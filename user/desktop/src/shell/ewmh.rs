//! Window geometry and state shared by the X11 protocol and shell decorations.
use super::{Shell, client_frame};
use crate::{draw::Rect, x11::Result};
use x11rb::protocol::xproto::{
    AtomEnum, CONFIGURE_NOTIFY_EVENT, ClientMessageEvent, ConfigWindow, ConfigureNotifyEvent,
    ConfigureRequestEvent, ConnectionExt, EventMask, PropMode, Window,
};
use x11rb::wrapper::ConnectionExt as _;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct WindowState {
    pub(super) fullscreen: bool,
    pub(super) max_horz: bool,
    pub(super) max_vert: bool,
}

impl WindowState {
    pub(super) fn maximized(self) -> bool {
        self.max_horz && self.max_vert
    }

    pub(super) fn constrained(self) -> bool {
        self.fullscreen || self.max_horz || self.max_vert
    }
}

impl Shell {
    pub(super) fn read_window_state(&self, window: Window) -> WindowState {
        let a = &self.x.atoms;
        let Some(reply) = self
            .x
            .conn
            .get_property(false, window, a.net_wm_state, AtomEnum::ATOM, 0, 32)
            .ok()
            .and_then(|request| request.reply().ok())
        else {
            return WindowState::default();
        };
        let mut state = WindowState::default();
        for atom in reply.value32().into_iter().flatten() {
            state.fullscreen |= atom == a.net_wm_state_fullscreen;
            state.max_horz |= atom == a.net_wm_state_max_horz;
            state.max_vert |= atom == a.net_wm_state_max_vert;
        }
        state
    }

    pub(super) fn publish_window_state(&self, window: Window) -> Result<()> {
        let Some(m) = self.windows.iter().find(|m| m.window == window) else {
            return Ok(());
        };
        let a = &self.x.atoms;
        let states: Vec<_> = [
            (m.state.fullscreen, a.net_wm_state_fullscreen),
            (m.state.max_horz, a.net_wm_state_max_horz),
            (m.state.max_vert, a.net_wm_state_max_vert),
            (m.minimized, a.net_wm_state_hidden),
        ]
        .into_iter()
        .filter_map(|(enabled, atom)| enabled.then_some(atom))
        .collect();
        self.x.conn.change_property32(
            PropMode::REPLACE,
            window,
            a.net_wm_state,
            AtomEnum::ATOM,
            &states,
        )?;
        self.x.conn.change_property32(
            PropMode::REPLACE,
            window,
            a.wm_state,
            a.wm_state,
            &[if m.minimized { 3 } else { 1 }, 0],
        )?;
        Ok(())
    }

    pub(super) fn publish_workarea(&self) -> Result<()> {
        let (top, height) = self.work_area_vertical();
        self.x.conn.change_property32(
            PropMode::REPLACE,
            self.x.root,
            self.x.atoms.net_workarea,
            AtomEnum::CARDINAL,
            &[0, top as u32, self.x.width.into(), height as u32],
        )?;
        Ok(())
    }

    pub(super) fn fullscreen_above_panel(&self) -> Option<Window> {
        self.z_stack
            .iter()
            .rev()
            .find_map(|window| {
                self.windows
                    .iter()
                    .find(|m| m.window == *window && !m.minimized)
            })
            .filter(|m| m.state.fullscreen)
            .map(|m| m.window)
    }

    fn state_geometry(&self, state: WindowState, normal: Rect, decorated: bool) -> Rect {
        if state.fullscreen {
            return Rect::new(0, 0, self.x.width.into(), self.x.height.into());
        }
        let (top, height) = self.work_area_vertical();
        let title = if decorated {
            self.theme.titlebar_height()
        } else {
            0
        };
        let border = if decorated && !state.maximized() {
            client_frame::BORDER
        } else {
            0
        };
        let mut rect = normal;
        if state.max_horz {
            rect.x = border;
            rect.w = (i32::from(self.x.width) - 2 * border).max(1);
        }
        if state.max_vert {
            rect.y = top + title;
            rect.h = (height - title - border).max(1);
        }
        rect
    }

    pub(super) fn apply_client_geometry(&mut self, window: Window, rect: Rect) -> Result<()> {
        let Some(m) = self.windows.iter_mut().find(|m| m.window == window) else {
            return Ok(());
        };
        m.x = rect.x.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
        m.y = rect.y.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
        m.width = rect.w.clamp(1, u16::MAX.into()) as u16;
        m.height = rect.h.clamp(1, u16::MAX.into()) as u16;
        self.x.move_resize(window, m.x, m.y, m.width, m.height)?;
        self.sync_frame(window, true)?;
        self.comp.mark_full_dirty();
        Ok(())
    }

    pub(super) fn set_window_state(&mut self, window: Window, state: WindowState) -> Result<()> {
        let Some(i) = self.windows.iter().position(|m| m.window == window) else {
            return Ok(());
        };
        let m = &mut self.windows[i];
        if m.state == state {
            return Ok(());
        }
        let normal = m.restore.unwrap_or_else(|| client_frame::client_rect(m));
        m.restore = state.constrained().then_some(normal);
        m.state = state;
        let decorated = client_frame::wanted(&self.x, window);
        let rect = self.state_geometry(state, normal, decorated);
        self.apply_client_geometry(window, rect)?;
        self.update_frame_policy(window)?;
        self.publish_window_state(window)?;
        self.raise_chrome_above_clients()?;
        Ok(())
    }

    pub(super) fn reflow_window_states(&mut self) -> Result<()> {
        let constrained: Vec<_> = self
            .windows
            .iter()
            .filter_map(|m| {
                let normal = m.restore?;
                Some((
                    m.window,
                    self.state_geometry(m.state, normal, m.frame.is_some()),
                ))
            })
            .collect();
        for (window, rect) in constrained {
            self.apply_client_geometry(window, rect)?;
        }
        Ok(())
    }

    pub(super) fn toggle_frame_max(&mut self, window: Window) -> Result<()> {
        let Some(m) = self.windows.iter().find(|m| m.window == window) else {
            return Ok(());
        };
        let maximize = !m.state.maximized();
        self.set_window_state(
            window,
            WindowState {
                max_horz: maximize,
                max_vert: maximize,
                ..m.state
            },
        )
    }

    pub(super) fn maximize_snapped_window(&mut self, window: Window, normal: Rect) -> Result<()> {
        if let Some(m) = self.windows.iter_mut().find(|m| m.window == window) {
            m.restore = Some(normal);
        }
        self.set_window_state(
            window,
            WindowState {
                max_horz: true,
                max_vert: true,
                fullscreen: false,
            },
        )
    }

    pub(super) fn handle_ewmh_message(&mut self, e: ClientMessageEvent) -> Result<bool> {
        if e.format != 32 {
            return Ok(false);
        }
        let a = &self.x.atoms;
        let data = e.data.as_data32();
        if e.type_ == a.net_request_frame_extents {
            let extents = if client_frame::wanted(&self.x, e.window) {
                let border = client_frame::BORDER as u32;
                [border, border, self.theme.titlebar_height() as u32, border]
            } else {
                [0; 4]
            };
            self.frame_extents(e.window, extents)?;
        } else if e.type_ == a.wm_change_state && data[0] == 3 {
            self.minimize_window(e.window)?;
        } else if e.type_ == a.net_wm_state {
            if data[0] > 2 {
                return Ok(true);
            }
            if let Some(m) = self.windows.iter().find(|m| m.window == e.window) {
                let mut state = m.state;
                for atom in [data[1], if data[2] != data[1] { data[2] } else { 0 }] {
                    let flag = if atom == a.net_wm_state_max_horz {
                        &mut state.max_horz
                    } else if atom == a.net_wm_state_max_vert {
                        &mut state.max_vert
                    } else if atom == a.net_wm_state_fullscreen {
                        &mut state.fullscreen
                    } else {
                        continue;
                    };
                    *flag = match data[0] {
                        0 => false,
                        1 => true,
                        _ => !*flag,
                    };
                }
                self.set_window_state(e.window, state)?;
            }
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn keep_window_state_geometry(&mut self, e: ConfigureRequestEvent) -> Result<bool> {
        let Some(m) = self.windows.iter_mut().find(|m| m.window == e.window) else {
            return Ok(false);
        };
        let Some(mut normal) = m.restore else {
            return Ok(false);
        };
        let mask = e.value_mask;
        if !m.state.fullscreen && !m.state.max_horz {
            if mask.contains(ConfigWindow::X) {
                normal.x = e.x.into();
            }
            if mask.contains(ConfigWindow::WIDTH) {
                normal.w = e.width.into();
            }
        }
        if !m.state.fullscreen && !m.state.max_vert {
            if mask.contains(ConfigWindow::Y) {
                normal.y = e.y.into();
            }
            if mask.contains(ConfigWindow::HEIGHT) {
                normal.h = e.height.into();
            }
        }
        m.restore = Some(normal);
        let (state, decorated) = (m.state, m.frame.is_some());
        let rect = self.state_geometry(state, normal, decorated);
        self.apply_client_geometry(e.window, rect)?;
        let Some(m) = self.windows.iter().find(|m| m.window == e.window) else {
            return Ok(true);
        };
        self.x.conn.send_event(
            false,
            e.window,
            EventMask::STRUCTURE_NOTIFY,
            ConfigureNotifyEvent {
                response_type: CONFIGURE_NOTIFY_EVENT,
                sequence: 0,
                event: e.window,
                window: e.window,
                above_sibling: x11rb::NONE,
                x: m.x,
                y: m.y,
                width: m.width,
                height: m.height,
                border_width: 0,
                override_redirect: false,
            },
        )?;
        Ok(true)
    }
}

pub(super) fn constrain_drag_size(
    hints: &x11rb::properties::WmSizeHints,
    width: i32,
    height: i32,
) -> (i32, i32) {
    let base = hints.base_size.or(hints.min_size).unwrap_or((0, 0));
    let min = hints.min_size.or(hints.base_size).unwrap_or((1, 1));
    let max = hints.max_size.unwrap_or((65535, 65535));
    let step = hints.size_increment.unwrap_or((1, 1));
    fn axis(value: i32, base: i32, min: i32, max: i32, step: i32) -> i32 {
        let min = min.clamp(1, 65535);
        let max = max.clamp(min, 65535);
        let value = value.clamp(min, max);
        let base = base.clamp(0, max);
        let step = step.clamp(1, 65535);
        let rounded = value - (value - base).rem_euclid(step);
        if rounded >= min {
            rounded
        } else if rounded + step <= max {
            rounded + step
        } else {
            value
        }
    }
    let w = axis(width, base.0, min.0, max.0, step.0);
    let h = axis(height, base.1, min.1, max.1, step.1);
    let Some((lo, hi)) = hints.aspect else {
        return (w, h);
    };
    let (wn, hn) = (i64::from(w), i64::from(h));
    let rounded_width = if lo.numerator > 0
        && lo.denominator > 0
        && wn * i64::from(lo.denominator) < hn * i64::from(lo.numerator)
    {
        let (num, den) = (i64::from(lo.numerator), i64::from(lo.denominator));
        ((hn * num + den - 1) / den + i64::from(step.0.clamp(1, 65535)) - 1).min(65535)
    } else if hi.numerator > 0
        && hi.denominator > 0
        && wn * i64::from(hi.denominator) > hn * i64::from(hi.numerator)
    {
        (hn * i64::from(hi.numerator) / i64::from(hi.denominator)).min(65535)
    } else {
        return (w, h);
    };
    (axis(rounded_width as i32, base.0, min.0, max.0, step.0), h)
}
