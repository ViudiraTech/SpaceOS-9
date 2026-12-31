//! Server-side chrome for X11 clients which do not draw their own decorations.
//! Four sibling strips provide exact input and non-composited drawing without
//! reparenting the client or intercepting events in its content area.

use super::{Managed, Shell};
use crate::draw::{Canvas, Rect, Sprite};
use crate::icons::{self, Icon};
use crate::ui::{self, CaptionHit};
use crate::x11::{CursorKind, Result, X};
use uxconf::ButtonLayout;
use x11rb::protocol::xproto::{
    AtomEnum, ButtonPressEvent, ConfigureWindowAux, ConnectionExt, EventMask, PropMode, StackMode,
    Window,
};
use x11rb::wrapper::ConnectionExt as WrapperExt;

pub(super) const BORDER: i32 = 5;

pub(super) struct Frame {
    pub(super) strips: [Window; 4],
    pub(super) title: Option<Canvas>,
    pub(super) rects: [Rect; 4],
    pub(super) restore: Option<Rect>,
    pub(super) active: bool,
    mapped: bool,
    hover: CaptionHit,
    click: Option<(u32, i16, i16)>,
}

fn property(x: &X, window: Window, atom: u32, kind: AtomEnum) -> Vec<u32> {
    x.conn
        .get_property(false, window, atom, kind, 0, 8)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(Iterator::collect))
        .unwrap_or_default()
}

pub(super) fn wanted(x: &X, window: Window) -> bool {
    let a = &x.atoms;
    let kinds = property(x, window, a.net_wm_type, AtomEnum::ATOM);
    if !kinds.is_empty()
        && !kinds
            .iter()
            .any(|k| *k == a.net_wm_type_normal || *k == a.net_wm_type_dialog)
    {
        return false;
    }
    if x.get_glass_extents(window).is_some()
        || x11rb::properties::WmClass::get(&x.conn, window)
            .ok()
            .and_then(|c| c.reply().ok())
            .flatten()
            .is_some_and(|c| c.class().eq_ignore_ascii_case(b"Spui"))
    {
        return false;
    }
    if property(x, window, a.gtk_frame_extents, AtomEnum::CARDINAL).len() == 4 {
        return false;
    }
    let motif = property(x, window, a.motif_wm_hints, AtomEnum::ANY);
    !matches!(motif.as_slice(), [flags, _, 0, ..] if flags & 2 != 0)
}

fn client_rect(m: &Managed) -> Rect {
    Rect::new(m.x.into(), m.y.into(), m.width.into(), m.height.into())
}

fn strips(r: Rect, title: i32, border: i32) -> [Rect; 4] {
    [
        Rect::new(r.x - border, r.y - title, r.w + 2 * border, title),
        Rect::new(r.x - border, r.y, border, r.h),
        Rect::new(r.right(), r.y, border, r.h),
        Rect::new(r.x - border, r.bottom(), r.w + 2 * border, border),
    ]
}

pub(crate) fn paint_icon(
    canvas: &mut Canvas,
    fallback: Icon,
    sprite: Option<&Sprite>,
    x: i32,
    y: i32,
    size: i32,
) {
    if let Some(sprite) = sprite {
        let (w, h) =
            crate::compositor::fit_aspect(sprite.width as i32, sprite.height as i32, size, size);
        canvas.blit_sprite_stretched_tint(
            Rect::new(x + (size - w) / 2, y + (size - h) / 2, w, h),
            sprite,
            None,
            255,
        );
    } else {
        icons::draw(canvas, fallback, x, y, size.max(1) as u32, None);
    }
}

impl Shell {
    pub(super) fn client_icon(&self, window: Window) -> Option<Sprite> {
        let fallback = self
            .x
            .get_icon_name(window)
            .ok()
            .flatten()
            .and_then(|n| Icon::from_prop_name(&n));
        if fallback.is_some() {
            None
        } else {
            super::client_icon::load(&self.x, window)
        }
    }

    pub(super) fn frame_owner(&self, window: Window) -> Option<(Window, usize)> {
        self.windows.iter().find_map(|m| {
            m.frame
                .as_ref()?
                .strips
                .iter()
                .position(|&id| id == window)
                .map(|part| (m.window, part))
        })
    }

    pub(super) fn update_frame_policy(&mut self, window: Window) -> Result<()> {
        let Some(i) = self.windows.iter().position(|m| m.window == window) else {
            return Ok(());
        };
        if wanted(&self.x, window) {
            if self.windows[i].frame.is_none() {
                let mut ids = [0; 4];
                for id in &mut ids {
                    *id = self.x.generate_id()?;
                    self.x.create_window(
                        *id,
                        self.x.root,
                        0,
                        0,
                        1,
                        1,
                        true,
                        EventMask::EXPOSURE
                            | EventMask::BUTTON_PRESS
                            | EventMask::POINTER_MOTION
                            | EventMask::LEAVE_WINDOW,
                        self.theme.window_border,
                    )?;
                }
                self.windows[i].frame = Some(Frame {
                    strips: ids,
                    title: None,
                    rects: [Rect::default(); 4],
                    restore: None,
                    active: false,
                    mapped: false,
                    hover: CaptionHit::None,
                    click: None,
                });
            }
            self.sync_frame(window, true)?;
            self.raise_chrome_above_clients()?;
        } else if let Some(frame) = self.windows[i].frame.take() {
            self.drop_frame(frame);
            self.frame_extents(window, [0; 4])?;
        }
        Ok(())
    }

    fn frame_extents(&self, window: Window, extents: [u32; 4]) -> Result<()> {
        self.x.conn.change_property32(
            PropMode::REPLACE,
            window,
            self.x.atoms.net_frame_extents,
            AtomEnum::CARDINAL,
            &extents,
        )?;
        Ok(())
    }

    pub(super) fn drop_frame(&mut self, frame: Frame) {
        for (id, r) in frame.strips.into_iter().zip(frame.rects) {
            let _ = self.x.destroy(id);
            self.comp.mark_dirty(r);
            if let Some(direct) = &mut self.comp.direct {
                direct.evict_window(id);
            }
        }
    }

    pub(super) fn refresh_frames(&mut self) -> Result<()> {
        let windows: Vec<_> = self
            .windows
            .iter()
            .filter(|m| m.frame.is_some())
            .map(|m| m.window)
            .collect();
        for window in windows {
            self.sync_frame(window, false)?;
        }
        Ok(())
    }

    pub(super) fn invalidate_client_frames(&mut self) {
        for m in &mut self.windows {
            if let Some(f) = &mut m.frame {
                f.title = None;
            }
        }
    }

    pub(super) fn sync_frame(&mut self, window: Window, redraw: bool) -> Result<()> {
        let Some(m) = self.windows.iter_mut().find(|m| m.window == window) else {
            return Ok(());
        };
        let client = client_rect(m);
        let Some(f) = &mut m.frame else { return Ok(()) };
        let maximized = f.restore.is_some();
        let border = if maximized { 0 } else { BORDER };
        let title = self.theme.titlebar_height();
        let rects = strips(client, title, border);
        let active = self.active == Some(window);
        let repaint = redraw
            || f.title.as_ref().is_none_or(|c| {
                c.width != rects[0].w as usize
                    || c.height != title as usize
                    || c.is_argb() != (self.comp.active && self.theme.is_vortexglass())
            })
            || f.active != active;
        let resized = f.rects != rects;
        if resized || repaint || f.mapped == m.minimized {
            for r in f.rects.into_iter().chain(rects) {
                self.comp.mark_dirty(r);
            }
        }
        let was_mapped = f.mapped;
        for (part, id) in f.strips.into_iter().enumerate() {
            let r = rects[part];
            if r.is_empty() || m.minimized {
                if f.mapped {
                    self.x.unmap(id)?;
                }
                continue;
            }
            if resized || !f.mapped {
                self.x
                    .move_resize(id, r.x as i16, r.y as i16, r.w as u16, r.h as u16)?;
                self.x.map(id)?;
            }
        }
        if resized || !f.mapped {
            Self::stack_frame(&self.x, window, f)?;
            if f.rects[0].h != title || f.rects[1].w != border {
                self.x.conn.change_property32(
                    PropMode::REPLACE,
                    window,
                    self.x.atoms.net_frame_extents,
                    AtomEnum::CARDINAL,
                    &[border as u32, border as u32, title as u32, border as u32],
                )?;
            }
        }
        f.mapped = !m.minimized;
        f.rects = rects;
        f.active = active;
        if m.minimized {
            return Ok(());
        }
        if repaint {
            let glass = self.comp.active && self.theme.is_vortexglass();
            let mut canvas = Canvas::new(
                rects[0].w as usize,
                title as usize,
                if glass { 0 } else { self.theme.titlebar },
            );
            canvas.set_argb(glass);
            if rects[0].w >= 32 {
                ui::titlebar_with_icon(
                    &mut canvas,
                    &mut self.text,
                    &self.theme,
                    rects[0].w,
                    m.icon,
                    &m.title,
                    active,
                    maximized,
                    self.config.wm_button_layout == ButtonLayout::Left,
                    f.hover,
                    m.app_icon.as_ref(),
                );
            }
            if !glass {
                canvas.enforce_opaque_rect(canvas.bounds());
            }
            if let Some(direct) = &mut self.comp.direct {
                direct.evict_window(f.strips[0]);
            }
            f.title = Some(canvas);
        }
        if !self.comp.active && (repaint || resized || !was_mapped) {
            if let Some(c) = &f.title {
                self.x.put_canvas(f.strips[0], c, c.bounds())?;
            }
            for (id, r) in f.strips.into_iter().zip(rects).skip(1) {
                if r.is_empty() {
                    continue;
                }
                let c = Canvas::new(r.w as usize, r.h as usize, self.theme.window_border);
                self.x.put_canvas(id, &c, c.bounds())?;
            }
        }
        Ok(())
    }

    pub(super) fn stack_frame(x: &X, owner: Window, frame: &Frame) -> Result<()> {
        let mut sibling = owner;
        for id in frame.strips {
            x.conn.configure_window(
                id,
                &ConfigureWindowAux::new()
                    .sibling(sibling)
                    .stack_mode(StackMode::ABOVE),
            )?;
            sibling = id;
        }
        Ok(())
    }

    fn frame_hit(&self, window: Window, part: usize, x: i32, y: i32) -> (CaptionHit, u32) {
        let Some(f) = self
            .windows
            .iter()
            .find(|m| m.window == window)
            .and_then(|m| m.frame.as_ref())
        else {
            return (CaptionHit::None, 0);
        };
        let w = f.rects[part].w;
        match part {
            0 => {
                let hit = ui::hit_caption_for(
                    &self.theme,
                    w,
                    x,
                    y,
                    self.config.wm_button_layout == ButtonLayout::Left,
                );
                if hit != CaptionHit::None || f.restore.is_some() {
                    return (hit, 0);
                }
                let m = if y < BORDER {
                    if x < 12 {
                        1
                    } else if x >= w - 12 {
                        3
                    } else {
                        2
                    }
                } else {
                    0
                };
                (hit, m)
            }
            1 => (
                CaptionHit::None,
                if y >= f.rects[part].h - 12 { 7 } else { 8 },
            ),
            2 => (
                CaptionHit::None,
                if y >= f.rects[part].h - 12 { 5 } else { 4 },
            ),
            _ => (
                CaptionHit::None,
                if x < 12 {
                    7
                } else if x >= w - 12 {
                    5
                } else {
                    6
                },
            ),
        }
    }

    pub(super) fn set_frame_hover(&mut self, window: Window, hover: CaptionHit) -> Result<()> {
        if let Some(f) = self
            .windows
            .iter_mut()
            .find(|m| m.window == window)
            .and_then(|m| m.frame.as_mut())
            && f.hover != hover
        {
            f.hover = hover;
            self.sync_frame(window, true)?;
        }
        Ok(())
    }

    pub(super) fn frame_motion(
        &mut self,
        window: Window,
        part: usize,
        x: i32,
        y: i32,
    ) -> Result<()> {
        let (hit, mode) = self.frame_hit(window, part, x, y);
        if let Some(f) = self
            .windows
            .iter()
            .find(|m| m.window == window)
            .and_then(|m| m.frame.as_ref())
        {
            self.x.set_cursor(
                f.strips[part],
                match mode {
                    1 | 5 => CursorKind::ResizeDiagF,
                    3 | 7 => CursorKind::ResizeDiagB,
                    2 | 6 => CursorKind::ResizeV,
                    4 | 8 => CursorKind::ResizeH,
                    _ => CursorKind::Default,
                },
            )?;
        }
        self.set_frame_hover(window, hit)
    }

    pub(super) fn frame_press(
        &mut self,
        window: Window,
        part: usize,
        e: ButtonPressEvent,
    ) -> Result<()> {
        if e.detail != 1 {
            return Ok(());
        }
        self.activate_at(window, e.time)?;
        let (hit, mode) = self.frame_hit(window, part, e.event_x.into(), e.event_y.into());
        match hit {
            CaptionHit::Close => self.x.send_delete(window),
            CaptionHit::Minimize => self.minimize_window(window),
            CaptionHit::Maximize => self.toggle_frame_max(window),
            CaptionHit::None => {
                if let Some(f) = self
                    .windows
                    .iter_mut()
                    .find(|m| m.window == window)
                    .and_then(|m| m.frame.as_mut())
                {
                    if mode == 0 {
                        let double = f.click.take().is_some_and(|(t, x, y)| {
                            e.time.wrapping_sub(t) < 400
                                && e.root_x.abs_diff(x) < 5
                                && e.root_y.abs_diff(y) < 5
                        });
                        if double {
                            return self.toggle_frame_max(window);
                        }
                        f.click = Some((e.time, e.root_x, e.root_y));
                        if f.restore.is_some() {
                            return Ok(());
                        }
                    }
                }
                self.start_wm_drag(window, mode, e.root_x.into(), e.root_y.into(), None, 1)
            }
        }
    }

    fn toggle_frame_max(&mut self, window: Window) -> Result<()> {
        let (top, height) = self.work_area_vertical();
        let Some(m) = self.windows.iter_mut().find(|m| m.window == window) else {
            return Ok(());
        };
        let current = client_rect(m);
        let Some(f) = m.frame.as_mut() else {
            return Ok(());
        };
        let target = if let Some(r) = f.restore.take() {
            r
        } else {
            f.restore = Some(current);
            let title = self.theme.titlebar_height();
            Rect::new(0, top + title, self.x.width.into(), (height - title).max(1))
        };
        self.x.move_resize(
            window,
            target.x as i16,
            target.y as i16,
            target.w as u16,
            target.h as u16,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strips_surround_client_without_intercepting_it() {
        let r = Rect::new(20, 50, 360, 200);
        for b in [0, BORDER] {
            let rects = strips(r, 30, b);
            assert!(rects.iter().all(|s| s.intersect(r).is_empty()));
            assert_eq!(rects[0].bottom(), r.y);
            assert_eq!(rects[3].y, r.bottom());
        }
    }
}
