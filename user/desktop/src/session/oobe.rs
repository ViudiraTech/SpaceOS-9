/*
 *
 *       user/desktop/src/session/oobe.rs
 *       SPUI out-of-box experience: clean matte macOS/Libadwaita setup wizard
 *
 *       2026/12/31 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! First-boot setup wizard presented by DDM when no human account exists and
//! `/var/lib/spaceos/oobe-complete` is absent.
//!
//! Visual style: calm matte neutral surfaces, a single centered column with
//! hairline-grouped Boxed Lists (inspired by macOS Setup Assistant and
//! Libadwaita / GNOME Initial Setup), one restrained accent color, and crisp
//! monoline SVG step icons with gentle fade/slide transitions.

use crate::ddm::auth::{password_strength_label, validate_password};
use crate::ddm::config::is_valid_user_name;
use crate::ddm::wire::ClientKind;
use crate::draw::{mix, Canvas, Rect, Sprite};
use crate::session::oobe_art::{
    find_keyboard, find_language, find_timezone, zone_time_and_offset, ArtCache, StepIcon,
    TimezoneEntry, UiGlyph, KEYBOARDS, LANGUAGES, MAP_HEIGHT, MAP_LAT_TOP, TIMEZONES,
};
use crate::session::session_ui::{avatar_color, draw_logo, user_initial, Backend, Message, Screen};
use crate::text::Face;
use crate::theme::discover_installed_themes;
use crate::ui::ease_out_cubic;
use crate::x11::{CursorKind, Key, Result};
use spime::client::SpimeClient;
use spime::proto::DaemonReply;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uxconf::{ThemeMode, ThemeStyle};
use x11rb::protocol::Event;

const TOTAL_STEPS: usize = 6;
const STEP_ANIM_MS: f32 = 240.0;
const THEME_ANIM_MS: f32 = 220.0;
const TZ_VISIBLE_ROWS: usize = 3;

const TITLES_ZH: [&str; TOTAL_STEPS] = [
    "欢迎使用 SpaceOS 9",
    "语言与键盘",
    "选择时区",
    "选择外观",
    "创建管理员账户",
    "设置已就绪",
];

const TITLES_EN: [&str; TOTAL_STEPS] = [
    "Welcome to SpaceOS 9",
    "Language & Keyboard",
    "Select Time Zone",
    "Choose Appearance",
    "Create Your Account",
    "You're All Set",
];

const SUBTITLES_ZH: [&str; TOTAL_STEPS] = [
    "几步完成基本设置，即可进入桌面。",
    "选择系统语言与默认键盘布局。",
    "点击地图或搜索你所在的城市。",
    "外观会立即生效，并同步到桌面。",
    "设置本地账户、密码和计算机名。",
    "核对以下信息，点击任意行可返回修改。",
];

const SUBTITLES_EN: [&str; TOTAL_STEPS] = [
    "A few quick steps and your desktop will be ready.",
    "Pick your system language and default keyboard layout.",
    "Click the map or search for your city below.",
    "Preview light or dark mode and desktop style.",
    "Set up your local account, password, and computer name.",
    "Review your choices. Click any row to make changes.",
];

#[derive(Clone, Debug)]
struct ThemeOption {
    id: String,
    name_zh: String,
    name_en: String,
    sub_zh: String,
    sub_en: String,
    style: ThemeStyle,
    accent: u32,
}

fn available_theme_options() -> Vec<ThemeOption> {
    let mut list = vec![
        ThemeOption {
            id: "vortexglass".to_string(),
            name_zh: "流光玻璃".to_string(),
            name_en: "VortexGlass".to_string(),
            sub_zh: "圆角浮窗与居中程序坞".to_string(),
            sub_en: "Rounded windows and centered dock".to_string(),
            style: ThemeStyle::VortexGlass,
            accent: 0x0071e3,
        },
        ThemeOption {
            id: "spui-4".to_string(),
            name_zh: "SPUI 4 现代".to_string(),
            name_en: "SPUI 4".to_string(),
            sub_zh: "利落边框与经典底部任务栏".to_string(),
            sub_en: "Crisp layout and classic taskbar".to_string(),
            style: ThemeStyle::Spui,
            accent: 0x3584e4,
        },
    ];
    for info in discover_installed_themes() {
        if info.id.eq_ignore_ascii_case("win98") {
            continue;
        }
        list.push(ThemeOption {
            id: info.id,
            name_zh: info.name.clone(),
            name_en: info.name,
            sub_zh: info.subtitle.clone(),
            sub_en: info.subtitle,
            style: info.base_style,
            accent: info.accent,
        });
    }
    list.truncate(3);
    list
}

#[derive(Clone, Copy, Debug)]
struct Palette {
    dark: bool,
    backdrop: u32,
    card: u32,
    card_border: u32,
    card_border_a: f32,
    group_bg: u32,
    group_border: u32,
    group_border_a: f32,
    hover: u32,
    hover_a: f32,
    hairline: u32,
    hairline_a: f32,
    text: u32,
    text_sec: u32,
    text_muted: u32,
    accent: u32,
    accent_soft_a: f32,
    btn_sec: u32,
    btn_sec_hover: u32,
    ok: u32,
    warn: u32,
    err: u32,
    dot_idle: u32,
    shadow_a: f32,
}

impl Palette {
    fn from_mode(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                backdrop: 0x161618,
                card: 0x222226,
                card_border: 0xffffff,
                card_border_a: 0.09,
                group_bg: 0x2a2a2f,
                group_border: 0xffffff,
                group_border_a: 0.08,
                hover: 0xffffff,
                hover_a: 0.06,
                hairline: 0xffffff,
                hairline_a: 0.08,
                text: 0xf5f5f7,
                text_sec: 0xb0b0b8,
                text_muted: 0x7e7e88,
                accent: 0x3b82f6,
                accent_soft_a: 0.16,
                btn_sec: 0x323238,
                btn_sec_hover: 0x3d3d44,
                ok: 0x34d399,
                warn: 0xfbbf24,
                err: 0xf87171,
                dot_idle: 0x45454d,
                shadow_a: 0.28,
            }
        } else {
            Self {
                dark: false,
                backdrop: 0xf2f2f7,
                card: 0xffffff,
                card_border: 0x000000,
                card_border_a: 0.08,
                group_bg: 0xf8f8fa,
                group_border: 0x000000,
                group_border_a: 0.08,
                hover: 0x000000,
                hover_a: 0.04,
                hairline: 0x000000,
                hairline_a: 0.075,
                text: 0x111318,
                text_sec: 0x4b5563,
                text_muted: 0x868c98,
                accent: 0x0071e3,
                accent_soft_a: 0.09,
                btn_sec: 0xf0f1f5,
                btn_sec_hover: 0xe4e6ec,
                ok: 0x059669,
                warn: 0xd97706,
                err: 0xdc2626,
                dot_idle: 0xd4d7de,
                shadow_a: 0.09,
            }
        }
    }

    fn lerp(a: Self, b: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        let lf = |x: f32, y: f32| x + (y - x) * t;
        Self {
            dark: if t < 0.5 { a.dark } else { b.dark },
            backdrop: mix(a.backdrop, b.backdrop, t),
            card: mix(a.card, b.card, t),
            card_border: mix(a.card_border, b.card_border, t),
            card_border_a: lf(a.card_border_a, b.card_border_a),
            group_bg: mix(a.group_bg, b.group_bg, t),
            group_border: mix(a.group_border, b.group_border, t),
            group_border_a: lf(a.group_border_a, b.group_border_a),
            hover: mix(a.hover, b.hover, t),
            hover_a: lf(a.hover_a, b.hover_a),
            hairline: mix(a.hairline, b.hairline, t),
            hairline_a: lf(a.hairline_a, b.hairline_a),
            text: mix(a.text, b.text, t),
            text_sec: mix(a.text_sec, b.text_sec, t),
            text_muted: mix(a.text_muted, b.text_muted, t),
            accent: mix(a.accent, b.accent, t),
            accent_soft_a: lf(a.accent_soft_a, b.accent_soft_a),
            btn_sec: mix(a.btn_sec, b.btn_sec, t),
            btn_sec_hover: mix(a.btn_sec_hover, b.btn_sec_hover, t),
            ok: mix(a.ok, b.ok, t),
            warn: mix(a.warn, b.warn, t),
            err: mix(a.err, b.err, t),
            dot_idle: mix(a.dot_idle, b.dot_idle, t),
            shadow_a: lf(a.shadow_a, b.shadow_a),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    None,
    WelcomeLang(usize),
    Language(usize),
    Keyboard(usize),
    TzSearch,
    TzPin(usize),
    TzRow(usize),
    ModeLight,
    ModeDark,
    ThemeRow(usize),
    FullName,
    Username,
    Password,
    Confirm,
    ShowPassword,
    Hostname,
    AutoLogin,
    SummaryRow(usize),
    Back,
    Next,
}

struct Oobe {
    screen: Screen,
    backend: Backend,
    art: ArtCache,
    themes: Vec<ThemeOption>,

    step: usize,
    prev_step: usize,
    anim_dir: i32,
    step_anim_start: Instant,
    prev_pal: Option<Palette>,
    theme_anim_start: Instant,

    language: String,
    keyboard: String,
    timezone: String,
    tz_search: String,
    tz_scroll: usize,
    selected_theme_id: String,
    selected_mode: ThemeMode,

    full_name: String,
    username: String,
    username_edited: bool,
    password: String,
    confirm: String,
    show_password: bool,
    hostname: String,
    auto_login: bool,

    focus: Focus,
    hover: Focus,
    error: String,
    waiting: bool,
    caps_lock: bool,
    last_clock: Instant,
    clock_text: String,
    clock_date: String,
    unix_now: i64,

    ime: SpimeClient,
    ime_preedit: String,
    ime_focus_sent: bool,
    ime_spot: Option<(i32, i32, i32)>,
}

pub fn run(arguments: &[String]) -> Result<()> {
    let socket = socket_argument(arguments).unwrap_or_else(|| "/run/ddm/greeter.sock".to_string());
    let backend = Backend::connect(&socket, ClientKind::Oobe)?;
    if backend.config.mode != ClientKind::Oobe {
        return Err("DDM is not in first-boot setup mode".into());
    }
    let screen = Screen::new(&backend.config.wallpaper)?;
    let mut oobe = Oobe::new(screen, backend);
    oobe.loop_until_done()
}

fn socket_argument(arguments: &[String]) -> Option<String> {
    let mut i = 0;
    while i < arguments.len() {
        if arguments[i] == "--socket" {
            return arguments.get(i + 1).cloned();
        }
        i += 1;
    }
    None
}

impl Oobe {
    fn new(screen: Screen, backend: Backend) -> Self {
        let themes = available_theme_options();
        let mut selected_theme_id = screen.config.theme_id.to_ascii_lowercase();
        if !themes.iter().any(|t| t.id == selected_theme_id) {
            selected_theme_id = themes
                .first()
                .map(|t| t.id.clone())
                .unwrap_or_else(|| "vortexglass".to_string());
        }
        let selected_mode = screen.config.mode;
        let language = if LANGUAGES.iter().any(|l| l.code == backend.config.locale) {
            backend.config.locale.clone()
        } else if backend.config.locale.starts_with("en") {
            "en_US".to_string()
        } else {
            "zh_CN".to_string()
        };
        let timezone = if TIMEZONES.iter().any(|z| z.zone == backend.config.timezone) {
            backend.config.timezone.clone()
        } else {
            "Asia/Shanghai".to_string()
        };
        let keyboard = if KEYBOARDS.iter().any(|k| k.code == backend.config.keyboard) {
            backend.config.keyboard.clone()
        } else {
            "us".to_string()
        };
        let hostname = if backend.config.hostname.is_empty() {
            "spaceos".to_string()
        } else {
            backend.config.hostname.clone()
        };
        let username = if backend.config.suggested_user.is_empty() {
            "spaceos".to_string()
        } else {
            backend.config.suggested_user.clone()
        };
        let unix_now = current_unix_seconds();
        let (clock_text, clock_date) = format_header_clock(&timezone, unix_now, &language);
        let ime = SpimeClient::new(screen.window);
        let past = Instant::now() - Duration::from_secs(2);
        let mut oobe = Self {
            screen,
            backend,
            art: ArtCache::new(),
            themes,
            step: 0,
            prev_step: 0,
            anim_dir: 1,
            step_anim_start: past,
            prev_pal: None,
            theme_anim_start: past,
            language,
            keyboard,
            timezone,
            tz_search: String::new(),
            tz_scroll: 0,
            selected_theme_id,
            selected_mode,
            full_name: String::new(),
            username,
            username_edited: false,
            password: String::new(),
            confirm: String::new(),
            show_password: false,
            hostname,
            auto_login: false,
            focus: Focus::Next,
            hover: Focus::None,
            error: String::new(),
            waiting: false,
            caps_lock: false,
            last_clock: Instant::now(),
            clock_text,
            clock_date,
            unix_now,
            ime,
            ime_preedit: String::new(),
            ime_focus_sent: false,
            ime_spot: None,
        };
        oobe.scroll_to_selected_tz();
        oobe
    }

    fn is_en(&self) -> bool {
        self.language.starts_with("en")
    }

    fn tr<'a>(&self, zh: &'a str, en: &'a str) -> &'a str {
        if self.is_en() { en } else { zh }
    }

    fn palette(&self) -> Palette {
        let target = Palette::from_mode(self.selected_mode == ThemeMode::Dark);
        if let Some(prev) = self.prev_pal {
            let t = self.theme_progress();
            if t < 1.0 {
                return Palette::lerp(prev, target, t);
            }
        }
        target
    }

    fn step_progress(&self) -> f32 {
        let raw = self.step_anim_start.elapsed().as_secs_f32() * 1000.0 / STEP_ANIM_MS;
        ease_out_cubic(raw.clamp(0.0, 1.0))
    }

    fn theme_progress(&self) -> f32 {
        let raw = self.theme_anim_start.elapsed().as_secs_f32() * 1000.0 / THEME_ANIM_MS;
        ease_out_cubic(raw.clamp(0.0, 1.0))
    }

    fn animating(&self) -> bool {
        self.step_progress() < 1.0 || self.theme_progress() < 1.0
    }

    fn refresh_clock(&mut self) {
        self.unix_now = current_unix_seconds();
        let (clk, dt) = format_header_clock(&self.timezone, self.unix_now, &self.language);
        if clk != self.clock_text || dt != self.clock_date {
            self.clock_text = clk;
            self.clock_date = dt;
            self.screen.needs_redraw = true;
        }
    }

    fn go_to(&mut self, next: usize) {
        let next = next.min(TOTAL_STEPS - 1);
        if next == self.step {
            return;
        }
        self.prev_step = self.step;
        self.anim_dir = if next > self.step { 1 } else { -1 };
        self.step = next;
        self.step_anim_start = Instant::now();
        self.error.clear();
        self.hover = Focus::None;
        self.focus = self.first_focus();
        if next == 2 {
            self.scroll_to_selected_tz();
        }
        self.sync_ime_focus();
        self.screen.needs_redraw = true;
    }

    fn set_appearance(&mut self, theme_id: &str, mode: ThemeMode) {
        if self.selected_theme_id == theme_id && self.selected_mode == mode {
            return;
        }
        if self.selected_mode != mode {
            self.prev_pal = Some(self.palette());
            self.theme_anim_start = Instant::now();
        }
        self.selected_theme_id = theme_id.to_string();
        self.selected_mode = mode;
        self.screen.config.theme_id = self.selected_theme_id.clone();
        self.screen.config.mode = mode;
        self.screen.needs_redraw = true;
    }

    fn filtered_timezones(&self) -> Vec<(usize, &'static TimezoneEntry)> {
        let raw = self.tz_search.trim();
        let lower = raw.to_ascii_lowercase();
        TIMEZONES
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                raw.is_empty()
                    || e.zone.to_ascii_lowercase().contains(&lower)
                    || e.city_en.to_ascii_lowercase().contains(&lower)
                    || e.region_en.to_ascii_lowercase().contains(&lower)
                    || e.city_zh.contains(raw)
                    || e.region_zh.contains(raw)
            })
            .collect()
    }

    fn scroll_to_selected_tz(&mut self) {
        let filtered = self.filtered_timezones();
        if let Some(pos) = filtered.iter().position(|(_, e)| e.zone == self.timezone) {
            let max_scroll = filtered.len().saturating_sub(TZ_VISIBLE_ROWS);
            self.tz_scroll = pos.saturating_sub(1).min(max_scroll);
        }
    }

    fn scroll_tz(&mut self, delta: i32) {
        if self.step != 2 {
            return;
        }
        let max_scroll = self.filtered_timezones().len().saturating_sub(TZ_VISIBLE_ROWS);
        let next = (self.tz_scroll as i32 + delta).clamp(0, max_scroll as i32) as usize;
        if next != self.tz_scroll {
            self.tz_scroll = next;
            self.screen.needs_redraw = true;
        }
    }

    fn loop_until_done(&mut self) -> Result<()> {
        loop {
            if self.screen.needs_redraw || self.animating() {
                self.draw();
                self.screen.present()?;
                if self.theme_progress() >= 1.0 {
                    self.prev_pal = None;
                }
            }
            if self.last_clock.elapsed() >= Duration::from_secs(1) {
                self.refresh_clock();
                self.last_clock = Instant::now();
            }
            let wait_ms = if self.animating() { 16 } else { 220 };
            let (_, backend_ready) = self.screen.wait(self.backend.fd(), wait_ms);
            if backend_ready {
                loop {
                    match self.backend.read_available() {
                        Ok(Some(msg)) => {
                            if self.handle_message(msg)? {
                                return Ok(());
                            }
                        }
                        Ok(None) => break,
                        Err(err) => return Err(err),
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
                    Event::ButtonPress(btn) => {
                        let _ = self.screen.x.focus(self.screen.window);
                        if btn.detail == 4 {
                            self.scroll_tz(-1);
                        } else if btn.detail == 5 {
                            self.scroll_tz(1);
                        } else {
                            self.handle_click(btn.event_x as i32, btn.event_y as i32);
                        }
                    }
                    Event::MotionNotify(m) => {
                        self.handle_motion(m.event_x as i32, m.event_y as i32);
                    }
                    Event::DestroyNotify(d) if d.window == self.screen.window => return Ok(()),
                    _ => {}
                }
            }
        }
    }

    fn handle_message(&mut self, msg: Message) -> Result<bool> {
        match msg {
            Message::OobeOk { .. } => return Ok(true),
            Message::Pong | Message::Config(_) | Message::PowerOk => {}
            Message::Error { message, retry_ms, .. } => {
                self.waiting = false;
                self.error = if retry_ms > 0 {
                    format!("{message}（{}s）", (retry_ms + 999) / 1000)
                } else {
                    message
                };
                self.screen.needs_redraw = true;
            }
            Message::LoginOk { .. } => {
                return Err("DDM returned a login response to the OOBE client".into())
            }
        }
        Ok(false)
    }

    fn ime_active(&self) -> bool {
        !self.waiting
            && ((self.step == 4 && self.focus == Focus::FullName)
                || (self.step == 2 && self.focus == Focus::TzSearch))
    }

    fn sync_ime_focus(&mut self) {
        let want = self.ime_active();
        if want != self.ime_focus_sent {
            self.ime_focus_sent = want;
            if want {
                self.ime.focus_in(self.screen.window);
                if let Some((x, y, h)) = self.ime_spot {
                    self.ime.set_spot(x, y, h);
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
        if !reply.commit_text.is_empty() {
            if self.step == 4 && self.focus == Focus::FullName {
                for ch in reply.commit_text.chars() {
                    if !ch.is_control() && self.full_name.chars().count() < 64 {
                        self.full_name.push(ch);
                        self.error.clear();
                    }
                }
                self.maybe_suggest_username();
                self.screen.needs_redraw = true;
            } else if self.step == 2 && self.focus == Focus::TzSearch {
                for ch in reply.commit_text.chars() {
                    if !ch.is_control() && self.tz_search.chars().count() < 40 {
                        self.tz_search.push(ch);
                    }
                }
                self.tz_scroll = 0;
                self.screen.needs_redraw = true;
            }
        }
    }

    fn maybe_suggest_username(&mut self) {
        if self.username_edited {
            return;
        }
        let s = suggest_username_from_name(&self.full_name);
        if !s.is_empty() {
            self.username = s;
        }
    }

    fn handle_key_release(&mut self, ev: x11rb::protocol::xproto::KeyReleaseEvent) {
        self.sync_ime_focus();
        if !self.ime_focus_sent {
            return;
        }
        let state: u16 = ev.state.into();
        let sym = self.screen.x.key_symbol(ev.detail, state);
        if let Some(reply) = self.ime.key_event(self.screen.window, false, sym, state, u16::from(ev.detail)) {
            self.apply_ime_reply(reply);
        }
    }

    fn handle_key(&mut self, ev: x11rb::protocol::xproto::KeyPressEvent) {
        let state: u16 = ev.state.into();
        let sym = self.screen.x.key_symbol(ev.detail, state);
        self.caps_lock = ev.state.contains(x11rb::protocol::xproto::KeyButMask::LOCK);
        self.sync_ime_focus();
        if self.ime_focus_sent {
            if let Some(reply) = self.ime.key_event(self.screen.window, true, sym, state, u16::from(ev.detail)) {
                let consumed = reply.consumed;
                self.apply_ime_reply(reply);
                if consumed {
                    return;
                }
            }
        }
        let key = Key { code: ev.detail, state, sym };
        if self.waiting {
            return;
        }
        if key.is_tab() {
            self.cycle_focus(!key.shift());
            self.sync_ime_focus();
            self.screen.needs_redraw = true;
            return;
        }
        if key.is_enter() {
            self.primary_action();
            return;
        }
        if key.is_escape() {
            if !self.error.is_empty() {
                self.error.clear();
                self.screen.needs_redraw = true;
            } else if self.step == 2 && !self.tz_search.is_empty() {
                self.tz_search.clear();
                self.scroll_to_selected_tz();
                self.screen.needs_redraw = true;
            } else if self.step > 0 {
                self.go_to(self.step - 1);
            }
            return;
        }
        if key.is_backspace() {
            match self.focus {
                Focus::FullName => {
                    self.full_name.pop();
                    self.maybe_suggest_username();
                }
                Focus::Username => {
                    self.username.pop();
                    self.username_edited = true;
                }
                Focus::Password => {
                    self.password.pop();
                }
                Focus::Confirm => {
                    self.confirm.pop();
                }
                Focus::Hostname => {
                    self.hostname.pop();
                }
                Focus::TzSearch => {
                    self.tz_search.pop();
                    self.tz_scroll = 0;
                }
                _ => return,
            }
            self.error.clear();
            self.screen.needs_redraw = true;
            return;
        }
        if key.sym == 0x20 {
            match self.focus {
                Focus::AutoLogin => {
                    self.auto_login = !self.auto_login;
                    self.screen.needs_redraw = true;
                    return;
                }
                Focus::ShowPassword => {
                    self.show_password = !self.show_password;
                    self.screen.needs_redraw = true;
                    return;
                }
                Focus::ModeLight => {
                    self.set_appearance(&self.selected_theme_id.clone(), ThemeMode::Light);
                    return;
                }
                Focus::ModeDark => {
                    self.set_appearance(&self.selected_theme_id.clone(), ThemeMode::Dark);
                    return;
                }
                _ => {}
            }
        }
        if self.step == 2 && self.focus != Focus::TzSearch {
            if key.sym == 0xff54 {
                self.scroll_tz(1);
                return;
            } else if key.sym == 0xff52 {
                self.scroll_tz(-1);
                return;
            }
        }
        if let Some(ch) = key.text().filter(|c| !c.is_control()) {
            match self.focus {
                Focus::FullName if self.full_name.chars().count() < 64 => {
                    self.full_name.push(ch);
                    self.maybe_suggest_username();
                }
                Focus::Username if self.username.chars().count() < 32 => {
                    self.username.push(ch);
                    self.username_edited = true;
                }
                Focus::Password if self.password.chars().count() < 128 => self.password.push(ch),
                Focus::Confirm if self.confirm.chars().count() < 128 => self.confirm.push(ch),
                Focus::Hostname if self.hostname.chars().count() < 63 => self.hostname.push(ch),
                Focus::TzSearch if self.tz_search.chars().count() < 40 => {
                    self.tz_search.push(ch);
                    self.tz_scroll = 0;
                }
                _ => return,
            }
            self.error.clear();
            self.screen.needs_redraw = true;
        }
    }

    fn cycle_focus(&mut self, forward: bool) {
        let targets = self.focus_targets();
        if targets.is_empty() {
            return;
        }
        let cur = targets.iter().position(|f| *f == self.focus).unwrap_or(0);
        let idx = if forward {
            (cur + 1) % targets.len()
        } else {
            (cur + targets.len() - 1) % targets.len()
        };
        self.focus = targets[idx];
    }

    fn first_focus(&self) -> Focus {
        match self.step {
            0 => Focus::Next,
            1 => Focus::Language(0),
            2 => Focus::TzSearch,
            3 => Focus::ModeLight,
            4 => Focus::FullName,
            _ => Focus::Next,
        }
    }

    fn focus_targets(&self) -> Vec<Focus> {
        match self.step {
            0 => vec![Focus::WelcomeLang(0), Focus::WelcomeLang(1), Focus::Next],
            1 => {
                let mut v: Vec<Focus> = (0..LANGUAGES.len()).map(Focus::Language).collect();
                v.extend((0..KEYBOARDS.len()).map(Focus::Keyboard));
                v.push(Focus::Back);
                v.push(Focus::Next);
                v
            }
            2 => vec![Focus::TzSearch, Focus::Back, Focus::Next],
            3 => {
                let mut v = vec![Focus::ModeLight, Focus::ModeDark];
                v.extend((0..self.themes.len()).map(Focus::ThemeRow));
                v.push(Focus::Back);
                v.push(Focus::Next);
                v
            }
            4 => vec![
                Focus::FullName,
                Focus::Username,
                Focus::Password,
                Focus::Confirm,
                Focus::Hostname,
                Focus::ShowPassword,
                Focus::AutoLogin,
                Focus::Back,
                Focus::Next,
            ],
            _ => vec![Focus::Back, Focus::Next],
        }
    }

    fn handle_click(&mut self, x: i32, y: i32) {
        if self.waiting {
            return;
        }
        let l = self.layout();
        if l.next.contains(x, y) {
            self.primary_action();
            return;
        }
        if self.step > 0 && l.back.contains(x, y) {
            self.go_to(self.step - 1);
            return;
        }
        for (i, dot) in l.dots.iter().enumerate() {
            let target = i + 1;
            if target < self.step && dot.expand(5).contains(x, y) {
                self.go_to(target);
                return;
            }
        }
        match self.step {
            0 => {
                for (i, r) in l.welcome_langs.iter().enumerate() {
                    if r.contains(x, y) {
                        self.language = if i == 0 { "zh_CN" } else { "en_US" }.to_string();
                        self.refresh_clock();
                        self.focus = Focus::WelcomeLang(i);
                        self.screen.needs_redraw = true;
                        return;
                    }
                }
            }
            1 => {
                for (i, r) in l.lang_rows.iter().enumerate() {
                    if r.contains(x, y) {
                        self.language = LANGUAGES[i].code.to_string();
                        self.refresh_clock();
                        self.focus = Focus::Language(i);
                        self.screen.needs_redraw = true;
                        return;
                    }
                }
                for (i, r) in l.kb_rows.iter().enumerate() {
                    if r.contains(x, y) {
                        self.keyboard = KEYBOARDS[i].code.to_string();
                        self.focus = Focus::Keyboard(i);
                        self.screen.needs_redraw = true;
                        return;
                    }
                }
            }
            2 => {
                if l.tz_search.contains(x, y) {
                    self.focus = Focus::TzSearch;
                    self.sync_ime_focus();
                    self.screen.needs_redraw = true;
                    return;
                }
                if l.tz_map.contains(x, y) {
                    let mut best: Option<(usize, i32)> = None;
                    for (i, &(px, py)) in l.tz_pins.iter().enumerate() {
                        let d2 = (x - px).pow(2) + (y - py).pow(2);
                        if d2 <= 20 * 20 && best.map_or(true, |(_, b)| d2 < b) {
                            best = Some((i, d2));
                        }
                    }
                    if let Some((i, _)) = best {
                        self.timezone = TIMEZONES[i].zone.to_string();
                        self.scroll_to_selected_tz();
                        self.refresh_clock();
                        self.screen.needs_redraw = true;
                    }
                    return;
                }
                let filtered = self.filtered_timezones();
                for (vis, r) in l.tz_rows.iter().enumerate() {
                    if r.contains(x, y) {
                        if let Some(&(_, entry)) = filtered.get(self.tz_scroll + vis) {
                            self.timezone = entry.zone.to_string();
                            self.refresh_clock();
                            self.screen.needs_redraw = true;
                        }
                        return;
                    }
                }
            }
            3 => {
                if l.mode_light.contains(x, y) {
                    self.set_appearance(&self.selected_theme_id.clone(), ThemeMode::Light);
                    self.focus = Focus::ModeLight;
                } else if l.mode_dark.contains(x, y) {
                    self.set_appearance(&self.selected_theme_id.clone(), ThemeMode::Dark);
                    self.focus = Focus::ModeDark;
                } else {
                    for (i, r) in l.theme_rows.iter().enumerate() {
                        if r.contains(x, y) {
                            let id = self.themes[i].id.clone();
                            let mode = self.selected_mode;
                            self.set_appearance(&id, mode);
                            self.focus = Focus::ThemeRow(i);
                            break;
                        }
                    }
                }
            }
            4 => {
                if l.show_pw.contains(x, y) {
                    self.show_password = !self.show_password;
                    self.focus = Focus::ShowPassword;
                } else if l.full_name.contains(x, y) {
                    self.focus = Focus::FullName;
                } else if l.username.contains(x, y) {
                    self.focus = Focus::Username;
                } else if l.password.contains(x, y) {
                    self.focus = Focus::Password;
                } else if l.confirm.contains(x, y) {
                    self.focus = Focus::Confirm;
                } else if l.hostname.contains(x, y) {
                    self.focus = Focus::Hostname;
                } else if l.auto_login.contains(x, y) {
                    self.auto_login = !self.auto_login;
                    self.focus = Focus::AutoLogin;
                }
                self.sync_ime_focus();
                self.screen.needs_redraw = true;
            }
            5 => {
                for &(target, r) in &l.summary_rows {
                    if r.contains(x, y) {
                        self.go_to(target);
                        return;
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_motion(&mut self, x: i32, y: i32) {
        let l = self.layout();
        let hover = if l.next.contains(x, y) {
            Focus::Next
        } else if self.step > 0 && l.back.contains(x, y) {
            Focus::Back
        } else {
            match self.step {
                0 => l.welcome_langs.iter().position(|r| r.contains(x, y)).map(Focus::WelcomeLang).unwrap_or(Focus::None),
                1 => l
                    .lang_rows
                    .iter()
                    .position(|r| r.contains(x, y))
                    .map(Focus::Language)
                    .or_else(|| l.kb_rows.iter().position(|r| r.contains(x, y)).map(Focus::Keyboard))
                    .unwrap_or(Focus::None),
                2 => {
                    if l.tz_search.contains(x, y) {
                        Focus::TzSearch
                    } else if l.tz_map.contains(x, y) {
                        let mut best: Option<(usize, i32)> = None;
                        for (i, &(px, py)) in l.tz_pins.iter().enumerate() {
                            let d2 = (x - px).pow(2) + (y - py).pow(2);
                            if d2 <= 18 * 18 && best.map_or(true, |(_, b)| d2 < b) {
                                best = Some((i, d2));
                            }
                        }
                        best.map(|(i, _)| Focus::TzPin(i)).unwrap_or(Focus::None)
                    } else {
                        l.tz_rows.iter().position(|r| r.contains(x, y)).map(Focus::TzRow).unwrap_or(Focus::None)
                    }
                }
                3 => {
                    if l.mode_light.contains(x, y) {
                        Focus::ModeLight
                    } else if l.mode_dark.contains(x, y) {
                        Focus::ModeDark
                    } else {
                        l.theme_rows.iter().position(|r| r.contains(x, y)).map(Focus::ThemeRow).unwrap_or(Focus::None)
                    }
                }
                4 => {
                    if l.show_pw.contains(x, y) {
                        Focus::ShowPassword
                    } else if l.full_name.contains(x, y) {
                        Focus::FullName
                    } else if l.username.contains(x, y) {
                        Focus::Username
                    } else if l.password.contains(x, y) {
                        Focus::Password
                    } else if l.confirm.contains(x, y) {
                        Focus::Confirm
                    } else if l.hostname.contains(x, y) {
                        Focus::Hostname
                    } else if l.auto_login.contains(x, y) {
                        Focus::AutoLogin
                    } else {
                        Focus::None
                    }
                }
                5 => l.summary_rows.iter().find(|(_, r)| r.contains(x, y)).map(|(s, _)| Focus::SummaryRow(*s)).unwrap_or(Focus::None),
                _ => Focus::None,
            }
        };
        if hover != self.hover {
            self.hover = hover;
            let cursor = if hover == Focus::None {
                CursorKind::Default
            } else {
                CursorKind::Pointer
            };
            let _ = self.screen.x.set_cursor(self.screen.window, cursor);
            self.screen.needs_redraw = true;
        }
    }

    fn primary_action(&mut self) {
        if self.waiting {
            return;
        }
        match self.step {
            0..=3 => self.go_to(self.step + 1),
            4 => {
                if let Err(err) = self.validate_account().and_then(|_| self.validate_hostname()) {
                    self.error = err;
                    self.screen.needs_redraw = true;
                    return;
                }
                self.go_to(5);
            }
            _ => self.commit(),
        }
    }

    fn validate_account(&self) -> std::result::Result<(), String> {
        if self.full_name.trim().is_empty() {
            return Err(self.tr("请输入显示名称", "Please enter your full name").to_string());
        }
        if !is_valid_user_name(&self.username) {
            return Err(self
                .tr(
                    "用户名需以小写字母或下划线开头，仅含小写字母、数字、_ 或 -",
                    "Username must start with a lowercase letter or _",
                )
                .to_string());
        }
        if self.password != self.confirm {
            return Err(self.tr("两次输入的密码不一致", "Passwords do not match").to_string());
        }
        Ok(())
    }

    fn validate_hostname(&self) -> std::result::Result<(), String> {
        let host = self.hostname.trim();
        if host.is_empty()
            || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
            || host.starts_with('-')
            || host.ends_with('-')
        {
            return Err(self
                .tr(
                    "计算机名仅支持字母、数字、连字符和点",
                    "Computer name may only use letters, digits, hyphens, and dots",
                )
                .to_string());
        }
        Ok(())
    }

    fn commit(&mut self) {
        if let Err(err) = self.validate_account().and_then(|_| self.validate_hostname()) {
            self.error = err;
            self.screen.needs_redraw = true;
            return;
        }
        self.waiting = true;
        self.error.clear();
        self.screen.needs_redraw = true;
        if let Err(err) = self.backend.oobe_commit(
            self.username.trim(),
            self.full_name.trim(),
            self.password.as_bytes(),
            &self.timezone,
            &self.language,
            &self.keyboard,
            self.hostname.trim(),
            self.auto_login,
            &self.selected_theme_id,
            self.selected_mode.as_str(),
        ) {
            self.waiting = false;
            self.error = err.to_string();
        }
    }

    fn layout(&self) -> Layout {
        compute_layout(self.screen.width, self.screen.height, self.step, self.themes.len())
    }

    fn draw(&mut self) {
        let pal = self.palette();
        let l = self.layout();
        let sw = self.screen.width;

        // Matte solid neutral background — zero gradients, zero aurora blobs.
        self.screen.canvas.fill(self.screen.canvas.bounds(), pal.backdrop);

        // Quiet outer top chrome: real SpaceOS 9 logo + single live clock.
        draw_logo(&mut self.screen, 22, 16, 18);
        self.screen.text.draw(&mut self.screen.canvas, "SpaceOS 9", 46.0, 29.0, 11.5, pal.text_sec, Face::Bold);
        let clk = if self.clock_date.is_empty() {
            self.clock_text.clone()
        } else {
            format!("{}  {}", self.clock_date, self.clock_text)
        };
        self.screen.text.draw_right(&mut self.screen.canvas, &clk, (sw - 24) as f32, 29.0, 11.0, pal.text_muted, Face::Ui);

        // Solid opaque central Setup Assistant window.
        draw_soft_shadow(&mut self.screen.canvas, l.card, 14, 16, 4, pal.shadow_a);
        self.screen.canvas.rounded_rect(l.card, 14, pal.card, 1.0);
        self.screen.canvas.rounded_border(l.card, 14, pal.card_border, pal.card_border_a, 1);

        let t = self.step_progress();
        let slide_y = ((1.0 - t) * 8.0).round() as i32;
        let cx = l.card.x + l.card.w / 2;

        if self.step == 0 {
            self.draw_welcome(&l, &pal, t, slide_y);
        } else {
            // Centered monoline step icon with clean fade+glide transition.
            let icon_cy = l.card.y + 46;
            self.draw_step_icon(cx, icon_cy, 46, &pal, t);

            let title = if self.is_en() { TITLES_EN[self.step] } else { TITLES_ZH[self.step] };
            let sub = if self.is_en() { SUBTITLES_EN[self.step] } else { SUBTITLES_ZH[self.step] };
            self.screen.text.draw_centered(&mut self.screen.canvas, title, cx as f32, (l.card.y + 96 + slide_y / 2) as f32, 23.0, pal.text, Face::Bold);
            self.screen.text.draw_centered(&mut self.screen.canvas, sub, cx as f32, (l.card.y + 118 + slide_y / 2) as f32, 12.0, pal.text_sec, Face::Ui);

            match self.step {
                1 => self.draw_locale_keyboard(&l, &pal),
                2 => self.draw_timezone(&l, &pal),
                3 => self.draw_appearance(&l, &pal),
                4 => self.draw_account(&l, &pal),
                _ => self.draw_ready(&l, &pal),
            }

            if !self.error.is_empty() {
                self.draw_error_line(&l, &pal);
            }

            // Bottom action bar with hairline separator.
            self.screen.canvas.fill_alpha(Rect::new(l.card.x + 1, l.footer_line_y, l.card.w - 2, 1), pal.hairline, pal.hairline_a);
            self.draw_footer(&l, &pal);
        }
    }

    fn draw_step_icon(&mut self, cx: i32, cy: i32, size: u32, pal: &Palette, t: f32) {
        let dir = self.anim_dir as f32;
        if t < 0.999 && self.prev_step != self.step {
            let old = StepIcon::from_step(self.prev_step);
            if let Some(sp) = self.art.step_icon(old, size, pal.accent, pal.dark) {
                let dx = (-t * 14.0 * dir).round() as i32;
                let op = ((1.0 - t) * 255.0).clamp(0.0, 255.0) as u8;
                self.screen.canvas.blit_sprite_opacity(cx - size as i32 / 2 + dx, cy - size as i32 / 2, sp, op);
            }
        }
        let cur = StepIcon::from_step(self.step);
        if let Some(sp) = self.art.step_icon(cur, size, pal.accent, pal.dark) {
            if t < 0.999 && self.prev_step != self.step {
                let dx = ((1.0 - t) * 14.0 * dir).round() as i32;
                let op = (t * 255.0).clamp(0.0, 255.0) as u8;
                self.screen.canvas.blit_sprite_opacity(cx - size as i32 / 2 + dx, cy - size as i32 / 2, sp, op);
            } else {
                self.screen.canvas.blit_sprite(cx - size as i32 / 2, cy - size as i32 / 2, sp);
            }
        }
    }

    fn draw_welcome(&mut self, l: &Layout, pal: &Palette, t: f32, slide_y: i32) {
        let cx = l.card.x + l.card.w / 2;
        let icon_y = l.card.y + l.card.h / 2 - 92;
        self.draw_step_icon(cx, icon_y, 72, pal, t);

        let title = self.tr("欢迎使用 SpaceOS 9", "Welcome to SpaceOS 9");
        let sub = self.tr("几步完成基本设置，即可进入桌面。", "A few quick steps and your desktop will be ready.");
        self.screen.text.draw_centered(&mut self.screen.canvas, title, cx as f32, (icon_y + 68 + slide_y) as f32, 30.0, pal.text, Face::Bold);
        self.screen.text.draw_centered(&mut self.screen.canvas, sub, cx as f32, (icon_y + 98 + slide_y) as f32, 13.0, pal.text_sec, Face::Ui);

        // Clean segmented language selector.
        let seg = Rect::new(l.welcome_langs[0].x - 3, l.welcome_langs[0].y - 3, l.welcome_langs[1].right() - l.welcome_langs[0].x + 6, l.welcome_langs[0].h + 6);
        self.screen.canvas.rounded_rect(seg, 9, pal.group_bg, 1.0);
        self.screen.canvas.rounded_border(seg, 9, pal.group_border, pal.group_border_a, 1);
        for (i, &r) in l.welcome_langs.iter().enumerate() {
            let active = if i == 0 { !self.is_en() } else { self.is_en() };
            let hovered = self.hover == Focus::WelcomeLang(i);
            if active {
                self.screen.canvas.rounded_rect(r, 7, pal.card, 1.0);
                self.screen.canvas.rounded_border(r, 7, pal.card_border, pal.card_border_a, 1);
            } else if hovered {
                self.screen.canvas.rounded_rect(r, 7, pal.hover, pal.hover_a);
            }
            let lbl = if i == 0 { "简体中文" } else { "English" };
            self.screen.text.draw_centered(
                &mut self.screen.canvas,
                lbl,
                (r.x + r.w / 2) as f32,
                (r.y + r.h / 2 + 4) as f32,
                11.5,
                if active { pal.text } else { pal.text_sec },
                if active { Face::Bold } else { Face::Ui },
            );
        }

        let btn_lbl = self.tr("继续", "Continue");
        self.draw_primary_btn(l.next, btn_lbl, self.hover == Focus::Next || self.focus == Focus::Next, pal);
    }

    fn draw_locale_keyboard(&mut self, l: &Layout, pal: &Palette) {
        let lbl_lang = self.tr("系统语言", "Language");
        let lbl_kb = self.tr("键盘布局", "Keyboard Layout");
        let lang_box = Rect::new(
            l.lang_rows[0].x,
            l.lang_rows[0].y,
            l.lang_rows[0].w,
            l.lang_rows.last().unwrap().bottom() - l.lang_rows[0].y,
        );
        let kb_box = Rect::new(
            l.kb_rows[0].x,
            l.kb_rows[0].y,
            l.kb_rows[0].w,
            l.kb_rows.last().unwrap().bottom() - l.kb_rows[0].y,
        );

        self.screen.text.draw(&mut self.screen.canvas, lbl_lang, (lang_box.x + 4) as f32, (lang_box.y - 8) as f32, 10.5, pal.text_muted, Face::Bold);
        self.screen.text.draw(&mut self.screen.canvas, lbl_kb, (kb_box.x + 4) as f32, (kb_box.y - 8) as f32, 10.5, pal.text_muted, Face::Bold);

        self.draw_boxed_group(lang_box, pal);
        for (i, &r) in l.lang_rows.iter().enumerate() {
            let entry = &LANGUAGES[i];
            let active = self.language == entry.code;
            let hovered = self.hover == Focus::Language(i) || self.focus == Focus::Language(i);
            self.draw_group_row_bg(r, i, l.lang_rows.len(), active, hovered, pal);
            self.screen.text.draw(&mut self.screen.canvas, entry.native, (r.x + 14) as f32, (r.y + r.h / 2 + 4) as f32, 12.0, pal.text, if active { Face::Bold } else { Face::Ui });
            if active {
                self.draw_check(r.right() - 24, r.y + (r.h - 14) / 2, pal.accent);
            } else {
                self.screen.text.draw_right(&mut self.screen.canvas, entry.tag, (r.right() - 14) as f32, (r.y + r.h / 2 + 4) as f32, 10.0, pal.text_muted, Face::Mono);
            }
            if i + 1 < l.lang_rows.len() {
                self.draw_hairline(r.x + 14, r.bottom(), r.w - 28, pal);
            }
        }

        self.draw_boxed_group(kb_box, pal);
        for (i, &r) in l.kb_rows.iter().enumerate() {
            let entry = &KEYBOARDS[i];
            let active = self.keyboard == entry.code;
            let hovered = self.hover == Focus::Keyboard(i) || self.focus == Focus::Keyboard(i);
            self.draw_group_row_bg(r, i, l.kb_rows.len(), active, hovered, pal);
            let name = if self.is_en() { entry.label_en } else { entry.label_zh };
            self.screen.text.draw(&mut self.screen.canvas, name, (r.x + 14) as f32, (r.y + r.h / 2 + 4) as f32, 12.0, pal.text, if active { Face::Bold } else { Face::Ui });
            if active {
                self.draw_check(r.right() - 24, r.y + (r.h - 14) / 2, pal.accent);
            } else {
                self.screen.text.draw_right(&mut self.screen.canvas, entry.badge, (r.right() - 14) as f32, (r.y + r.h / 2 + 4) as f32, 10.0, pal.text_muted, Face::Mono);
            }
            if i + 1 < l.kb_rows.len() {
                self.draw_hairline(r.x + 14, r.bottom(), r.w - 28, pal);
            }
        }
    }

    fn draw_timezone(&mut self, l: &Layout, pal: &Palette) {
        // Edge-to-edge flat neutral world map matching 360:129 aspect (zero letterboxing).
        if let Some(sp) = self.art.world_map(l.tz_map.w.max(1) as u32, l.tz_map.h.max(1) as u32, pal.dark) {
            let mut masked = sp.clone();
            apply_rounded_mask(&mut masked, 10.0);
            self.screen.canvas.blit_sprite(l.tz_map.x, l.tz_map.y, &masked);
        }
        self.screen.canvas.rounded_border(l.tz_map, 10, pal.group_border, pal.group_border_a, 1);

        let hovered_pin = match self.hover {
            Focus::TzPin(i) => Some(i),
            _ => None,
        };
        for (i, entry) in TIMEZONES.iter().enumerate() {
            let (px, py) = l.tz_pins[i];
            let selected = entry.zone == self.timezone;
            let hovered = hovered_pin == Some(i);
            if selected {
                self.screen.canvas.ring(px as f32, py as f32, 7.5, 1.5, pal.accent, 0.90);
                self.screen.canvas.circle(px as f32, py as f32, 4.0, pal.accent, 1.0);
                self.screen.canvas.circle(px as f32, py as f32, 1.7, 0xffffff, 1.0);
            } else if hovered {
                self.screen.canvas.circle(px as f32, py as f32, 3.8, pal.text, 0.85);
            } else {
                self.screen.canvas.circle(px as f32, py as f32, 2.2, if pal.dark { 0x9ca3af } else { 0x64748b }, 0.72);
            }
        }

        // Single clean Boxed List combining search input + 3 visible city rows.
        let list_box = Rect::new(
            l.tz_search.x,
            l.tz_search.y,
            l.tz_search.w,
            l.tz_rows.last().unwrap().bottom() - l.tz_search.y,
        );
        self.draw_boxed_group(list_box, pal);

        let sv = self.tz_search.clone();
        let sp = if self.focus == Focus::TzSearch { self.ime_preedit.clone() } else { String::new() };
        let sph = self.tr("搜索城市或时区（如 Shanghai、Tokyo、UTC）", "Search city or zone…").to_string();
        let caret = self.draw_inline_input(
            l.tz_search,
            &sv,
            &sp,
            &sph,
            self.focus == Focus::TzSearch,
            Some(UiGlyph::Search),
            None,
            None,
            pal,
        );
        self.sync_ime_focus();
        if self.ime_focus_sent && self.focus == Focus::TzSearch {
            let spot = (caret.x, caret.y, caret.h.max(1));
            if self.ime_spot != Some(spot) {
                self.ime_spot = Some(spot);
                self.ime.set_spot(spot.0, spot.1, spot.2);
            }
        }
        self.draw_hairline(list_box.x, l.tz_search.bottom(), list_box.w, pal);

        let filtered = self.filtered_timezones();
        let max_scroll = filtered.len().saturating_sub(TZ_VISIBLE_ROWS);
        if self.tz_scroll > max_scroll {
            self.tz_scroll = max_scroll;
        }
        if filtered.is_empty() {
            let msg = self.tr("未找到匹配的时区", "No matching time zone");
            self.screen.text.draw_centered(
                &mut self.screen.canvas,
                msg,
                (list_box.x + list_box.w / 2) as f32,
                (l.tz_search.bottom() + 56) as f32,
                11.5,
                pal.text_muted,
                Face::Ui,
            );
            return;
        }

        for (vis, &r) in l.tz_rows.iter().enumerate() {
            let Some(&(_, entry)) = filtered.get(self.tz_scroll + vis) else {
                break;
            };
            let active = entry.zone == self.timezone;
            let hovered = self.hover == Focus::TzRow(vis);
            if active {
                self.screen.canvas.fill_alpha(r.inset(1), pal.accent, pal.accent_soft_a);
            } else if hovered {
                self.screen.canvas.fill_alpha(r.inset(1), pal.hover, pal.hover_a);
            }
            let (lt, off) = zone_time_and_offset(entry.zone, self.unix_now);
            let city = if self.is_en() { entry.city_en } else { entry.city_zh };
            let reg = if self.is_en() { entry.region_en } else { entry.region_zh };
            self.screen.text.draw(&mut self.screen.canvas, city, (r.x + 14) as f32, (r.y + r.h / 2 + 4) as f32, 12.0, pal.text, if active { Face::Bold } else { Face::Ui });
            self.screen.text.draw(&mut self.screen.canvas, reg, (r.x + 132) as f32, (r.y + r.h / 2 + 4) as f32, 10.5, pal.text_muted, Face::Ui);
            let tm = format!("{:02}:{:02}  {off}", lt.hour, lt.minute);
            self.screen.text.draw_right(
                &mut self.screen.canvas,
                &tm,
                (r.right() - if active { 38 } else { 18 }) as f32,
                (r.y + r.h / 2 + 4) as f32,
                10.5,
                if active { pal.accent } else { pal.text_sec },
                Face::Mono,
            );
            if active {
                self.draw_check(r.right() - 28, r.y + (r.h - 14) / 2, pal.accent);
            }
            if vis + 1 < TZ_VISIBLE_ROWS && self.tz_scroll + vis + 1 < filtered.len() {
                self.draw_hairline(r.x + 14, r.bottom(), r.w - 28, pal);
            }
        }

        // Subtle scrollbar thumb inside right edge when list overflows.
        if filtered.len() > TZ_VISIBLE_ROWS {
            let ty = l.tz_rows[0].y + 4;
            let th = (l.tz_rows.last().unwrap().bottom() - ty - 4).max(16);
            let tx = list_box.right() - 7;
            let thumb_h = ((th as f32 * TZ_VISIBLE_ROWS as f32 / filtered.len() as f32).round() as i32).clamp(18, th);
            let thumb_y = ty + (((th - thumb_h) as f32 * self.tz_scroll as f32) / max_scroll.max(1) as f32).round() as i32;
            self.screen.canvas.rounded_rect(Rect::new(tx, thumb_y, 3, thumb_h), 2, pal.text_muted, 0.38);
        }
    }

    fn draw_appearance(&mut self, l: &Layout, pal: &Palette) {
        self.draw_mode_tile(l.mode_light, false, self.selected_mode == ThemeMode::Light, self.hover == Focus::ModeLight || self.focus == Focus::ModeLight, pal);
        self.draw_mode_tile(l.mode_dark, true, self.selected_mode == ThemeMode::Dark, self.hover == Focus::ModeDark || self.focus == Focus::ModeDark, pal);

        let style_lbl = self.tr("桌面风格", "Desktop Style");
        let tbox = Rect::new(
            l.theme_rows[0].x,
            l.theme_rows[0].y,
            l.theme_rows[0].w,
            l.theme_rows.last().unwrap().bottom() - l.theme_rows[0].y,
        );
        self.screen.text.draw(&mut self.screen.canvas, style_lbl, (tbox.x + 4) as f32, (tbox.y - 8) as f32, 10.5, pal.text_muted, Face::Bold);
        self.draw_boxed_group(tbox, pal);

        for i in 0..l.theme_rows.len() {
            let r = l.theme_rows[i];
            let opt = self.themes[i].clone();
            let active = self.selected_theme_id == opt.id;
            let hovered = self.hover == Focus::ThemeRow(i) || self.focus == Focus::ThemeRow(i);
            self.draw_group_row_bg(r, i, l.theme_rows.len(), active, hovered, pal);

            // Crisp miniature style swatch reflecting active light/dark mode.
            let sw = Rect::new(r.x + 14, r.y + (r.h - 38) / 2, 60, 38);
            self.draw_style_swatch(sw, opt.id == "vortexglass" || opt.style == ThemeStyle::VortexGlass, pal.dark, opt.accent, pal);

            let name = if self.is_en() { &opt.name_en } else { &opt.name_zh };
            let sub = if self.is_en() { &opt.sub_en } else { &opt.sub_zh };
            self.screen.text.draw(&mut self.screen.canvas, name, (sw.right() + 14) as f32, (r.y + 24) as f32, 12.5, pal.text, Face::Bold);
            self.screen.text.draw(&mut self.screen.canvas, sub, (sw.right() + 14) as f32, (r.y + 42) as f32, 10.5, pal.text_muted, Face::Ui);
            if active {
                self.draw_check(r.right() - 28, r.y + (r.h - 14) / 2, pal.accent);
            }
            if i + 1 < l.theme_rows.len() {
                self.draw_hairline(r.x + 14, r.bottom(), r.w - 28, pal);
            }
        }
    }

    fn draw_mode_tile(&mut self, rect: Rect, dark_preview: bool, active: bool, hovered: bool, pal: &Palette) {
        let preview = Rect::new(rect.x, rect.y, rect.w, rect.h - 28);
        let bg = if dark_preview { 0x1e2028 } else { 0xe9edf3 };
        let win = if dark_preview { 0x2d303b } else { 0xffffff };
        let bar = if dark_preview { 0x14151b } else { 0xf4f6f9 };
        let ln1 = if dark_preview { 0x4f5565 } else { 0xcbd2dd };
        let ln2 = if dark_preview { 0x3b404e } else { 0xe2e6ee };

        let mut buf = Canvas::new(preview.w.max(1) as usize, preview.h.max(1) as usize, bg);
        let w = Rect::new(26, 16, preview.w - 52, preview.h - 32);
        buf.rounded_rect(w, 6, win, 1.0);
        buf.rounded_border(w, 6, if dark_preview { 0xffffff } else { 0x000000 }, 0.08, 1);
        buf.rounded_rect_corners(Rect::new(w.x, w.y, w.w, 12), [6, 6, 0, 0], bar, 1.0);
        buf.circle((w.x + 9) as f32, (w.y + 6) as f32, 2.2, 0xf43f5e, 0.9);
        buf.circle((w.x + 16) as f32, (w.y + 6) as f32, 2.2, 0xfbbf24, 0.9);
        buf.circle((w.x + 23) as f32, (w.y + 6) as f32, 2.2, 0x22c55e, 0.9);
        buf.rounded_rect(Rect::new(w.x + 10, w.y + 22, 42, 5), 2, pal.accent, 0.95);
        buf.rounded_rect(Rect::new(w.x + 10, w.y + 33, (w.w - 28).max(20), 4), 2, ln1, 1.0);
        buf.rounded_rect(Rect::new(w.x + 10, w.y + 42, (w.w - 52).max(16), 4), 2, ln2, 1.0);
        buf.fill(Rect::new(0, preview.h - 10, preview.w, 10), bar);

        let rgba: Vec<u8> = buf
            .pixels()
            .iter()
            .flat_map(|&px| [((px >> 16) & 0xff) as u8, ((px >> 8) & 0xff) as u8, (px & 0xff) as u8, 255])
            .collect();
        let mut sp = Sprite::from_rgba_premul(preview.w as u32, preview.h as u32, &rgba);
        apply_rounded_mask(&mut sp, 10.0);
        self.screen.canvas.blit_sprite(preview.x, preview.y, &sp);

        if active {
            self.screen.canvas.rounded_border(preview, 10, pal.accent, 1.0, 2);
        } else if hovered {
            self.screen.canvas.rounded_border(preview, 10, pal.text_muted, 0.6, 1);
        } else {
            self.screen.canvas.rounded_border(preview, 10, pal.group_border, pal.group_border_a * 1.4, 1);
        }

        let lbl = if dark_preview { self.tr("深色", "Dark") } else { self.tr("浅色", "Light") };
        self.screen.text.draw_centered(
            &mut self.screen.canvas,
            lbl,
            (rect.x + rect.w / 2) as f32,
            (preview.bottom() + 20) as f32,
            12.0,
            if active { pal.accent } else { pal.text_sec },
            if active { Face::Bold } else { Face::Ui },
        );
    }

    fn draw_style_swatch(&mut self, sw: Rect, is_glass: bool, dark: bool, accent: u32, pal: &Palette) {
        let bg = if dark { 0x1d2028 } else { 0xe4e9f2 };
        let win = if dark { 0x2f3441 } else { 0xffffff };
        let bar = if dark { 0x12141a } else { 0xf8fafc };
        let line = if dark { 0x4b5563 } else { 0xcbd5e1 };
        self.screen.canvas.rounded_rect(sw, 6, bg, 1.0);
        let r = if is_glass { 5 } else { 1 };
        let w = Rect::new(sw.x + 9, sw.y + 6, sw.w - 18, sw.h - 17);
        self.screen.canvas.rounded_rect(w, r, win, 1.0);
        self.screen.canvas.rounded_rect(Rect::new(w.x + 5, w.y + 5, 16, 3), 1, accent, 0.95);
        self.screen.canvas.rounded_rect(Rect::new(w.x + 5, w.y + 11, w.w - 14, 2), 1, line, 0.9);
        if is_glass {
            // Detached floating pill dock with tiny app dots.
            let dock = Rect::new(sw.x + 15, sw.bottom() - 8, sw.w - 30, 5);
            self.screen.canvas.rounded_rect(dock, 3, bar, 0.96);
            self.screen.canvas.rounded_border(dock, 3, if dark { 0xffffff } else { 0x000000 }, 0.14, 1);
            for d in 0..3 {
                self.screen.canvas.circle((dock.x + 8 + d * 7) as f32, (dock.y + 2) as f32 + 0.5, 1.3, if d == 0 { accent } else { line }, 1.0);
            }
        } else {
            // Full-width crisp taskbar anchored edge-to-edge on bottom.
            let tb = Rect::new(sw.x + 1, sw.bottom() - 8, sw.w - 2, 7);
            self.screen.canvas.rounded_rect_corners(tb, [0, 0, 5, 5], bar, 1.0);
            self.screen.canvas.fill(Rect::new(tb.x + 4, tb.y + 2, 10, 3), accent);
            self.screen.canvas.fill(Rect::new(tb.x + 17, tb.y + 2, 8, 3), line);
            self.screen.canvas.fill(Rect::new(tb.right() - 12, tb.y + 2, 8, 3), line);
        }
        self.screen.canvas.rounded_border(sw, 6, pal.group_border, pal.group_border_a * 1.4, 1);
    }

    fn draw_account(&mut self, l: &Layout, pal: &Palette) {
        let form_box = Rect::new(
            l.full_name.x,
            l.full_name.y,
            l.full_name.w,
            l.hostname.bottom() - l.full_name.y,
        );
        self.draw_boxed_group(form_box, pal);

        let lbl_w = 104;
        let rows: [(Rect, &str, Focus); 5] = [
            (l.full_name, self.tr("显示名称", "Full Name"), Focus::FullName),
            (l.username, self.tr("用户名", "Username"), Focus::Username),
            (l.password, self.tr("密码", "Password"), Focus::Password),
            (l.confirm, self.tr("确认密码", "Verify"), Focus::Confirm),
            (l.hostname, self.tr("计算机名", "Computer"), Focus::Hostname),
        ];

        let pw_masked = if self.show_password { self.password.clone() } else { "•".repeat(self.password.chars().count()) };
        let cf_masked = if self.show_password { self.confirm.clone() } else { "•".repeat(self.confirm.chars().count()) };
        let un_ok = !self.username.is_empty() && is_valid_user_name(&self.username);
        let host_ok = !self.hostname.trim().is_empty() && self.validate_hostname().is_ok();

        for (i, &(row, label, fk)) in rows.iter().enumerate() {
            let focused = self.focus == fk;
            if focused {
                self.screen.canvas.fill_alpha(row.inset(1), pal.accent, if pal.dark { 0.10 } else { 0.05 });
            }
            self.screen.text.draw(&mut self.screen.canvas, label, (row.x + 16) as f32, (row.y + row.h / 2 + 4) as f32, 11.5, pal.text_sec, Face::Bold);

            let input_rect = Rect::new(row.x + lbl_w, row.y, row.w - lbl_w, row.h);
            match fk {
                Focus::FullName => {
                    let v = self.full_name.clone();
                    let p = if focused { self.ime_preedit.clone() } else { String::new() };
                    let ph = self.tr("例如：林知夏", "Alex Chen").to_string();
                    let st = (!self.full_name.trim().is_empty()).then_some((UiGlyph::Check, pal.ok));
                    let caret = self.draw_inline_input(input_rect, &v, &p, &ph, focused, None, st, None, pal);
                    self.sync_ime_focus();
                    if self.ime_focus_sent && focused {
                        let spot = (caret.x, caret.y, caret.h.max(1));
                        if self.ime_spot != Some(spot) {
                            self.ime_spot = Some(spot);
                            self.ime.set_spot(spot.0, spot.1, spot.2);
                        }
                    }
                }
                Focus::Username => {
                    let v = self.username.clone();
                    let ph = self.tr("小写字母、数字、_ 或 -", "lowercase, digits, _ or -").to_string();
                    let st = (!self.username.is_empty()).then_some(if un_ok { (UiGlyph::Check, pal.ok) } else { (UiGlyph::Alert, pal.err) });
                    self.draw_inline_input(input_rect, &v, "", &ph, focused, None, st, None, pal);
                }
                Focus::Password => {
                    let ph = self.tr("可留空，建议 8 位以上", "Optional (8+ chars recommended)").to_string();
                    let eye = if self.show_password { UiGlyph::EyeOff } else { UiGlyph::Eye };
                    let hov = self.hover == Focus::ShowPassword || self.focus == Focus::ShowPassword;
                    self.draw_inline_input(input_rect, &pw_masked, "", &ph, focused, None, None, Some((eye, hov)), pal);
                }
                Focus::Confirm => {
                    let ph = self.tr("再次输入密码", "Re-enter password").to_string();
                    let st = (!self.confirm.is_empty()).then_some(if self.confirm == self.password { (UiGlyph::Check, pal.ok) } else { (UiGlyph::Alert, pal.err) });
                    self.draw_inline_input(input_rect, &cf_masked, "", &ph, focused, None, st, None, pal);
                }
                _ => {
                    let v = self.hostname.clone();
                    let ph = self.tr("spaceos", "spaceos").to_string();
                    let st = (!self.hostname.trim().is_empty()).then_some(if host_ok { (UiGlyph::Check, pal.ok) } else { (UiGlyph::Alert, pal.err) });
                    self.draw_inline_input(input_rect, &v, "", &ph, focused, None, st, None, pal);
                }
            }
            if i + 1 < rows.len() {
                self.draw_hairline(row.x + 16, row.bottom(), row.w - 32, pal);
            }
        }

        // Thin password strength meter right beneath the grouped form.
        let (score, s_zh, s_en) = if self.password.is_empty() {
            (0, "账户默认加入管理员组，无远程遥测。", "Admin account · Local only, zero telemetry.")
        } else {
            match validate_password(&self.password, &self.username, &self.full_name) {
                Ok(s) => (
                    s.max(1),
                    password_strength_label(s),
                    match s {
                        0 => "Weak password",
                        1 => "Fair password",
                        2 => "Good password",
                        _ => "Strong password",
                    },
                ),
                Err(_) => (1, "密码强度较弱", "Weak password"),
            }
        };
        let bar_y = form_box.bottom() + 12;
        let sc = match score {
            1 => pal.err,
            2 => pal.warn,
            3 => mix(pal.warn, pal.ok, 0.6),
            _ => pal.ok,
        };
        if score > 0 {
            let gap = 5;
            let sw = (form_box.w - gap * 3) / 4;
            for i in 0..4 {
                self.screen.canvas.rounded_rect(
                    Rect::new(form_box.x + i * (sw + gap), bar_y, sw, 3),
                    2,
                    if i < score as i32 { sc } else { pal.dot_idle },
                    1.0,
                );
            }
        }
        let note = self.tr(s_zh, s_en);
        let note_col = if score == 0 { pal.text_muted } else { sc };
        self.screen.text.draw(&mut self.screen.canvas, note, (form_box.x + 2) as f32, (bar_y + if score > 0 { 18 } else { 12 }) as f32, 10.5, note_col, Face::Ui);
        if self.caps_lock {
            let cap = self.tr("大写锁定已开启", "Caps Lock is on");
            self.screen.text.draw_right(&mut self.screen.canvas, cap, form_box.right() as f32, (bar_y + if score > 0 { 18 } else { 12 }) as f32, 10.5, pal.warn, Face::Bold);
        }

        // Single clean auto-login row.
        self.draw_boxed_group(l.auto_login, pal);
        if self.hover == Focus::AutoLogin || self.focus == Focus::AutoLogin {
            self.screen.canvas.rounded_rect(l.auto_login.inset(1), 9, pal.hover, pal.hover_a);
        }
        let auto_lbl = self.tr("启动后自动登录此账户", "Sign in automatically on startup");
        self.screen.text.draw(&mut self.screen.canvas, auto_lbl, (l.auto_login.x + 16) as f32, (l.auto_login.y + l.auto_login.h / 2 + 4) as f32, 11.5, pal.text, Face::Ui);
        self.draw_toggle(Rect::new(l.auto_login.right() - 52, l.auto_login.y + (l.auto_login.h - 22) / 2, 38, 22), self.auto_login, pal);
    }

    fn draw_ready(&mut self, l: &Layout, pal: &Palette) {
        let sbox = Rect::new(
            l.summary_rows[0].1.x,
            l.summary_rows[0].1.y,
            l.summary_rows[0].1.w,
            l.summary_rows.last().unwrap().1.bottom() - l.summary_rows[0].1.y,
        );
        self.draw_boxed_group(sbox, pal);

        let lang = find_language(&self.language);
        let kb = find_keyboard(&self.keyboard);
        let tz = find_timezone(&self.timezone);
        let (_, off) = zone_time_and_offset(tz.zone, self.unix_now);
        let theme_name = self
            .themes
            .iter()
            .find(|t| t.id == self.selected_theme_id)
            .map(|t| if self.is_en() { t.name_en.as_str() } else { t.name_zh.as_str() })
            .unwrap_or("VortexGlass");
        let mode_lbl = if self.selected_mode == ThemeMode::Dark { self.tr("深色", "Dark") } else { self.tr("浅色", "Light") };
        let login_suffix = if self.auto_login { self.tr(" · 自动登录", " · Auto sign-in") } else { "" };

        let rows: [(&str, String); 6] = [
            (self.tr("账户", "Account"), format!("{}  (@{})", self.full_name.trim(), self.username.trim())),
            (self.tr("语言", "Language"), lang.native.to_string()),
            (self.tr("键盘", "Keyboard"), format!("{} ({})", if self.is_en() { kb.label_en } else { kb.label_zh }, kb.badge)),
            (self.tr("时区", "Time Zone"), format!("{} ({off})", if self.is_en() { tz.city_en } else { tz.city_zh })),
            (self.tr("外观", "Appearance"), format!("{mode_lbl} · {theme_name}")),
            (self.tr("设备", "Computer"), format!("{}.local{login_suffix}", self.hostname.trim())),
        ];

        for (i, &(target, r)) in l.summary_rows.iter().enumerate() {
            let (label, value) = &rows[i];
            let hovered = self.hover == Focus::SummaryRow(target);
            if hovered {
                self.screen.canvas.fill_alpha(r.inset(1), pal.hover, pal.hover_a);
            }
            self.screen.text.draw(&mut self.screen.canvas, label, (r.x + 16) as f32, (r.y + r.h / 2 + 4) as f32, 11.5, pal.text_muted, Face::Ui);
            let shown = self.screen.text.truncate(value, (r.w - 150) as f32, 12.0, Face::Ui);
            if i == 0 {
                let vw = self.screen.text.measure(&shown, 12.0, Face::Ui) as i32;
                self.draw_mini_avatar(r.right() - 32 - vw - 18, r.y + r.h / 2, 10, pal);
            }
            self.screen.text.draw_right(&mut self.screen.canvas, &shown, (r.right() - 32) as f32, (r.y + r.h / 2 + 4) as f32, 12.0, pal.text, Face::Ui);
            if let Some(ch) = self.art.glyph(UiGlyph::ChevronRight, 13, pal.text_muted) {
                self.screen.canvas.blit_sprite(r.right() - 24, r.y + (r.h - 13) / 2, ch);
            }
            if i + 1 < l.summary_rows.len() {
                self.draw_hairline(r.x + 16, r.bottom(), r.w - 32, pal);
            }
        }
    }

    fn draw_footer(&mut self, l: &Layout, pal: &Palette) {
        let back_hov = self.hover == Focus::Back || self.focus == Focus::Back;
        self.screen.canvas.rounded_rect(l.back, 8, if back_hov { pal.btn_sec_hover } else { pal.btn_sec }, 1.0);
        self.screen.canvas.rounded_border(l.back, 8, pal.group_border, pal.group_border_a, 1);
        if let Some(g) = self.art.glyph(UiGlyph::ChevronLeft, 13, pal.text_sec) {
            self.screen.canvas.blit_sprite(l.back.x + 10, l.back.y + (l.back.h - 13) / 2, g);
        }
        let back_lbl = self.tr("上一步", "Back");
        self.screen.text.draw_centered(&mut self.screen.canvas, back_lbl, (l.back.x + l.back.w / 2 + 5) as f32, (l.back.y + l.back.h / 2 + 4) as f32, 11.5, pal.text, Face::Bold);

        for (i, &dot) in l.dots.iter().enumerate() {
            let s = i + 1;
            let active = s == self.step;
            let done = s < self.step;
            self.screen.canvas.rounded_rect(
                dot,
                dot.h / 2,
                if active { pal.accent } else if done { mix(pal.accent, pal.dot_idle, 0.45) } else { pal.dot_idle },
                1.0,
            );
        }

        let lbl = if self.waiting {
            self.tr("正在保存…", "Saving…")
        } else if self.step == TOTAL_STEPS - 1 {
            self.tr("开始使用", "Start")
        } else {
            self.tr("继续", "Continue")
        };
        self.draw_primary_btn(l.next, lbl, self.hover == Focus::Next || self.focus == Focus::Next, pal);
    }

    fn draw_primary_btn(&mut self, rect: Rect, label: &str, hovered: bool, pal: &Palette) {
        let color = if hovered { mix(pal.accent, 0xffffff, 0.12) } else { pal.accent };
        self.screen.canvas.rounded_rect(rect, 8, color, 1.0);
        self.screen.text.draw_centered(&mut self.screen.canvas, label, (rect.x + rect.w / 2) as f32, (rect.y + rect.h / 2 + 4) as f32, 12.0, 0xffffff, Face::Bold);
    }

    fn draw_boxed_group(&mut self, rect: Rect, pal: &Palette) {
        self.screen.canvas.rounded_rect(rect, 10, pal.group_bg, 1.0);
        self.screen.canvas.rounded_border(rect, 10, pal.group_border, pal.group_border_a, 1);
    }

    fn draw_group_row_bg(&mut self, rect: Rect, idx: usize, len: usize, active: bool, hovered: bool, pal: &Palette) {
        if !active && !hovered {
            return;
        }
        let radii = [
            if idx == 0 { 9 } else { 0 },
            if idx == 0 { 9 } else { 0 },
            if idx + 1 == len { 9 } else { 0 },
            if idx + 1 == len { 9 } else { 0 },
        ];
        if active {
            self.screen.canvas.rounded_rect_corners(rect.inset(1), radii, pal.accent, pal.accent_soft_a);
        } else {
            self.screen.canvas.rounded_rect_corners(rect.inset(1), radii, pal.hover, pal.hover_a);
        }
    }

    fn draw_hairline(&mut self, x: i32, y: i32, w: i32, pal: &Palette) {
        self.screen.canvas.fill_alpha(Rect::new(x, y, w.max(0), 1), pal.hairline, pal.hairline_a);
    }

    fn draw_check(&mut self, x: i32, y: i32, color: u32) {
        if let Some(g) = self.art.glyph(UiGlyph::Check, 14, color) {
            self.screen.canvas.blit_sprite(x, y, g);
        }
    }

    fn draw_toggle(&mut self, rect: Rect, on: bool, pal: &Palette) {
        self.screen.canvas.rounded_rect(rect, rect.h / 2, if on { pal.accent } else { pal.dot_idle }, 1.0);
        let r = rect.h as f32 * 0.5 - 2.5;
        let cx = if on { rect.right() as f32 - rect.h as f32 * 0.5 } else { rect.x as f32 + rect.h as f32 * 0.5 };
        self.screen.canvas.circle(cx, rect.y as f32 + rect.h as f32 * 0.5, r, 0xffffff, 1.0);
    }

    fn draw_mini_avatar(&mut self, cx: i32, cy: i32, radius: i32, pal: &Palette) {
        let seed = if self.full_name.trim().is_empty() { self.username.trim() } else { self.full_name.trim() };
        let col = avatar_color(seed, &self.screen.theme);
        self.screen.canvas.circle(cx as f32, cy as f32, radius as f32, col, 1.0);
        self.screen.canvas.ring(cx as f32, cy as f32, radius as f32, 1.0, pal.card, 0.55);
        let ch = user_initial(&self.full_name, &self.username);
        self.screen.text.draw_centered(&mut self.screen.canvas, &ch, cx as f32, (cy + radius / 3) as f32, radius as f32 * 0.92, 0xffffff, Face::Bold);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_inline_input(
        &mut self,
        rect: Rect,
        value: &str,
        preedit: &str,
        placeholder: &str,
        focused: bool,
        left_icon: Option<UiGlyph>,
        right_status: Option<(UiGlyph, u32)>,
        right_btn: Option<(UiGlyph, bool)>,
        pal: &Palette,
    ) -> Rect {
        let left_pad = if let Some(kind) = left_icon {
            if let Some(g) = self.art.glyph(kind, 14, pal.text_muted) {
                self.screen.canvas.blit_sprite(rect.x + 14, rect.y + (rect.h - 14) / 2, g);
            }
            36
        } else {
            8
        };
        let mut right_pad = 14;
        if let Some((kind, hov)) = right_btn {
            let b = Rect::new(rect.right() - 34, rect.y + (rect.h - 24) / 2, 24, 24);
            if hov {
                self.screen.canvas.rounded_rect(b, 6, pal.hover, pal.hover_a * 2.0);
            }
            if let Some(g) = self.art.glyph(kind, 15, if hov { pal.text } else { pal.text_sec }) {
                self.screen.canvas.blit_sprite(b.x + 4, b.y + 4, g);
            }
            right_pad = 40;
        } else if let Some((kind, col)) = right_status {
            if let Some(g) = self.art.glyph(kind, 14, col) {
                self.screen.canvas.blit_sprite(rect.right() - 28, rect.y + (rect.h - 14) / 2, g);
            }
            right_pad = 36;
        }

        let inner_w = (rect.w - left_pad - right_pad).max(16) as f32;
        let tx = rect.x + left_pad;
        let base_y = (rect.y + rect.h / 2 + 4) as f32;
        let combined = format!("{value}{preedit}");
        let clip = Rect::new(tx - 2, rect.y + 2, (rect.w - left_pad - right_pad + 4).max(1), rect.h - 4);
        let mut caret_x = tx;
        if combined.is_empty() {
            let ph = self.screen.text.truncate(placeholder, inner_w, 11.5, Face::Ui);
            self.screen.canvas.with_clip(clip, |c| {
                self.screen.text.draw(c, &ph, tx as f32, base_y, 11.5, pal.text_muted, Face::Ui);
            });
        } else {
            let full_w = self.screen.text.measure(&combined, 12.0, Face::Ui);
            let scroll = if full_w > inner_w { full_w - inner_w } else { 0.0 };
            let dx = tx as f32 - scroll;
            let pre_x = dx + self.screen.text.measure(value, 12.0, Face::Ui);
            let end_x = dx + full_w;
            self.screen.canvas.with_clip(clip, |c| {
                self.screen.text.draw(c, value, dx, base_y, 12.0, pal.text, Face::Ui);
                if !preedit.is_empty() {
                    let pw = self.screen.text.measure(preedit, 12.0, Face::Ui);
                    self.screen.text.draw(c, preedit, pre_x, base_y, 12.0, pal.accent, Face::Ui);
                    c.fill(Rect::new(pre_x as i32, (base_y + 2.0) as i32, pw.max(2.0) as i32, 1), pal.accent);
                }
                if focused {
                    c.fill(Rect::new(end_x as i32 + 1, rect.y + 10, 1, rect.h - 20), pal.accent);
                }
            });
            caret_x = end_x as i32;
        }
        Rect::new(caret_x, rect.y + 6, 1, rect.h - 12)
    }

    fn draw_error_line(&mut self, l: &Layout, pal: &Palette) {
        let msg = self.screen.text.truncate(&self.error, (l.col_w - 24) as f32, 11.0, Face::Ui);
        let cx = l.card.x + l.card.w / 2;
        self.screen.text.draw_centered(&mut self.screen.canvas, &msg, cx as f32, (l.footer_line_y - 12) as f32, 11.0, pal.err, Face::Ui);
    }
}

struct Layout {
    card: Rect,
    col_w: i32,
    footer_line_y: i32,
    back: Rect,
    next: Rect,
    dots: Vec<Rect>,
    welcome_langs: [Rect; 2],
    lang_rows: Vec<Rect>,
    kb_rows: Vec<Rect>,
    tz_map: Rect,
    tz_pins: Vec<(i32, i32)>,
    tz_search: Rect,
    tz_rows: Vec<Rect>,
    mode_light: Rect,
    mode_dark: Rect,
    theme_rows: Vec<Rect>,
    full_name: Rect,
    username: Rect,
    password: Rect,
    confirm: Rect,
    hostname: Rect,
    show_pw: Rect,
    auto_login: Rect,
    summary_rows: Vec<(usize, Rect)>,
}

fn compute_layout(sw: i32, sh: i32, step: usize, theme_count: usize) -> Layout {
    let card_w = (sw - 120).clamp(660, 740).min((sw - 32).max(600));
    let card_h = (sh - 104).clamp(536, 610).min((sh - 64).max(480));
    let card = Rect::new((sw - card_w) / 2, ((sh - card_h) / 2 + 12).max(44), card_w, card_h);
    let col_w = (card.w - 112).min(612);
    let col_x = card.x + (card.w - col_w) / 2;
    let footer_line_y = card.bottom() - 60;

    let back = Rect::new(card.x + 28, footer_line_y + 13, 96, 34);
    // Step 0 Welcome: keep emblem, title, subtitle, switcher, and button tightly centered.
    let center_y = card.y + card.h / 2;
    let next = if step == 0 {
        Rect::new(card.x + card.w / 2 - 84, center_y + 82, 168, 38)
    } else {
        Rect::new(card.right() - 134, footer_line_y + 13, 106, 34)
    };

    let dot_count = TOTAL_STEPS - 1;
    let active_w = 18;
    let dot_w = 6;
    let gap = 7;
    let total_dw = (dot_count as i32 - 1) * (dot_w + gap) + active_w;
    let mut dx = card.x + (card.w - total_dw) / 2;
    let dy = footer_line_y + 27;
    let mut dots = Vec::with_capacity(dot_count);
    for i in 0..dot_count {
        let w = if i + 1 == step { active_w } else { dot_w };
        dots.push(Rect::new(dx, dy, w, 6));
        dx += w + gap;
    }

    let welcome_langs = [
        Rect::new(card.x + card.w / 2 - 96, center_y + 34, 94, 28),
        Rect::new(card.x + card.w / 2 + 2, center_y + 34, 94, 28),
    ];

    // Step 1: Two side-by-side Boxed Lists inside `col_w`.
    let c_gap = 18;
    let half_w = (col_w - c_gap) / 2;
    let row_h = 38;
    let list_y = card.y + 158;
    let lang_rows: Vec<Rect> = (0..LANGUAGES.len())
        .map(|i| Rect::new(col_x, list_y + i as i32 * row_h, half_w, row_h))
        .collect();
    let kb_rows: Vec<Rect> = (0..KEYBOARDS.len())
        .map(|i| Rect::new(col_x + half_w + c_gap, list_y + i as i32 * row_h, half_w, row_h))
        .collect();

    // Step 2: World map strictly matching `render_svg_xml` aspect-fit projection
    // so every city pin lands exactly on its SVG continent coordinate at any resolution.
    let map_h = ((col_w as f32 * MAP_HEIGHT / 360.0).round() as i32).clamp(160, 224);
    let tz_map = Rect::new(col_x, card.y + 140, col_w, map_h);
    let map_scale = (tz_map.w as f32 / 360.0).min(tz_map.h as f32 / MAP_HEIGHT);
    let map_ox = (tz_map.w as f32 - 360.0 * map_scale) * 0.5;
    let map_oy = (tz_map.h as f32 - MAP_HEIGHT * map_scale) * 0.5;
    let tz_pins = TIMEZONES
        .iter()
        .map(|e| {
            let sx = e.lon + 180.0;
            let sy = MAP_LAT_TOP - e.lat;
            (
                tz_map.x + (map_ox + sx * map_scale).round() as i32,
                tz_map.y + (map_oy + sy * map_scale).round() as i32,
            )
        })
        .collect();
    let tz_search = Rect::new(col_x, tz_map.bottom() + 14, col_w, 38);
    let tz_rows: Vec<Rect> = (0..TZ_VISIBLE_ROWS)
        .map(|i| Rect::new(col_x, tz_search.bottom() + i as i32 * 36, col_w, 36))
        .collect();

    // Step 3: Light / Dark preview tiles + desktop style Boxed List.
    let m_w = col_w.min(540);
    let m_x = card.x + (card.w - m_w) / 2;
    let t_gap = 20;
    let tw = (m_w - t_gap) / 2;
    let mode_light = Rect::new(m_x, card.y + 144, tw, 152);
    let mode_dark = Rect::new(m_x + tw + t_gap, card.y + 144, tw, 152);
    let theme_top = mode_light.bottom() + 34;
    let theme_rows: Vec<Rect> = (0..theme_count)
        .map(|i| Rect::new(m_x, theme_top + i as i32 * 56, m_w, 56))
        .collect();

    // Step 4: One clean grouped form Boxed List + auto-login toggle row.
    let f_w = col_w.min(520);
    let f_x = card.x + (card.w - f_w) / 2;
    let f_top = card.y + 146;
    let f_h = 44;
    let full_name = Rect::new(f_x, f_top, f_w, f_h);
    let username = Rect::new(f_x, f_top + f_h, f_w, f_h);
    let password = Rect::new(f_x, f_top + f_h * 2, f_w, f_h);
    let confirm = Rect::new(f_x, f_top + f_h * 3, f_w, f_h);
    let hostname = Rect::new(f_x, f_top + f_h * 4, f_w, f_h);
    let show_pw = Rect::new(password.right() - 36, password.y + 8, 28, 28);
    let auto_login = Rect::new(f_x, hostname.bottom() + 40, f_w, 46);

    // Step 5: One centered clickable Boxed List summary.
    let s_w = col_w.min(500);
    let s_x = card.x + (card.w - s_w) / 2;
    let s_top = card.y + 152;
    let s_h = 46;
    let targets = [4, 1, 1, 2, 3, 4];
    let summary_rows = targets
        .into_iter()
        .enumerate()
        .map(|(i, target)| (target, Rect::new(s_x, s_top + i as i32 * s_h, s_w, s_h)))
        .collect();

    Layout {
        card,
        col_w,
        footer_line_y,
        back,
        next,
        dots,
        welcome_langs,
        lang_rows,
        kb_rows,
        tz_map,
        tz_pins,
        tz_search,
        tz_rows,
        mode_light,
        mode_dark,
        theme_rows,
        full_name,
        username,
        password,
        confirm,
        hostname,
        show_pw,
        auto_login,
        summary_rows,
    }
}

/// Subtle neutral multi-layer filled drop shadow (no hollow offset lip).
fn draw_soft_shadow(canvas: &mut Canvas, rect: Rect, radius: i32, spread: i32, y_offset: i32, max_alpha: f32) {
    let layers = 7;
    for i in (1..=layers).rev() {
        let t = i as f32 / layers as f32;
        let pad = (spread as f32 * t).round() as i32;
        let oy = (y_offset as f32 * (0.3 + 0.7 * t)).round() as i32;
        let a = max_alpha * (1.0 - t * 0.70) / (layers as f32 * 0.48);
        let r = Rect::new(rect.x - pad, rect.y - pad + oy, rect.w + pad * 2, rect.h + pad * 2);
        canvas.rounded_rect(r, radius + pad, 0x000000, a.clamp(0.0, 0.16));
    }
}

fn suggest_username_from_name(full_name: &str) -> String {
    let mut out = String::new();
    for ch in full_name.chars() {
        let lc = ch.to_ascii_lowercase();
        if lc.is_ascii_lowercase() || (lc.is_ascii_digit() && !out.is_empty()) {
            out.push(lc);
        } else if (ch == ' ' || ch == '_' || ch == '-') && !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 24 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if is_valid_user_name(&out) { out } else { String::new() }
}

fn apply_rounded_mask(sprite: &mut Sprite, radius: f32) {
    let w = sprite.width as i32;
    let h = sprite.height as i32;
    let r = radius.max(1.0).min((w.min(h) as f32) * 0.5);
    for y in 0..h {
        let fy = y as f32 + 0.5;
        let dy = if fy < r { r - fy } else if fy > h as f32 - r { fy - (h as f32 - r) } else { 0.0 };
        if dy <= 0.0 {
            continue;
        }
        let row = y as usize * w as usize;
        for x in 0..w {
            let fx = x as f32 + 0.5;
            let dx = if fx < r { r - fx } else if fx > w as f32 - r { fx - (w as f32 - r) } else { 0.0 };
            if dx <= 0.0 {
                continue;
            }
            let cov = (r - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
            if cov >= 1.0 {
                continue;
            }
            let px = sprite.pixels[row + x as usize];
            sprite.pixels[row + x as usize] = if cov <= 0.0 {
                0
            } else {
                let scale = |s: u32| ((((px >> s) & 0xff) as f32) * cov).round() as u32;
                (scale(24) << 24) | (scale(16) << 16) | (scale(8) << 8) | scale(0)
            };
        }
    }
}

fn current_unix_seconds() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn format_header_clock(timezone: &str, unix: i64, language: &str) -> (String, String) {
    let (lt, _) = zone_time_and_offset(timezone, unix);
    let clk = format!("{:02}:{:02}", lt.hour, lt.minute);
    let date = if language.starts_with("en") {
        let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let wd = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        format!("{}, {} {}", wd.get(lt.weekday.clamp(0, 6) as usize).unwrap_or(&""), months.get((lt.month - 1).clamp(0, 11) as usize).unwrap_or(&""), lt.day)
    } else {
        let wd = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];
        format!("{}月{}日 {}", lt.month, lt.day, wd.get(lt.weekday.clamp(0, 6) as usize).unwrap_or(&""))
    };
    (clk, date)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::session_ui::UiConfig;
    use std::path::PathBuf;

    #[test]
    fn suggests_clean_usernames() {
        assert_eq!(suggest_username_from_name("Alex Chen"), "alex-chen");
        assert_eq!(suggest_username_from_name("  Lin99  "), "lin99");
        assert_eq!(suggest_username_from_name("林知夏"), "");
    }

    #[test]
    fn all_timezones_and_icons_render() {
        for entry in TIMEZONES {
            let (lt, off) = zone_time_and_offset(entry.zone, 1_767_225_600);
            assert!((0..=23).contains(&lt.hour));
            assert!(off.starts_with("UTC"));
        }
        let mut cache = ArtCache::new();
        for step in 0..TOTAL_STEPS {
            for dark in [false, true] {
                let sp = cache.step_icon(StepIcon::from_step(step), 48, 0x0071e3, dark).unwrap();
                assert_eq!((sp.width, sp.height), (48, 48));
            }
        }
        assert!(cache.world_map(360, 129, false).is_some());
        assert!(cache.world_map(360, 129, true).is_some());
    }

    #[test]
    fn layouts_fit_without_overlap() {
        for (sw, sh) in [(1024, 768), (1280, 720), (1280, 800), (1920, 1080)] {
            for step in 0..TOTAL_STEPS {
                let l = compute_layout(sw, sh, step, 2);
                assert!(l.card.x >= 0 && l.card.right() <= sw);
                assert!(l.card.y >= 40 && l.card.bottom() <= sh);
                match step {
                    1 => assert!(l.lang_rows.last().unwrap().bottom() <= l.footer_line_y - 12),
                    2 => assert!(l.tz_rows.last().unwrap().bottom() <= l.footer_line_y - 12),
                    3 => assert!(l.theme_rows.last().unwrap().bottom() <= l.footer_line_y - 12),
                    4 => assert!(l.auto_login.bottom() <= l.footer_line_y - 12),
                    5 => assert!(l.summary_rows.last().unwrap().1.bottom() <= l.footer_line_y - 12),
                    _ => {}
                }
            }
        }
    }

    fn save_png(canvas: &Canvas, path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = std::fs::File::create(path).expect("create png");
        let w = std::io::BufWriter::new(file);
        let mut enc = png::Encoder::new(w, canvas.width as u32, canvas.height as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().expect("write header");
        let mut rgb = Vec::with_capacity(canvas.width * canvas.height * 3);
        for &px in canvas.pixels() {
            rgb.push(((px >> 16) & 0xFF) as u8);
            rgb.push(((px >> 8) & 0xFF) as u8);
            rgb.push((px & 0xFF) as u8);
        }
        writer.write_image_data(&rgb).expect("write image data");
    }

    #[test]
    #[ignore]
    fn oobe_render_step_screenshots() {
        let out_dir = PathBuf::from(
            std::env::var("OOBE_SHOT_DIR").unwrap_or_else(|_| "/tmp/oobe_shots".to_string()),
        );
        let _ = std::fs::create_dir_all(&out_dir);
        let ui_cfg = UiConfig {
            mode: ClientKind::Oobe,
            hostname: "spaceos-dev".to_string(),
            last_user: String::new(),
            last_session: "spui".to_string(),
            allow_power: true,
            sessions: Vec::new(),
            users: Vec::new(),
            locale: "zh_CN".to_string(),
            timezone: "Asia/Shanghai".to_string(),
            keyboard: "us".to_string(),
            version: "9.0".to_string(),
            suggested_user: "spaceos".to_string(),
            wallpaper: String::new(),
        };
        let screen = Screen::new("").expect("connect to Xvfb");
        let mut oobe = Oobe::new(screen, Backend::for_test(ui_cfg));
        oobe.full_name = "林知夏".to_string();
        oobe.username = "zhixia".to_string();
        oobe.password = "SpaceOS#2026!".to_string();
        oobe.confirm = "SpaceOS#2026!".to_string();
        oobe.unix_now = 1_767_225_600;
        let (c, d) = format_header_clock(&oobe.timezone, oobe.unix_now, &oobe.language);
        oobe.clock_text = c;
        oobe.clock_date = d;

        let settle = |o: &mut Oobe| {
            let past = Instant::now() - Duration::from_secs(2);
            o.step_anim_start = past;
            o.theme_anim_start = past;
            o.prev_pal = None;
        };

        oobe.set_appearance("vortexglass", ThemeMode::Light);
        settle(&mut oobe);
        for step in 0..TOTAL_STEPS {
            oobe.step = step;
            oobe.prev_step = step;
            oobe.focus = oobe.first_focus();
            oobe.draw();
            save_png(&oobe.screen.canvas, &out_dir.join(format!("light_step{step}.png")));
        }

        oobe.set_appearance("spui-4", ThemeMode::Dark);
        settle(&mut oobe);
        for step in [0, 1, 2, 3, 4, 5] {
            oobe.step = step;
            oobe.prev_step = step;
            oobe.focus = oobe.first_focus();
            oobe.draw();
            save_png(&oobe.screen.canvas, &out_dir.join(format!("dark_step{step}.png")));
        }
    }
}
