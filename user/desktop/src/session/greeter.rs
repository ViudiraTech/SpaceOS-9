/*
 *
 *       user/desktop/src/session/greeter.rs
 *       SPUI DDM greeter: theme-adaptive full-screen login, session picker and power actions
 *
 *       2026/11/01 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The greeter is an unprivileged X client.  It renders account and session
//! choices from DDM's configuration, follows the active SPUI desktop theme
//! (built-in or declarative `theme.toml` skin + wallpaper + clock format),
//! sends password bytes over the local socket, and exits as soon as the daemon
//! reports a successful login.  It never reads `/etc/shadow` and never starts
//! a process as another user.

use crate::session::session_ui::{draw_error, draw_logo, Backend, Message, Screen};
use crate::ddm::wire::{ClientKind, ErrorCode, PowerAction};
use crate::draw::{mix, Canvas, Rect};
use crate::icons::{self, Icon};
use crate::text::Face;
use crate::ui;
use crate::x11::{Key, Result};
use spime::client::SpimeClient;
use spime::proto::DaemonReply;
use std::time::{Duration, Instant};
use x11rb::protocol::Event;

const SHAKE_DURATION_MS: f32 = 380.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Username,
    Password,
    Show,
    Login,
    User(usize),
    OtherUser,
    SessionTrigger,
    SessionOption(usize),
    Reboot,
    PowerOff,
    ConfirmCancel,
    ConfirmOk,
    None,
}

struct Greeter {
    screen: Screen,
    backend: Backend,
    username: String,
    password: String,
    session: String,
    selected_user: Option<usize>,
    manual_user: bool,
    session_menu_open: bool,
    focus: Focus,
    hover: Focus,
    error: String,
    waiting: bool,
    wait_started: Option<Instant>,
    shake_started: Option<Instant>,
    show_password: bool,
    caps_lock: bool,
    confirm_power: Option<PowerAction>,
    clock: String,
    date: String,
    last_clock: Instant,
    ime: SpimeClient,
    ime_preedit: String,
    ime_focus_sent: bool,
    ime_spot: Option<(i32, i32, i32)>,
}

pub fn run(arguments: &[String]) -> Result<()> {
    let socket = socket_argument(arguments).unwrap_or_else(|| "/run/ddm/greeter.sock".to_string());
    let backend = Backend::connect(&socket, ClientKind::Greeter)?;
    if backend.config.mode != ClientKind::Greeter {
        return Err("DDM is in first-boot setup mode".into());
    }
    let screen = Screen::new(&backend.config.wallpaper)?;
    let mut greeter = Greeter::new(screen, backend);
    greeter.loop_until_done()
}

fn socket_argument(arguments: &[String]) -> Option<String> {
    let mut index = 0;
    while index < arguments.len() {
        if arguments[index] == "--socket" {
            return arguments.get(index + 1).cloned();
        }
        index += 1;
    }
    None
}

impl Greeter {
    fn new(screen: Screen, backend: Backend) -> Self {
        let username = if backend
            .config
            .users
            .iter()
            .any(|user| user.name == backend.config.last_user)
        {
            backend.config.last_user.clone()
        } else {
            backend
                .config
                .users
                .first()
                .map(|user| user.name.clone())
                .unwrap_or_default()
        };
        let selected_user = backend
            .config
            .users
            .iter()
            .position(|user| user.name == username);
        let manual_user = selected_user.is_none();
        let session = if backend
            .config
            .sessions
            .iter()
            .any(|session| session.id == backend.config.last_session)
        {
            backend.config.last_session.clone()
        } else {
            backend
                .config
                .sessions
                .first()
                .map(|session| session.id.clone())
                .unwrap_or_default()
        };
        let (clock, date) = screen.format_clock();
        let ime = SpimeClient::new(screen.window);
        Self {
            screen,
            backend,
            username,
            password: String::new(),
            session,
            selected_user,
            manual_user,
            session_menu_open: false,
            focus: if manual_user {
                Focus::Username
            } else {
                Focus::Password
            },
            hover: Focus::None,
            error: String::new(),
            waiting: false,
            wait_started: None,
            shake_started: None,
            show_password: false,
            caps_lock: false,
            confirm_power: None,
            clock,
            date,
            last_clock: Instant::now(),
            ime,
            ime_preedit: String::new(),
            ime_focus_sent: false,
            ime_spot: None,
        }
    }

    fn anim_active(&self) -> bool {
        self.waiting
            || self
                .shake_started
                .is_some_and(|t| t.elapsed().as_secs_f32() * 1000.0 < SHAKE_DURATION_MS)
            || ui::has_active_animations()
    }

    fn shake_offset_x(&mut self) -> i32 {
        let Some(started) = self.shake_started else {
            return 0;
        };
        let ms = started.elapsed().as_secs_f32() * 1000.0;
        if ms >= SHAKE_DURATION_MS {
            self.shake_started = None;
            return 0;
        }
        let p = ms / SHAKE_DURATION_MS;
        let damp = (1.0 - p).powi(2);
        ((p * std::f32::consts::TAU * 3.5).sin() * 11.0 * damp).round() as i32
    }

    fn loop_until_done(&mut self) -> Result<()> {
        loop {
            if self.screen.check_theme_reload() {
                let (clock, date) = self.screen.format_clock();
                self.clock = clock;
                self.date = date;
            }
            if self.anim_active() {
                self.screen.needs_redraw = true;
            }
            if self.screen.needs_redraw {
                self.draw();
                self.screen.present()?;
            }
            if self.last_clock.elapsed() >= Duration::from_millis(500) {
                let (clock, date) = self.screen.format_clock();
                if clock != self.clock || date != self.date {
                    self.clock = clock;
                    self.date = date;
                    self.screen.needs_redraw = true;
                }
                self.last_clock = Instant::now();
            }
            let wait_ms = if self.anim_active() { 16 } else { 100 };
            let (_, backend_ready) = self.screen.wait(self.backend.fd(), wait_ms);
            if backend_ready {
                loop {
                    match self.backend.read_available() {
                        Ok(Some(message)) => {
                            if self.handle_message(message)? {
                                return Ok(());
                            }
                        }
                        Ok(None) => break,
                        Err(error) => return Err(error),
                    }
                }
            }
            while let Some(event) = self.screen.x.poll()? {
                if self.screen.handle_event(&event) {
                    continue;
                }
                match event {
                    Event::KeyPress(key) => self.handle_key(key),
                    Event::KeyRelease(key) => self.handle_key_release(key),
                    Event::ClientMessage(msg) if msg.type_ == self.screen.x.atoms.spime_notify => {
                        for _ in 0..8 {
                            let Some(reply) = self.ime.poll_pending() else {
                                break;
                            };
                            let more = reply.consumed;
                            self.apply_ime_reply(reply);
                            if !more {
                                break;
                            }
                        }
                    }
                    Event::ButtonPress(button) => {
                        let _ = self.screen.x.focus(self.screen.window);
                        ui::notify_pointer_button(
                            button.event_x as i32,
                            button.event_y as i32,
                            button.detail,
                            true,
                        );
                        self.handle_click(
                            button.event_x as i32,
                            button.event_y as i32,
                            button.detail,
                        );
                    }
                    Event::ButtonRelease(button) => {
                        ui::notify_pointer_button(
                            button.event_x as i32,
                            button.event_y as i32,
                            button.detail,
                            false,
                        );
                        self.screen.needs_redraw = true;
                    }
                    Event::MotionNotify(motion) => {
                        ui::notify_pointer_motion(
                            motion.event_x as i32,
                            motion.event_y as i32,
                            false,
                        );
                        self.handle_motion(motion.event_x as i32, motion.event_y as i32);
                    }
                    Event::LeaveNotify(_) => {
                        ui::notify_pointer_leave();
                        if self.hover != Focus::None {
                            self.hover = Focus::None;
                            self.screen.needs_redraw = true;
                        }
                    }
                    Event::DestroyNotify(destroy) if destroy.window == self.screen.window => {
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }
    }

    fn handle_message(&mut self, message: Message) -> Result<bool> {
        match message {
            Message::LoginOk { .. } => return Ok(true),
            Message::PowerOk => return Ok(true),
            Message::Pong | Message::Config(_) => {}
            Message::Error {
                code,
                message,
                retry_ms,
            } => {
                self.waiting = false;
                self.wait_started = None;
                self.shake_started = Some(Instant::now());
                self.error = if retry_ms > 0 {
                    let seconds = (retry_ms + 999) / 1000;
                    format!("{message}，{} 秒后可重试", seconds)
                } else {
                    message
                };
                if code == ErrorCode::Protocol as u16 {
                    return Err(self.error.clone().into());
                }
                self.password.clear();
                self.focus = Focus::Password;
                self.screen.needs_redraw = true;
            }
            Message::OobeOk { .. } => {
                return Err("DDM returned an OOBE response to the greeter".into())
            }
        }
        Ok(false)
    }

    fn sync_ime_focus(&mut self) {
        let want = !self.waiting
            && self.confirm_power.is_none()
            && !self.session_menu_open
            && self.manual_user
            && self.focus == Focus::Username;
        if want != self.ime_focus_sent {
            self.ime_focus_sent = want;
            if want {
                self.ime.focus_in(self.screen.window);
                if let Some((rx, ry, h)) = self.ime_spot {
                    self.ime.set_spot(rx, ry, h);
                }
            } else {
                self.ime.focus_out(self.screen.window);
                self.ime_spot = None;
                if !self.ime_preedit.is_empty() {
                    self.ime_preedit.clear();
                    self.screen.needs_redraw = true;
                }
            }
        }
    }

    fn apply_ime_reply(&mut self, reply: DaemonReply) {
        if reply.preedit.text != self.ime_preedit {
            self.ime_preedit = reply.preedit.text;
            self.screen.needs_redraw = true;
        }
        if !reply.commit_text.is_empty() && self.manual_user && self.focus == Focus::Username {
            for ch in reply.commit_text.chars() {
                if !ch.is_control() && self.username.chars().count() < 32 {
                    self.username.push(ch);
                    self.error.clear();
                }
            }
            self.screen.needs_redraw = true;
        }
    }

    fn handle_key_release(&mut self, event: x11rb::protocol::xproto::KeyReleaseEvent) {
        self.sync_ime_focus();
        if !self.ime_focus_sent {
            return;
        }
        let state: u16 = event.state.into();
        let sym = self.screen.x.key_symbol(event.detail, state);
        if let Some(reply) = self.ime.key_event(
            self.screen.window,
            false,
            sym,
            state,
            u16::from(event.detail),
        ) {
            self.apply_ime_reply(reply);
        }
    }

    fn handle_key(&mut self, event: x11rb::protocol::xproto::KeyPressEvent) {
        let state: u16 = event.state.into();
        let sym = self.screen.x.key_symbol(event.detail, state);
        self.caps_lock = event
            .state
            .contains(x11rb::protocol::xproto::KeyButMask::LOCK);
        self.sync_ime_focus();
        if self.ime_focus_sent {
            if let Some(reply) = self.ime.key_event(
                self.screen.window,
                true,
                sym,
                state,
                u16::from(event.detail),
            ) {
                let consumed = reply.consumed;
                self.apply_ime_reply(reply);
                if consumed {
                    return;
                }
            }
        }
        let key = Key {
            code: event.detail,
            state,
            sym,
        };
        if self.confirm_power.is_some() {
            if key.is_escape() {
                self.confirm_power = None;
                self.screen.needs_redraw = true;
            } else if key.is_enter() {
                self.confirm_power_action();
            }
            return;
        }
        if self.session_menu_open {
            if key.is_escape() {
                self.session_menu_open = false;
                self.screen.needs_redraw = true;
                return;
            }
        }
        if key.is_tab() {
            self.session_menu_open = false;
            self.cycle_focus(!key.shift());
            self.screen.needs_redraw = true;
            return;
        }
        // Arrow up/down switches user accounts cleanly when not editing username.
        if (sym == 0xff52 || sym == 0xff54)
            && !self.backend.config.users.is_empty()
            && !self.manual_user
        {
            let count = self.backend.config.users.len().min(5);
            let cur = self.selected_user.unwrap_or(0);
            let next = if sym == 0xff54 {
                (cur + 1) % count
            } else {
                (cur + count - 1) % count
            };
            self.select_user(next);
            self.screen.needs_redraw = true;
            return;
        }
        if key.is_enter() {
            match self.focus {
                Focus::Show => {
                    self.show_password = !self.show_password;
                    self.screen.needs_redraw = true;
                }
                Focus::OtherUser => {
                    self.toggle_manual_user();
                    self.screen.needs_redraw = true;
                }
                Focus::SessionTrigger => {
                    self.session_menu_open = !self.session_menu_open;
                    self.screen.needs_redraw = true;
                }
                Focus::Reboot if self.backend.config.allow_power => {
                    self.confirm_power = Some(PowerAction::Reboot);
                    self.screen.needs_redraw = true;
                }
                Focus::PowerOff if self.backend.config.allow_power => {
                    self.confirm_power = Some(PowerAction::PowerOff);
                    self.screen.needs_redraw = true;
                }
                Focus::User(idx) => {
                    self.select_user(idx);
                    self.screen.needs_redraw = true;
                }
                _ => self.submit(),
            }
            return;
        }
        if key.is_escape() {
            if !self.error.is_empty() {
                self.error.clear();
                self.screen.needs_redraw = true;
            } else if self.manual_user && !self.backend.config.users.is_empty() {
                self.select_user(self.selected_user.unwrap_or(0));
                self.screen.needs_redraw = true;
            }
            return;
        }
        if key.is_backspace() {
            match self.focus {
                Focus::Username if self.manual_user => {
                    self.username.pop();
                }
                Focus::Password => {
                    self.password.pop();
                }
                _ => {}
            }
            self.screen.needs_redraw = true;
            return;
        }
        if let Some(ch) = key.text().filter(|ch| !ch.is_control()) {
            match self.focus {
                Focus::Username if self.manual_user && self.username.chars().count() < 32 => {
                    self.username.push(ch);
                    self.error.clear();
                    self.screen.needs_redraw = true;
                }
                Focus::Password if self.password.chars().count() < 128 => {
                    self.password.push(ch);
                    self.error.clear();
                    self.screen.needs_redraw = true;
                }
                _ if !self.manual_user && self.password.chars().count() < 128 => {
                    // Typing immediately routes into password box like Plasma 6 / macOS / Win11.
                    self.focus = Focus::Password;
                    self.password.push(ch);
                    self.error.clear();
                    self.screen.needs_redraw = true;
                }
                _ => {}
            }
        }
    }

    fn cycle_focus(&mut self, forward: bool) {
        let mut targets = Vec::new();
        if self.manual_user {
            targets.push(Focus::Username);
        }
        targets.push(Focus::Password);
        targets.push(Focus::Show);
        targets.push(Focus::Login);
        for index in 0..self.backend.config.users.len().min(5) {
            targets.push(Focus::User(index));
        }
        if !self.backend.config.users.is_empty() {
            targets.push(Focus::OtherUser);
        }
        if !self.backend.config.sessions.is_empty() {
            targets.push(Focus::SessionTrigger);
        }
        if self.backend.config.allow_power {
            targets.push(Focus::Reboot);
            targets.push(Focus::PowerOff);
        }
        if targets.is_empty() {
            return;
        }
        let current = targets
            .iter()
            .position(|focus| *focus == self.focus)
            .unwrap_or(0);
        let next = if forward {
            (current + 1) % targets.len()
        } else {
            (current + targets.len() - 1) % targets.len()
        };
        self.focus = targets[next];
    }

    fn toggle_manual_user(&mut self) {
        if self.manual_user && !self.backend.config.users.is_empty() {
            let idx = self.selected_user.unwrap_or(0);
            self.select_user(idx);
        } else {
            self.manual_user = true;
            self.selected_user = None;
            self.username.clear();
            self.password.clear();
            self.error.clear();
            self.focus = Focus::Username;
        }
    }

    fn handle_click(&mut self, x: i32, y: i32, button: u8) {
        if button != 1 {
            return;
        }
        if self.confirm_power.is_some() {
            let card = self.confirm_card();
            if self.confirm_cancel_rect(card).contains(x, y) || !card.contains(x, y) {
                self.confirm_power = None;
            } else if self.confirm_ok_rect(card).contains(x, y) {
                self.confirm_power_action();
            }
            self.screen.needs_redraw = true;
            return;
        }
        let layout = self.layout(0);
        if self.session_menu_open {
            for (index, rect) in layout.session_options.iter().enumerate() {
                if rect.contains(x, y) {
                    if let Some(session) = self.backend.config.sessions.get(index) {
                        self.session = session.id.clone();
                    }
                    self.session_menu_open = false;
                    self.focus = Focus::Password;
                    self.screen.needs_redraw = true;
                    return;
                }
            }
            self.session_menu_open = false;
            if layout.session_trigger.contains(x, y) {
                self.screen.needs_redraw = true;
                return;
            }
        }
        if layout.session_trigger.contains(x, y) && !self.backend.config.sessions.is_empty() {
            self.session_menu_open = !self.session_menu_open;
        } else if self.backend.config.allow_power && layout.reboot.contains(x, y) {
            self.confirm_power = Some(PowerAction::Reboot);
        } else if self.backend.config.allow_power && layout.power_off.contains(x, y) {
            self.confirm_power = Some(PowerAction::PowerOff);
        } else if self.manual_user && layout.username.contains(x, y) {
            self.focus = Focus::Username;
        } else if layout.show.contains(x, y) {
            self.show_password = !self.show_password;
            self.focus = Focus::Password;
        } else if layout.password.contains(x, y) {
            self.focus = Focus::Password;
        } else if layout.login.contains(x, y) {
            self.submit();
            return;
        } else if layout.other_user.contains(x, y) {
            self.toggle_manual_user();
        } else {
            for (index, rect) in layout.user_rows.iter().enumerate() {
                if rect.contains(x, y) {
                    self.select_user(index);
                    break;
                }
            }
        }
        self.screen.needs_redraw = true;
    }

    fn handle_motion(&mut self, x: i32, y: i32) {
        let hover = if self.confirm_power.is_some() {
            let card = self.confirm_card();
            if self.confirm_cancel_rect(card).contains(x, y) {
                Focus::ConfirmCancel
            } else if self.confirm_ok_rect(card).contains(x, y) {
                Focus::ConfirmOk
            } else {
                Focus::None
            }
        } else {
            let layout = self.layout(0);
            if self.session_menu_open {
                if let Some(index) = layout
                    .session_options
                    .iter()
                    .position(|rect| rect.contains(x, y))
                {
                    Focus::SessionOption(index)
                } else if layout.session_trigger.contains(x, y) {
                    Focus::SessionTrigger
                } else {
                    Focus::None
                }
            } else if layout.session_trigger.contains(x, y)
                && !self.backend.config.sessions.is_empty()
            {
                Focus::SessionTrigger
            } else if self.backend.config.allow_power && layout.reboot.contains(x, y) {
                Focus::Reboot
            } else if self.backend.config.allow_power && layout.power_off.contains(x, y) {
                Focus::PowerOff
            } else if self.manual_user && layout.username.contains(x, y) {
                Focus::Username
            } else if layout.show.contains(x, y) {
                Focus::Show
            } else if layout.password.contains(x, y) {
                Focus::Password
            } else if layout.login.contains(x, y) {
                Focus::Login
            } else if layout.other_user.contains(x, y) {
                Focus::OtherUser
            } else if let Some(index) = layout.user_rows.iter().position(|rect| rect.contains(x, y))
            {
                Focus::User(index)
            } else {
                Focus::None
            }
        };
        if hover != self.hover {
            self.hover = hover;
            let cursor = if hover == Focus::None {
                crate::x11::CursorKind::Default
            } else {
                crate::x11::CursorKind::Pointer
            };
            let _ = self.screen.x.set_cursor(self.screen.window, cursor);
            self.screen.needs_redraw = true;
        }
    }

    fn select_user(&mut self, index: usize) {
        if let Some(user) = self.backend.config.users.get(index) {
            self.username = user.name.clone();
            self.selected_user = Some(index);
            self.manual_user = false;
            self.password.clear();
            self.error.clear();
            self.focus = Focus::Password;
        }
    }

    fn submit(&mut self) {
        if self.waiting {
            return;
        }
        if self.username.trim().is_empty() {
            self.error = "请输入用户名".to_string();
            self.manual_user = true;
            self.focus = Focus::Username;
            self.shake_started = Some(Instant::now());
            self.screen.needs_redraw = true;
            return;
        }
        self.error.clear();
        self.waiting = true;
        self.wait_started = Some(Instant::now());
        self.screen.needs_redraw = true;
        if let Err(error) = self.backend.login(
            self.username.trim(),
            self.password.as_bytes(),
            &self.session,
        ) {
            self.waiting = false;
            self.wait_started = None;
            self.shake_started = Some(Instant::now());
            self.error = error.to_string();
        }
    }

    fn confirm_power_action(&mut self) {
        if let Some(action) = self.confirm_power.take() {
            self.waiting = true;
            self.wait_started = Some(Instant::now());
            if let Err(error) = self.backend.power(action) {
                self.waiting = false;
                self.wait_started = None;
                self.error = error.to_string();
            }
            self.screen.needs_redraw = true;
        }
    }

    fn active_session_name(&self) -> &str {
        self.backend
            .config
            .sessions
            .iter()
            .find(|s| s.id == self.session)
            .map(|s| s.name.as_str())
            .or_else(|| {
                self.backend
                    .config
                    .sessions
                    .first()
                    .map(|s| s.name.as_str())
            })
            .unwrap_or("默认会话")
    }

    fn layout(&self, shake_x: i32) -> Layout {
        let top_h = self.screen.topbar_height();
        let hdr_h = self.screen.card_header_height();
        let sw = self.screen.width;
        let sh = self.screen.height;
        let show_hero_clock = sh >= 650;

        let card_w = (sw - 48).clamp(580, 820);
        let sidebar_w = if self.backend.config.users.is_empty() {
            0
        } else {
            (card_w / 3).clamp(220, 272)
        };
        let base_body_h = if self.manual_user { 418 } else { 378 };
        let card_h = (base_body_h + hdr_h).min(sh - top_h - 32);

        let hero_h = if show_hero_clock { 104 } else { 0 };
        let avail_h = (sh - top_h).max(card_h);
        let group_h = hero_h + card_h;
        let group_y = top_h + ((avail_h - group_h) / 2).max(12);
        let hero_y = group_y;
        let card_y = group_y + hero_h;
        let card = Rect::new((sw - card_w) / 2 + shake_x, card_y, card_w, card_h);

        let body_top = card.y + hdr_h;
        let mut user_rows = Vec::new();
        let visible_users = self.backend.config.users.len().min(5);
        for index in 0..visible_users {
            user_rows.push(Rect::new(
                card.x + 16,
                body_top + 52 + index as i32 * 54,
                (sidebar_w - 32).max(0),
                46,
            ));
        }
        let other_user = if sidebar_w > 0 {
            Rect::new(card.x + 16, card.bottom() - 48, sidebar_w - 32, 34)
        } else {
            Rect::default()
        };

        let form_area_x = card.x + sidebar_w;
        let form_area_w = card.w - sidebar_w;
        let pad_x = if sidebar_w > 0 { 42 } else { 88 };
        let field_w = (form_area_w - pad_x * 2).clamp(260, 400);
        let field_x = form_area_x + (form_area_w - field_w) / 2;

        let avatar_cx = form_area_x + form_area_w / 2;
        let avatar_cy = body_top + 66;

        let (username, password) = if self.manual_user {
            let u = Rect::new(field_x, body_top + 158, field_w, 40);
            let p = Rect::new(field_x, body_top + 226, field_w, 40);
            (u, p)
        } else {
            let u = Rect::default();
            let p = Rect::new(field_x, body_top + 178, field_w, 42);
            (u, p)
        };
        let show = Rect::new(password.right() - 38, password.y + 5, 32, password.h - 10);
        let error_rect = Rect::new(field_x, password.bottom() + 12, field_w, 28);
        let login = Rect::new(field_x, error_rect.bottom() + 12, field_w, 40);

        // Topbar right controls: [Session pill] [KB badge] [Reboot] [PowerOff]
        let btn_h = (top_h - 8).clamp(20, 26);
        let btn_y = (top_h - btn_h) / 2;
        let mut rx = sw - 12;

        let (power_off, reboot) = if self.backend.config.allow_power {
            let po_w = 68;
            let po = Rect::new(rx - po_w, btn_y, po_w, btn_h);
            rx -= po_w + 6;
            let rb_w = 68;
            let rb = Rect::new(rx - rb_w, btn_y, rb_w, btn_h);
            rx -= rb_w + 10;
            (po, rb)
        } else {
            (Rect::default(), Rect::default())
        };

        let kb_w = 40;
        let kb_badge = Rect::new(rx - kb_w, btn_y, kb_w, btn_h);
        rx -= kb_w + 8;

        let sess_w = 136;
        let session_trigger = if self.backend.config.sessions.is_empty() {
            Rect::default()
        } else {
            Rect::new(rx - sess_w, btn_y, sess_w, btn_h)
        };

        let menu_w = 196;
        let menu_x = (session_trigger.right() - menu_w).max(8);
        let menu_y = top_h + 6;
        let menu_h = (self.backend.config.sessions.len() as i32 * 34 + 12).max(44);
        let session_menu = Rect::new(menu_x, menu_y, menu_w, menu_h);
        let session_options = (0..self.backend.config.sessions.len())
            .map(|i| Rect::new(menu_x + 6, menu_y + 6 + i as i32 * 34, menu_w - 12, 30))
            .collect();

        Layout {
            show_hero_clock,
            hero_y,
            card,
            sidebar_w,
            avatar_cx,
            avatar_cy,
            username,
            password,
            show,
            error_rect,
            login,
            user_rows,
            other_user,
            kb_badge,
            session_trigger,
            session_menu,
            session_options,
            reboot,
            power_off,
        }
    }

    fn confirm_card(&self) -> Rect {
        Rect::new(
            (self.screen.width - 420) / 2,
            (self.screen.height - 208) / 2,
            420,
            208,
        )
    }

    fn confirm_cancel_rect(&self, card: Rect) -> Rect {
        Rect::new(card.right() - 206, card.bottom() - 54, 90, 34)
    }

    fn confirm_ok_rect(&self, card: Rect) -> Rect {
        Rect::new(card.right() - 106, card.bottom() - 54, 90, 34)
    }

    fn draw(&mut self) {
        let shake_x = self.shake_offset_x();
        let theme = self.screen.theme;
        let is_win98 = theme.is_win98();
        let layout = self.layout(shake_x);

        self.screen.draw_background();
        self.draw_topbar(&layout);

        if layout.show_hero_clock {
            let (clk_col, clk_muted, clk_shadow) = self.screen.clock_palette();
            let cx = (self.screen.width / 2) as f32;
            let time_y = (layout.hero_y + 52) as f32;
            if let Some(sh) = clk_shadow {
                self.screen.text.draw_centered(
                    &mut self.screen.canvas,
                    &self.clock,
                    cx + 1.5,
                    time_y + 2.0,
                    48.0,
                    sh,
                    Face::Bold,
                );
            }
            self.screen.text.draw_centered(
                &mut self.screen.canvas,
                &self.clock,
                cx,
                time_y,
                48.0,
                clk_col,
                Face::Bold,
            );
            if !self.date.is_empty() {
                let date_y = (layout.hero_y + 78) as f32;
                if let Some(sh) = clk_shadow {
                    self.screen.text.draw_centered(
                        &mut self.screen.canvas,
                        &self.date,
                        cx + 1.0,
                        date_y + 1.0,
                        13.0,
                        sh,
                        Face::Ui,
                    );
                }
                self.screen.text.draw_centered(
                    &mut self.screen.canvas,
                    &self.date,
                    cx,
                    date_y,
                    13.0,
                    clk_muted,
                    Face::Ui,
                );
            }
        }

        // Main themed login card.
        let header_title = if is_win98 {
            "登录到 SpaceOS"
        } else {
            theme
                .skin()
                .and_then(|s| s.ddm.as_ref())
                .map(|d| d.welcome_title.as_str())
                .unwrap_or("SpaceOS Display Manager")
        };
        let content = self
            .screen
            .draw_themed_card(layout.card, layout.sidebar_w, header_title);

        // Left account rail.
        if layout.sidebar_w > 0 {
            self.screen.text.draw(
                &mut self.screen.canvas,
                "账户",
                (layout.card.x + 20) as f32,
                (content.y + 32) as f32,
                11.5,
                theme.text_muted,
                Face::Bold,
            );
            for (index, user) in self.backend.config.users.iter().take(5).enumerate() {
                let row = layout.user_rows[index];
                let selected = !self.manual_user && self.selected_user == Some(index);
                let hovered = self.hover == Focus::User(index) || self.focus == Focus::User(index);
                let fg = ui::list_item_bg(&mut self.screen.canvas, &theme, row, selected, hovered);
                let sub_fg = if selected && (is_win98 || theme.skin().is_some()) {
                    mix(fg, theme.accent_soft, 0.25)
                } else {
                    theme.text_muted
                };
                self.screen.draw_avatar(
                    row.x + 28,
                    row.y + row.h / 2,
                    15,
                    &user.name,
                    &user.display,
                    selected,
                );
                let display = self.screen.text.truncate(
                    &user.display,
                    (row.w - 60).max(32) as f32,
                    12.5,
                    Face::Bold,
                );
                self.screen.text.draw(
                    &mut self.screen.canvas,
                    &display,
                    (row.x + 52) as f32,
                    (row.y + 20) as f32,
                    12.5,
                    fg,
                    Face::Bold,
                );
                let handle = self.screen.text.truncate(
                    &format!("@{}", user.name),
                    (row.w - 60).max(32) as f32,
                    10.0,
                    Face::Mono,
                );
                self.screen.text.draw(
                    &mut self.screen.canvas,
                    &handle,
                    (row.x + 52) as f32,
                    (row.y + 36) as f32,
                    10.0,
                    sub_fg,
                    Face::Mono,
                );
            }

            // "Other user" switcher button.
            let other_label = if self.manual_user {
                "← 返回账户列表"
            } else {
                "+ 其他账户…"
            };
            let other_hov = self.hover == Focus::OtherUser || self.focus == Focus::OtherUser;
            ui::button(
                &mut self.screen.canvas,
                &mut self.screen.text,
                &theme,
                layout.other_user,
                other_label,
                None,
                false,
                other_hov,
            );
        }

        // Right authentication pane.
        let active_display = self
            .backend
            .config
            .users
            .iter()
            .find(|u| u.name == self.username.trim())
            .map(|u| u.display.clone())
            .unwrap_or_else(|| {
                if self.username.trim().is_empty() {
                    "其他账户".to_string()
                } else {
                    self.username.trim().to_string()
                }
            });
        self.screen.draw_avatar(
            layout.avatar_cx,
            layout.avatar_cy,
            32,
            &self.username,
            &active_display,
            true,
        );
        let shown_name = self.screen.text.truncate(
            &active_display,
            (layout.password.w + 24) as f32,
            18.0,
            Face::Bold,
        );
        self.screen.text.draw_centered(
            &mut self.screen.canvas,
            &shown_name,
            layout.avatar_cx as f32,
            (layout.avatar_cy + 56) as f32,
            18.0,
            theme.text,
            Face::Bold,
        );
        let subtitle = if self.manual_user {
            theme
                .skin()
                .and_then(|s| s.ddm.as_ref())
                .map(|d| d.welcome_subtitle.clone())
                .unwrap_or_else(|| "请输入本地账户用户名与密码".to_string())
        } else {
            format!("@{} · {}", self.username, self.backend.config.hostname)
        };
        let shown_sub = self.screen.text.truncate(
            &subtitle,
            (layout.password.w + 32) as f32,
            11.0,
            if self.manual_user {
                Face::Ui
            } else {
                Face::Mono
            },
        );
        self.screen.text.draw_centered(
            &mut self.screen.canvas,
            &shown_sub,
            layout.avatar_cx as f32,
            (layout.avatar_cy + 76) as f32,
            11.0,
            theme.text_muted,
            if self.manual_user {
                Face::Ui
            } else {
                Face::Mono
            },
        );

        if self.manual_user {
            self.screen.text.draw(
                &mut self.screen.canvas,
                "用户名",
                layout.username.x as f32,
                (layout.username.y - 8) as f32,
                10.5,
                theme.text_muted,
                Face::Ui,
            );
            let caret = ui::text_input_ime(
                &mut self.screen.canvas,
                &mut self.screen.text,
                &theme,
                layout.username,
                &self.username,
                &self.ime_preedit,
                "输入用户名",
                self.focus == Focus::Username,
                None,
            );
            self.sync_ime_focus();
            if self.ime_focus_sent {
                let spot = (caret.x, caret.y, caret.h.max(1));
                if self.ime_spot != Some(spot) {
                    self.ime_spot = Some(spot);
                    self.ime.set_spot(spot.0, spot.1, spot.2);
                }
            }
        } else {
            self.sync_ime_focus();
        }

        self.screen.text.draw(
            &mut self.screen.canvas,
            "密码",
            layout.password.x as f32,
            (layout.password.y - 8) as f32,
            10.5,
            theme.text_muted,
            Face::Ui,
        );
        if self.caps_lock {
            let badge_w = 96;
            let badge = Rect::new(
                layout.password.right() - badge_w,
                layout.password.y - 22,
                badge_w,
                18,
            );
            if is_win98 {
                self.screen.canvas.fill(badge, theme.warning);
            } else {
                self.screen.canvas.rounded_rect(
                    badge,
                    9,
                    mix(theme.window, theme.warning, 0.24),
                    0.96,
                );
                self.screen
                    .canvas
                    .rounded_border(badge, 9, theme.warning, 0.65, 1);
            }
            self.screen.text.draw_centered(
                &mut self.screen.canvas,
                "大写锁定已开",
                (badge.x + badge.w / 2) as f32,
                (badge.y + 13) as f32,
                9.5,
                if is_win98 { 0x000000 } else { theme.warning },
                Face::Bold,
            );
        }

        let password_display = if self.show_password {
            self.password.clone()
        } else {
            let count = self.password.chars().count().min(28);
            "•".repeat(count)
        };
        ui::text_input(
            &mut self.screen.canvas,
            &mut self.screen.text,
            &theme,
            layout.password,
            &password_display,
            "输入密码后按 Enter 登录",
            self.focus == Focus::Password,
            None,
        );
        draw_eye_button(
            &mut self.screen.canvas,
            &theme,
            layout.show,
            self.show_password,
            self.hover == Focus::Show || self.focus == Focus::Show,
        );

        if !self.error.is_empty() {
            draw_error(&mut self.screen, layout.error_rect, &self.error);
        }

        if self.waiting {
            self.draw_waiting_pill(layout.login);
        } else {
            ui::button(
                &mut self.screen.canvas,
                &mut self.screen.text,
                &theme,
                layout.login,
                "登录  →",
                None,
                true,
                self.hover == Focus::Login || self.focus == Focus::Login,
            );
        }

        let meta = format!(
            "DDM {} · {} · {}",
            self.backend.config.version,
            self.active_session_name(),
            self.backend.config.timezone
        );
        let meta_trunc =
            self.screen
                .text
                .truncate(&meta, (layout.password.w + 32) as f32, 9.5, Face::Mono);
        self.screen.text.draw_centered(
            &mut self.screen.canvas,
            &meta_trunc,
            layout.avatar_cx as f32,
            (layout.card.bottom() - 16) as f32,
            9.5,
            theme.text_muted,
            Face::Mono,
        );

        if self.session_menu_open {
            self.draw_session_menu(&layout);
        }

        if let Some(action) = self.confirm_power {
            self.draw_power_confirm(action);
        }
    }

    fn draw_topbar(&mut self, layout: &Layout) {
        self.screen.draw_topbar_bg();
        let top_h = self.screen.topbar_height();
        let (fg, muted) = self.screen.topbar_colors();
        let theme = self.screen.theme;
        let is_win98 = theme.is_win98();

        // Left: brand logo + OS name + hostname
        draw_logo(&mut self.screen, 12, (top_h - 18) / 2, 18);
        self.screen.text.draw(
            &mut self.screen.canvas,
            "SpaceOS 9",
            36.0,
            (top_h / 2 + 4) as f32,
            12.0,
            fg,
            Face::Bold,
        );
        let host =
            self.screen
                .text
                .truncate(&self.backend.config.hostname, 180.0, 10.5, Face::Mono);
        self.screen.text.draw(
            &mut self.screen.canvas,
            &format!("· {host}"),
            116.0,
            (top_h / 2 + 4) as f32,
            10.5,
            muted,
            Face::Mono,
        );

        // Center compact clock when viewport is short.
        if !layout.show_hero_clock {
            let compact = if self.date.is_empty() {
                self.clock.clone()
            } else {
                format!("{}  {}", self.date, self.clock)
            };
            self.screen.text.draw_centered(
                &mut self.screen.canvas,
                &compact,
                (self.screen.width / 2) as f32,
                (top_h / 2 + 4) as f32,
                11.5,
                fg,
                Face::Bold,
            );
        }

        // Right: session pill
        if !self.backend.config.sessions.is_empty() {
            let hov = self.hover == Focus::SessionTrigger
                || self.focus == Focus::SessionTrigger
                || self.session_menu_open;
            draw_topbar_pill(
                &mut self.screen.canvas,
                &theme,
                layout.session_trigger,
                hov,
                false,
            );
            let sess_name = self.active_session_name().to_string();
            let label = self.screen.text.truncate(
                &sess_name,
                (layout.session_trigger.w - 28).max(20) as f32,
                10.5,
                Face::Ui,
            );
            self.screen.text.draw(
                &mut self.screen.canvas,
                &label,
                (layout.session_trigger.x + 10) as f32,
                (layout.session_trigger.y + layout.session_trigger.h / 2 + 4) as f32,
                10.5,
                fg,
                Face::Ui,
            );
            // Tiny downward chevron.
            let cx = layout.session_trigger.right() - 12;
            let cy = layout.session_trigger.y + layout.session_trigger.h / 2 - 1;
            self.screen.canvas.line(cx - 3, cy, cx, cy + 3, muted, 0.9);
            self.screen.canvas.line(cx, cy + 3, cx + 3, cy, muted, 0.9);
        }

        // Keyboard layout badge.
        if !is_win98 {
            self.screen.canvas.rounded_rect(
                layout.kb_badge,
                5,
                if theme.is_dark() { 0xffffff } else { 0x0f172a },
                0.08,
            );
        } else {
            ui::sunken_bevel(&mut self.screen.canvas, &theme, layout.kb_badge);
        }
        let kb = self.backend.config.keyboard.to_ascii_uppercase();
        let kb_short = self.screen.text.truncate(&kb, 30.0, 9.5, Face::Mono);
        self.screen.text.draw_centered(
            &mut self.screen.canvas,
            &kb_short,
            (layout.kb_badge.x + layout.kb_badge.w / 2) as f32,
            (layout.kb_badge.y + layout.kb_badge.h / 2 + 4) as f32,
            9.5,
            fg,
            Face::Mono,
        );

        // Power controls.
        if self.backend.config.allow_power {
            let rb_hov = self.hover == Focus::Reboot || self.focus == Focus::Reboot;
            draw_topbar_pill(
                &mut self.screen.canvas,
                &theme,
                layout.reboot,
                rb_hov,
                false,
            );
            draw_restart_icon(
                &mut self.screen.canvas,
                layout.reboot.x + 14,
                layout.reboot.y + layout.reboot.h / 2,
                fg,
            );
            self.screen.text.draw(
                &mut self.screen.canvas,
                "重启",
                (layout.reboot.x + 25) as f32,
                (layout.reboot.y + layout.reboot.h / 2 + 4) as f32,
                10.5,
                fg,
                Face::Ui,
            );

            let po_hov = self.hover == Focus::PowerOff || self.focus == Focus::PowerOff;
            draw_topbar_pill(
                &mut self.screen.canvas,
                &theme,
                layout.power_off,
                po_hov,
                true,
            );
            let po_fg = if po_hov && !is_win98 { 0xffffff } else { fg };
            draw_power_icon(
                &mut self.screen.canvas,
                layout.power_off.x + 14,
                layout.power_off.y + layout.power_off.h / 2,
                po_fg,
            );
            self.screen.text.draw(
                &mut self.screen.canvas,
                "关机",
                (layout.power_off.x + 25) as f32,
                (layout.power_off.y + layout.power_off.h / 2 + 4) as f32,
                10.5,
                po_fg,
                Face::Ui,
            );
        }
    }

    fn draw_session_menu(&mut self, layout: &Layout) {
        let theme = self.screen.theme;
        let menu = layout.session_menu;
        if theme.is_win98() {
            self.screen.canvas.fill(menu, theme.panel);
            ui::window_outer_bevel(&mut self.screen.canvas, &theme, menu);
        } else if let Some(skin) = theme.skin() {
            let r = skin.controls.popup_radius.clamp(2, 12);
            self.screen
                .canvas
                .rounded_drop_shadow(menu, r + 2, 14, 4, 0.32);
            skin.controls
                .popup_surface
                .paint(&mut self.screen.canvas, menu, [r; 4]);
        } else {
            self.screen.draw_frosted_panel(
                menu,
                10,
                theme.window,
                if theme.is_dark() { 0.90 } else { 0.94 },
            );
        }
        for (index, session) in self.backend.config.sessions.iter().enumerate() {
            let rect = layout.session_options[index];
            let active = session.id == self.session;
            let hovered = self.hover == Focus::SessionOption(index);
            let fg = ui::list_item_bg(&mut self.screen.canvas, &theme, rect, active, hovered);
            if active {
                self.screen.text.draw(
                    &mut self.screen.canvas,
                    "✓",
                    (rect.x + 8) as f32,
                    (rect.y + 19) as f32,
                    11.0,
                    fg,
                    Face::Bold,
                );
            }
            let name = self.screen.text.truncate(
                &session.name,
                (rect.w - 32).max(20) as f32,
                11.5,
                Face::Ui,
            );
            self.screen.text.draw(
                &mut self.screen.canvas,
                &name,
                (rect.x + 24) as f32,
                (rect.y + 19) as f32,
                11.5,
                fg,
                if active { Face::Bold } else { Face::Ui },
            );
        }
    }

    fn draw_waiting_pill(&mut self, rect: Rect) {
        let theme = self.screen.theme;
        let r = if theme.is_win98() { 0 } else { 8 };
        if theme.is_win98() {
            self.screen.canvas.fill(rect, theme.panel);
            ui::sunken_bevel(&mut self.screen.canvas, &theme, rect);
        } else {
            self.screen.canvas.rounded_rect(
                rect,
                r,
                mix(theme.panel_high, theme.accent, 0.22),
                0.95,
            );
            self.screen
                .canvas
                .rounded_border(rect, r, theme.accent, 0.65, 1);
        }
        let elapsed = self
            .wait_started
            .map(|t| t.elapsed().as_secs_f32())
            .unwrap_or(0.0);
        let cx = (rect.x + rect.w / 2 - 44) as f32;
        let cy = (rect.y + rect.h / 2) as f32;
        for i in 0..3 {
            let phase = (elapsed * 4.2 - i as f32 * 0.55).sin() * 0.5 + 0.5;
            self.screen.canvas.circle(
                cx + i as f32 * 9.0,
                cy,
                2.2 + phase * 1.4,
                theme.accent,
                0.35 + phase * 0.65,
            );
        }
        self.screen.text.draw(
            &mut self.screen.canvas,
            "正在验证凭据…",
            cx + 30.0,
            cy + 4.0,
            12.0,
            theme.text,
            Face::Ui,
        );
    }

    fn draw_power_confirm(&mut self, action: PowerAction) {
        let theme = self.screen.theme;
        let card = self.confirm_card();
        self.screen
            .canvas
            .fill_alpha(self.screen.canvas.bounds(), 0x000000, 0.52);

        let dialog_title = match action {
            PowerAction::Reboot => "重新启动",
            PowerAction::PowerOff => "关闭计算机",
        };
        let content = self.screen.draw_themed_card(card, 0, dialog_title);

        let icon = match action {
            PowerAction::Reboot => Icon::Refresh,
            PowerAction::PowerOff => Icon::Shutdown,
        };
        let icon_bg = mix(theme.window, theme.danger, 0.16);
        let icx = content.x + 36;
        let icy = content.y + 44;
        if !theme.is_win98() {
            self.screen
                .canvas
                .circle(icx as f32, icy as f32, 20.0, icon_bg, 1.0);
        }
        icons::draw(
            &mut self.screen.canvas,
            icon,
            icx - 11,
            icy - 11,
            22,
            Some(if action == PowerAction::PowerOff {
                theme.danger
            } else {
                theme.accent
            }),
        );

        let title = match action {
            PowerAction::Reboot => "确定要重新启动计算机吗？",
            PowerAction::PowerOff => "确定要关闭计算机吗？",
        };
        self.screen.text.draw(
            &mut self.screen.canvas,
            title,
            (content.x + 68) as f32,
            (content.y + 40) as f32,
            16.0,
            theme.text,
            Face::Bold,
        );
        self.screen.text.draw(
            &mut self.screen.canvas,
            "系统将安全停止后台服务并同步磁盘数据。",
            (content.x + 68) as f32,
            (content.y + 64) as f32,
            11.5,
            theme.text_muted,
            Face::Ui,
        );
        let cancel = self.confirm_cancel_rect(card);
        let ok = self.confirm_ok_rect(card);
        ui::button(
            &mut self.screen.canvas,
            &mut self.screen.text,
            &theme,
            cancel,
            "取消",
            None,
            false,
            self.hover == Focus::ConfirmCancel,
        );
        ui::button(
            &mut self.screen.canvas,
            &mut self.screen.text,
            &theme,
            ok,
            if action == PowerAction::Reboot {
                "重启"
            } else {
                "关机"
            },
            None,
            true,
            self.hover == Focus::ConfirmOk,
        );
    }
}

fn draw_topbar_pill(
    canvas: &mut Canvas,
    theme: &crate::theme::Theme,
    rect: Rect,
    hovered: bool,
    danger: bool,
) {
    if theme.is_win98() {
        canvas.fill(rect, theme.panel);
        if hovered {
            ui::sunken_bevel(canvas, theme, rect);
        } else {
            ui::raised_bevel(canvas, theme, rect);
        }
        return;
    }
    if hovered {
        let col = if danger {
            theme.danger
        } else if theme.is_dark() {
            0xffffff
        } else {
            0x0f172a
        };
        let alpha = if danger { 0.85 } else { 0.14 };
        canvas.rounded_rect(rect, 6, col, alpha);
    } else {
        canvas.rounded_rect(
            rect,
            6,
            if theme.is_dark() { 0xffffff } else { 0x0f172a },
            0.06,
        );
    }
}

fn draw_eye_button(
    canvas: &mut Canvas,
    theme: &crate::theme::Theme,
    rect: Rect,
    visible: bool,
    hovered: bool,
) {
    if theme.is_win98() {
        canvas.fill(rect, theme.panel);
        if hovered {
            ui::sunken_bevel(canvas, theme, rect);
        } else {
            ui::raised_bevel(canvas, theme, rect);
        }
    } else if hovered {
        canvas.rounded_rect(rect, 6, theme.panel_hover, 0.9);
    }
    let cx = rect.x + rect.w / 2;
    let cy = rect.y + rect.h / 2;
    let col = if hovered {
        theme.accent
    } else {
        theme.text_muted
    };
    // Crisp vector eye outline (upper + lower arc segments) + pupil.
    canvas.line(cx - 7, cy, cx - 3, cy - 4, col, 0.92);
    canvas.line(cx - 3, cy - 4, cx + 3, cy - 4, col, 0.92);
    canvas.line(cx + 3, cy - 4, cx + 7, cy, col, 0.92);
    canvas.line(cx - 7, cy, cx - 3, cy + 4, col, 0.92);
    canvas.line(cx - 3, cy + 4, cx + 3, cy + 4, col, 0.92);
    canvas.line(cx + 3, cy + 4, cx + 7, cy, col, 0.92);
    canvas.circle(cx as f32, cy as f32, 2.2, col, 0.95);
    if visible {
        canvas.line(cx - 6, cy + 5, cx + 6, cy - 5, col, 0.95);
    }
}

fn draw_restart_icon(canvas: &mut Canvas, cx: i32, cy: i32, color: u32) {
    // Crisp circular refresh arc + arrowhead (works even without external SVG icon pack).
    let r = 4.6f32;
    let steps = 14;
    let mut prev: Option<(i32, i32)> = None;
    for i in 0..=steps {
        let a = -0.35 + (i as f32 / steps as f32) * 4.85;
        let px = (cx as f32 + r * a.cos()).round() as i32;
        let py = (cy as f32 + r * a.sin()).round() as i32;
        if let Some((x0, y0)) = prev {
            canvas.line(x0, y0, px, py, color, 0.92);
        }
        prev = Some((px, py));
    }
    // Arrowhead at top-right of arc.
    canvas.line(cx + 2, cy - 5, cx + 5, cy - 2, color, 0.95);
    canvas.line(cx + 5, cy - 2, cx + 1, cy - 1, color, 0.95);
}

fn draw_power_icon(canvas: &mut Canvas, cx: i32, cy: i32, color: u32) {
    // Crisp IEC 5009 standby power glyph: open ring + vertical top stem.
    let r = 4.8f32;
    let steps = 14;
    let mut prev: Option<(i32, i32)> = None;
    for i in 0..=steps {
        let a = -1.05 + (i as f32 / steps as f32) * 5.24;
        let px = (cx as f32 + r * a.cos()).round() as i32;
        let py = (cy as f32 + r * a.sin()).round() as i32;
        if let Some((x0, y0)) = prev {
            canvas.line(x0, y0, px, py, color, 0.92);
        }
        prev = Some((px, py));
    }
    canvas.fill(Rect::new(cx, cy - 6, 2, 6), color);
}

struct Layout {
    show_hero_clock: bool,
    hero_y: i32,
    card: Rect,
    sidebar_w: i32,
    avatar_cx: i32,
    avatar_cy: i32,
    username: Rect,
    password: Rect,
    show: Rect,
    error_rect: Rect,
    login: Rect,
    user_rows: Vec<Rect>,
    other_user: Rect,
    kb_badge: Rect,
    session_trigger: Rect,
    session_menu: Rect,
    session_options: Vec<Rect>,
    reboot: Rect,
    power_off: Rect,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::session_ui::{SessionInfo, UiConfig, UserInfo};
    use std::path::PathBuf;
    use uxconf::{BackdropStyle, DesktopConfig, ThemeMode, ThemeStyle};

    fn write_canvas_png(canvas: &Canvas, path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = std::fs::File::create(path).expect("create ddm screenshot png");
        let w = std::io::BufWriter::new(file);
        let mut enc = png::Encoder::new(w, canvas.width as u32, canvas.height as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().expect("write ddm png header");
        let mut rgb = Vec::with_capacity(canvas.width * canvas.height * 3);
        for &px in canvas.pixels() {
            rgb.push(((px >> 16) & 0xFF) as u8);
            rgb.push(((px >> 8) & 0xFF) as u8);
            rgb.push((px & 0xFF) as u8);
        }
        writer.write_image_data(&rgb).expect("write ddm png data");
    }

    #[test]
    #[ignore]
    fn ddm_render_themed_screenshots() {
        let out_dir = PathBuf::from(
            std::env::var("DDM_SCREENSHOT_DIR").unwrap_or_else(|_| "/tmp/ddm_shots".to_string()),
        );
        let _ = std::fs::create_dir_all(&out_dir);
        let ui_cfg = UiConfig {
            mode: ClientKind::Greeter,
            hostname: "spaceos-workstation".to_string(),
            last_user: "jitianyu".to_string(),
            last_session: "spui".to_string(),
            allow_power: true,
            sessions: vec![
                SessionInfo {
                    id: "spui".to_string(),
                    name: "SPUI 4.0 桌面".to_string(),
                },
                SessionInfo {
                    id: "tty".to_string(),
                    name: "终端会话".to_string(),
                },
            ],
            users: vec![
                UserInfo {
                    name: "jitianyu".to_string(),
                    display: "JiTianYu".to_string(),
                },
                UserInfo {
                    name: "guest".to_string(),
                    display: "访客账户".to_string(),
                },
            ],
            locale: "zh_CN".to_string(),
            timezone: "Asia/Shanghai".to_string(),
            keyboard: "us".to_string(),
            version: "SpaceOS 9".to_string(),
            suggested_user: "jitianyu".to_string(),
            wallpaper: String::new(),
        };

        let screen = Screen::new("").expect("connect to Xvfb display");
        let backend = Backend::for_test(ui_cfg);
        let mut greeter = Greeter::new(screen, backend);
        greeter.password = "space1234".to_string();
        greeter.clock = "09:41".to_string();
        greeter.date = "2026年12月5日 星期六".to_string();

        let make_cfg = |id: &str,
                        style: ThemeStyle,
                        mode: ThemeMode,
                        accent: u32,
                        solid: Option<u32>|
         -> DesktopConfig {
            let mut c = DesktopConfig::default();
            c.theme_id = id.to_string();
            c.theme_style = style;
            c.mode = mode;
            c.accent = accent;
            if let Some(sc) = solid {
                c.backdrop_style = BackdropStyle::Solid;
                c.solid_color = sc;
            } else {
                c.backdrop_style = BackdropStyle::Cover;
            }
            c
        };

        let cases: Vec<(&str, DesktopConfig)> = vec![
            (
                "ddm_spui4_dark.png",
                make_cfg("spui-4", ThemeStyle::Spui, ThemeMode::Dark, 0x3b82f6, None),
            ),
            (
                "ddm_spui4_light.png",
                make_cfg("spui-4", ThemeStyle::Spui, ThemeMode::Light, 0x3b82f6, None),
            ),
            (
                "ddm_vortex_aero.png",
                make_cfg(
                    "vortexglass",
                    ThemeStyle::VortexGlass,
                    ThemeMode::Light,
                    0x5898d8,
                    None,
                ),
            ),
            (
                "ddm_winxp_luna.png",
                make_cfg("winxp", ThemeStyle::Spui, ThemeMode::Light, 0x245edb, None),
            ),
            (
                "ddm_aqua.png",
                make_cfg("aqua", ThemeStyle::Spui, ThemeMode::Light, 0x1678ff, None),
            ),
            (
                "ddm_ambiance.png",
                make_cfg(
                    "ambiance",
                    ThemeStyle::Spui,
                    ThemeMode::Light,
                    0xdd4814,
                    None,
                ),
            ),
            (
                "ddm_win98.png",
                make_cfg(
                    "win98",
                    ThemeStyle::Win98,
                    ThemeMode::Light,
                    0x000080,
                    Some(0x008080),
                ),
            ),
        ];

        for (file, cfg) in cases {
            greeter.screen.apply_test_config(cfg);
            greeter.draw();
            write_canvas_png(&greeter.screen.canvas, &out_dir.join(file));
        }
    }
}
