/*
 *
 *       user/spui_ui/src/ui.rs
 *       Native SPUI 4.0 chrome, buttons, switches, segmented controls and scrollbars
 *
 *       2026/10/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Compact native desktop controls: 34px single-line window titlebar with
//! left- or right-aligned Minimize / Maximize-Restore / Close buttons, flat
//! 1px-bordered surfaces, buttons, switches, segmented controls, color swatches,
//! text inputs and scrollbars.

use crate::draw::{mix, Canvas, Rect, Sprite};
use crate::icons::{self, Icon};
use crate::text::{Face, TextRenderer};
use crate::theme::{Theme, RADIUS_CONTROL, TITLEBAR_HEIGHT, VORTEX_TITLEBAR_HEIGHT};
use crate::vortex::{self, WinBtnKind};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

pub const MOTION_TOGGLE: f32 = 0.18;
pub const MOTION_INDICATOR: f32 = 0.22;
pub const MOTION_SCROLL: f32 = 0.17;
#[allow(dead_code)]
pub const MOTION_HOVER: f32 = 0.12;
pub const MOTION_PRESS: f32 = 0.095;
pub const SCROLLBAR_HIT_W: i32 = 12;

/// Material/iOS-style decelerating curve: fast response, gentle settle.
#[inline]
pub fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WidgetId(pub u64);

impl WidgetId {
    pub fn new<T: Hash>(val: T) -> Self {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        val.hash(&mut hasher);
        Self(hasher.finish())
    }
}

pub trait IntoWidgetId {
    fn into_widget_id(self) -> WidgetId;
}

impl<T: Hash> IntoWidgetId for T {
    fn into_widget_id(self) -> WidgetId {
        WidgetId::new(self)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FloatTween {
    from: f32,
    to: f32,
    start: Instant,
    duration: f32,
}

impl FloatTween {
    pub fn new(value: f32) -> Self {
        Self {
            from: value,
            to: value,
            start: Instant::now(),
            duration: 0.0,
        }
    }

    pub fn set_target(&mut self, target: f32, now: Instant, duration: f32) {
        if (target - self.to).abs() <= f32::EPSILON {
            return;
        }
        self.from = self.value(now);
        self.to = target;
        self.start = now;
        self.duration = duration;
    }

    pub fn value(&self, now: Instant) -> f32 {
        if self.duration <= 0.0 {
            return self.to;
        }
        let t = (now.saturating_duration_since(self.start).as_secs_f32() / self.duration)
            .clamp(0.0, 1.0);
        self.from + (self.to - self.from) * ease_out_cubic(t)
    }

    pub fn active(&self, now: Instant) -> bool {
        self.duration > 0.0
            && now.saturating_duration_since(self.start).as_secs_f32() < self.duration
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RectTween {
    from: [f32; 4],
    to: [f32; 4],
    start: Instant,
    duration: f32,
}

impl RectTween {
    pub fn new(rect: Rect) -> Self {
        let value = [rect.x as f32, rect.y as f32, rect.w as f32, rect.h as f32];
        Self {
            from: value,
            to: value,
            start: Instant::now(),
            duration: 0.0,
        }
    }

    pub fn set_target(&mut self, rect: Rect, now: Instant, duration: f32) {
        let target = [rect.x as f32, rect.y as f32, rect.w as f32, rect.h as f32];
        if self.to == target {
            return;
        }
        let current = self.value(now);
        self.from = [
            current.x as f32,
            current.y as f32,
            current.w as f32,
            current.h as f32,
        ];
        self.to = target;
        self.start = now;
        self.duration = duration;
    }

    pub fn value(&self, now: Instant) -> Rect {
        if self.duration <= 0.0 {
            return rect_from_values(self.to);
        }
        let t = (now.saturating_duration_since(self.start).as_secs_f32() / self.duration)
            .clamp(0.0, 1.0);
        let eased = ease_out_cubic(t);
        let mut value = [0.0; 4];
        for index in 0..4 {
            value[index] = self.from[index] + (self.to[index] - self.from[index]) * eased;
        }
        rect_from_values(value)
    }

    pub fn active(&self, now: Instant) -> bool {
        self.duration > 0.0
            && now.saturating_duration_since(self.start).as_secs_f32() < self.duration
    }
}

fn rect_from_values(value: [f32; 4]) -> Rect {
    Rect::new(
        value[0].round() as i32,
        value[1].round() as i32,
        value[2].round() as i32,
        value[3].round() as i32,
    )
}

#[derive(Default)]
pub struct AnimationManager {
    toggles: HashMap<WidgetId, FloatTween>,
    rects: HashMap<WidgetId, RectTween>,
    floats: HashMap<WidgetId, FloatTween>,
    scroll_deadlines: HashMap<WidgetId, Instant>,
    pointer_down: bool,
    press_origin: (i32, i32),
    pointer_pos: (i32, i32),
    press_until: Option<Instant>,
}

impl AnimationManager {
    pub fn animate_bool(&mut self, id: WidgetId, target: bool, duration: f32) -> f32 {
        let desired = if target { 1.0 } else { 0.0 };
        let now = Instant::now();
        let tween = self
            .toggles
            .entry(id)
            .or_insert_with(|| FloatTween::new(desired));
        tween.set_target(desired, now, duration);
        tween.value(now)
    }

    pub fn animate_rect(&mut self, id: WidgetId, target: Rect, duration: f32) -> Rect {
        let now = Instant::now();
        let tween = self
            .rects
            .entry(id)
            .or_insert_with(|| RectTween::new(target));
        tween.set_target(target, now, duration);
        tween.value(now)
    }

    pub fn animate_float(&mut self, id: WidgetId, target: f32, duration: f32) -> f32 {
        let now = Instant::now();
        let tween = self
            .floats
            .entry(id)
            .or_insert_with(|| FloatTween::new(target));
        tween.set_target(target, now, duration);
        tween.value(now)
    }

    pub fn keep_scroll_alive(&mut self, id: WidgetId, duration: f32) {
        if duration <= 0.0 {
            self.scroll_deadlines.remove(&id);
        } else {
            self.scroll_deadlines.insert(
                id,
                Instant::now() + Duration::from_secs_f32(duration + 0.02),
            );
        }
    }

    pub fn notify_pointer_button(&mut self, x: i32, y: i32, button: u8, down: bool) {
        if button != 1 {
            return;
        }
        self.pointer_pos = (x, y);
        if down {
            self.pointer_down = true;
            self.press_origin = (x, y);
            self.press_until = Some(Instant::now() + Duration::from_secs_f32(MOTION_PRESS));
        } else {
            self.pointer_down = false;
        }
    }

    pub fn notify_pointer_motion(&mut self, x: i32, y: i32, button1_held: bool) {
        self.pointer_pos = (x, y);
        if !button1_held {
            self.pointer_down = false;
        }
    }

    pub fn notify_pointer_leave(&mut self) {
        self.pointer_down = false;
    }

    pub fn is_rect_pressed(&self, rect: Rect) -> bool {
        if rect.is_empty() || !rect.contains(self.press_origin.0, self.press_origin.1) {
            return false;
        }
        if !rect.contains(self.pointer_pos.0, self.pointer_pos.1) {
            return false;
        }
        if self.pointer_down {
            return true;
        }
        self.press_until.is_some_and(|until| Instant::now() < until)
    }

    pub fn has_active(&self) -> bool {
        let now = Instant::now();
        self.toggles.values().any(|t| t.active(now))
            || self.rects.values().any(|t| t.active(now))
            || self.floats.values().any(|t| t.active(now))
            || self.scroll_deadlines.values().any(|&until| now < until)
            || self.press_until.is_some_and(|until| now < until)
    }
}

thread_local! {
    static ANIM_MGR: std::cell::RefCell<AnimationManager> = std::cell::RefCell::new(AnimationManager::default());
}

pub fn animate_bool(id: impl IntoWidgetId, target: bool, duration: f32) -> f32 {
    let wid = id.into_widget_id();
    ANIM_MGR.with(|m| m.borrow_mut().animate_bool(wid, target, duration))
}

pub fn animate_rect(id: impl IntoWidgetId, target: Rect, duration: f32) -> Rect {
    let wid = id.into_widget_id();
    ANIM_MGR.with(|m| m.borrow_mut().animate_rect(wid, target, duration))
}

pub fn animate_float(id: impl IntoWidgetId, target: f32, duration: f32) -> f32 {
    let wid = id.into_widget_id();
    ANIM_MGR.with(|m| m.borrow_mut().animate_float(wid, target, duration))
}

pub fn notify_pointer_button(x: i32, y: i32, button: u8, down: bool) {
    ANIM_MGR.with(|m| m.borrow_mut().notify_pointer_button(x, y, button, down));
}

pub fn notify_pointer_motion(x: i32, y: i32, button1_held: bool) {
    ANIM_MGR.with(|m| m.borrow_mut().notify_pointer_motion(x, y, button1_held));
}

pub fn notify_pointer_leave() {
    ANIM_MGR.with(|m| m.borrow_mut().notify_pointer_leave());
}

pub fn is_rect_pressed(rect: Rect) -> bool {
    ANIM_MGR.with(|m| m.borrow().is_rect_pressed(rect))
}

pub fn has_active_animations() -> bool {
    ANIM_MGR.with(|m| m.borrow().has_active())
}

fn keep_scroll_alive(id: WidgetId, duration: f32) {
    ANIM_MGR.with(|m| m.borrow_mut().keep_scroll_alive(id, duration));
}

pub const CAPTION_BTN_W: i32 = 42;
const WIN98_CAPTION_BTN_W: i32 = 18;
const WIN98_CAPTION_BTN_H: i32 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptionHit {
    None,
    Minimize,
    Maximize,
    Close,
}

#[inline]
pub fn raised_bevel(canvas: &mut Canvas, theme: &Theme, rect: Rect) {
    canvas.bevel(
        rect,
        theme.bevel_light,
        theme.bevel_hi,
        theme.bevel_dark,
        theme.bevel_shadow,
    );
}

#[inline]
pub fn sunken_bevel(canvas: &mut Canvas, theme: &Theme, rect: Rect) {
    canvas.bevel(
        rect,
        theme.bevel_shadow,
        theme.bevel_dark,
        theme.bevel_light,
        theme.bevel_hi,
    );
}

#[inline]
pub fn window_outer_bevel(canvas: &mut Canvas, theme: &Theme, rect: Rect) {
    canvas.bevel(
        rect,
        theme.bevel_hi,
        theme.bevel_light,
        theme.bevel_dark,
        theme.bevel_shadow,
    );
}

/// Fill a list/navigation row background and return the high-contrast foreground color.
pub fn list_item_bg(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    selected: bool,
    hovered: bool,
) -> u32 {
    if let Some(skin) = theme.skin() {
        let ctrl = &skin.controls;
        let r = ctrl.list_item_radius;
        if selected {
            ctrl.list_item_selected.paint(canvas, rect, [r; 4]);
            return ctrl.list_item_selected_text;
        } else if hovered {
            ctrl.list_item_hover.paint(canvas, rect, [r; 4]);
        }
        return theme.text;
    }
    if theme.is_win98() {
        if selected {
            canvas.fill(rect, theme.selection_bg);
            theme.selection_text
        } else {
            if hovered {
                canvas.fill(rect, theme.panel_hover);
            }
            theme.text
        }
    } else if theme.is_vortexglass() {
        let dark = theme.is_dark();
        if selected {
            let (top_c, bot_c) = if dark {
                (
                    mix(0x22466e, theme.accent, 0.30),
                    mix(0x16314f, theme.accent, 0.25),
                )
            } else {
                (
                    mix(0xe1f0fe, theme.accent, 0.14),
                    mix(0xbddbfd, theme.accent, 0.20),
                )
            };
            canvas.rounded_rect(rect, RADIUS_CONTROL, bot_c, 0.96);
            canvas.with_clip(rect.inset(1), |c| {
                c.fill_gradient_v(rect.inset(1), top_c, bot_c, 1.0, 1.0);
            });
            canvas.rounded_border(rect, RADIUS_CONTROL, theme.aero_hover_border(), 0.92, 1);
            if rect.w > 4 && rect.h > 4 {
                canvas.rounded_border(
                    rect.inset(1),
                    (RADIUS_CONTROL - 1).max(1),
                    0xffffff,
                    if dark { 0.24 } else { 0.65 },
                    1,
                );
            }
        } else if hovered {
            let (top_c, bot_c) = if dark {
                (0x243446, 0x1a2736)
            } else {
                (0xf3f8ff, 0xe0eeff)
            };
            canvas.rounded_rect(rect, RADIUS_CONTROL, bot_c, 0.92);
            canvas.with_clip(rect.inset(1), |c| {
                c.fill_gradient_v(rect.inset(1), top_c, bot_c, 1.0, 1.0);
            });
            canvas.rounded_border(
                rect,
                RADIUS_CONTROL,
                if dark {
                    theme.aero_hover_border()
                } else {
                    0x9fc2e6
                },
                0.78,
                1,
            );
        }
        if dark {
            0xf2f7fd
        } else {
            0x0c1828
        }
    } else {
        if selected {
            canvas.rounded_rect(rect, RADIUS_CONTROL, theme.accent_soft, 1.0);
            if rect.h >= 20 {
                canvas.fill(Rect::new(rect.x, rect.y + 5, 3, rect.h - 10), theme.accent);
            }
        } else if hovered {
            canvas.rounded_rect(rect, RADIUS_CONTROL, theme.panel_hover, 1.0);
        }
        theme.text
    }
}

pub fn caption_button_rect(window_width: i32, kind: CaptionHit, buttons_left: bool) -> Rect {
    if buttons_left {
        match kind {
            CaptionHit::Close => Rect::new(0, 0, CAPTION_BTN_W, TITLEBAR_HEIGHT),
            CaptionHit::Minimize => Rect::new(CAPTION_BTN_W, 0, CAPTION_BTN_W, TITLEBAR_HEIGHT),
            CaptionHit::Maximize => Rect::new(CAPTION_BTN_W * 2, 0, CAPTION_BTN_W, TITLEBAR_HEIGHT),
            CaptionHit::None => Rect::default(),
        }
    } else {
        match kind {
            CaptionHit::Close => Rect::new(
                window_width - CAPTION_BTN_W,
                0,
                CAPTION_BTN_W,
                TITLEBAR_HEIGHT,
            ),
            CaptionHit::Maximize => Rect::new(
                window_width - CAPTION_BTN_W * 2,
                0,
                CAPTION_BTN_W,
                TITLEBAR_HEIGHT,
            ),
            CaptionHit::Minimize => Rect::new(
                window_width - CAPTION_BTN_W * 3,
                0,
                CAPTION_BTN_W,
                TITLEBAR_HEIGHT,
            ),
            CaptionHit::None => Rect::default(),
        }
    }
}

pub fn caption_button_rect_for(
    theme: &Theme,
    window_width: i32,
    kind: CaptionHit,
    buttons_left: bool,
) -> Rect {
    if let Some(skin) = theme.skin() {
        let cb = &skin.caption_buttons;
        let th = skin.titlebar.height;
        let bw = cb.width;
        let bh = cb.height;
        let gap = cb.gap;
        let mr = cb.margin_right;
        let y = if cb.margin_top > 0 {
            cb.margin_top
        } else {
            (th - bh) / 2
        };
        return if buttons_left {
            match kind {
                CaptionHit::Close => Rect::new(mr, y, bw, bh),
                CaptionHit::Minimize => Rect::new(mr + bw + gap, y, bw, bh),
                CaptionHit::Maximize => Rect::new(mr + (bw + gap) * 2, y, bw, bh),
                CaptionHit::None => Rect::default(),
            }
        } else {
            let right = (window_width - mr).max(bw * 3 + gap * 2 + 6);
            match kind {
                CaptionHit::Close => Rect::new(right - bw, y, bw, bh),
                CaptionHit::Maximize => Rect::new(right - bw * 2 - gap, y, bw, bh),
                CaptionHit::Minimize => Rect::new(right - bw * 3 - gap * 2, y, bw, bh),
                CaptionHit::None => Rect::default(),
            }
        };
    }
    if theme.is_vortexglass() {
        return if buttons_left {
            match kind {
                CaptionHit::Close => Rect::new(2, 1, 41, 18),
                CaptionHit::Maximize => Rect::new(43, 1, 26, 18),
                CaptionHit::Minimize => Rect::new(69, 1, 26, 18),
                CaptionHit::None => Rect::default(),
            }
        } else {
            match kind {
                CaptionHit::Close => Rect::new(window_width - 43, 1, 41, 18),
                CaptionHit::Maximize => Rect::new(window_width - 69, 1, 26, 18),
                CaptionHit::Minimize => Rect::new(window_width - 95, 1, 26, 18),
                CaptionHit::None => Rect::default(),
            }
        };
    }
    if !theme.is_win98() {
        return caption_button_rect(window_width, kind, buttons_left);
    }
    let th = theme.titlebar_height();
    let bar_h = (th - 4).max(WIN98_CAPTION_BTN_H);
    let y = 3 + (bar_h - WIN98_CAPTION_BTN_H) / 2;
    let bw = WIN98_CAPTION_BTN_W;
    let bh = WIN98_CAPTION_BTN_H;
    if buttons_left {
        match kind {
            CaptionHit::Close => Rect::new(5, y, bw, bh),
            CaptionHit::Maximize => Rect::new(5 + bw + 2, y, bw, bh),
            CaptionHit::Minimize => Rect::new(5 + bw * 2 + 2, y, bw, bh),
            CaptionHit::None => Rect::default(),
        }
    } else {
        let right = (window_width - 5).max(bw * 3 + 12);
        match kind {
            CaptionHit::Close => Rect::new(right - bw, y, bw, bh),
            CaptionHit::Maximize => Rect::new(right - bw * 2 - 2, y, bw, bh),
            CaptionHit::Minimize => Rect::new(right - bw * 3 - 2, y, bw, bh),
            CaptionHit::None => Rect::default(),
        }
    }
}

pub fn hit_caption_for(
    theme: &Theme,
    window_width: i32,
    x: i32,
    y: i32,
    buttons_left: bool,
) -> CaptionHit {
    let th = theme.titlebar_height();
    if y < 0 || y >= th {
        return CaptionHit::None;
    }
    for kind in [
        CaptionHit::Close,
        CaptionHit::Maximize,
        CaptionHit::Minimize,
    ] {
        if caption_button_rect_for(theme, window_width, kind, buttons_left).contains(x, y) {
            return kind;
        }
    }
    CaptionHit::None
}

fn draw_win98_caption_glyph(
    canvas: &mut Canvas,
    rect: Rect,
    kind: CaptionHit,
    maximized: bool,
    fg: u32,
) {
    match kind {
        CaptionHit::Minimize => {
            canvas.fill(Rect::new(rect.x + 4, rect.bottom() - 5, 7, 2), fg);
        }
        CaptionHit::Maximize => {
            if maximized {
                let bx = rect.x + 4;
                let by = rect.y + 3;
                canvas.border_1px(Rect::new(bx + 2, by, 7, 7), fg);
                canvas.fill(Rect::new(bx + 2, by + 1, 7, 1), fg);
                canvas.border_1px(Rect::new(bx, by + 3, 7, 7), fg);
                canvas.fill(Rect::new(bx, by + 4, 7, 1), fg);
            } else {
                let sq = Rect::new(rect.x + 4, rect.y + 3, 10, 9);
                canvas.border_1px(sq, fg);
                canvas.fill(Rect::new(sq.x, sq.y + 1, sq.w, 1), fg);
            }
        }
        CaptionHit::Close => {
            let cx = rect.x + 5;
            let cy = rect.y + 4;
            canvas.line(cx, cy, cx + 7, cy + 7, fg, 1.0);
            canvas.line(cx + 1, cy, cx + 7, cy + 6, fg, 1.0);
            canvas.line(cx + 7, cy, cx, cy + 7, fg, 1.0);
            canvas.line(cx + 6, cy, cx, cy + 6, fg, 1.0);
        }
        CaptionHit::None => {}
    }
}

fn draw_custom_caption_glyph(
    canvas: &mut Canvas,
    rect: Rect,
    kind: CaptionHit,
    maximized: bool,
    fg: u32,
) {
    if rect.w < 18 || rect.h < 18 {
        let cx = rect.x + rect.w / 2;
        let cy = rect.y + rect.h / 2;
        match kind {
            CaptionHit::Minimize => {
                let w = (rect.w - 6).max(4);
                canvas.fill(Rect::new(cx - w / 2, cy - 1, w, 2), fg);
            }
            CaptionHit::Maximize => {
                if maximized {
                    canvas.border_1px(Rect::new(cx - 2, cy - 3, 5, 5), fg);
                    canvas.border_1px(Rect::new(cx - 4, cy - 1, 5, 5), fg);
                } else {
                    canvas.border_1px(Rect::new(cx - 3, cy - 3, 6, 6), fg);
                    canvas.fill(Rect::new(cx - 3, cy - 2, 6, 1), fg);
                }
            }
            CaptionHit::Close => {
                let d = (rect.w.min(rect.h) / 4).max(2);
                canvas.line(cx - d, cy - d, cx + d, cy + d, fg, 1.0);
                canvas.line(cx + d, cy - d, cx - d, cy + d, fg, 1.0);
            }
            CaptionHit::None => {}
        }
        return;
    }
    match kind {
        CaptionHit::Minimize => {
            canvas.fill(Rect::new(rect.x + 5, rect.bottom() - 6, 8, 3), fg);
        }
        CaptionHit::Maximize => {
            if maximized {
                let bx = rect.x + 4;
                let by = rect.y + 4;
                canvas.border_1px(Rect::new(bx + 3, by, 9, 9), fg);
                canvas.fill(Rect::new(bx + 3, by + 1, 9, 2), fg);
                canvas.border_1px(Rect::new(bx, by + 3, 9, 9), fg);
                canvas.fill(Rect::new(bx, by + 4, 9, 2), fg);
            } else {
                let sq = Rect::new(rect.x + 5, rect.y + 5, 11, 11);
                canvas.border_1px(sq, fg);
                canvas.fill(Rect::new(sq.x, sq.y + 1, sq.w, 2), fg);
            }
        }
        CaptionHit::Close => {
            let cx0 = rect.x + 5;
            let cy0 = rect.y + 5;
            let cx1 = rect.right() - 6;
            let cy1 = rect.bottom() - 6;
            canvas.line(cx0, cy0, cx1, cy1, fg, 1.0);
            canvas.line(cx0 + 1, cy0, cx1, cy1 - 1, fg, 1.0);
            canvas.line(cx0, cy0 + 1, cx1 - 1, cy1, fg, 1.0);
            canvas.line(cx1, cy0, cx0, cy1, fg, 1.0);
            canvas.line(cx1 - 1, cy0, cx0, cy1 - 1, fg, 1.0);
            canvas.line(cx1, cy0 + 1, cx0 + 1, cy1, fg, 1.0);
        }
        CaptionHit::None => {}
    }
}

#[allow(clippy::too_many_arguments)]
pub fn titlebar(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    theme: &Theme,
    width: i32,
    app_icon: Icon,
    title: &str,
    active: bool,
    maximized: bool,
    buttons_left: bool,
    hover: CaptionHit,
) {
    titlebar_with_icon(canvas,text,theme,width,app_icon,title,active,maximized,buttons_left,hover,None);
}

#[allow(clippy::too_many_arguments)]
pub fn titlebar_with_icon(canvas: &mut Canvas, text: &mut TextRenderer, theme: &Theme, width: i32,
    app_icon: Icon, title: &str, active: bool, maximized: bool, buttons_left: bool, hover: CaptionHit,
    sprite: Option<&Sprite>,
) {
    let draw_icon = |canvas: &mut Canvas, x, y| {
        if let Some(sprite) = sprite {
            let side = sprite.width.max(sprite.height).max(1);
            let w = ((sprite.width * 16) / side).max(1) as i32;
            let h = ((sprite.height * 16) / side).max(1) as i32;
            canvas.blit_sprite_stretched_tint(Rect::new(x+(16-w)/2,y+(16-h)/2,w,h),sprite,None,255);
        } else { icons::draw(canvas,app_icon,x,y,16,None); }
    };
    if let Some(skin) = theme.skin() {
        let th = skin.titlebar.height;
        let top_r = if maximized { 0 } else { skin.window.top_radius };
        let bar = Rect::new(0, 0, width, th);
        let surf = if active {
            &skin.titlebar.active
        } else {
            &skin.titlebar.inactive
        };
        surf.paint(canvas, bar, [top_r, top_r, 0, 0]);

        let glow_op = if active { 0.85 } else { 0.30 };
        if let Some((col, gw)) = skin.titlebar.edge_glow_left {
            let gw = gw.clamp(2, width / 2);
            for dx in 0..gw {
                let a = glow_op * (1.0 - dx as f32 / gw as f32);
                canvas.fill_alpha(Rect::new(dx, 1, 1, (th - 2).max(1)), col, a);
            }
        }
        if let Some((col, gw)) = skin.titlebar.edge_glow_right {
            let gw = gw.clamp(2, width / 2);
            for dx in 0..gw {
                let a = glow_op * (1.0 - dx as f32 / gw as f32);
                canvas.fill_alpha(Rect::new(width - 1 - dx, 1, 1, (th - 2).max(1)), col, a);
            }
        }

        let cb = &skin.caption_buttons;
        let btn_cluster_w = cb.width * 3 + cb.gap * 2 + cb.margin_right;
        let baseline = th as f32 * 0.5 + 4.5;
        let (icon_x, title_x, shown) =
            if skin.titlebar.title_align == crate::theme::TitleAlign::Center {
                let avail_w = (width - btn_cluster_w * 2 - 28).max(32) as f32;
                let shown = text.truncate(title, avail_w, 12.5, Face::Bold);
                let tw = text.measure(&shown, 12.5, Face::Bold);
                let total_w = 20.0 + tw;
                let min_left = if buttons_left {
                    (btn_cluster_w + 10) as f32
                } else {
                    10.0
                };
                let group_x = ((width as f32 - total_w) * 0.5).max(min_left);
                (group_x.round() as i32, group_x + 20.0, shown)
            } else {
                let (ix, tx) = if buttons_left {
                    (btn_cluster_w + 8, (btn_cluster_w + 28) as f32)
                } else {
                    (7, 27.0)
                };
                let max_title_w = (width - btn_cluster_w - 38).max(32) as f32;
                let shown = text.truncate(title, max_title_w, 12.5, Face::Bold);
                (ix, tx, shown)
            };
        draw_icon(canvas, icon_x, (th - 16) / 2);
        if active {
            if let Some(sh_col) = skin.titlebar.text_shadow {
                text.draw(
                    canvas,
                    &shown,
                    title_x + 1.0,
                    baseline + 1.0,
                    12.5,
                    sh_col,
                    Face::Bold,
                );
            }
        }
        let fg = if active {
            skin.titlebar.text_color
        } else {
            skin.titlebar.inactive_text_color
        };
        text.draw(canvas, &shown, title_x, baseline, 12.5, fg, Face::Bold);

        for kind in [
            CaptionHit::Minimize,
            CaptionHit::Maximize,
            CaptionHit::Close,
        ] {
            let btn = caption_button_rect_for(theme, width, kind, buttons_left);
            let is_hov = hover == kind;
            let is_pressed = is_rect_pressed(btn);
            let btn_surf = match kind {
                CaptionHit::Close => {
                    if is_pressed {
                        &cb.close_active
                    } else if is_hov {
                        &cb.close_hover
                    } else {
                        &cb.close_normal
                    }
                }
                CaptionHit::Maximize if maximized => {
                    if is_pressed {
                        &cb.restore_active
                    } else if is_hov {
                        &cb.restore_hover
                    } else {
                        &cb.restore_normal
                    }
                }
                CaptionHit::Maximize => {
                    if is_pressed {
                        &cb.max_active
                    } else if is_hov {
                        &cb.max_hover
                    } else {
                        &cb.max_normal
                    }
                }
                CaptionHit::Minimize => {
                    if is_pressed {
                        &cb.min_active
                    } else if is_hov {
                        &cb.min_hover
                    } else {
                        &cb.min_normal
                    }
                }
                CaptionHit::None => continue,
            };
            let faded_inactive = !active && !is_hov && cb.inactive_opacity < 0.99;
            if faded_inactive {
                if let Some(ref sp) = btn_surf.sprite {
                    let op = (cb.inactive_opacity.clamp(0.2, 1.0) * 255.0).round() as u8;
                    if sp.width == btn.w as u32 && sp.height == btn.h as u32 {
                        canvas.blit_sprite_opacity(btn.x, btn.y, sp, op);
                    } else {
                        let scaled = sp.scale_bilinear(btn.w.max(1) as u32, btn.h.max(1) as u32);
                        canvas.blit_sprite_opacity(btn.x, btn.y, &scaled, op);
                    }
                    continue;
                }
            }
            btn_surf.paint(canvas, btn, [cb.radius; 4]);
            if btn_surf.sprite.is_none() {
                let shift = i32::from(is_pressed);
                draw_custom_caption_glyph(
                    canvas,
                    btn.offset(shift, shift),
                    kind,
                    maximized,
                    cb.glyph_color,
                );
            }
            if faded_inactive && btn_surf.sprite.is_none() {
                let fade = (1.0 - cb.inactive_opacity).clamp(0.0, 0.75);
                let veil = skin
                    .titlebar
                    .inactive
                    .bg
                    .as_ref()
                    .map_or(theme.titlebar_inactive, |b| b.primary_color());
                canvas.rounded_rect(btn, cb.radius, veil, fade);
            }
        }
        return;
    }

    if theme.is_win98() {
        let th = theme.titlebar_height();
        canvas.fill(Rect::new(0, 0, width, th), theme.panel);
        let bar = Rect::new(3, 3, (width - 6).max(1), (th - 4).max(1));
        let (left_c, right_c) = if active {
            (theme.titlebar, theme.titlebar_hi)
        } else {
            (theme.titlebar_inactive, theme.titlebar_inactive_hi)
        };
        canvas.horizontal_gradient(bar, left_c, right_c);

        let (icon_x, title_x) = if buttons_left {
            (
                bar.x + WIN98_CAPTION_BTN_W * 3 + 10,
                (bar.x + WIN98_CAPTION_BTN_W * 3 + 30) as f32,
            )
        } else {
            (bar.x + 4, (bar.x + 24) as f32)
        };
        draw_icon(canvas, icon_x, bar.y + (bar.h - 16) / 2);
        let max_title_w = (bar.w - WIN98_CAPTION_BTN_W * 3 - 36).max(32) as f32;
        let shown = text.truncate(title, max_title_w, 12.0, Face::Bold);
        let fg = if active {
            theme.titlebar_text
        } else {
            theme.titlebar_inactive_text
        };
        text.draw(
            canvas,
            &shown,
            title_x,
            bar.y as f32 + bar.h as f32 * 0.5 + 4.3,
            12.0,
            fg,
            Face::Bold,
        );

        let glyph_fg = theme.text;
        for kind in [
            CaptionHit::Minimize,
            CaptionHit::Maximize,
            CaptionHit::Close,
        ] {
            let btn = caption_button_rect_for(theme, width, kind, buttons_left);
            let is_hov = hover == kind;
            let is_pressed = is_rect_pressed(btn);
            let fill = if is_pressed {
                mix(theme.panel, theme.bevel_shadow, 0.16)
            } else if is_hov {
                if kind == CaptionHit::Close {
                    mix(theme.panel, theme.danger, 0.20)
                } else {
                    theme.panel_hover
                }
            } else {
                theme.panel
            };
            canvas.fill(btn, fill);
            if is_pressed {
                sunken_bevel(canvas, theme, btn);
                draw_win98_caption_glyph(canvas, btn.offset(1, 1), kind, maximized, glyph_fg);
            } else {
                raised_bevel(canvas, theme, btn);
                draw_win98_caption_glyph(canvas, btn, kind, maximized, glyph_fg);
            }
        }
        return;
    }

    if theme.is_vortexglass() {
        let bar = Rect::new(0, 0, width, VORTEX_TITLEBAR_HEIGHT);
        if canvas.is_argb() {
            // Clear transparent so Shell compositor's Uinxed-Kernel frost + top.png +
            // reflection.png sheen shines seamlessly behind icon, title, and buttons.
            canvas.clear_transparent(bar, theme.titlebar);
        } else {
            vortex::draw_glass_chrome_overlay(canvas, bar, 0, theme, active, 0, 0, None);
            canvas.fill_alpha(
                Rect::new(0, VORTEX_TITLEBAR_HEIGHT - 1, width, 1),
                if active {
                    theme.window_border_active
                } else {
                    theme.window_border
                },
                0.78,
            );
        }

        let (icon_x, title_x) = if buttons_left {
            (104, 127.0)
        } else {
            (10, 32.0)
        };
        draw_icon(canvas, icon_x, (VORTEX_TITLEBAR_HEIGHT - 16) / 2);

        let max_title_w = (width - 108 - 38).max(40) as f32;
        let shown = text.truncate(title, max_title_w, 12.5, Face::Ui);
        let glow = crate::text::TextGlow::aero_title(theme.is_dark(), active);
        let glow_clip = Rect::new(0, 1, width, (VORTEX_TITLEBAR_HEIGHT - 2).max(1));
        canvas.with_clip(glow_clip, |c| {
            text.draw_glow(c, &shown, title_x, 20.0, 12.5, Face::Ui, glow);
        });
        let title_color = if theme.is_dark() {
            if active {
                0xf4f8fc
            } else {
                0xb8c8da
            }
        } else if active {
            0x000000
        } else {
            0x3a4350
        };
        text.draw(canvas, &shown, title_x, 20.0, 12.5, title_color, Face::Ui);

        for kind in [
            CaptionHit::Minimize,
            CaptionHit::Maximize,
            CaptionHit::Close,
        ] {
            let btn = caption_button_rect_for(theme, width, kind, buttons_left);
            let hov_t = animate_bool(btn, hover == kind, MOTION_HOVER);
            let pressed = is_rect_pressed(btn);
            let sprite_kind = match kind {
                CaptionHit::Minimize => WinBtnKind::Minimize,
                CaptionHit::Maximize if maximized => WinBtnKind::Restore,
                CaptionHit::Maximize => WinBtnKind::Maximize,
                CaptionHit::Close => WinBtnKind::Close,
                CaptionHit::None => continue,
            };
            if !vortex::draw_aero_caption_sprite(canvas, btn, sprite_kind, active, hov_t, pressed) {
                let col = if kind == CaptionHit::Close && (pressed || hov_t > 0.1) {
                    theme.danger
                } else {
                    0xffffff
                };
                canvas.rounded_rect(
                    btn,
                    3,
                    col,
                    if pressed { 0.65 } else { 0.25 + 0.35 * hov_t },
                );
            }
        }
        return;
    }

    let bg = if active {
        theme.titlebar
    } else {
        theme.titlebar_inactive
    };
    canvas.fill(Rect::new(0, 0, width, TITLEBAR_HEIGHT), bg);
    canvas.fill(
        Rect::new(0, TITLEBAR_HEIGHT - 1, width, 1),
        theme.window_border,
    );

    let (icon_x, title_x) = if buttons_left {
        (CAPTION_BTN_W * 3 + 10, (CAPTION_BTN_W * 3 + 33) as f32)
    } else {
        (11, 34.0)
    };
    draw_icon(canvas, icon_x, (TITLEBAR_HEIGHT - 16) / 2);

    let max_title_w = (width - CAPTION_BTN_W * 3 - 48).max(40) as f32;
    let shown = text.truncate(title, max_title_w, 12.5, Face::Ui);
    let title_color = if active { theme.text } else { theme.text_muted };
    text.draw(canvas, &shown, title_x, 22.0, 12.5, title_color, Face::Ui);

    // Minimize button: crisp 10px horizontal bar with animated hover fade.
    let min_rect = caption_button_rect(width, CaptionHit::Minimize, buttons_left);
    let min_hov = animate_bool(min_rect, hover == CaptionHit::Minimize, MOTION_HOVER);
    if min_hov > 0.001 {
        canvas.rounded_rect(
            Rect::new(min_rect.x, 1, min_rect.w, TITLEBAR_HEIGHT - 2),
            0,
            theme.panel_hover,
            min_hov,
        );
    }
    let glyph_fg = if active {
        theme.text_dim
    } else {
        theme.text_muted
    };
    canvas.fill(
        Rect::new(
            min_rect.x + (CAPTION_BTN_W - 10) / 2,
            TITLEBAR_HEIGHT / 2,
            10,
            1,
        ),
        glyph_fg,
    );

    // Maximize / Restore button: crisp 10x10 square with animated hover fade.
    let max_rect = caption_button_rect(width, CaptionHit::Maximize, buttons_left);
    let max_hov = animate_bool(max_rect, hover == CaptionHit::Maximize, MOTION_HOVER);
    if max_hov > 0.001 {
        canvas.rounded_rect(
            Rect::new(max_rect.x, 1, max_rect.w, TITLEBAR_HEIGHT - 2),
            0,
            theme.panel_hover,
            max_hov,
        );
    }
    if maximized {
        let bx = max_rect.x + (CAPTION_BTN_W - 10) / 2;
        let by = (TITLEBAR_HEIGHT - 10) / 2;
        canvas.fill(Rect::new(bx + 2, by, 8, 1), glyph_fg);
        canvas.fill(Rect::new(bx + 9, by, 1, 8), glyph_fg);
        canvas.fill(Rect::new(bx + 2, by, 1, 2), glyph_fg);
        canvas.fill(Rect::new(bx + 8, by + 7, 2, 1), glyph_fg);
        canvas.border_1px(Rect::new(bx, by + 2, 8, 8), glyph_fg);
    } else {
        let sq = Rect::new(
            max_rect.x + (CAPTION_BTN_W - 10) / 2,
            (TITLEBAR_HEIGHT - 10) / 2,
            10,
            10,
        );
        canvas.border_1px(sq, glyph_fg);
    }

    // Close button: red hover background with crisp 10x10 'X' and animated hover fade.
    let close_rect = caption_button_rect(width, CaptionHit::Close, buttons_left);
    let close_hov = animate_bool(close_rect, hover == CaptionHit::Close, MOTION_HOVER);
    if close_hov > 0.001 {
        canvas.rounded_rect(
            Rect::new(close_rect.x, 0, close_rect.w, TITLEBAR_HEIGHT - 1),
            0,
            theme.danger,
            close_hov,
        );
    }
    let close_fg = if close_hov > 0.001 {
        mix(glyph_fg, 0xffffff, close_hov)
    } else {
        glyph_fg
    };
    let cx = close_rect.x + (CAPTION_BTN_W - 10) / 2;
    let cy = (TITLEBAR_HEIGHT - 10) / 2;
    canvas.line(cx, cy, cx + 9, cy + 9, close_fg, 1.0);
    canvas.line(cx + 9, cy, cx, cy + 9, close_fg, 1.0);
}

pub fn window_border(canvas: &mut Canvas, theme: &Theme, active: bool, maximized: bool) {
    if maximized {
        return;
    }
    let bounds = canvas.bounds();
    if let Some(skin) = theme.skin() {
        let bw = skin.window.border_width;
        let th = skin.titlebar.height;
        let top_r = skin.window.top_radius;
        let bot_r = skin.window.bottom_radius;
        let frame = if active {
            &skin.window.active_frame
        } else {
            &skin.window.inactive_frame
        };
        let fill_col = frame
            .bg
            .as_ref()
            .map(|b| b.primary_color())
            .unwrap_or(if active {
                theme.window_border_active
            } else {
                theme.window_border
            });
        let body_h = (bounds.h - th).max(0);
        if body_h > 0 && bw > 0 {
            canvas.fill(Rect::new(0, th, bw, body_h), fill_col);
            canvas.fill(Rect::new(bounds.w - bw, th, bw, body_h), fill_col);
            canvas.fill(Rect::new(0, bounds.h - bw, bounds.w, bw), fill_col);
        }
        if !frame.box_shadows.is_empty() {
            crate::theme::paint_css_inset_shadows(
                canvas,
                bounds,
                &frame.box_shadows,
                [top_r, top_r, bot_r, bot_r],
            );
        } else if let Some((col, a, w)) = frame.border {
            canvas.rounded_border_corners(bounds, [top_r, top_r, bot_r, bot_r], col, a, w);
        }
        return;
    }
    if theme.is_win98() {
        let bw = theme.window_border_width();
        let th = theme.titlebar_height();
        let body_h = (bounds.h - th).max(0);
        if body_h > 0 {
            canvas.fill(Rect::new(0, th, bw, body_h), theme.panel);
            canvas.fill(Rect::new(bounds.w - bw, th, bw, body_h), theme.panel);
            canvas.fill(Rect::new(0, bounds.h - bw, bounds.w, bw), theme.panel);
        }
        window_outer_bevel(canvas, theme, bounds);
        return;
    }
    let color = if active {
        theme.window_border_active
    } else {
        theme.window_border
    };
    if theme.is_vortexglass() {
        // Composited ARGB windows receive Uinxed-Kernel's external Aero glass frame
        // (`top/left/right/bottom.png`) and thin client rim from the Shell compositor.
        if canvas.is_argb() {
            return;
        }
        let r = theme.radius_window();
        if bounds.w > 4 && bounds.h > 4 {
            canvas.rounded_border(
                bounds.inset(1),
                (r - 1).max(1),
                0xffffff,
                if active {
                    if theme.is_dark() {
                        0.26
                    } else {
                        0.56
                    }
                } else {
                    0.22
                },
                1,
            );
        }
        canvas.rounded_border(bounds, r, color, 0.92, 1);
        return;
    }
    canvas.border_1px(bounds, color);
}

pub fn popup_surface(canvas: &mut Canvas, theme: &Theme, rect: Rect, radius: i32) {
    if let Some(skin) = theme.skin() {
        let r = if radius > 0 {
            skin.controls.popup_radius.min(radius).max(2)
        } else {
            0
        };
        skin.controls.popup_surface.paint(canvas, rect, [r; 4]);
        return;
    }
    if theme.is_win98() {
        canvas.fill(rect, theme.panel);
        window_outer_bevel(canvas, theme, rect);
        return;
    }
    if theme.is_vortexglass() {
        let dark = theme.is_dark();
        canvas.rounded_rect(
            rect,
            radius,
            theme.panel,
            if canvas.is_argb() { 0.88 } else { 1.0 },
        );
        if rect.w > 4 && rect.h > 4 {
            canvas.rounded_border(
                rect.inset(1),
                (radius - 1).max(1),
                0xffffff,
                if dark { 0.22 } else { 0.62 },
                1,
            );
        }
        canvas.rounded_border(rect, radius, theme.panel_border, 0.92, 1);
        return;
    }
    canvas.rounded_rect(rect, radius, theme.panel, 1.0);
    canvas.rounded_border(rect, radius, theme.panel_border, 1.0, 1);
}

pub fn card(canvas: &mut Canvas, theme: &Theme, rect: Rect) {
    if let Some(skin) = theme.skin() {
        let r = skin.controls.card_radius;
        skin.controls.card.paint(canvas, rect, [r; 4]);
        return;
    }
    if theme.is_win98() {
        canvas.fill(rect, theme.window);
        // Classic Win98 GroupBox etched border strictly inside `rect`.
        if rect.w >= 4 && rect.h >= 4 {
            canvas.border_1px(
                Rect::new(rect.x + 1, rect.y + 1, rect.w - 1, rect.h - 1),
                theme.bevel_light,
            );
            canvas.border_1px(
                Rect::new(rect.x, rect.y, rect.w - 1, rect.h - 1),
                theme.bevel_shadow,
            );
        }
        return;
    }
    if theme.is_vortexglass() {
        let dark = theme.is_dark();
        let top_c = if dark {
            mix(theme.window_high, 0xffffff, 0.05)
        } else {
            mix(theme.window_high, 0xffffff, 0.45)
        };
        canvas.rounded_rect(rect, 6, theme.window_high, 1.0);
        if rect.w > 4 && rect.h > 6 {
            let gloss = Rect::new(
                rect.x + 1,
                rect.y + 1,
                rect.w - 2,
                (rect.h / 2).clamp(4, 24),
            );
            canvas.with_clip(rect.inset(1), |c| {
                c.fill_gradient_v(gloss, top_c, theme.window_high, 1.0, 0.0);
            });
            canvas.rounded_border(
                rect.inset(1),
                5,
                0xffffff,
                if dark { 0.16 } else { 0.72 },
                1,
            );
        }
        canvas.rounded_border(rect, 6, theme.window_border, 0.92, 1);
        return;
    }
    canvas.rounded_rect(rect, 6, theme.window_high, 1.0);
    canvas.rounded_border(rect, 6, theme.window_border, 1.0, 1);
}

/// Draw a Windows 7 Aero 4-stop glossy bevel pill/button surface.
#[allow(clippy::too_many_arguments)]
pub fn draw_win7_glossy_box(
    canvas: &mut Canvas,
    rect: Rect,
    radius: i32,
    top_hi: u32,
    top_lo: u32,
    bot_hi: u32,
    bot_lo: u32,
    border: u32,
    inner_rim: f32,
) {
    if rect.is_empty() {
        return;
    }
    canvas.rounded_glossy_4stop(rect, radius, top_hi, top_lo, bot_hi, bot_lo, 1.0);
    if rect.w > 2 && rect.h > 2 && inner_rim > 0.002 {
        canvas.rounded_border(rect.inset(1), (radius - 1).max(0), 0xffffff, inner_rim, 1);
    }
    canvas.rounded_border(rect, radius, border, 1.0, 1);
}

/// Draw a Windows 7 Aero glossy crystal button/key surface with pearl/slate/accent variants.
#[allow(clippy::too_many_arguments)]
pub fn draw_aero_surface(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    radius: i32,
    accent: bool,
    cool: bool,
    hover_t: f32,
    pressed: bool,
) {
    if rect.is_empty() {
        return;
    }
    let dark = theme.is_dark();
    let h = hover_t.clamp(0.0, 1.0);
    let (mut th, mut tl, mut bh, mut bl, base_border) = if dark {
        if accent {
            (
                mix(0x2a5c8f, theme.accent, 0.55),
                mix(0x1b4066, theme.accent, 0.50),
                mix(0x122b47, theme.accent, 0.45),
                mix(0x18395e, theme.accent, 0.50),
                mix(0x4aa3e8, theme.accent, 0.55),
            )
        } else if cool {
            (0x2f3c4f, 0x232e3e, 0x161f2c, 0x1c2737, 0x45556b)
        } else {
            (0x364254, 0x283242, 0x1c2431, 0x232d3d, 0x48586e)
        }
    } else if accent {
        (
            mix(0x9ed5fa, theme.accent, 0.35),
            mix(0x52a6eb, theme.accent, 0.45),
            mix(0x2178ca, theme.accent, 0.45),
            mix(0x3a94df, theme.accent, 0.40),
            theme.aero_press_border(),
        )
    } else if cool {
        (0xfafcff, 0xecf3f9, 0xd8e3ef, 0xe5eef8, 0x9cb1c8)
    } else {
        (0xffffff, 0xf3f7fc, 0xe5ecf4, 0xf0f5fb, 0x8ea3b9)
    };

    if pressed {
        let press_tint = if dark { 0x0b1624 } else { 0xb5d6f0 };
        th = mix(th, press_tint, 0.28);
        tl = mix(tl, press_tint, 0.25);
        bh = mix(bh, press_tint, 0.18);
        bl = mix(bl, press_tint, 0.22);
    } else if h > 0.001 {
        let glow_top = if dark { 0x4a75a6 } else { 0xf4faff };
        let glow_bot = if dark { 0x2b5079 } else { 0xd0e8fb };
        th = mix(th, glow_top, h * 0.52);
        tl = mix(tl, glow_top, h * 0.42);
        bh = mix(bh, glow_bot, h * 0.46);
        bl = mix(bl, glow_bot, h * 0.48);
    }

    let brd = if pressed {
        theme.aero_press_border()
    } else if h > 0.001 {
        mix(base_border, theme.aero_hover_border(), h)
    } else {
        base_border
    };
    let rim = if dark {
        0.22 + h * 0.14
    } else if accent {
        0.58 + h * 0.16
    } else {
        0.84
    };
    draw_win7_glossy_box(canvas, rect, radius, th, tl, bh, bl, brd, rim);
}

/// Paint an extended DWM Aero glass toolbar region directly under the titlebar.
///
/// When `glass_transparent` is true, pixels in `rect` become ARGB transparent so
/// the Shell compositor renders live blurred wallpaper/windows seamlessly behind
/// both the titlebar and toolbar; otherwise paints standalone VortexGlass chrome.
pub fn draw_aero_extended_toolbar(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    glass_transparent: bool,
    active: bool,
) {
    if rect.is_empty() {
        return;
    }
    if glass_transparent {
        let full_w = canvas.width as i32;
        canvas.clear_transparent(Rect::new(0, rect.y, full_w, rect.h), theme.panel);
    } else {
        crate::vortex::draw_glass_chrome_overlay(canvas, rect, 0, theme, active, 0, 0, None);
    }
    if rect.h >= 2 {
        let line_x = if glass_transparent { 0 } else { rect.x };
        let line_w = if glass_transparent {
            canvas.width as i32
        } else {
            rect.w
        };
        let gleam = if theme.is_dark() { 0x94b8de } else { 0xffffff };
        canvas.fill_alpha(
            Rect::new(line_x, rect.y + rect.h - 2, line_w, 1),
            gleam,
            if glass_transparent { 0.35 } else { 0.62 },
        );
        canvas.fill(
            Rect::new(line_x, rect.y + rect.h - 1, line_w, 1),
            theme.window_border,
        );
    }
}

/// Draw a dark/light Aero translucent floating pill or HUD overlay panel.
pub fn draw_aero_floating_pill(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    radius: i32,
    dark_hud: bool,
) {
    if rect.is_empty() {
        return;
    }
    let use_dark = dark_hud || theme.is_dark();
    if rect.w > 4 && rect.h > 4 {
        canvas.rounded_rect(
            Rect::new(rect.x, rect.y + 1, rect.w, rect.h),
            radius,
            0x000000,
            if use_dark { 0.38 } else { 0.18 },
        );
    }
    let (bg_top, bg_bot, brd, rim) = if use_dark {
        (0x283548, 0x131b26, 0x5c7799, 0x9ac5f0)
    } else {
        (0xf7fbff, 0xdfeaf6, 0x8ea7c4, 0xffffff)
    };
    canvas.rounded_rect(rect, radius, bg_bot, if use_dark { 0.86 } else { 0.90 });
    let inner = rect.inset(1);
    if !inner.is_empty() {
        canvas.with_clip(inner, |c| {
            c.fill_gradient_v(
                inner,
                bg_top,
                bg_bot,
                if use_dark { 0.88 } else { 0.94 },
                if use_dark { 0.84 } else { 0.90 },
            );
        });
        canvas.rounded_border(
            inner,
            (radius - 1).max(1),
            rim,
            if use_dark { 0.24 } else { 0.78 },
            1,
        );
    }
    canvas.rounded_border(rect, radius, brd, 0.92, 1);
}

/// Draw a horizontal window/app toolbar surface adapting to the active theme.
pub fn toolbar_surface(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    glass_toolbar: bool,
    active: bool,
) {
    if rect.is_empty() {
        return;
    }
    if theme.is_vortexglass() {
        draw_aero_extended_toolbar(canvas, theme, rect, glass_toolbar, active);
    } else if let Some(skin) = theme.skin() {
        skin.controls.toolbar_bg.paint(canvas, rect, [0; 4]);
    } else if theme.is_win98() {
        canvas.fill(rect, theme.panel);
        if rect.h >= 2 {
            canvas.fill(
                Rect::new(rect.x, rect.bottom() - 2, rect.w, 1),
                theme.bevel_shadow,
            );
            canvas.fill(
                Rect::new(rect.x, rect.bottom() - 1, rect.w, 1),
                theme.bevel_hi,
            );
        }
    } else {
        canvas.fill(rect, theme.panel);
        canvas.fill(
            Rect::new(rect.x, rect.bottom() - 1, rect.w, 1),
            theme.window_border,
        );
    }
}

/// Draw a bottom window status bar surface with top separator adapting to the active theme.
pub fn status_bar_surface(canvas: &mut Canvas, theme: &Theme, rect: Rect) {
    if rect.is_empty() {
        return;
    }
    if theme.is_vortexglass() {
        draw_aero_surface(canvas, theme, rect, 0, false, false, 0.0, false);
        canvas.fill(Rect::new(rect.x, rect.y, rect.w, 1), theme.window_border);
    } else if let Some(skin) = theme.skin() {
        skin.controls.toolbar_bg.paint(canvas, rect, [0; 4]);
        canvas.fill(Rect::new(rect.x, rect.y, rect.w, 1), theme.window_border);
    } else if theme.is_win98() {
        canvas.fill(rect, theme.panel);
        canvas.fill(Rect::new(rect.x, rect.y, rect.w, 1), theme.bevel_shadow);
        if rect.h >= 2 {
            canvas.fill(Rect::new(rect.x, rect.y + 1, rect.w, 1), theme.bevel_hi);
        }
    } else {
        canvas.fill(rect, theme.panel);
        canvas.fill(Rect::new(rect.x, rect.y, rect.w, 1), theme.window_border);
    }
}

/// Draw a standard sidebar navigation pane with right divider.
pub fn sidebar_surface(canvas: &mut Canvas, theme: &Theme, rect: Rect) {
    if rect.is_empty() {
        return;
    }
    canvas.fill(rect, theme.window_alt);
    let sep = if theme.is_win98() {
        theme.bevel_shadow
    } else {
        theme.window_border
    };
    canvas.fill(Rect::new(rect.right() - 1, rect.y, 1, rect.h), sep);
}

/// Optionally fill a list/table container body for classic contrast themes.
pub fn table_body_bg(canvas: &mut Canvas, theme: &Theme, rect: Rect) {
    if !rect.is_empty() && theme.is_win98() {
        canvas.fill(rect, theme.input_bg);
    }
}

/// Draw a single-line or multi-line input / LCD / readout well frame.
pub fn input_frame(canvas: &mut Canvas, theme: &Theme, rect: Rect, focused: bool) {
    if rect.is_empty() {
        return;
    }
    if let Some(skin) = theme.skin() {
        let ctrl = &skin.controls;
        let rad = ctrl.input_radius;
        canvas.rounded_rect(rect, rad, ctrl.input_bg, 1.0);
        let brd = if focused {
            ctrl.input_focus_border
        } else {
            ctrl.input_border
        };
        canvas.rounded_border(rect, rad, brd, 1.0, 1);
    } else if theme.is_win98() {
        canvas.fill(rect, theme.input_bg);
        sunken_bevel(canvas, theme, rect);
    } else if theme.is_vortexglass() {
        let dark = theme.is_dark();
        let rad = theme.radius_control();
        let focus_t = animate_bool(rect, focused, 0.15);
        canvas.rounded_rect(rect, rad, theme.input_bg, 1.0);
        if rect.w > 4 && rect.h > 4 {
            canvas.fill_alpha(
                Rect::new(rect.x + 1, rect.y + 1, rect.w - 2, 1),
                0x000000,
                if dark { 0.32 } else { 0.14 },
            );
        }
        let idle_brd = if dark { theme.panel_border } else { 0xabadb3 };
        let focus_brd = theme.aero_hover_border();
        let border = if focus_t > 0.001 {
            mix(idle_brd, focus_brd, focus_t)
        } else {
            idle_brd
        };
        canvas.rounded_border(rect, rad, border, 1.0, 1);
        if focus_t > 0.001 {
            canvas.rounded_border(rect.inset(-2), rad + 2, focus_brd, 0.32 * focus_t, 2);
        }
    } else {
        let focus_t = animate_bool(rect, focused, 0.15);
        canvas.rounded_rect(rect, RADIUS_CONTROL, theme.input_bg, 1.0);
        let border = if focus_t > 0.001 {
            mix(theme.panel_border, theme.accent, focus_t)
        } else {
            theme.panel_border
        };
        canvas.rounded_border(rect, RADIUS_CONTROL, border, 1.0, 1);
        if focus_t > 0.001 {
            canvas.rounded_border(
                rect.inset(-2),
                RADIUS_CONTROL + 2,
                theme.accent,
                0.28 * focus_t,
                2,
            );
        }
    }
}

/// Paint a browser or panel tab item and return the contrast foreground text color.
#[allow(dead_code)]
pub fn tab_item(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    active: bool,
    hovered: bool,
    pressed: bool,
    custom_radii: Option<[i32; 4]>,
) -> u32 {
    if rect.is_empty() {
        return theme.text;
    }
    if let Some(skin) = theme.skin() {
        let ctrl = &skin.controls;
        let radii = custom_radii.unwrap_or(ctrl.tab_radii);
        let surf = if active {
            &ctrl.tab_active
        } else if hovered {
            &ctrl.tab_hover
        } else {
            &ctrl.tab_normal
        };
        surf.paint(canvas, rect, radii);
        return if active {
            ctrl.tab_active_text
        } else {
            ctrl.tab_text
        };
    }
    if theme.is_win98() {
        let bg = if active {
            theme.window
        } else if hovered {
            theme.panel_hover
        } else {
            theme.panel
        };
        canvas.fill(rect, bg);
        if pressed && !active {
            sunken_bevel(canvas, theme, rect);
        } else {
            raised_bevel(canvas, theme, rect);
        }
        if active && rect.w > 2 && rect.h > 2 {
            canvas.fill(
                Rect::new(rect.x + 1, rect.bottom() - 2, rect.w - 2, 2),
                theme.window,
            );
        }
        return theme.text;
    }
    if theme.is_vortexglass() {
        let rad = custom_radii.map_or(6, |r| r[0]);
        if active || hovered {
            draw_aero_surface(
                canvas,
                theme,
                rect,
                rad,
                active,
                true,
                if hovered { 0.85 } else { 0.25 },
                pressed,
            );
        } else {
            let pill_bg = if theme.is_dark() { 0x1d2b3e } else { 0xeaf3fc };
            canvas.rounded_rect_corners(rect, custom_radii.unwrap_or([rad; 4]), pill_bg, 0.56);
            canvas.rounded_border_corners(
                rect,
                custom_radii.unwrap_or([rad; 4]),
                theme.window_border,
                0.50,
                1,
            );
        }
        if active && rect.w > 24 {
            canvas.fill_alpha(
                Rect::new(rect.x + 8, rect.y + 2, rect.w - 16, 2),
                theme.accent,
                0.85,
            );
        }
        return if active || hovered {
            theme.text
        } else {
            theme.text_muted
        };
    }
    let radii = custom_radii.unwrap_or([RADIUS_CONTROL; 4]);
    let bg = if active {
        theme.window_high
    } else if hovered {
        theme.panel_hover
    } else {
        mix(theme.panel, theme.window, 0.35)
    };
    canvas.rounded_rect_corners(rect, radii, bg, 1.0);
    if active {
        canvas.rounded_border_corners(rect, radii, theme.window_border, 1.0, 1);
        if rect.w > 20 {
            canvas.fill(
                Rect::new(rect.x + 10, rect.y + 2, rect.w - 20, 2),
                theme.accent,
            );
        }
        theme.text
    } else {
        theme.text_muted
    }
}

/// Paint a selectable filter chip/pill and return the contrast foreground text color.
pub fn filter_pill(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    selected: bool,
    hovered: bool,
) -> u32 {
    if rect.is_empty() {
        return theme.text;
    }
    let r = theme.radius_control();
    if theme.is_win98() {
        canvas.fill(
            rect,
            if selected {
                theme.window_alt
            } else if hovered {
                theme.panel_hover
            } else {
                theme.panel
            },
        );
        if selected {
            sunken_bevel(canvas, theme, rect);
        } else {
            raised_bevel(canvas, theme, rect);
        }
        return theme.text;
    }
    if theme.is_vortexglass() {
        draw_aero_surface(
            canvas,
            theme,
            rect,
            r,
            selected,
            !selected,
            if hovered { 1.0 } else { 0.0 },
            false,
        );
        return if selected { 0xffffff } else { theme.text };
    }
    if let Some(skin) = theme.skin() {
        let ctrl = &skin.controls;
        let surf = if selected {
            &ctrl.button_primary
        } else if hovered {
            &ctrl.button_hover
        } else {
            &ctrl.button_normal
        };
        surf.paint(canvas, rect, [ctrl.button_radius; 4]);
        return if selected {
            ctrl.button_primary_text
        } else {
            ctrl.button_text
        };
    }
    let bg = if selected {
        theme.accent
    } else if hovered {
        theme.panel_hover
    } else {
        theme.window_alt
    };
    canvas.rounded_rect(rect, r, bg, 1.0);
    if !selected {
        canvas.rounded_border(rect, r, theme.window_border, 1.0, 1);
    }
    if selected {
        theme.selection_text
    } else {
        theme.text_dim
    }
}

/// Paint a selectable option/preset card with hover and selected highlight states.
pub fn selectable_card(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    selected: bool,
    hovered: bool,
) {
    if rect.is_empty() {
        return;
    }
    if theme.is_win98() {
        canvas.fill(
            rect,
            if selected {
                theme.window_alt
            } else if hovered {
                theme.panel_hover
            } else {
                theme.panel
            },
        );
        if selected {
            sunken_bevel(canvas, theme, rect);
        } else {
            raised_bevel(canvas, theme, rect);
        }
        return;
    }
    if let Some(skin) = theme.skin() {
        let cr = skin.controls.card_radius;
        skin.controls.card.paint(canvas, rect, [cr; 4]);
        if hovered && !selected {
            skin.controls.list_item_hover.paint(canvas, rect, [cr; 4]);
        }
        if selected {
            canvas.rounded_border(rect, cr, skin.controls.input_focus_border, 1.0, 2);
        }
        return;
    }
    let cr = theme.radius_control();
    let fill = if selected {
        theme.accent_soft
    } else if hovered {
        theme.panel_hover
    } else if theme.is_vortexglass() {
        theme.window_high
    } else {
        theme.window_alt
    };
    canvas.rounded_rect(rect, cr, fill, 1.0);
    let brd = if selected {
        if theme.is_vortexglass() {
            theme.aero_press_border()
        } else {
            theme.accent
        }
    } else if hovered && theme.is_vortexglass() {
        theme.aero_hover_border()
    } else {
        theme.window_border
    };
    canvas.rounded_border(rect, cr, brd, 1.0, if selected { 2 } else { 1 });
}

/// Paint an icon/glyph/keypad action button background and return foreground text color.
pub fn action_button_surface(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    primary: bool,
    hovered: bool,
    pressed: bool,
    pill_primary: bool,
) -> u32 {
    if rect.is_empty() {
        return theme.text;
    }
    if theme.is_win98() {
        let bg = if primary {
            theme.accent
        } else if hovered {
            theme.panel_hover
        } else {
            theme.panel
        };
        canvas.fill(rect, bg);
        if pressed {
            sunken_bevel(canvas, theme, rect);
        } else {
            raised_bevel(canvas, theme, rect);
        }
        return if primary { 0xffffff } else { theme.text };
    }
    if theme.is_vortexglass() {
        let radius = if primary && pill_primary {
            rect.h / 2
        } else {
            theme.radius_control().max(5)
        };
        draw_aero_surface(
            canvas,
            theme,
            rect,
            radius,
            primary,
            !primary,
            if hovered { 1.0 } else { 0.0 },
            pressed,
        );
        return if primary { 0xffffff } else { theme.text };
    }
    if let Some(skin) = theme.skin() {
        let ctrl = &skin.controls;
        let radius = if primary && pill_primary {
            rect.h / 2
        } else {
            ctrl.button_radius
        };
        let surf = if primary {
            if pressed {
                &ctrl.button_primary_active
            } else if hovered {
                &ctrl.button_primary_hover
            } else {
                &ctrl.button_primary
            }
        } else if pressed {
            &ctrl.button_active
        } else if hovered {
            &ctrl.button_hover
        } else {
            &ctrl.button_normal
        };
        surf.paint(canvas, rect, [radius; 4]);
        return if primary {
            ctrl.button_primary_text
        } else {
            ctrl.button_text
        };
    }
    let radius = if primary && pill_primary {
        rect.h / 2
    } else {
        theme.radius_control()
    };
    let base = if primary {
        theme.accent
    } else {
        theme.panel_high
    };
    let bg = if pressed {
        mix(base, 0x000000, 0.14)
    } else if hovered {
        if theme.is_dark() {
            mix(base, 0xffffff, 0.14)
        } else {
            mix(base, 0x000000, 0.08)
        }
    } else {
        base
    };
    canvas.rounded_rect(rect, radius, bg, 1.0);
    if !primary {
        canvas.rounded_border(rect, radius, theme.window_border, 1.0, 1);
    }
    if primary {
        0xffffff
    } else {
        theme.text
    }
}

/// Return tactile 1px press offset for classic/skeuomorphic themes.
pub const fn button_press_offset(theme: &Theme, pressed: bool) -> i32 {
    if pressed && (theme.is_win98() || theme.skin().is_some()) {
        1
    } else {
        0
    }
}

/// Paint a decorative accent square/album art tile adapting to the active theme.
pub fn accent_tile_surface(canvas: &mut Canvas, theme: &Theme, rect: Rect, active: bool) {
    if rect.is_empty() {
        return;
    }
    if theme.is_win98() {
        canvas.fill(rect, theme.accent);
        sunken_bevel(canvas, theme, rect);
    } else if theme.is_vortexglass() {
        draw_aero_surface(
            canvas,
            theme,
            rect,
            theme.radius_card(),
            true,
            false,
            if active { 0.35 } else { 0.0 },
            false,
        );
        crate::vortex::blit_aero_sheen(canvas, rect.inset(1), 0, 0, None, 0.42);
    } else {
        canvas.rounded_rect(rect, theme.radius_card(), theme.accent, 1.0);
        canvas.circle(
            rect.x as f32 + rect.w as f32 * 0.5,
            rect.y as f32 + rect.h as f32 * 0.5,
            (rect.w.min(rect.h) as f32 * 0.36).clamp(16.0, 44.0),
            theme.window_high,
            0.24,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub fn button_anim(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    theme: &Theme,
    rect: Rect,
    label: &str,
    leading_icon: Option<Icon>,
    primary: bool,
    hover_t: f32,
    pressed: bool,
) {
    if let Some(skin) = theme.skin() {
        let ctrl = &skin.controls;
        let rad = [ctrl.button_radius; 4];
        let surf = if primary {
            if pressed {
                &ctrl.button_primary_active
            } else if hover_t > 0.25 {
                &ctrl.button_primary_hover
            } else {
                &ctrl.button_primary
            }
        } else if pressed {
            &ctrl.button_active
        } else if hover_t > 0.25 {
            &ctrl.button_hover
        } else {
            &ctrl.button_normal
        };
        surf.paint(canvas, rect, rad);
        let fg = if primary {
            ctrl.button_primary_text
        } else {
            ctrl.button_text
        };
        let shift = i32::from(pressed);
        let baseline = rect.y as f32 + rect.h as f32 * 0.5 + 4.5 + shift as f32;
        if let Some(ic) = leading_icon {
            let label_w = text.measure(label, 12.5, Face::Ui);
            let total_w = 16.0 + if label.is_empty() { 0.0 } else { 6.0 + label_w };
            let start_x = rect.x as f32 + (rect.w as f32 - total_w) * 0.5 + shift as f32;
            icons::draw(
                canvas,
                ic,
                start_x.round() as i32,
                rect.y + (rect.h - 16) / 2 + shift,
                16,
                Some(fg),
            );
            if !label.is_empty() {
                text.draw(canvas, label, start_x + 22.0, baseline, 12.5, fg, Face::Ui);
            }
        } else {
            text.draw_centered(
                canvas,
                label,
                rect.x as f32 + rect.w as f32 * 0.5 + shift as f32,
                baseline,
                12.5,
                fg,
                Face::Ui,
            );
        }
        return;
    }

    if theme.is_win98() {
        let base = if pressed {
            mix(theme.panel, theme.bevel_shadow, 0.14)
        } else if hover_t > 0.001 {
            mix(theme.panel, theme.panel_hover, hover_t.clamp(0.0, 1.0))
        } else {
            theme.panel
        };
        canvas.fill(rect, base);
        let bevel_r = if primary {
            canvas.border_1px(rect, theme.bevel_dark);
            rect.inset(1)
        } else {
            rect
        };
        if pressed {
            sunken_bevel(canvas, theme, bevel_r);
        } else {
            raised_bevel(canvas, theme, bevel_r);
        }
        if (pressed || primary) && rect.w >= 14 && rect.h >= 12 {
            canvas.dotted_border_1px(rect.inset(4), theme.text);
        }
        let fg = theme.text;
        let shift = i32::from(pressed);
        let baseline = rect.y as f32 + rect.h as f32 * 0.5 + 4.5 + shift as f32;
        if let Some(ic) = leading_icon {
            let label_w = text.measure(label, 12.5, Face::Ui);
            let total_w = 16.0 + if label.is_empty() { 0.0 } else { 6.0 + label_w };
            let start_x = rect.x as f32 + (rect.w as f32 - total_w) * 0.5 + shift as f32;
            icons::draw(
                canvas,
                ic,
                start_x.round() as i32,
                rect.y + (rect.h - 16) / 2 + shift,
                16,
                Some(fg),
            );
            if !label.is_empty() {
                text.draw(canvas, label, start_x + 22.0, baseline, 12.5, fg, Face::Ui);
            }
        } else {
            text.draw_centered(
                canvas,
                label,
                rect.x as f32 + rect.w as f32 * 0.5 + shift as f32,
                baseline,
                12.5,
                fg,
                Face::Ui,
            );
        }
        return;
    }

    if theme.is_vortexglass() {
        let dark = theme.is_dark();
        let hover_t = hover_t.clamp(0.0, 1.0);
        let rad = theme.radius_control();
        let draw_r = if pressed {
            Rect::new(rect.x, rect.y + 1, rect.w, (rect.h - 1).max(1))
        } else {
            rect
        };
        let (mut th, mut tl, mut bh, mut bl, mut brd, rim) = if primary {
            if dark {
                (
                    mix(0x3a6e9e, theme.accent, 0.35),
                    mix(0x28547e, theme.accent, 0.35),
                    mix(0x163858, theme.accent, 0.42),
                    mix(0x244f78, theme.accent, 0.38),
                    theme.aero_hover_border(),
                    0.34,
                )
            } else {
                (
                    mix(0xf1f9fe, theme.accent, 0.14),
                    mix(0xd6eefc, theme.accent, 0.22),
                    mix(0xb3def7, theme.accent, 0.34),
                    mix(0x94cef2, theme.accent, 0.38),
                    theme.aero_hover_border(),
                    0.82,
                )
            }
        } else if dark {
            (
                0x314154,
                0x263445,
                0x1a2533,
                0x202d3d,
                theme.panel_border,
                0.22,
            )
        } else {
            (0xf4f5f6, 0xebedef, 0xdddddd, 0xcfcfcf, 0x707070, 0.85)
        };
        if pressed {
            let p_c = if dark {
                (0x182b3e, 0x1e354c, 0x24415e, 0x2b4d6e)
            } else {
                (0xbde1f4, 0xc9e8f8, 0xa2d6f2, 0x8cc9ec)
            };
            th = p_c.0;
            tl = p_c.1;
            bh = p_c.2;
            bl = p_c.3;
            brd = theme.aero_press_border();
        } else if hover_t > 0.001 {
            let (ht_hi, ht_lo, hb_hi, hb_lo) = if dark {
                (
                    mix(0x3a5a7a, theme.accent, 0.25),
                    mix(0x2b4865, theme.accent, 0.25),
                    mix(0x1d3650, theme.accent, 0.32),
                    mix(0x264463, theme.accent, 0.30),
                )
            } else {
                (
                    mix(0xeaf6fd, theme.accent, 0.12),
                    mix(0xd9f0fc, theme.accent, 0.18),
                    mix(0xbee6fd, theme.accent, 0.24),
                    mix(0xa7d9f5, theme.accent, 0.28),
                )
            };
            th = mix(th, ht_hi, hover_t);
            tl = mix(tl, ht_lo, hover_t);
            bh = mix(bh, hb_hi, hover_t);
            bl = mix(bl, hb_lo, hover_t);
            brd = mix(brd, theme.aero_hover_border(), hover_t);
        }
        draw_win7_glossy_box(canvas, draw_r, rad, th, tl, bh, bl, brd, rim);
        let fg = if dark {
            0xf2f7fc
        } else if primary {
            0x0a1c30
        } else {
            0x14181f
        };
        let baseline = draw_r.y as f32 + draw_r.h as f32 * 0.5 + 4.5;
        if let Some(ic) = leading_icon {
            let label_w = text.measure(label, 12.5, Face::Ui);
            let total_w = 16.0 + if label.is_empty() { 0.0 } else { 6.0 + label_w };
            let start_x = draw_r.x as f32 + (draw_r.w as f32 - total_w) * 0.5;
            icons::draw(
                canvas,
                ic,
                start_x.round() as i32,
                draw_r.y + (draw_r.h - 16) / 2,
                16,
                Some(fg),
            );
            if !label.is_empty() {
                text.draw(canvas, label, start_x + 22.0, baseline, 12.5, fg, Face::Ui);
            }
        } else {
            text.draw_centered(
                canvas,
                label,
                draw_r.x as f32 + draw_r.w as f32 * 0.5,
                baseline,
                12.5,
                fg,
                Face::Ui,
            );
        }
        return;
    }

    let base = if primary {
        theme.accent
    } else {
        theme.panel_high
    };
    let hover_factor = hover_t.clamp(0.0, 1.0);
    let mut bg = if hover_factor > 0.001 {
        if theme.is_dark() {
            mix(base, 0xffffff, 0.12 * hover_factor)
        } else {
            mix(base, 0x000000, 0.08 * hover_factor)
        }
    } else {
        base
    };
    if pressed {
        bg = mix(bg, 0x000000, 0.15);
    }

    let draw_r = if pressed {
        Rect::new(rect.x, rect.y + 1, rect.w, rect.h)
    } else {
        rect
    };

    canvas.rounded_rect(draw_r, RADIUS_CONTROL, bg, 1.0);
    if !primary {
        canvas.rounded_border(draw_r, RADIUS_CONTROL, theme.window_border, 1.0, 1);
    }
    let fg = if primary { 0xffffff } else { theme.text };
    let baseline = draw_r.y as f32 + draw_r.h as f32 * 0.5 + 4.5;
    if let Some(ic) = leading_icon {
        let label_w = text.measure(label, 12.5, Face::Ui);
        let total_w = 16.0 + if label.is_empty() { 0.0 } else { 6.0 + label_w };
        let start_x = draw_r.x as f32 + (draw_r.w as f32 - total_w) * 0.5;
        icons::draw(
            canvas,
            ic,
            start_x.round() as i32,
            draw_r.y + (draw_r.h - 16) / 2,
            16,
            Some(fg),
        );
        if !label.is_empty() {
            text.draw(canvas, label, start_x + 22.0, baseline, 12.5, fg, Face::Ui);
        }
    } else {
        text.draw_centered(
            canvas,
            label,
            draw_r.x as f32 + draw_r.w as f32 * 0.5,
            baseline,
            12.5,
            fg,
            Face::Ui,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub fn button(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    theme: &Theme,
    rect: Rect,
    label: &str,
    leading_icon: Option<Icon>,
    primary: bool,
    hover: bool,
) {
    let hover_t = animate_bool(rect, hover, MOTION_HOVER);
    let pressed = is_rect_pressed(rect);
    button_anim(
        canvas,
        text,
        theme,
        rect,
        label,
        leading_icon,
        primary,
        hover_t,
        pressed,
    );
}

#[allow(dead_code, clippy::too_many_arguments)]
pub fn button_with_id(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    theme: &Theme,
    id: impl IntoWidgetId,
    rect: Rect,
    label: &str,
    leading_icon: Option<Icon>,
    primary: bool,
    hover: bool,
    pressed: bool,
) {
    let hover_t = animate_bool(id, hover, MOTION_HOVER);
    let pressed = pressed || is_rect_pressed(rect);
    button_anim(
        canvas,
        text,
        theme,
        rect,
        label,
        leading_icon,
        primary,
        hover_t,
        pressed,
    );
}

/// Pill-shaped boolean toggle switch (`38 × 20` to `42 × 22` recommended) with continuous animation progress `0.0..=1.0`.
pub fn toggle_switch_anim(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    progress: f32,
    hover: bool,
) {
    let p = progress.clamp(0.0, 1.0);
    if let Some(skin) = theme.skin() {
        let ctrl = &skin.controls;
        let tr = if ctrl.switch_radius >= 0 {
            ctrl.switch_radius
        } else {
            (rect.h / 2).max(1)
        };
        let track_surf = if p >= 0.5 {
            &ctrl.switch_track_on
        } else {
            &ctrl.switch_track_off
        };
        track_surf.paint(canvas, rect, [tr; 4]);
        let pad = 2;
        let knob_d = (rect.h - pad * 2).max(6);
        let stretch = ((0.5 - (p - 0.5).abs()) * 2.0).clamp(0.0, 1.0);
        let knob_w = knob_d + (stretch * 3.0).round() as i32;
        let knob_rad = if ctrl.switch_radius >= 0 {
            ctrl.switch_radius.min(knob_d / 2)
        } else {
            knob_d / 2
        };
        let start_x = rect.x + pad;
        let end_x = rect.right() - knob_w - pad;
        let knob_x = (start_x as f32 + (end_x - start_x) as f32 * p).round() as i32;
        let knob_r = Rect::new(knob_x, rect.y + pad, knob_w, knob_d);
        canvas.rounded_rect(knob_r.offset(0, 1), knob_rad, 0x000000, 0.22);
        ctrl.switch_knob.paint(canvas, knob_r, [knob_rad; 4]);
        return;
    }
    if theme.is_win98() {
        let pressed = is_rect_pressed(rect);
        let track_bg = if p > 0.5 {
            mix(theme.window_alt, theme.accent, 0.28)
        } else {
            theme.input_bg
        };
        canvas.fill(rect, track_bg);
        sunken_bevel(canvas, theme, rect);
        let inner = rect.inset(2);
        let knob_w = (inner.w / 2).max(10);
        let travel = (inner.w - knob_w).max(0);
        let knob_x = inner.x + ((travel as f32) * p).round() as i32;
        let knob = Rect::new(knob_x, inner.y, knob_w, inner.h);
        if p > 0.25 && inner.w > 8 {
            canvas.fill(
                Rect::new(inner.x, inner.y, (knob_x - inner.x + 2).max(0), inner.h),
                theme.accent,
            );
        }
        canvas.fill(
            knob,
            if pressed {
                mix(theme.panel, theme.bevel_shadow, 0.16)
            } else if hover {
                theme.panel_hover
            } else {
                theme.panel
            },
        );
        if pressed {
            sunken_bevel(canvas, theme, knob);
        } else {
            raised_bevel(canvas, theme, knob);
        }
        return;
    }

    let radius = (rect.h / 2).max(1);
    if theme.is_vortexglass() {
        let dark = theme.is_dark();
        let (off_hi, off_lo) = if dark {
            (0x16202c, 0x243344)
        } else {
            (0xc8d2dc, 0xeef3f8)
        };
        let (on_hi, on_lo) = if dark {
            (
                mix(0x3a82ba, theme.accent, 0.55),
                mix(0x1b4c7a, theme.accent, 0.55),
            )
        } else {
            (
                mix(0x6ec3f7, theme.accent, 0.45),
                mix(0x287bc0, theme.accent, 0.50),
            )
        };
        let trk_hi = mix(off_hi, on_hi, p);
        let trk_lo = mix(off_lo, on_lo, p);
        let trk_mid_hi = mix(trk_hi, trk_lo, 0.35);
        let trk_mid_lo = mix(trk_hi, trk_lo, 0.72);
        let brd = if hover {
            theme.aero_hover_border()
        } else {
            mix(theme.panel_border, theme.aero_hover_border(), p * 0.7)
        };
        draw_win7_glossy_box(
            canvas,
            rect,
            radius,
            trk_hi,
            trk_mid_hi,
            trk_mid_lo,
            trk_lo,
            brd,
            if dark { 0.25 } else { 0.52 },
        );
        let pad = 2;
        let knob_d = (rect.h - pad * 2).max(6);
        let stretch = ((0.5 - (p - 0.5).abs()) * 2.0).clamp(0.0, 1.0);
        let knob_w = knob_d + (stretch * 3.0).round() as i32;
        let knob_r_rad = knob_d / 2;
        let start_x = rect.x + pad;
        let end_x = rect.right() - knob_w - pad;
        let knob_x = (start_x as f32 + (end_x - start_x) as f32 * p).round() as i32;
        let knob_r = Rect::new(knob_x, rect.y + pad, knob_w, knob_d);
        canvas.rounded_rect(knob_r.offset(0, 1), knob_r_rad, 0x000000, 0.28);
        draw_win7_glossy_box(
            canvas,
            knob_r,
            knob_r_rad,
            0xffffff,
            0xf3f7fb,
            0xdce5ef,
            0xc4d2e0,
            if hover {
                theme.aero_hover_border()
            } else {
                0x6e8094
            },
            0.85,
        );
        return;
    }
    let off_color = if theme.is_dark() { 0x36363e } else { 0xd4d4dc };
    let mut base = mix(off_color, theme.accent, p);
    if hover {
        base = if theme.is_dark() {
            mix(base, 0xffffff, 0.10)
        } else {
            mix(base, 0x000000, 0.08)
        };
    }
    canvas.rounded_rect(rect, radius, base, 1.0);
    if p < 0.95 {
        let border_alpha = (1.0 - p).clamp(0.0, 1.0);
        canvas.rounded_border(rect, radius, theme.window_border, border_alpha, 1);
    }
    let pad = 2;
    let knob_d = (rect.h - pad * 2).max(6);
    // Tactile squish/stretch during motion
    let stretch = ((0.5 - (p - 0.5).abs()) * 2.0).clamp(0.0, 1.0);
    let knob_w = knob_d + (stretch * 3.0).round() as i32;

    let start_x = rect.x + pad;
    let end_x = rect.right() - knob_w - pad;
    let knob_x = (start_x as f32 + (end_x - start_x) as f32 * p).round() as i32;

    // Soft drop shadow under the knob
    let shadow_rect = Rect::new(knob_x, rect.y + pad + 1, knob_w, knob_d);
    canvas.rounded_rect(shadow_rect, knob_d / 2, 0x000000, 0.24);

    let knob_rect = Rect::new(knob_x, rect.y + pad, knob_w, knob_d);
    canvas.rounded_rect(knob_rect, knob_d / 2, 0xffffff, 1.0);
}

/// Pill-shaped boolean toggle switch (`38 × 20` recommended) with automatic smooth animation.
pub fn toggle_switch(canvas: &mut Canvas, theme: &Theme, rect: Rect, checked: bool, hover: bool) {
    let p = animate_bool(rect, checked, MOTION_TOGGLE);
    toggle_switch_anim(canvas, theme, rect, p, hover);
}

/// Pill-shaped boolean toggle switch with explicit widget ID and automatic smooth animation.
pub fn toggle_switch_with_id(
    canvas: &mut Canvas,
    theme: &Theme,
    id: impl IntoWidgetId,
    rect: Rect,
    checked: bool,
    hover: bool,
) {
    let p = animate_bool(id, checked, MOTION_TOGGLE);
    toggle_switch_anim(canvas, theme, rect, p, hover);
}

fn draw_progress_bar_impl(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    p: f32,
    color: Option<u32>,
) {
    let fg = color.unwrap_or(theme.accent);
    if let Some(skin) = theme.skin() {
        let ctrl = &skin.controls;
        ctrl.progress_track.paint(canvas, rect, [3; 4]);
        let inner = rect.inset(2);
        if inner.w > 2 && inner.h > 2 && p > 0.001 {
            let max_w = ((inner.w as f32) * p).round() as i32;
            if ctrl.progress_chunk_w <= 0 {
                let r = ctrl
                    .progress_fill
                    .radii
                    .unwrap_or([(inner.h / 2).max(1); 4]);
                ctrl.progress_fill.paint(
                    canvas,
                    Rect::new(inner.x, inner.y, max_w.max(1).min(inner.w), inner.h),
                    r,
                );
            } else {
                let chunk_w = ctrl.progress_chunk_w.max(2);
                let step = chunk_w + ctrl.progress_chunk_gap.max(0);
                let mut bx = inner.x;
                while bx < inner.x + max_w {
                    let w = chunk_w.min(inner.x + max_w - bx).min(inner.right() - bx);
                    if w <= 0 {
                        break;
                    }
                    ctrl.progress_fill
                        .paint(canvas, Rect::new(bx, inner.y, w, inner.h), [1; 4]);
                    bx += step.max(1);
                }
            }
        }
        return;
    }
    if theme.is_win98() {
        canvas.fill(rect, theme.panel);
        sunken_bevel(canvas, theme, rect);
        let inner = rect.inset(2);
        if inner.w > 2 && inner.h > 2 && p > 0.001 {
            let max_w = ((inner.w as f32) * p).round() as i32;
            let mut bx = inner.x;
            let block_w = 8;
            let step = 10;
            while bx < inner.x + max_w {
                let w = block_w.min(inner.x + max_w - bx).min(inner.right() - bx);
                if w <= 0 {
                    break;
                }
                canvas.fill(Rect::new(bx, inner.y, w, inner.h), fg);
                bx += step;
            }
        }
        return;
    }
    let radius = (rect.h / 2).max(1);
    if theme.is_vortexglass() {
        let dark = theme.is_dark();
        let (tr_hi, tr_lo) = if dark {
            (0x131b24, 0x202d3c)
        } else {
            (0xc8cdd4, 0xf2f4f7)
        };
        draw_win7_glossy_box(
            canvas,
            rect,
            radius,
            tr_hi,
            mix(tr_hi, tr_lo, 0.5),
            tr_lo,
            tr_lo,
            theme.window_border,
            if dark { 0.16 } else { 0.72 },
        );
        let fill_w = ((rect.w as f32) * p).round() as i32;
        if fill_w > 2 {
            let fill_col = color.unwrap_or(0x10b820);
            let top_hi = mix(fill_col, 0xffffff, 0.62);
            let top_lo = mix(fill_col, 0xffffff, 0.24);
            let bot_hi = mix(fill_col, 0x000000, 0.10);
            let bot_lo = mix(fill_col, 0xffffff, 0.18);
            let fill_r = Rect::new(rect.x, rect.y, fill_w.min(rect.w), rect.h);
            draw_win7_glossy_box(
                canvas,
                fill_r,
                radius,
                top_hi,
                top_lo,
                bot_hi,
                bot_lo,
                mix(fill_col, 0x000000, 0.32),
                if dark { 0.35 } else { 0.72 },
            );
            canvas.with_clip(fill_r.inset(1), |c| {
                c.diagonal_shimmer(fill_r.inset(1), 0.35, 32.0, 0xffffff, 0.26);
            });
        }
        return;
    }
    canvas.rounded_rect(rect, radius, theme.window_alt, 1.0);
    canvas.rounded_border(rect, radius, theme.window_border, 1.0, 1);
    let fill_w = ((rect.w as f32) * p).round() as i32;
    if fill_w > 0 {
        let fill_rect = Rect::new(rect.x, rect.y, fill_w.min(rect.w), rect.h);
        canvas.rounded_rect(fill_rect, radius, fg, 1.0);
    }
}

/// Linear horizontal progress bar with rounded caps and automatic smooth animation.
pub fn progress_bar(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    progress: f32,
    color: Option<u32>,
) {
    let p_target = progress.clamp(0.0, 1.0);
    let p = animate_float(rect, p_target, 0.22);
    draw_progress_bar_impl(canvas, theme, rect, p, color);
}

#[allow(dead_code)]
pub fn progress_bar_with_id(
    canvas: &mut Canvas,
    theme: &Theme,
    id: impl IntoWidgetId,
    rect: Rect,
    progress: f32,
    color: Option<u32>,
) {
    let p_target = progress.clamp(0.0, 1.0);
    let p = animate_float(id, p_target, 0.22);
    draw_progress_bar_impl(canvas, theme, rect, p, color);
}

/// Smooth horizontal slider with filled track, animated expandable thumb and glow.
#[allow(dead_code)]
pub fn slider(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    progress: f32,
    hover: bool,
    dragging: bool,
) {
    let p = progress.clamp(0.0, 1.0);
    if let Some(skin) = theme.skin() {
        let ctrl = &skin.controls;
        let hover_t = animate_bool(rect, hover || dragging, 0.12);
        let track_h = 5;
        let track_y = rect.y + (rect.h - track_h) / 2;
        let track_rect = Rect::new(rect.x, track_y, rect.w, track_h);
        ctrl.slider_track.paint(canvas, track_rect, [2; 4]);
        let active_w = (((rect.w - 2).max(0) as f32) * p).round() as i32;
        if active_w > 0 {
            let clip_r = Rect::new(rect.x + 1, track_y + 1, active_w, (track_h - 2).max(1));
            canvas.with_clip(clip_r, |c| {
                ctrl.slider_fill.paint(c, track_rect.inset(1), [2; 4]);
            });
        }
        let thumb_w = 12;
        let thumb_h = rect.h.clamp(16, 20);
        let travel = (rect.w - thumb_w).max(0);
        let thumb_x = rect.x + ((travel as f32) * p).round() as i32;
        let thumb_y = rect.y + (rect.h - thumb_h) / 2;
        let thumb_r = Rect::new(thumb_x, thumb_y, thumb_w, thumb_h);
        let rad = ctrl.slider_thumb_radius.min(thumb_w / 2);
        canvas.rounded_rect(thumb_r.offset(0, 1), rad, 0x000000, 0.20);
        let thumb_surf = if dragging || hover_t > 0.25 {
            &ctrl.slider_thumb_hover
        } else {
            &ctrl.slider_thumb
        };
        thumb_surf.paint(canvas, thumb_r, [rad; 4]);
        return;
    }
    if theme.is_win98() {
        let track_h = 4;
        let track_y = rect.y + (rect.h - track_h) / 2;
        let track_rect = Rect::new(rect.x, track_y, rect.w, track_h);
        canvas.fill(track_rect, theme.input_bg);
        sunken_bevel(canvas, theme, track_rect);
        let active_w = ((rect.w - 4).max(0) as f32 * p).round() as i32;
        if active_w > 0 {
            canvas.fill(
                Rect::new(rect.x + 2, track_y + 1, active_w, 2),
                theme.accent,
            );
        }
        let thumb_w = 10;
        let thumb_h = rect.h.clamp(14, 18);
        let thumb_x = (rect.x as f32 + (rect.w as f32) * p).round() as i32 - thumb_w / 2;
        let thumb_y = rect.y + (rect.h - thumb_h) / 2;
        let thumb_r = Rect::new(thumb_x, thumb_y, thumb_w, thumb_h);
        let pressed = dragging || is_rect_pressed(thumb_r) || is_rect_pressed(rect);
        canvas.fill(
            thumb_r,
            if pressed {
                mix(theme.panel, theme.bevel_shadow, 0.16)
            } else if hover {
                theme.panel_hover
            } else {
                theme.panel
            },
        );
        if pressed {
            sunken_bevel(canvas, theme, thumb_r);
        } else {
            raised_bevel(canvas, theme, thumb_r);
        }
        return;
    }

    let hover_t = animate_bool(rect, hover || dragging, 0.12);
    if theme.is_vortexglass() {
        let dark = theme.is_dark();
        let track_h = 4;
        let track_y = rect.y + (rect.h - track_h) / 2;
        let track_rect = Rect::new(rect.x, track_y, rect.w, track_h);
        canvas.rounded_rect(track_rect, 2, if dark { 0x1a2533 } else { 0xd0d7df }, 1.0);

        let active_w = (((rect.w - 2).max(0) as f32) * p).round() as i32;
        if active_w > 0 {
            let active_r = Rect::new(rect.x + 1, track_y + 1, active_w, (track_h - 2).max(1));
            canvas.fill(active_r, theme.accent);
        }
        canvas.rounded_border(track_rect, 2, theme.window_border, 0.9, 1);

        let thumb_w = 11;
        let thumb_h = rect.h.clamp(16, 20);
        let travel = (rect.w - thumb_w).max(0);
        let thumb_x = rect.x + ((travel as f32) * p).round() as i32;
        let thumb_y = rect.y + (rect.h - thumb_h) / 2;
        let thumb_r = Rect::new(thumb_x, thumb_y, thumb_w, thumb_h);
        let (th, tl, bh, bl, brd) = if dragging {
            (
                0xbee6fd,
                0xa7d9f5,
                0x89c7eb,
                0x6cb7e2,
                theme.aero_press_border(),
            )
        } else if hover_t > 0.01 {
            (
                mix(0xf4f5f6, 0xeaf6fd, hover_t),
                mix(0xebedef, 0xd9f0fc, hover_t),
                mix(0xdddddd, 0xbee6fd, hover_t),
                mix(0xcfcfcf, 0xa7d9f5, hover_t),
                mix(
                    if dark { theme.panel_border } else { 0x707070 },
                    theme.aero_hover_border(),
                    hover_t,
                ),
            )
        } else if dark {
            (0x3a4c62, 0x2c3c4f, 0x202d3c, 0x28384a, theme.panel_border)
        } else {
            (0xf4f5f6, 0xebedef, 0xdddddd, 0xcfcfcf, 0x707070)
        };
        canvas.rounded_rect(thumb_r.offset(0, 1), 3, 0x000000, 0.22);
        draw_win7_glossy_box(
            canvas,
            thumb_r,
            3,
            th,
            tl,
            bh,
            bl,
            brd,
            if dark { 0.35 } else { 0.85 },
        );
        return;
    }
    let track_h = 4;
    let track_y = rect.y + (rect.h - track_h) / 2;
    let track_rect = Rect::new(rect.x, track_y, rect.w, track_h);
    canvas.rounded_rect(track_rect, 2, theme.window_alt, 1.0);
    canvas.rounded_border(track_rect, 2, theme.window_border, 1.0, 1);

    let active_w = ((rect.w as f32) * p).round() as i32;
    if active_w > 0 {
        let active_r = Rect::new(rect.x, track_y, active_w, track_h);
        canvas.rounded_rect(active_r, 2, theme.accent, 1.0);
    }

    let thumb_d = (14.0 + if dragging { 4.0 } else { 2.0 * hover_t }).round() as i32;
    let thumb_x = (rect.x as f32 + (rect.w as f32) * p).round() as i32 - thumb_d / 2;
    let thumb_y = rect.y + (rect.h - thumb_d) / 2;
    let thumb_r = Rect::new(thumb_x, thumb_y, thumb_d, thumb_d);
    // Drop shadow
    canvas.rounded_rect(thumb_r.offset(0, 1), thumb_d / 2, 0x000000, 0.25);
    canvas.rounded_rect(thumb_r, thumb_d / 2, 0xffffff, 1.0);
    if hover_t > 0.001 {
        canvas.rounded_border(thumb_r, thumb_d / 2, theme.accent, 0.60 * hover_t, 2);
    }
}

/// Compute the hit rectangle of `index` inside a `count`-option `segmented_control`.
pub fn segmented_item_rect(rect: Rect, count: usize, index: usize) -> Rect {
    if count == 0 || index >= count {
        return Rect::default();
    }
    let inner = rect.inset(2);
    let x0 = inner.x + ((inner.w * index as i32) / count as i32);
    let x1 = if index + 1 == count {
        inner.right()
    } else {
        inner.x + ((inner.w * (index + 1) as i32) / count as i32)
    };
    Rect::new(x0, inner.y, (x1 - x0).max(1), inner.h.max(1))
}

/// Multi-option segmented selector control with animated indicator slider.
pub fn segmented_control_anim(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    theme: &Theme,
    rect: Rect,
    labels: &[&str],
    indicator_rect: Rect,
    selected: usize,
    hover_idx: Option<usize>,
) {
    if let Some(skin) = theme.skin() {
        let ctrl = &skin.controls;
        let baseline = rect.y as f32 + rect.h as f32 * 0.5 + 4.3;
        for (i, label) in labels.iter().enumerate() {
            let mut seg = segmented_item_rect(rect, labels.len(), i);
            let is_sel = i == selected;
            if is_sel {
                seg.y -= 1;
                seg.h += 1;
            }
            let surf = if is_sel {
                &ctrl.tab_active
            } else if hover_idx == Some(i) {
                &ctrl.tab_hover
            } else {
                &ctrl.tab_normal
            };
            surf.paint(canvas, seg, ctrl.tab_radii);
            let fg = if is_sel {
                ctrl.tab_active_text
            } else {
                ctrl.tab_text
            };
            let face = if is_sel { Face::Bold } else { Face::Ui };
            text.draw_centered(
                canvas,
                label,
                seg.x as f32 + seg.w as f32 * 0.5,
                baseline,
                12.0,
                fg,
                face,
            );
        }
        return;
    }

    if theme.is_win98() {
        canvas.fill(rect, theme.panel);
        sunken_bevel(canvas, theme, rect);
        let baseline = rect.y as f32 + rect.h as f32 * 0.5 + 4.3;
        for (i, label) in labels.iter().enumerate() {
            let seg = segmented_item_rect(rect, labels.len(), i);
            let is_sel = i == selected;
            let is_pressed = is_rect_pressed(seg);
            if is_sel {
                canvas.fill(seg, theme.accent);
                sunken_bevel(canvas, theme, seg);
            } else if is_pressed {
                canvas.fill(seg, mix(theme.panel, theme.bevel_shadow, 0.16));
                sunken_bevel(canvas, theme, seg);
            } else {
                canvas.fill(
                    seg,
                    if hover_idx == Some(i) {
                        theme.panel_hover
                    } else {
                        theme.panel
                    },
                );
                raised_bevel(canvas, theme, seg);
            }
            let shift = i32::from(is_sel || is_pressed) as f32;
            let fg = if is_sel {
                theme.selection_text
            } else {
                theme.text
            };
            let face = if is_sel { Face::Bold } else { Face::Ui };
            text.draw_centered(
                canvas,
                label,
                seg.x as f32 + seg.w as f32 * 0.5 + shift,
                baseline + shift,
                12.0,
                fg,
                face,
            );
        }
        return;
    }

    if theme.is_vortexglass() {
        let dark = theme.is_dark();
        let rad = theme.radius_control();
        draw_win7_glossy_box(
            canvas,
            rect,
            rad + 1,
            if dark { 0x16202c } else { 0xd9e0e8 },
            if dark { 0x1c2836 } else { 0xe6ebf2 },
            if dark { 0x202d3d } else { 0xf0f4f8 },
            if dark { 0x182330 } else { 0xe1e7ef },
            theme.window_border,
            if dark { 0.16 } else { 0.65 },
        );
        if !indicator_rect.is_empty() {
            let (th, tl, bh, bl) = if dark {
                (
                    mix(0x366a9a, theme.accent, 0.35),
                    mix(0x28547c, theme.accent, 0.35),
                    mix(0x183858, theme.accent, 0.42),
                    mix(0x244e76, theme.accent, 0.38),
                )
            } else {
                (
                    mix(0xf1f9fe, theme.accent, 0.14),
                    mix(0xd6eefc, theme.accent, 0.24),
                    mix(0xb3def7, theme.accent, 0.35),
                    mix(0x94cef2, theme.accent, 0.40),
                )
            };
            draw_win7_glossy_box(
                canvas,
                indicator_rect,
                rad,
                th,
                tl,
                bh,
                bl,
                theme.aero_hover_border(),
                if dark { 0.35 } else { 0.82 },
            );
        }
        let baseline = rect.y as f32 + rect.h as f32 * 0.5 + 4.3;
        for (i, label) in labels.iter().enumerate() {
            let seg = segmented_item_rect(rect, labels.len(), i);
            let is_sel = i == selected;
            if hover_idx == Some(i) && !is_sel {
                canvas.rounded_rect(seg, rad, if dark { 0x2c425a } else { 0xeef7fe }, 0.72);
            }
            let fg = if is_sel {
                if dark {
                    0xf4f8fc
                } else {
                    0x0a1c30
                }
            } else {
                theme.text_dim
            };
            text.draw_centered(
                canvas,
                label,
                seg.x as f32 + seg.w as f32 * 0.5,
                baseline,
                12.0,
                fg,
                if is_sel { Face::Bold } else { Face::Ui },
            );
        }
        return;
    }

    canvas.rounded_rect(rect, RADIUS_CONTROL + 1, theme.window_alt, 1.0);
    canvas.rounded_border(rect, RADIUS_CONTROL + 1, theme.window_border, 1.0, 1);
    if !indicator_rect.is_empty() {
        // Drop shadow for the sliding pill
        canvas.rounded_rect(indicator_rect.offset(0, 1), RADIUS_CONTROL, 0x000000, 0.22);
        canvas.rounded_rect(indicator_rect, RADIUS_CONTROL, theme.accent, 1.0);
    }
    let baseline = rect.y as f32 + rect.h as f32 * 0.5 + 4.3;
    for (i, label) in labels.iter().enumerate() {
        let seg = segmented_item_rect(rect, labels.len(), i);
        let is_sel = i == selected;
        if hover_idx == Some(i) && !is_sel {
            canvas.rounded_rect(seg, RADIUS_CONTROL, theme.panel_hover, 1.0);
        }
        let fg = if is_sel { 0xffffff } else { theme.text_dim };
        let face = if is_sel { Face::Bold } else { Face::Ui };
        text.draw_centered(
            canvas,
            label,
            seg.x as f32 + seg.w as f32 * 0.5,
            baseline,
            12.0,
            fg,
            face,
        );
    }
}

/// Multi-option segmented selector control with automatic smooth animation.
pub fn segmented_control(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    theme: &Theme,
    rect: Rect,
    labels: &[&str],
    selected: usize,
    hover_idx: Option<usize>,
) {
    let seg = segmented_item_rect(rect, labels.len(), selected);
    let ind_rect = animate_rect(rect, seg, MOTION_INDICATOR);
    segmented_control_anim(
        canvas, text, theme, rect, labels, ind_rect, selected, hover_idx,
    );
}

/// Multi-option segmented selector control with explicit widget ID and automatic smooth animation.
pub fn segmented_control_with_id(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    theme: &Theme,
    id: impl IntoWidgetId,
    rect: Rect,
    labels: &[&str],
    selected: usize,
    hover_idx: Option<usize>,
) {
    let seg = segmented_item_rect(rect, labels.len(), selected);
    let ind_rect = animate_rect(id, seg, MOTION_INDICATOR);
    segmented_control_anim(
        canvas, text, theme, rect, labels, ind_rect, selected, hover_idx,
    );
}

/// Circular color swatch with animated active ring indicator.
pub fn color_swatch(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    color: u32,
    selected: bool,
    hover: bool,
) {
    if theme.is_win98() {
        let box_r = rect.inset(2);
        canvas.fill(box_r, color);
        sunken_bevel(canvas, theme, box_r);
        if selected {
            canvas.border_1px(rect, theme.text);
            canvas.border_1px(rect.inset(1), theme.bevel_light);
        } else if hover {
            canvas.border_1px(rect, theme.bevel_shadow);
        }
        return;
    }
    if let Some(skin) = theme.skin() {
        let sel_t = animate_bool(rect, selected, 0.18);
        let hov_t = animate_bool(rect.offset(1, 1), hover, 0.12);
        let cx = rect.x as f32 + rect.w as f32 * 0.5;
        let cy = rect.y as f32 + rect.h as f32 * 0.5;
        let radius = (rect.w.min(rect.h) as f32 * 0.5 - 3.0).max(4.0);
        canvas.circle(cx, cy, radius, color, 1.0);
        canvas.ring(cx, cy, radius, 1.0, skin.controls.input_border, 0.72);
        if sel_t > 0.001 {
            canvas.ring(
                cx,
                cy,
                radius + 2.2 * sel_t,
                1.8 * sel_t,
                skin.controls.input_focus_border,
                0.95 * sel_t,
            );
            canvas.circle(cx, cy, 3.2 * sel_t, 0xffffff, 0.98 * sel_t);
        } else if hov_t > 0.001 {
            canvas.ring(
                cx,
                cy,
                radius + 1.8 * hov_t,
                1.4 * hov_t,
                theme.text_muted,
                0.75 * hov_t,
            );
        }
        return;
    }
    let sel_t = animate_bool(rect, selected, 0.18);
    let hov_t = animate_bool(rect.offset(1, 1), hover, 0.12);
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let radius = (rect.w.min(rect.h) as f32 * 0.5 - 3.0).max(4.0);
    canvas.circle(cx, cy, radius, color, 1.0);
    if theme.is_vortexglass() {
        canvas.circle(cx, cy - radius * 0.25, radius * 0.58, 0xffffff, 0.26);
    }
    canvas.ring(cx, cy, radius, 1.0, 0x000000, 0.18);
    if sel_t > 0.001 {
        canvas.ring(
            cx,
            cy,
            radius + 2.2 * sel_t,
            1.8 * sel_t,
            theme.text,
            0.92 * sel_t,
        );
        canvas.circle(cx, cy, 3.2 * sel_t, 0xffffff, 0.98 * sel_t);
    } else if hov_t > 0.001 {
        canvas.ring(
            cx,
            cy,
            radius + 1.8 * hov_t,
            1.4 * hov_t,
            theme.text_muted,
            0.75 * hov_t,
        );
    }
}

pub fn icon_button(
    canvas: &mut Canvas,
    theme: &Theme,
    rect: Rect,
    icon: Icon,
    enabled: bool,
    hover: bool,
) {
    let pressed = enabled && is_rect_pressed(rect);
    if let Some(skin) = theme.skin() {
        let ctrl = &skin.controls;
        let hover_t = animate_bool(rect, hover && enabled, MOTION_HOVER);
        let rad = [ctrl.button_radius; 4];
        if pressed {
            ctrl.icon_button_active.paint(canvas, rect, rad);
        } else if hover_t > 0.25 {
            ctrl.icon_button_hover.paint(canvas, rect, rad);
        }
        let tint = if enabled {
            if hover_t > 0.001 || pressed {
                ctrl.button_text
            } else {
                theme.text_dim
            }
        } else {
            theme.text_muted
        };
        let shift = i32::from(pressed);
        icons::draw(
            canvas,
            icon,
            rect.x + (rect.w - 16) / 2 + shift,
            rect.y + (rect.h - 16) / 2 + shift,
            16,
            Some(tint),
        );
        return;
    }
    if theme.is_win98() {
        if pressed {
            canvas.fill(rect, mix(theme.panel, theme.bevel_shadow, 0.16));
            sunken_bevel(canvas, theme, rect);
        } else if hover && enabled {
            canvas.fill(rect, theme.panel_hover);
            raised_bevel(canvas, theme, rect);
        }
        let shift = i32::from(pressed);
        let tint = if enabled {
            theme.text
        } else {
            theme.text_muted
        };
        icons::draw(
            canvas,
            icon,
            rect.x + (rect.w - 16) / 2 + shift,
            rect.y + (rect.h - 16) / 2 + shift,
            16,
            Some(tint),
        );
        return;
    }
    let hover_t = animate_bool(rect, hover && enabled, MOTION_HOVER);
    if theme.is_vortexglass() && enabled && (pressed || hover_t > 0.001) {
        let dark = theme.is_dark();
        let rad = theme.radius_control();
        if pressed {
            draw_win7_glossy_box(
                canvas,
                rect,
                rad,
                if dark { 0x1a2e44 } else { 0xbde1f4 },
                if dark { 0x203852 } else { 0xc9e8f8 },
                if dark { 0x254260 } else { 0xa2d6f2 },
                if dark { 0x2a4b6d } else { 0x8cc9ec },
                theme.aero_press_border(),
                0.70,
            );
        } else {
            let mix_a = hover_t.clamp(0.0, 1.0);
            draw_win7_glossy_box(
                canvas,
                rect,
                rad,
                if dark { 0x354d66 } else { 0xf4f9fe },
                if dark { 0x293e54 } else { 0xdcf0fc },
                if dark { 0x1e2f42 } else { 0xc2e6fc },
                if dark { 0x243a50 } else { 0xadd9f7 },
                mix(theme.panel_border, theme.aero_hover_border(), mix_a),
                if dark { 0.30 * mix_a } else { 0.80 * mix_a },
            );
        }
    } else if pressed {
        canvas.rounded_rect(
            rect,
            RADIUS_CONTROL,
            mix(theme.panel_hover, 0x000000, 0.15),
            1.0,
        );
    } else if hover_t > 0.001 {
        canvas.rounded_rect(rect, RADIUS_CONTROL, theme.panel_hover, hover_t);
    }
    let tint = if enabled {
        if hover_t > 0.001 || pressed {
            mix(
                theme.text_dim,
                theme.text,
                hover_t.max(f32::from(u8::from(pressed))),
            )
        } else {
            theme.text_dim
        }
    } else {
        theme.text_muted
    };
    let shift_y = i32::from(pressed);
    icons::draw(
        canvas,
        icon,
        rect.x + (rect.w - 16) / 2,
        rect.y + (rect.h - 16) / 2 + shift_y,
        16,
        Some(tint),
    );
}

#[allow(clippy::too_many_arguments)]
pub fn text_input(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    theme: &Theme,
    rect: Rect,
    value: &str,
    placeholder: &str,
    focused: bool,
    leading_icon: Option<Icon>,
) {
    let _ = text_input_ime(
        canvas,
        text,
        theme,
        rect,
        value,
        "",
        placeholder,
        focused,
        leading_icon,
    );
}

/// Draw a single-line text input box with optional inline IME preedit composition and return
/// the window-local caret rectangle for candidate popup positioning.
pub fn text_input_ime(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    theme: &Theme,
    rect: Rect,
    value: &str,
    preedit: &str,
    placeholder: &str,
    focused: bool,
    leading_icon: Option<Icon>,
) -> Rect {
    input_frame(canvas, theme, rect, focused);

    let mut text_x = rect.x + 10;
    if let Some(ic) = leading_icon {
        icons::draw(
            canvas,
            ic,
            rect.x + 9,
            rect.y + (rect.h - 16) / 2,
            16,
            Some(theme.text_muted),
        );
        text_x = rect.x + 31;
    }

    let active_preedit = if focused { preedit } else { "" };
    let baseline = rect.y as f32 + rect.h as f32 * 0.5 + 4.5;
    let inner_clip = Rect::new(
        text_x,
        rect.y + 2,
        (rect.right() - text_x - 8).max(0),
        rect.h - 4,
    );
    let mut caret_x = text_x;
    canvas.with_clip(inner_clip, |c| {
        if value.is_empty() && active_preedit.is_empty() {
            text.draw(
                c,
                placeholder,
                text_x as f32,
                baseline,
                12.5,
                theme.text_muted,
                Face::Ui,
            );
            if focused {
                c.fill(
                    Rect::new(text_x, rect.y + (rect.h - 16) / 2, 1, 16),
                    theme.accent,
                );
            }
        } else {
            let val_w = if value.is_empty() {
                0.0
            } else {
                text.measure(value, 12.5, Face::Ui)
            };
            let pre_w = if active_preedit.is_empty() {
                0.0
            } else {
                text.measure(active_preedit, 12.5, Face::Ui)
            };
            let max_w = (inner_clip.w - 4).max(1) as f32;
            let total_w = val_w + pre_w;
            let draw_x = if total_w > max_w {
                text_x as f32 - (total_w - max_w)
            } else {
                text_x as f32
            };
            if !value.is_empty() {
                text.draw(c, value, draw_x, baseline, 12.5, theme.text, Face::Ui);
            }
            if !active_preedit.is_empty() {
                let pre_x = draw_x + val_w;
                let bg_rect = Rect::new(
                    pre_x.floor() as i32,
                    rect.y + (rect.h - 18) / 2,
                    pre_w.ceil() as i32 + 2,
                    18,
                );
                c.fill_alpha(bg_rect, theme.accent, 0.14);
                text.draw(
                    c,
                    active_preedit,
                    pre_x,
                    baseline,
                    12.5,
                    theme.text,
                    Face::Ui,
                );
                c.fill(
                    Rect::new(
                        pre_x.floor() as i32,
                        (baseline + 2.5) as i32,
                        pre_w.ceil().max(1.0) as i32,
                        2,
                    ),
                    theme.accent,
                );
            }
            caret_x = (draw_x + val_w + pre_w + 1.0) as i32;
            if focused {
                c.fill(
                    Rect::new(caret_x, rect.y + (rect.h - 16) / 2, 1, 16),
                    theme.accent,
                );
            }
        }
    });
    let clamped_cx = caret_x.clamp(rect.x + 4, (rect.right() - 2).max(rect.x + 4));
    Rect::new(clamped_cx, rect.y + 4, 1, (rect.h - 8).max(16))
}

/// Smooth inertial & interactive vertical scroll state shared across scrollable apps.
#[derive(Clone, Debug)]
pub struct SmoothScroll {
    id: WidgetId,
    tween: FloatTween,
    max_offset: f32,
    viewport_len: f32,
    total_len: f32,
    last_track: Rect,
    dragging: bool,
    drag_grab_off: i32,
    hovered: bool,
    last_wheel_at: Option<Instant>,
}

impl SmoothScroll {
    pub fn new(id: impl IntoWidgetId) -> Self {
        Self {
            id: id.into_widget_id(),
            tween: FloatTween::new(0.0),
            max_offset: 0.0,
            viewport_len: 1.0,
            total_len: 1.0,
            last_track: Rect::default(),
            dragging: false,
            drag_grab_off: 0,
            hovered: false,
            last_wheel_at: None,
        }
    }

    pub fn offset(&self) -> f32 {
        self.tween.value(Instant::now()).clamp(0.0, self.max_offset)
    }

    pub fn offset_i32(&self) -> i32 {
        self.offset().round() as i32
    }

    pub fn target(&self) -> f32 {
        self.tween.to.clamp(0.0, self.max_offset)
    }

    #[allow(dead_code)]
    pub fn max_offset(&self) -> f32 {
        self.max_offset
    }

    pub fn is_animating(&self) -> bool {
        self.tween.active(Instant::now())
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn is_hovered(&self) -> bool {
        self.hovered
    }

    pub fn set_bounds(&mut self, viewport_len: f32, total_len: f32, track: Rect) {
        self.viewport_len = viewport_len.max(1.0);
        self.total_len = total_len.max(self.viewport_len);
        self.max_offset = (self.total_len - self.viewport_len).max(0.0);
        self.last_track = track;
        if self.tween.to > self.max_offset {
            self.tween.to = self.max_offset;
        }
        if self.tween.from > self.max_offset {
            self.tween.from = self.max_offset;
        }
        if self.max_offset <= 0.0 {
            self.dragging = false;
            self.hovered = false;
        }
    }

    pub fn snap_to(&mut self, offset: f32) {
        let clamped = offset.clamp(0.0, self.max_offset.max(offset.max(0.0)));
        let now = Instant::now();
        self.tween.from = clamped;
        self.tween.to = clamped;
        self.tween.start = now;
        self.tween.duration = 0.0;
        keep_scroll_alive(self.id, 0.0);
    }

    pub fn animate_to(&mut self, target: f32, duration: f32) {
        let clamped = target.clamp(0.0, self.max_offset);
        let now = Instant::now();
        self.tween.set_target(clamped, now, duration);
        keep_scroll_alive(self.id, duration);
    }

    pub fn wheel(&mut self, delta_px: f32) -> bool {
        if self.max_offset <= 0.0 || delta_px == 0.0 {
            return false;
        }
        let now = Instant::now();
        let boost = if self
            .last_wheel_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < Duration::from_millis(85))
        {
            1.22
        } else {
            1.0
        };
        self.last_wheel_at = Some(now);
        let current_target = self.tween.to.clamp(0.0, self.max_offset);
        let next = (current_target + delta_px * boost).clamp(0.0, self.max_offset);
        if (next - self.offset()).abs() < 0.25 && (next - current_target).abs() < 0.25 {
            return false;
        }
        self.tween.set_target(next, now, MOTION_SCROLL);
        keep_scroll_alive(self.id, MOTION_SCROLL);
        true
    }

    fn current_thumb_rect(&self) -> Option<Rect> {
        scrollbar_thumb_rect_f32(
            self.last_track,
            self.total_len,
            self.viewport_len,
            self.offset(),
        )
    }

    pub fn handle_button(&mut self, x: i32, y: i32, button: u8, down: bool) -> bool {
        if button != 1 {
            return false;
        }
        if !down {
            if self.dragging {
                self.dragging = false;
                return true;
            }
            return false;
        }
        if self.max_offset <= 0.0 || !self.last_track.contains(x, y) {
            return false;
        }
        if let Some(thumb) = self.current_thumb_rect() {
            if y >= thumb.y && y < thumb.bottom() {
                let cur = self.offset();
                self.snap_to(cur);
                self.dragging = true;
                self.drag_grab_off = (y - thumb.y).clamp(0, thumb.h.max(1));
                return true;
            }
            let page_step = (self.viewport_len * 0.85).max(36.0);
            let dir = if y < thumb.y { -1.0 } else { 1.0 };
            self.animate_to(self.target() + dir * page_step, MOTION_SCROLL);
            return true;
        }
        false
    }

    pub fn handle_motion(&mut self, x: i32, y: i32) -> bool {
        if self.dragging {
            if let Some(thumb) = self.current_thumb_rect() {
                let travel = (self.last_track.h - thumb.h).max(1) as f32;
                let desired_y = (y - self.drag_grab_off - self.last_track.y) as f32;
                let frac = (desired_y / travel).clamp(0.0, 1.0);
                let next = frac * self.max_offset;
                if (next - self.offset()).abs() >= 0.25 {
                    self.snap_to(next);
                    return true;
                }
            }
            return true;
        }
        let hov = self.max_offset > 0.0 && self.last_track.contains(x, y);
        if hov != self.hovered {
            self.hovered = hov;
            return true;
        }
        false
    }

    pub fn draw_v(
        &mut self,
        canvas: &mut Canvas,
        theme: &Theme,
        track: Rect,
        viewport: f32,
        total: f32,
    ) {
        self.set_bounds(viewport, total, track);
        if total <= viewport || viewport <= 0.0 || track.h <= 8 {
            return;
        }
        scrollbar_v_animated(
            canvas,
            theme,
            self.id,
            track,
            total,
            viewport,
            self.offset(),
            self.hovered,
            self.dragging,
            self.is_animating(),
        );
    }
}

fn scrollbar_thumb_rect_f32(track: Rect, total: f32, visible: f32, offset: f32) -> Option<Rect> {
    if total <= visible || visible <= 0.0 || track.h <= 8 {
        return None;
    }
    let thumb_h = ((track.h as f32 * visible) / total)
        .max(28.0)
        .min(track.h as f32);
    let max_offset = (total - visible).max(1.0);
    let travel = (track.h as f32 - thumb_h).max(0.0);
    let frac = (offset.clamp(0.0, max_offset)) / max_offset;
    let thumb_y = track.y + (frac * travel).round() as i32;
    Some(Rect::new(track.x, thumb_y, track.w, thumb_h.round() as i32))
}

#[allow(clippy::too_many_arguments)]
pub fn scrollbar_v_animated(
    canvas: &mut Canvas,
    theme: &Theme,
    id: impl IntoWidgetId,
    track: Rect,
    total: f32,
    visible: f32,
    offset: f32,
    hovered: bool,
    dragging: bool,
    scrolling: bool,
) {
    let Some(base_thumb) = scrollbar_thumb_rect_f32(track, total, visible, offset) else {
        return;
    };
    if let Some(skin) = theme.skin() {
        let ctrl = &skin.controls;
        let bar_w = track.w.clamp(11, ctrl.scrollbar_width.max(12));
        let bar_x = track.right() - bar_w;
        let track_r = Rect::new(bar_x, track.y, bar_w, track.h);
        ctrl.scrollbar_track.paint(canvas, track_r, [0; 4]);
        let thumb_r = Rect::new(
            bar_x,
            base_thumb.y,
            bar_w,
            base_thumb.h.max(20).min(track.h),
        );
        let thumb_surf = if dragging {
            &ctrl.scrollbar_thumb_active
        } else if hovered {
            &ctrl.scrollbar_thumb_hover
        } else {
            &ctrl.scrollbar_thumb
        };
        thumb_surf.paint(canvas, thumb_r, [2; 4]);
        if thumb_r.h >= 22 {
            let cy = thumb_r.y + thumb_r.h / 2;
            let gx = thumb_r.x + 3;
            let gw = (thumb_r.w - 6).max(3);
            let light = ctrl.scrollbar_grip_light.unwrap_or(0xeef4fe);
            let dark = ctrl.scrollbar_grip_dark.unwrap_or(0x7da4f2);
            for dy in [-3, 0, 3] {
                canvas.fill(Rect::new(gx, cy + dy, gw, 1), light);
                canvas.fill(Rect::new(gx + 1, cy + dy + 1, gw, 1), dark);
            }
        }
        return;
    }
    if theme.is_win98() {
        let bar_w = track.w.clamp(10, 14);
        let bar_x = track.right() - bar_w;
        canvas.dither_checkerboard(
            Rect::new(bar_x, track.y, bar_w, track.h),
            theme.scrollbar_track,
            theme.bevel_light,
        );
        let thumb = Rect::new(
            bar_x,
            base_thumb.y,
            bar_w,
            base_thumb.h.max(18).min(track.h),
        );
        canvas.fill(
            thumb,
            if dragging {
                mix(theme.scrollbar_thumb, theme.bevel_shadow, 0.16)
            } else if hovered {
                theme.panel_hover
            } else {
                theme.scrollbar_thumb
            },
        );
        if dragging {
            sunken_bevel(canvas, theme, thumb);
        } else {
            raised_bevel(canvas, theme, thumb);
        }
        return;
    }
    let expand_t = animate_bool(id, hovered || dragging || scrolling, 0.14);
    if theme.is_vortexglass() {
        let dark = theme.is_dark();
        let bar_w = track.w.clamp(10, 13);
        let bar_x = track.right() - bar_w;
        let track_r = Rect::new(bar_x, track.y, bar_w, track.h);
        canvas.horizontal_gradient(
            track_r,
            if dark { 0x151e29 } else { 0xe5e8ec },
            if dark { 0x1d2937 } else { 0xf5f7fa },
        );
        let thumb_r = Rect::new(
            bar_x + 1,
            base_thumb.y,
            (bar_w - 2).max(6),
            base_thumb.h.max(20).min(track.h),
        );
        let (th, brd) = if dragging {
            (
                if dark {
                    (0x244668, 0x1b3754, 0x152b44, 0x1e3c5c)
                } else {
                    (0xd2ebfc, 0xbbe1fa, 0x9ed4f7, 0xb5dff9)
                },
                theme.aero_press_border(),
            )
        } else if hovered {
            (
                if dark {
                    (0x365270, 0x2b435c, 0x203347, 0x284058)
                } else {
                    (0xeaf6fd, 0xd8effc, 0xbce4fc, 0xa8dbfa)
                },
                theme.aero_hover_border(),
            )
        } else {
            (
                if dark {
                    (0x2c3b4c, 0x243140, 0x1b2633, 0x212d3c)
                } else {
                    (0xf6f7f9, 0xeef0f3, 0xdcdedf, 0xe8eaed)
                },
                theme.window_border,
            )
        };
        draw_win7_glossy_box(
            canvas,
            thumb_r,
            3,
            th.0,
            th.1,
            th.2,
            th.3,
            brd,
            if dark { 0.25 } else { 0.72 },
        );
        if thumb_r.h >= 24 {
            let cy = thumb_r.y + thumb_r.h / 2;
            let gx = thumb_r.x + 2;
            let gw = (thumb_r.w - 4).max(2);
            let gc = if dark { 0x8096ad } else { 0x8f97a3 };
            for dy in [-3, 0, 3] {
                canvas.fill(Rect::new(gx, cy + dy, gw, 1), gc);
            }
        }
        return;
    }
    let track_alpha = 0.20 + 0.65 * expand_t;
    let track_pill = Rect::new(
        (track.right() - (4.0 + 4.0 * expand_t).round() as i32 - 3).max(track.x),
        track.y,
        ((4.0 + 4.0 * expand_t).round() as i32 + 2).min(track.w),
        track.h,
    );
    canvas.rounded_rect(
        track_pill,
        (track_pill.w / 2).max(2),
        theme.scrollbar_track,
        track_alpha,
    );

    let thumb_w = (4.0 + (track.w - 6).clamp(3, 5) as f32 * expand_t)
        .round()
        .clamp(4.0, (track.w - 2).max(4) as f32) as i32;
    let thumb_x = track.right() - 2 - thumb_w;
    let thumb = Rect::new(thumb_x, base_thumb.y, thumb_w, base_thumb.h);
    let thumb_color = if dragging {
        mix(theme.scrollbar_thumb, theme.accent, 0.65)
    } else {
        mix(theme.scrollbar_thumb, theme.text, 0.28 * expand_t)
    };
    canvas.rounded_rect(thumb, (thumb_w / 2).max(2), thumb_color, 1.0);
}

#[allow(dead_code)]
pub fn scrollbar_v(
    canvas: &mut Canvas,
    theme: &Theme,
    track: Rect,
    total: usize,
    visible: usize,
    offset: usize,
) {
    scrollbar_v_animated(
        canvas,
        theme,
        track,
        track,
        total as f32,
        visible as f32,
        offset as f32,
        false,
        false,
        false,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ease_out_cubic() {
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        let mid = ease_out_cubic(0.5);
        assert!(
            mid > 0.5,
            "Ease-out cubic should accelerate early: mid={}",
            mid
        );
        assert!((mid - 0.875).abs() < 1e-4);
    }

    #[test]
    fn test_widget_id() {
        let id1 = "test_toggle".into_widget_id();
        let id2 = "test_toggle".into_widget_id();
        let id3 = "other_toggle".into_widget_id();
        assert_eq!(id1, id2);
        assert_ne!(id1, id3);

        let r_id1 = Rect::new(10, 20, 30, 40).into_widget_id();
        let r_id2 = Rect::new(10, 20, 30, 40).into_widget_id();
        assert_eq!(r_id1, r_id2);
    }

    #[test]
    fn test_animate_bool() {
        let p0 = animate_bool("unit_test_toggle", false, 0.2);
        assert_eq!(p0, 0.0);
        let p1 = animate_bool("unit_test_toggle", true, 0.2);
        assert!(p1 >= 0.0 && p1 <= 1.0);
        assert!(has_active_animations());
    }

    #[test]
    fn test_animate_rect() {
        let r0 = Rect::new(0, 0, 100, 30);
        let r1 = Rect::new(50, 0, 100, 30);
        let out0 = animate_rect("unit_test_rect", r0, 0.2);
        assert_eq!(out0, r0);
        let out1 = animate_rect("unit_test_rect", r1, 0.2);
        assert_eq!(out1.y, 0);
        assert_eq!(out1.w, 100);
        assert_eq!(out1.h, 30);
    }

    #[test]
    fn test_smooth_scroll_wheel_track_and_drag() {
        let mut s = SmoothScroll::new("test_smooth_scroll");
        let track = Rect::new(200, 50, 12, 300);
        s.set_bounds(300.0, 1200.0, track);
        assert_eq!(s.max_offset(), 900.0);

        // Wheel clamps cleanly and triggers active animation.
        assert!(s.wheel(120.0));
        assert!(s.target() > 0.0 && s.target() <= 900.0);
        assert!(s.is_animating());

        // Over-scrolling down clamps cleanly to max_offset.
        assert!(s.wheel(5000.0));
        assert_eq!(s.target(), 900.0);
        s.snap_to(0.0);
        assert_eq!(s.offset(), 0.0);
        assert!(!s.is_animating());

        // Track click below thumb pages smoothly downward.
        assert!(s.handle_button(206, 260, 1, true));
        assert!(s.target() > 200.0);
        s.snap_to(0.0);

        // Grab thumb near top and drag halfway down -> maps 1:1 immediately.
        assert!(s.handle_button(206, 60, 1, true));
        assert!(s.is_dragging());
        let drag_to_y = 60 + 112; // ~half of travel
        assert!(s.handle_motion(160, drag_to_y)); // off-axis X remains captured
        assert!(s.offset() > 350.0 && s.offset() < 550.0);
        assert!(!s.is_animating());
        assert!(s.handle_button(160, drag_to_y, 1, false));
        assert!(!s.is_dragging());
    }

    #[test]
    fn test_pointer_press_and_win98_dotted_dither() {
        let btn = Rect::new(20, 30, 80, 28);
        assert!(!is_rect_pressed(btn));

        // Pressing inside `btn` activates pressed state and animation keep-alive.
        notify_pointer_button(40, 42, 1, true);
        assert!(is_rect_pressed(btn));
        assert!(has_active_animations());

        // Dragging outside while held temporarily un-presses the button (Win32 behavior).
        notify_pointer_motion(5, 5, true);
        assert!(!is_rect_pressed(btn));

        // Dragging back inside re-presses the button.
        notify_pointer_motion(45, 44, true);
        assert!(is_rect_pressed(btn));

        // Releasing inside keeps the short press-flash alive briefly, while releasing outside clears.
        notify_pointer_button(45, 44, 1, false);
        assert!(is_rect_pressed(btn));
        notify_pointer_motion(5, 5, false);
        assert!(!is_rect_pressed(btn));

        // Verify Win98 dotted focus border & checkerboard dither primitives.
        let mut canvas = Canvas::new(32, 32, 0xc0c0c0);
        canvas.dither_checkerboard(Rect::new(4, 4, 8, 8), 0xc0c0c0, 0xffffff);
        assert_eq!(canvas.pixels()[4 * 32 + 4], 0xc0c0c0);
        assert_eq!(canvas.pixels()[4 * 32 + 5], 0xffffff);
        assert_eq!(canvas.pixels()[5 * 32 + 4], 0xffffff);
        assert_eq!(canvas.pixels()[5 * 32 + 5], 0xc0c0c0);

        canvas.dotted_border_1px(Rect::new(14, 14, 12, 10), 0x000000);
        assert_eq!(canvas.pixels()[14 * 32 + 14], 0x000000);
        assert_eq!(canvas.pixels()[14 * 32 + 15], 0xc0c0c0);
        assert_eq!(canvas.pixels()[14 * 32 + 16], 0x000000);
    }

    #[test]
    fn vortex_caption_buttons_fit_win7_sprite_cluster_without_overlap() {
        let mut cfg = uxconf::DesktopConfig::default();
        cfg.theme_style = uxconf::ThemeStyle::VortexGlass;
        let theme = Theme::from_config(&cfg);
        assert!(theme.is_vortexglass());

        for buttons_left in [false, true] {
            let min_r = caption_button_rect_for(&theme, 640, CaptionHit::Minimize, buttons_left);
            let max_r = caption_button_rect_for(&theme, 640, CaptionHit::Maximize, buttons_left);
            let close_r = caption_button_rect_for(&theme, 640, CaptionHit::Close, buttons_left);
            assert_eq!((min_r.w, min_r.h), (26, 18));
            assert_eq!((max_r.w, max_r.h), (26, 18));
            assert_eq!((close_r.w, close_r.h), (41, 18));
            assert_eq!((min_r.y, max_r.y, close_r.y), (1, 1, 1));
            if buttons_left {
                assert_eq!(close_r.right(), max_r.x);
                assert_eq!(max_r.right(), min_r.x);
                assert!(min_r.right() < 104);
            } else {
                assert_eq!(min_r.right(), max_r.x);
                assert_eq!(max_r.right(), close_r.x);
                assert!(close_r.right() < 640);
                assert!(min_r.x > 640 - 104);
            }
        }
    }
}
