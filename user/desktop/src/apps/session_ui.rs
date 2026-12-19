/*
 *
 *       user/desktop/src/apps/session_ui.rs
 *       Full-screen DDM greeter/OOBE primitives and greeter protocol client
 *
 *       2026/11/01 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The greeter and OOBE wizard are ordinary unprivileged X clients.  They share
//! this module for the full-screen window, the wallpaper cache and the bounded
//! socket client used to talk to the privileged DDM daemon.

use crate::ddm::wire::{self, ClientKind, Opcode, Reader, Writer};
use crate::draw::{mix, BlurScratch, Canvas, Rect};
use crate::icons;
use crate::text::{Face, TextRenderer};
use crate::theme::{self, Theme};
use crate::ui;
use crate::x11::{Result, X};
use std::fs;
use std::io;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uxconf::{BackdropStyle, DesktopConfig};

const MAX_FRAME: usize = 128 * 1024;
pub const POWER_SOCKET: &str = "/run/ddm/power.sock";

#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct UserInfo {
    pub name: String,
    pub display: String,
}

#[derive(Clone, Debug)]
pub struct UiConfig {
    pub mode: ClientKind,
    pub hostname: String,
    pub last_user: String,
    pub last_session: String,
    pub allow_power: bool,
    pub sessions: Vec<SessionInfo>,
    pub users: Vec<UserInfo>,
    pub locale: String,
    pub timezone: String,
    pub keyboard: String,
    pub version: String,
    pub suggested_user: String,
    pub wallpaper: String,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub enum Message {
    Config(UiConfig),
    LoginOk {
        user: String,
        session: String,
    },
    OobeOk {
        user: String,
    },
    PowerOk,
    Pong,
    Error {
        code: u16,
        message: String,
        retry_ms: u32,
    },
}

pub struct Backend {
    fd: RawFd,
    buffer: Vec<u8>,
    pub config: UiConfig,
}

impl Backend {
    pub fn connect(socket: &str, kind: ClientKind) -> Result<Self> {
        let fd = connect_retry(socket)?;
        let mut backend = Self {
            fd,
            buffer: Vec::new(),
            config: UiConfig {
                mode: kind,
                hostname: String::new(),
                last_user: String::new(),
                last_session: String::new(),
                allow_power: false,
                sessions: Vec::new(),
                users: Vec::new(),
                locale: "zh_CN".to_string(),
                timezone: "UTC".to_string(),
                keyboard: "us".to_string(),
                version: String::new(),
                suggested_user: "user".to_string(),
                wallpaper: "/usr/share/spui/wallpapers/alpine-peaks.jpg".to_string(),
            },
        };
        let mut hello = Writer::new(Opcode::Hello);
        hello.u16(wire::PROTOCOL_VERSION).u8(kind as u8);
        backend.send(&hello.finish())?;
        // The daemon sends ServerConfig immediately after Hello.  Wait for it
        // with a bounded timeout rather than assuming a scheduling order.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match backend.read_available()? {
                Some(Message::Config(config)) => {
                    backend.config = config;
                    return Ok(backend);
                }
                Some(Message::Error { message, .. }) => {
                    return Err(format!("daemon rejected greeter: {message}").into())
                }
                Some(_) => {}
                None => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        Err("timed out waiting for DDM configuration".into())
    }

    pub fn fd(&self) -> RawFd {
        self.fd
    }

    pub fn send(&self, payload: &[u8]) -> Result<()> {
        send_fd_frame(self.fd, payload)
    }

    pub fn login(&self, user: &str, password: &[u8], session: &str) -> Result<()> {
        let mut writer = Writer::new(Opcode::Login);
        writer.string(user).bytes(password).string(session);
        self.send(&writer.finish())
    }

    pub fn oobe_commit(
        &self,
        user: &str,
        full_name: &str,
        password: &[u8],
        timezone: &str,
        locale: &str,
        keyboard: &str,
        hostname: &str,
        auto_login: bool,
    ) -> Result<()> {
        let mut writer = Writer::new(Opcode::OobeCommit);
        writer
            .string(user)
            .string(full_name)
            .bytes(password)
            .string(timezone)
            .string(locale)
            .string(keyboard)
            .string(hostname)
            .bool(auto_login);
        self.send(&writer.finish())
    }

    pub fn power(&self, action: crate::ddm::wire::PowerAction) -> Result<()> {
        let mut writer = Writer::new(Opcode::Power);
        writer.u8(action as u8);
        self.send(&writer.finish())
    }

    /// Non-blocking read of one complete frame.  `None` means the socket has
    /// no complete frame yet; an error means the daemon closed or the stream
    /// violated the framing contract.
    pub fn read_available(&mut self) -> Result<Option<Message>> {
        // Frames already buffered must be consumed before recv(2): after one
        // recv returns several frames the socket is no longer readable, but
        // the remaining frames are still valid protocol input.
        if let Some(payload) = wire::parse_frame(&mut self.buffer)? {
            return decode_frame(&payload).map(Some);
        }
        let mut chunk = [0u8; 8192];
        let count = unsafe {
            libc::recv(
                self.fd,
                chunk.as_mut_ptr() as *mut libc::c_void,
                chunk.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if count == 0 {
            return Err("DDM closed the greeter socket".into());
        }
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(error.into());
        }
        self.buffer.extend_from_slice(&chunk[..count as usize]);
        if self.buffer.len() > MAX_FRAME {
            return Err("DDM frame buffer overflow".into());
        }
        let Some(payload) = wire::parse_frame(&mut self.buffer)? else {
            return Ok(None);
        };
        decode_frame(&payload).map(Some)
    }
}

fn send_fd_frame(fd: RawFd, payload: &[u8]) -> Result<()> {
    let frame = wire::encode_frame(payload)?;
    let mut offset = 0;
    while offset < frame.len() {
        let written = unsafe {
            libc::send(
                fd,
                frame[offset..].as_ptr() as *const libc::c_void,
                frame.len() - offset,
                libc::MSG_NOSIGNAL,
            )
        };
        if written < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if written == 0 {
            return Err("DDM socket closed".into());
        }
        offset += written as usize;
    }
    Ok(())
}

/// Request a graceful `PowerOff` or `Reboot` via the active user's DDM power
/// socket so the splash UI and `systemg` orderly shutdown execute together.
pub fn send_power_request(action: crate::ddm::wire::PowerAction) -> Result<()> {
    let stream = UnixStream::connect(POWER_SOCKET)?;
    stream.set_nonblocking(true)?;
    let fd = stream.as_raw_fd();
    let mut writer = Writer::new(Opcode::Power);
    writer.u8(action as u8);
    send_fd_frame(fd, &writer.finish())?;

    let mut buffer = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Some(payload) = wire::parse_frame(&mut buffer)? {
            return match decode_frame(&payload)? {
                Message::PowerOk => Ok(()),
                Message::Error { message, .. } => Err(message.into()),
                _ => Err("DDM 返回了无效电源应答".into()),
            };
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        };
        let remaining_ms = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis()
            .min(500) as i32;
        let ready = unsafe { libc::poll(&mut pfd, 1, remaining_ms.max(10)) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if ready == 0 {
            continue;
        }
        let mut chunk = [0u8; 4096];
        let count = unsafe {
            libc::recv(
                fd,
                chunk.as_mut_ptr() as *mut libc::c_void,
                chunk.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if count == 0 {
            return Err("DDM 电源连接已关闭".into());
        }
        if count < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                continue;
            }
            return Err(err.into());
        }
        buffer.extend_from_slice(&chunk[..count as usize]);
        if buffer.len() > MAX_FRAME {
            return Err("DDM 电源应答帧过大".into());
        }
    }
    Err("等待 DDM 电源应答超时".into())
}

fn decode_frame(payload: &[u8]) -> Result<Message> {
    let mut reader = Reader::new(payload);
    let opcode = reader.opcode()?;
    let message = match opcode {
        Opcode::ServerConfig => Message::Config(parse_config(&mut reader)?),
        Opcode::LoginOk => Message::LoginOk {
            user: reader.string()?,
            session: reader.string()?,
        },
        Opcode::OobeOk => Message::OobeOk {
            user: reader.string()?,
        },
        Opcode::PowerOk => Message::PowerOk,
        Opcode::Pong => Message::Pong,
        Opcode::Error => Message::Error {
            code: reader.u16()?,
            message: reader.string()?,
            retry_ms: reader.u32()?,
        },
        other => return Err(format!("unexpected DDM opcode {other:?}").into()),
    };
    reader.finish()?;
    Ok(message)
}

impl Drop for Backend {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

#[cfg(test)]
impl Backend {
    pub fn for_test(config: UiConfig) -> Self {
        Self {
            fd: -1,
            buffer: Vec::new(),
            config,
        }
    }
}

fn parse_config(reader: &mut Reader<'_>) -> Result<UiConfig> {
    let mode = ClientKind::from_u8(reader.u8()?).ok_or("invalid client mode")?;
    let hostname = reader.string()?;
    let last_user = reader.string()?;
    let last_session = reader.string()?;
    let allow_power = reader.bool()?;
    let mut sessions = Vec::new();
    for _ in 0..reader.u16()? {
        sessions.push(SessionInfo {
            id: reader.string()?,
            name: reader.string()?,
        });
    }
    let mut users = Vec::new();
    for _ in 0..reader.u16()? {
        users.push(UserInfo {
            name: reader.string()?,
            display: reader.string()?,
        });
    }
    let locale = reader.string()?;
    let timezone = reader.string()?;
    let keyboard = reader.string()?;
    let version = reader.string()?;
    let suggested_user = reader.string()?;
    let wallpaper = reader.string()?;
    Ok(UiConfig {
        mode,
        hostname,
        last_user,
        last_session,
        allow_power,
        sessions,
        users,
        locale,
        timezone,
        keyboard,
        version,
        suggested_user,
        wallpaper,
    })
}

fn connect_retry(path: &str) -> Result<RawFd> {
    let mut last_error = None;
    for _ in 0..100 {
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path.as_bytes();
        if bytes.len() >= address.sun_path.len() {
            unsafe {
                libc::close(fd);
            }
            return Err("DDM socket path is too long".into());
        }
        for (slot, byte) in address.sun_path.iter_mut().zip(bytes.iter()) {
            *slot = *byte as libc::c_char;
        }
        let result = unsafe {
            libc::connect(
                fd,
                &address as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if result == 0 {
            return Ok(fd);
        }
        last_error = Some(io::Error::last_os_error());
        unsafe {
            libc::close(fd);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(last_error
        .map(|error| error.to_string())
        .unwrap_or_else(|| "cannot connect to DDM".to_string())
        .into())
}

pub struct Screen {
    pub x: X,
    pub window: u32,
    pub width: i32,
    pub height: i32,
    pub canvas: Canvas,
    backing: u32,
    pub text: TextRenderer,
    pub config: DesktopConfig,
    pub theme: Theme,
    background: Vec<u32>,
    blurred_background: Vec<u32>,
    wallpaper_path: String,
    theme_stamp: Option<SystemTime>,
    uxconf_stamp: u64,
    last_theme_check: Instant,
    pub needs_redraw: bool,
}

impl Screen {
    pub fn new(wallpaper_path: &str) -> Result<Self> {
        let x = X::connect()?;
        let width = i32::from(x.width);
        let height = i32::from(x.height);

        let mut config = uxconf::storage::load_desktop_config_readonly();
        let _ = theme::fallback_missing_theme(&mut config);
        let theme = Theme::from_config(&config);
        let init_bg = if theme.is_win98() {
            config.solid_color
        } else {
            theme.bg_top
        };

        let win = x.generate_id()?;
        x.create_window(
            win,
            x.root,
            0,
            0,
            width as u16,
            height as u16,
            true,
            x11_event_mask(),
            init_bg,
        )?;
        x.set_title(win, "SpaceOS Login")?;
        x.set_class(win, "spui", "SpuiGreeter")?;
        x.set_wm_type(win, x.atoms.net_wm_type_normal)?;
        let _ = x.apply_screensaver_timeout(0);

        let mut text =
            TextRenderer::load().map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
        text.set_ui_scale(theme.ui_scale());
        let (background, blurred_background) = build_backdrops(
            &config,
            &theme,
            wallpaper_path,
            width as usize,
            height as usize,
        );
        let mut canvas = x.create_canvas(width as usize, height as usize, init_bg);
        canvas.copy_background(&background);
        let backing = x.create_backing(win, width as u16, height as u16)?;
        x.put_canvas(backing, &canvas, canvas.bounds())?;
        x.set_background_pixmap(win, backing)?;
        x.map(win)?;
        x.raise(win)?;
        let _ = x.focus(win);
        x.flush()?;
        Ok(Self {
            x,
            window: win,
            width,
            height,
            canvas,
            backing,
            text,
            config,
            theme,
            background,
            blurred_background,
            wallpaper_path: wallpaper_path.to_string(),
            theme_stamp: theme::theme_reload_stamp(),
            uxconf_stamp: uxconf_config_stamp(),
            last_theme_check: Instant::now(),
            needs_redraw: true,
        })
    }

    /// Periodically re-read `uxconf` / theme package stamps so DDM stays
    /// synchronized with theme or wallpaper updates on disk.
    pub fn check_theme_reload(&mut self) -> bool {
        if self.last_theme_check.elapsed() < Duration::from_secs(2) {
            return false;
        }
        self.last_theme_check = Instant::now();
        let next_theme_stamp = theme::theme_reload_stamp();
        let next_uxconf_stamp = uxconf_config_stamp();
        if next_theme_stamp == self.theme_stamp && next_uxconf_stamp == self.uxconf_stamp {
            return false;
        }
        self.theme_stamp = next_theme_stamp;
        self.uxconf_stamp = next_uxconf_stamp;
        let mut next_cfg = uxconf::storage::load_desktop_config_readonly();
        let _ = theme::fallback_missing_theme(&mut next_cfg);
        let next_theme = Theme::from_config(&next_cfg);
        let backdrop_changed = next_theme != self.theme
            || next_cfg.wallpaper != self.config.wallpaper
            || next_cfg.backdrop_style != self.config.backdrop_style
            || next_cfg.solid_color != self.config.solid_color;
        self.config = next_cfg;
        self.theme = next_theme;
        self.text.set_ui_scale(self.theme.ui_scale());
        if backdrop_changed {
            let (bg, blur) = build_backdrops(
                &self.config,
                &self.theme,
                &self.wallpaper_path,
                self.width as usize,
                self.height as usize,
            );
            self.background = bg;
            self.blurred_background = blur;
        }
        self.needs_redraw = true;
        true
    }

    pub fn draw_background(&mut self) {
        self.canvas.copy_background(&self.background);
    }

    #[cfg(test)]
    pub fn apply_test_config(&mut self, mut cfg: DesktopConfig) {
        let _ = theme::fallback_missing_theme(&mut cfg);
        self.theme = Theme::from_config(&cfg);
        self.config = cfg;
        self.text.set_ui_scale(self.theme.ui_scale());
        let (bg, blur) = build_backdrops(
            &self.config,
            &self.theme,
            &self.wallpaper_path,
            self.width as usize,
            self.height as usize,
        );
        self.background = bg;
        self.blurred_background = blur;
    }

    pub fn topbar_height(&self) -> i32 {
        if let Some(ddm) = self.theme.skin().and_then(|s| s.ddm.as_ref()) {
            ddm.topbar_height
        } else if let Some(skin) = self.theme.skin() {
            skin.taskbar.height.unwrap_or(32).clamp(28, 38)
        } else if self.theme.is_win98() {
            28
        } else {
            34
        }
    }

    pub fn topbar_colors(&self) -> (u32, u32) {
        if let Some(ddm) = self.theme.skin().and_then(|s| s.ddm.as_ref()) {
            (ddm.topbar_text, ddm.topbar_muted)
        } else if let Some(skin) = self.theme.skin() {
            (skin.taskbar.tray_text, skin.taskbar.tray_muted_text)
        } else if self.theme.is_win98() {
            (self.theme.text, self.theme.text_muted)
        } else if self.theme.is_dark() {
            (0xf3f6fc, 0xb8c3d4)
        } else {
            (0x141b26, 0x4b586b)
        }
    }

    pub fn card_header_height(&self) -> i32 {
        if self.theme.is_win98() {
            26
        } else if let Some(ddm) = self.theme.skin().and_then(|s| s.ddm.as_ref()) {
            ddm.card_header_height
        } else if let Some(skin) = self.theme.skin() {
            skin.titlebar.height.clamp(24, 34)
        } else {
            0
        }
    }

    pub fn clock_palette(&self) -> (u32, u32, Option<u32>) {
        if let Some(ddm) = self.theme.skin().and_then(|s| s.ddm.as_ref()) {
            return (ddm.clock_color, ddm.clock_muted, ddm.clock_shadow);
        }
        if self.theme.is_win98() {
            return (0xffffff, 0xd8f0f0, Some(0x003333));
        }
        // Sample average luminance of the hero-clock band in the rendered backdrop
        // so light themes / bright wallpapers automatically switch to dark ink.
        let w = self.width.max(1) as usize;
        let h = self.height.max(1) as usize;
        if self.background.len() >= w * h {
            let x0 = w / 2 - (w / 10).min(120);
            let x1 = (w / 2 + (w / 10).min(120)).min(w);
            let y0 = (h / 8).min(h - 1);
            let y1 = (y0 + 80).min(h);
            let mut sum = 0u64;
            let mut cnt = 0u64;
            let mut y = y0;
            while y < y1 {
                let mut x = x0;
                while x < x1 {
                    let px = self.background[y * w + x];
                    let r = (px >> 16) & 0xff;
                    let g = (px >> 8) & 0xff;
                    let b = px & 0xff;
                    sum += (r * 299 + g * 587 + b * 114) as u64 / 1000;
                    cnt += 1;
                    x += 8;
                }
                y += 8;
            }
            if cnt > 0 && (sum / cnt) > 155 {
                return (0x0f172a, 0x334155, Some(0xffffff));
            }
        }
        (0xffffff, 0xdce6f7, Some(0x080c14))
    }

    pub fn draw_topbar_bg(&mut self) {
        let h = self.topbar_height();
        let bar = Rect::new(0, 0, self.width, h);
        let theme = self.theme;
        if let Some(ddm) = theme.skin().and_then(|s| s.ddm.as_ref()) {
            if !ddm.topbar.is_empty() {
                if ddm.blur_backdrop {
                    self.blit_blurred_region(bar, 0);
                }
                ddm.topbar.paint(&mut self.canvas, bar, [0; 4]);
                return;
            }
        }
        if let Some(skin) = theme.skin() {
            skin.taskbar.bg.paint(&mut self.canvas, bar, [0; 4]);
            return;
        }
        if theme.is_win98() {
            self.canvas.fill(bar, theme.panel);
            self.canvas
                .fill(Rect::new(0, h - 2, self.width, 1), theme.bevel_shadow);
            self.canvas
                .fill(Rect::new(0, h - 1, self.width, 1), theme.bevel_dark);
            return;
        }
        self.blit_blurred_region(bar, 0);
        if theme.is_vortexglass() {
            let tint = if theme.is_dark() {
                mix(0x101926, theme.accent, 0.14)
            } else {
                mix(0xeaf2fb, theme.accent, 0.14)
            };
            self.canvas
                .fill_alpha(bar, tint, if theme.is_dark() { 0.68 } else { 0.72 });
            crate::vortex::blit_aero_sheen(
                &mut self.canvas,
                bar,
                bar.x,
                bar.y,
                None,
                if theme.is_dark() { 0.12 } else { 0.24 },
            );
            self.canvas.fill_alpha(
                Rect::new(0, h - 1, self.width, 1),
                if theme.is_dark() { 0xffffff } else { 0x6b8eb2 },
                if theme.is_dark() { 0.14 } else { 0.45 },
            );
        } else {
            let tint = if theme.is_dark() {
                mix(theme.panel, 0x090c12, 0.35)
            } else {
                mix(theme.panel_high, 0xffffff, 0.35)
            };
            self.canvas
                .fill_alpha(bar, tint, if theme.is_dark() { 0.72 } else { 0.78 });
            self.canvas.fill_alpha(
                Rect::new(0, h - 1, self.width, 1),
                if theme.is_dark() { 0xffffff } else { 0x0f172a },
                if theme.is_dark() { 0.10 } else { 0.10 },
            );
        }
    }

    pub fn blit_blurred_region(&mut self, rect: Rect, radius: i32) {
        if self.blurred_background.len()
            != (self.width as usize).saturating_mul(self.height as usize)
        {
            return;
        }
        let bounds = Rect::new(0, 0, self.width, self.height);
        let vis = rect.intersect(bounds);
        if vis.is_empty() {
            return;
        }
        let w = self.width as usize;
        let r = radius.max(0).min(rect.w / 2).min(rect.h / 2);
        let rf = r as f32;
        let fb = self.canvas.pixels_mut();
        for py in vis.y..vis.bottom() {
            let row = (py as usize) * w;
            let ly = py - rect.y;
            let dy_corner = if r > 0 && ly < r {
                rf - (ly as f32 + 0.5)
            } else if r > 0 && ly >= rect.h - r {
                (ly as f32 + 0.5) - (rect.h as f32 - rf)
            } else {
                0.0
            };
            for px in vis.x..vis.right() {
                let lx = px - rect.x;
                let dx_corner = if r > 0 && lx < r {
                    rf - (lx as f32 + 0.5)
                } else if r > 0 && lx >= rect.w - r {
                    (lx as f32 + 0.5) - (rect.w as f32 - rf)
                } else {
                    0.0
                };
                if dx_corner > 0.0 && dy_corner > 0.0 {
                    let dist = (dx_corner * dx_corner + dy_corner * dy_corner).sqrt();
                    let cov = (rf - dist + 0.5).clamp(0.0, 1.0);
                    if cov <= 0.0 {
                        continue;
                    }
                    let idx = row + px as usize;
                    let blurred = self.blurred_background[idx];
                    if cov >= 1.0 {
                        fb[idx] = blurred;
                    } else {
                        fb[idx] = mix(fb[idx], blurred, cov);
                    }
                } else {
                    let idx = row + px as usize;
                    fb[idx] = self.blurred_background[idx];
                }
            }
        }
        self.canvas.mark_dirty(vis);
    }

    /// Paint a frosted acrylic / glass panel using the pre-blurred wallpaper backdrop.
    pub fn draw_frosted_panel(&mut self, rect: Rect, radius: i32, tint: u32, tint_alpha: f32) {
        self.canvas.rounded_drop_shadow(
            rect,
            radius + 2,
            22,
            6,
            if self.theme.is_dark() { 0.48 } else { 0.26 },
        );
        self.blit_blurred_region(rect, radius);
        self.canvas.rounded_rect(rect, radius, tint, tint_alpha);
        if self.theme.is_vortexglass() {
            self.canvas.with_clip(rect.inset(1), |c| {
                crate::vortex::blit_aero_sheen(
                    c,
                    rect.inset(1),
                    rect.x,
                    rect.y,
                    None,
                    if self.theme.is_dark() { 0.14 } else { 0.28 },
                );
            });
            self.canvas.rounded_border(
                rect.inset(1),
                (radius - 1).max(1),
                0xffffff,
                if self.theme.is_dark() { 0.24 } else { 0.78 },
                1,
            );
            self.canvas
                .rounded_border(rect, radius, self.theme.aero_hover_border(), 0.82, 1);
        } else {
            self.canvas.rounded_border(
                rect.inset(1),
                (radius - 1).max(1),
                0xffffff,
                if self.theme.is_dark() { 0.10 } else { 0.62 },
                1,
            );
            self.canvas.rounded_border(
                rect,
                radius,
                if self.theme.is_dark() {
                    mix(self.theme.window_border, 0xffffff, 0.12)
                } else {
                    mix(self.theme.window_border, 0x000000, 0.08)
                },
                0.85,
                1,
            );
        }
    }

    /// Paint the themed main card shell (Win98, VortexGlass, Declarative Custom Skin, or SPUI 4).
    /// Returns the content rect below any theme-supplied card header strip.
    pub fn draw_themed_card(&mut self, card: Rect, sidebar_width: i32, header_title: &str) -> Rect {
        let theme = self.theme;
        if theme.is_win98() {
            self.canvas.fill(card, theme.panel);
            ui::window_outer_bevel(&mut self.canvas, &theme, card);
            let tb = Rect::new(card.x + 3, card.y + 3, card.w - 6, 22);
            self.canvas
                .horizontal_gradient(tb, theme.titlebar, theme.titlebar_hi);
            self.text.draw(
                &mut self.canvas,
                header_title,
                (tb.x + 8) as f32,
                (tb.y + 15) as f32,
                11.5,
                theme.titlebar_text,
                Face::Bold,
            );
            if sidebar_width > 0 {
                let sep_x = card.x + sidebar_width;
                self.canvas.fill(
                    Rect::new(sep_x, tb.bottom() + 6, 1, card.h - 36),
                    theme.bevel_shadow,
                );
                self.canvas.fill(
                    Rect::new(sep_x + 1, tb.bottom() + 6, 1, card.h - 36),
                    theme.bevel_light,
                );
            }
            return Rect::new(card.x + 3, tb.bottom() + 1, card.w - 6, card.h - 26);
        }

        if let Some(skin) = theme.skin() {
            if let Some(ddm) = skin.ddm.as_ref() {
                let r = ddm.card_radius;
                self.canvas.rounded_drop_shadow(
                    card,
                    r + 2,
                    22,
                    6,
                    if theme.is_dark() { 0.48 } else { 0.28 },
                );
                if ddm.card_blur {
                    self.blit_blurred_region(card, r);
                }
                if !ddm.card.is_empty() {
                    ddm.card.paint(&mut self.canvas, card, [r; 4]);
                } else {
                    self.canvas
                        .rounded_rect(card, r, ddm.card_tint, ddm.card_tint_alpha);
                    self.canvas
                        .rounded_border(card, r, theme.window_border, 0.9, 1);
                }
                let mut content = card;
                if ddm.card_header_height > 0 && !ddm.card_header.is_empty() {
                    let hdr = Rect::new(card.x + 1, card.y + 1, card.w - 2, ddm.card_header_height);
                    ddm.card_header.paint(
                        &mut self.canvas,
                        hdr,
                        [(r - 1).max(0), (r - 1).max(0), 0, 0],
                    );
                    if let Some(sh) = ddm.card_header_shadow {
                        self.text.draw(
                            &mut self.canvas,
                            header_title,
                            (hdr.x + 15) as f32,
                            (hdr.y + hdr.h / 2 + 5) as f32,
                            12.0,
                            sh,
                            Face::Bold,
                        );
                    }
                    self.text.draw(
                        &mut self.canvas,
                        header_title,
                        (hdr.x + 14) as f32,
                        (hdr.y + hdr.h / 2 + 4) as f32,
                        12.0,
                        ddm.card_header_text,
                        Face::Bold,
                    );
                    content = Rect::new(
                        card.x + 1,
                        hdr.bottom(),
                        card.w - 2,
                        card.bottom() - hdr.bottom() - 1,
                    );
                }
                if sidebar_width > 0 {
                    let sb = Rect::new(content.x, content.y, sidebar_width, content.h);
                    let sb_r = if ddm.card_header_height > 0 {
                        [0, 0, 0, (r - 1).max(0)]
                    } else {
                        [(r - 1).max(0), 0, 0, (r - 1).max(0)]
                    };
                    if !ddm.card_sidebar.is_empty() {
                        ddm.card_sidebar.paint(&mut self.canvas, sb, sb_r);
                    } else {
                        self.canvas
                            .rounded_rect_corners(sb, sb_r, theme.window_alt, 0.84);
                        self.canvas.fill(
                            Rect::new(sb.right() - 1, sb.y, 1, sb.h),
                            theme.window_border,
                        );
                    }
                }
                return content;
            }

            // Generic fallback for any third-party `theme.toml` without explicit `[ddm]`.
            let r = skin
                .window
                .top_radius
                .max(skin.controls.card_radius)
                .clamp(4, 16);
            self.canvas.rounded_drop_shadow(card, r + 2, 20, 6, 0.35);
            self.blit_blurred_region(card, r);
            skin.controls.card.paint(&mut self.canvas, card, [r; 4]);
            let th = skin.titlebar.height.clamp(24, 34);
            let hdr = Rect::new(card.x + 1, card.y + 1, card.w - 2, th);
            skin.titlebar.active.paint(
                &mut self.canvas,
                hdr,
                [(r - 1).max(0), (r - 1).max(0), 0, 0],
            );
            self.text.draw(
                &mut self.canvas,
                header_title,
                (hdr.x + 14) as f32,
                (hdr.y + th / 2 + 4) as f32,
                12.0,
                skin.titlebar.text_color,
                Face::Bold,
            );
            let content = Rect::new(
                card.x + 1,
                hdr.bottom(),
                card.w - 2,
                card.bottom() - hdr.bottom() - 1,
            );
            if sidebar_width > 0 {
                let sb = Rect::new(content.x, content.y, sidebar_width, content.h);
                self.canvas.rounded_rect_corners(
                    sb,
                    [0, 0, 0, (r - 1).max(0)],
                    theme.window_alt,
                    0.88,
                );
                self.canvas.fill(
                    Rect::new(sb.right() - 1, sb.y, 1, sb.h),
                    theme.window_border,
                );
            }
            return content;
        }

        // Built-in VortexGlass or SPUI 4 frosted acrylic card.
        let r = if theme.is_vortexglass() { 14 } else { 16 };
        let tint = if theme.is_dark() {
            mix(theme.window, 0x0b1019, 0.25)
        } else {
            mix(theme.window, 0xffffff, 0.30)
        };
        let alpha = if theme.is_vortexglass() {
            if theme.is_dark() {
                0.78
            } else {
                0.80
            }
        } else if theme.is_dark() {
            0.84
        } else {
            0.88
        };
        self.draw_frosted_panel(card, r, tint, alpha);
        if sidebar_width > 0 {
            let sb = Rect::new(card.x + 1, card.y + 1, sidebar_width, card.h - 2);
            let sb_r = [(r - 1).max(0), 0, 0, (r - 1).max(0)];
            let sb_tint = if theme.is_vortexglass() {
                mix(
                    theme.window_alt,
                    theme.accent,
                    if theme.is_dark() { 0.16 } else { 0.12 },
                )
            } else {
                theme.window_alt
            };
            self.canvas.rounded_rect_corners(
                sb,
                sb_r,
                sb_tint,
                if theme.is_dark() { 0.62 } else { 0.68 },
            );
            self.canvas.fill_alpha(
                Rect::new(sb.right() - 1, sb.y + 10, 1, (sb.h - 20).max(1)),
                if theme.is_dark() { 0xffffff } else { 0x0f172a },
                0.10,
            );
        }
        card.inset(1)
    }

    pub fn draw_avatar(
        &mut self,
        cx: i32,
        cy: i32,
        radius: i32,
        username: &str,
        display: &str,
        selected: bool,
    ) {
        let theme = self.theme;
        let initial = user_initial(display, username);
        let font_size = (radius as f32 * 0.82).clamp(11.0, 28.0);
        if theme.is_win98() {
            let side = radius * 2;
            let badge = Rect::new(cx - radius, cy - radius, side, side);
            self.canvas.fill(badge, theme.accent);
            if selected {
                ui::sunken_bevel(&mut self.canvas, &theme, badge);
            } else {
                ui::raised_bevel(&mut self.canvas, &theme, badge);
            }
            self.text.draw_centered(
                &mut self.canvas,
                &initial,
                cx as f32,
                (cy as f32) + font_size * 0.36,
                font_size,
                0xffffff,
                Face::Bold,
            );
            return;
        }
        let base_col = avatar_color(username, &theme);
        let ring_col = theme
            .skin()
            .and_then(|s| s.ddm.as_ref())
            .map(|d| d.avatar_ring)
            .unwrap_or(theme.accent);
        if selected {
            self.canvas.ring(
                cx as f32,
                cy as f32,
                radius as f32 + 3.0,
                2.2,
                ring_col,
                0.92,
            );
            self.canvas.ring(
                cx as f32,
                cy as f32,
                radius as f32 + 6.0,
                1.5,
                ring_col,
                0.28,
            );
        }
        self.canvas
            .circle(cx as f32, cy as f32, radius as f32, base_col, 1.0);
        // Subtle top gloss highlight on the avatar disc.
        self.canvas.circle(
            cx as f32,
            cy as f32 - radius as f32 * 0.24,
            radius as f32 * 0.72,
            0xffffff,
            0.14,
        );
        self.canvas.ring(
            cx as f32,
            cy as f32,
            radius as f32,
            1.1,
            0xffffff,
            if theme.is_dark() { 0.26 } else { 0.55 },
        );
        let initial_color = theme
            .skin()
            .and_then(|s| s.ddm.as_ref())
            .map(|d| d.avatar_text)
            .unwrap_or(0xffffff);
        self.text.draw_centered(
            &mut self.canvas,
            &initial,
            cx as f32,
            (cy as f32) + font_size * 0.36,
            font_size,
            initial_color,
            Face::Bold,
        );
    }

    pub fn format_clock(&self) -> (String, String) {
        format_clock_for(&self.config)
    }

    pub fn present(&mut self) -> Result<()> {
        let dirty = self.canvas.take_dirty();
        let area = if dirty.is_empty() {
            Rect::new(0, 0, self.width, self.height)
        } else {
            dirty
        };
        self.x.put_canvas(self.backing, &self.canvas, area)?;
        self.x.clear_area(self.window, area)?;
        self.x.flush()?;
        self.needs_redraw = false;
        Ok(())
    }

    pub fn handle_event(&mut self, event: &x11rb::protocol::Event) -> bool {
        use x11rb::protocol::Event;
        match event {
            Event::Expose(expose) if expose.window == self.window => {
                self.needs_redraw = true;
                true
            }
            Event::ConfigureNotify(configure) if configure.window == self.window => {
                if i32::from(configure.width) != self.width
                    || i32::from(configure.height) != self.height
                {
                    self.resize(i32::from(configure.width), i32::from(configure.height));
                }
                true
            }
            _ => false,
        }
    }

    fn resize(&mut self, width: i32, height: i32) {
        let width = width.max(1);
        let height = height.max(1);
        let _ = self.x.free_pixmap(self.backing);
        let _ = self.x.release_canvas(&self.canvas);
        self.width = width;
        self.height = height;
        let init_bg = if self.theme.is_win98() {
            self.config.solid_color
        } else {
            self.theme.bg_top
        };
        self.canvas = self
            .x
            .create_canvas(width as usize, height as usize, init_bg);
        if let Ok(backing) = self
            .x
            .create_backing(self.window, width as u16, height as u16)
        {
            self.backing = backing;
            let _ = self.x.set_background_pixmap(self.window, backing);
        }
        let (bg, blur) = build_backdrops(
            &self.config,
            &self.theme,
            &self.wallpaper_path,
            width as usize,
            height as usize,
        );
        self.background = bg;
        self.blurred_background = blur;
        self.needs_redraw = true;
    }

    pub fn wait(&mut self, backend_fd: RawFd, timeout_ms: i32) -> (bool, bool) {
        let anim_active = crate::ui::has_active_animations();
        let timeout = if anim_active { 16 } else { timeout_ms };
        let (x_ready, _, backend_ready) = self.x.wait_fds(None, Some(backend_fd), timeout);
        if crate::ui::has_active_animations() {
            self.needs_redraw = true;
        }
        (x_ready, backend_ready)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.x.free_pixmap(self.backing);
        let _ = self.x.release_canvas(&self.canvas);
        let _ = self.x.destroy(self.window);
        let _ = self.x.flush();
    }
}

fn x11_event_mask() -> x11rb::protocol::xproto::EventMask {
    use x11rb::protocol::xproto::EventMask;
    EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::KEY_RELEASE
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::FOCUS_CHANGE
}

fn uxconf_config_stamp() -> u64 {
    let usr_dir = match std::env::var("UXCONF_USER_DIR") {
        Ok(val) if !val.is_empty() => PathBuf::from(val),
        _ => PathBuf::from(uxconf::storage::DEFAULT_USER_DIR),
    };
    let sys_dir = uxconf::storage::resolve_system_dir(None);
    let mut hash = 14695981039346656037u64;
    for dir in [&sys_dir, &usr_dir] {
        for ch in ["appearance.conf", "desktop.conf", "datetime.conf"] {
            if let Ok(meta) = fs::metadata(dir.join(ch)) {
                if let Ok(modified) = meta.modified() {
                    if let Ok(dur) = modified.duration_since(UNIX_EPOCH) {
                        hash ^= dur.as_nanos() as u64;
                        hash = hash.wrapping_mul(1099511628211);
                    }
                }
                hash ^= meta.len();
                hash = hash.wrapping_mul(1099511628211);
            }
        }
    }
    hash
}

fn decode_wallpaper_file(path: &Path) -> Option<crate::draw::Sprite> {
    let bytes = fs::read(path).ok()?;
    icons::decode_image_bytes(&bytes)
}

fn build_backdrops(
    config: &DesktopConfig,
    theme: &Theme,
    fallback_wallpaper: &str,
    width: usize,
    height: usize,
) -> (Vec<u32>, Vec<u32>) {
    let bg = session_backdrop(config, theme, fallback_wallpaper, width, height);
    if theme.is_win98() || width == 0 || height == 0 {
        return (bg.clone(), bg);
    }
    let radius = theme
        .skin()
        .and_then(|s| s.ddm.as_ref())
        .map(|d| if d.blur_backdrop { d.blur_radius } else { 0 })
        .unwrap_or(16);
    if radius <= 0 {
        return (bg.clone(), bg);
    }
    let mut blurred = bg.clone();
    let mut scratch = BlurScratch::default();
    crate::draw::blur_rect_fast(
        &mut blurred,
        width,
        height,
        Rect::new(0, 0, width as i32, height as i32),
        radius,
        &mut scratch,
    );
    (bg, blurred)
}

pub fn session_backdrop(
    config: &DesktopConfig,
    theme: &Theme,
    fallback_path: &str,
    width: usize,
    height: usize,
) -> Vec<u32> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    if theme.is_win98() {
        let solid = if config.backdrop_style == BackdropStyle::Solid {
            config.solid_color
        } else {
            theme.bg_top
        };
        return vec![solid; width.saturating_mul(height)];
    }

    let ddm = theme.skin().and_then(|s| s.ddm.as_ref());
    let want_wallpaper = ddm.map_or(true, |d| d.show_wallpaper);
    let mut canvas = Canvas::new(width, height, theme.bg_top);
    let bounds = Rect::new(0, 0, width as i32, height as i32);

    let mut painted_wallpaper = false;
    if want_wallpaper && config.backdrop_style != BackdropStyle::Solid {
        let primary = config.wallpaper_path();
        let sprite = decode_wallpaper_file(Path::new(&primary)).or_else(|| {
            if !fallback_path.is_empty() && fallback_path != primary {
                decode_wallpaper_file(Path::new(fallback_path))
            } else {
                None
            }
        });
        if let Some(sp) = sprite {
            let scaled = match config.backdrop_style {
                BackdropStyle::Cover => sp.scale_cover_opaque(width, height),
                BackdropStyle::Contain => {
                    sp.scale_contain_opaque(width, height, config.solid_color)
                }
                BackdropStyle::Stretch => sp.scale_stretch_opaque(width, height),
                BackdropStyle::Solid => Vec::new(),
            };
            if scaled.len() == width * height {
                canvas.copy_background(&scaled);
                painted_wallpaper = true;
            }
        }
    }

    if !painted_wallpaper {
        if config.backdrop_style == BackdropStyle::Solid {
            let top = mix(
                config.solid_color,
                0xffffff,
                if theme.is_dark() { 0.06 } else { 0.12 },
            );
            let bot = mix(config.solid_color, 0x000000, 0.22);
            canvas.vertical_gradient(bounds, top, bot);
        } else if theme.is_vortexglass() {
            crate::vortex::draw_aero_aurora(
                &mut canvas,
                bounds,
                theme.accent,
                theme.is_dark(),
                0.35,
            );
        } else {
            canvas.vertical_gradient(bounds, theme.bg_top, theme.bg_bottom);
            let glow_stops = [
                (0.0, mix(theme.accent, 0xffffff, 0.20)),
                (0.55, mix(theme.bg_top, theme.accent, 0.25)),
                (1.0, theme.bg_bottom),
            ];
            canvas.multi_stop_radial_gradient(bounds, 0.50, 0.28, &glow_stops, [0; 4], 0.35);
        }
    }

    // Subtle atmospheric scrim + vignette so hero clock & frosted cards stay crisp over any wallpaper.
    let (scrim_color, scrim_alpha) = if let Some(d) = ddm {
        (d.backdrop_scrim, d.backdrop_scrim_alpha)
    } else if theme.is_dark() {
        (mix(0x060910, theme.bg_top, 0.20), 0.36)
    } else {
        (mix(0x0b1322, theme.bg_top, 0.25), 0.20)
    };
    if scrim_alpha > 0.005 {
        let fb = canvas.pixels_mut();
        let inv_w = if width > 1 {
            1.0 / (width - 1) as f32
        } else {
            0.0
        };
        let inv_h = if height > 1 {
            1.0 / (height - 1) as f32
        } else {
            0.0
        };
        for y in 0..height {
            let ny = y as f32 * inv_h - 0.5;
            let row = y * width;
            for x in 0..width {
                let nx = x as f32 * inv_w - 0.5;
                let radial = ((nx * nx + ny * ny) * 2.2).clamp(0.0, 1.0);
                // Top & bottom subtle gradient + radial vignette.
                let alpha = (scrim_alpha * (0.68 + 0.58 * radial)).clamp(0.0, 0.78);
                fb[row + x] = mix(fb[row + x], scrim_color, alpha);
            }
        }
    }

    if let Some(d) = ddm {
        for layer in &d.backdrop_layers {
            let rect = layer
                .anchor
                .resolve_rect(bounds, layer.x, layer.y, layer.w, layer.h);
            layer.surface.paint(&mut canvas, rect, layer.radii);
        }
    }

    canvas.pixels().to_vec()
}

pub fn format_clock_for(config: &DesktopConfig) -> (String, String) {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&seconds, &mut tm);
    }
    let clock = if config.clock_24h {
        if config.clock_seconds {
            format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
        } else {
            format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
        }
    } else {
        let ampm = if tm.tm_hour >= 12 { "下午" } else { "上午" };
        let h12 = match tm.tm_hour % 12 {
            0 => 12,
            h => h,
        };
        if config.clock_seconds {
            format!("{ampm} {h12}:{:02}:{:02}", tm.tm_min, tm.tm_sec)
        } else {
            format!("{ampm} {h12}:{:02}", tm.tm_min)
        }
    };
    let date = if config.clock_show_date {
        let weekdays = [
            "星期日",
            "星期一",
            "星期二",
            "星期三",
            "星期四",
            "星期五",
            "星期六",
        ];
        let weekday = weekdays.get(tm.tm_wday.clamp(0, 6) as usize).unwrap_or(&"");
        format!(
            "{}年{}月{}日 · {}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            weekday
        )
    } else {
        String::new()
    };
    (clock, date)
}

pub fn avatar_color(username: &str, theme: &Theme) -> u32 {
    if let Some(ddm) = theme.skin().and_then(|s| s.ddm.as_ref()) {
        if username.trim().is_empty() {
            return ddm.avatar_bg;
        }
    }
    let mut h: u32 = 2166136261;
    for b in username.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(16777619);
    }
    let palette = [
        theme.accent,
        0x2563eb,
        0x7c3aed,
        0x0891b2,
        0x059669,
        0xd97706,
        0xe11d48,
        0x4f46e5,
    ];
    let picked = palette[(h as usize) % palette.len()];
    mix(picked, theme.accent, 0.28)
}

pub fn draw_logo(screen: &mut Screen, x: i32, y: i32, size: u32) {
    icons::draw(&mut screen.canvas, icons::Icon::SpaceLogo, x, y, size, None);
}

pub fn draw_error(screen: &mut Screen, rect: Rect, message: &str) {
    if message.is_empty() {
        return;
    }
    let theme = screen.theme;
    if theme.is_win98() {
        screen
            .canvas
            .fill(rect, mix(theme.panel, theme.danger, 0.14));
        screen.canvas.border_1px(rect, theme.danger);
    } else {
        let bg = mix(
            theme.window,
            theme.danger,
            if theme.is_dark() { 0.24 } else { 0.13 },
        );
        screen.canvas.rounded_rect(rect, 7, bg, 0.96);
        screen.canvas.rounded_border(rect, 7, theme.danger, 0.55, 1);
    }
    let cx = (rect.x + 14) as f32;
    let cy = (rect.y + rect.h / 2) as f32;
    screen.canvas.circle(cx, cy, 6.5, theme.danger, 1.0);
    screen.text.draw_centered(
        &mut screen.canvas,
        "!",
        cx,
        cy + 4.0,
        10.0,
        0xffffff,
        Face::Bold,
    );
    let shown = screen
        .text
        .truncate(message, (rect.w - 34).max(16) as f32, 11.5, Face::Ui);
    screen.text.draw(
        &mut screen.canvas,
        &shown,
        (rect.x + 28) as f32,
        (rect.y + rect.h / 2 + 4) as f32,
        11.5,
        if theme.is_dark() {
            mix(theme.danger, 0xffffff, 0.35)
        } else {
            theme.danger
        },
        Face::Ui,
    );
}

pub fn user_initial(display: &str, user: &str) -> String {
    display
        .chars()
        .find(|c| !c.is_whitespace())
        .or_else(|| user.chars().next())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uxconf::{BackdropStyle, DesktopConfig, ThemeMode, ThemeStyle};

    #[test]
    fn session_backdrop_respects_solid_and_theme_styles() {
        let mut cfg = DesktopConfig::default();
        cfg.backdrop_style = BackdropStyle::Solid;
        cfg.solid_color = 0x224466;
        let theme = Theme::from_config(&cfg);
        let bg = session_backdrop(&cfg, &theme, "", 64, 48);
        assert_eq!(bg.len(), 64 * 48);
        // Solid backdrop produces non-uniform vertical tint around solid_color (not flat black)
        assert_ne!(bg[0], 0);
        assert_ne!(bg[0], bg[64 * 47]);

        // Win98 backdrop uses flat solid color / classic teal without vignette
        let mut cfg98 = DesktopConfig::default();
        cfg98.theme_id = "win98".to_string();
        cfg98.theme_style = ThemeStyle::Win98;
        cfg98.backdrop_style = BackdropStyle::Solid;
        cfg98.solid_color = 0x008080;
        let theme98 = Theme::from_config(&cfg98);
        let bg98 = session_backdrop(&cfg98, &theme98, "", 32, 32);
        assert_eq!(bg98[0] & 0x00ff_ffff, 0x008080);

        // Pre-blurred backdrop matches dimensions
        let (bg2, blur2) = build_backdrops(&cfg, &theme, "", 64, 48);
        assert_eq!(bg2.len(), 64 * 48);
        assert_eq!(blur2.len(), 64 * 48);

        // Dark mode vs light mode produce distinct backdrops
        let mut cfg_light = DesktopConfig::default();
        cfg_light.theme_id = "spui-4".to_string();
        cfg_light.theme_style = ThemeStyle::Spui;
        cfg_light.mode = ThemeMode::Light;
        cfg_light.backdrop_style = BackdropStyle::Cover;
        cfg_light.wallpaper.clear();
        let mut cfg_dark = cfg_light.clone();
        cfg_dark.mode = ThemeMode::Dark;
        let bg_l = session_backdrop(&cfg_light, &Theme::from_config(&cfg_light), "", 48, 36);
        let bg_d = session_backdrop(&cfg_dark, &Theme::from_config(&cfg_dark), "", 48, 36);
        assert_ne!(bg_l[48 * 18 + 24], bg_d[48 * 18 + 24]);
    }

    #[test]
    fn format_clock_respects_config_flags() {
        let mut cfg = DesktopConfig::default();
        cfg.clock_24h = true;
        cfg.clock_seconds = false;
        cfg.clock_show_date = true;
        let (t1, d1) = format_clock_for(&cfg);
        assert_eq!(t1.len(), 5, "expected HH:MM, got {t1}");
        assert!(!d1.is_empty());

        cfg.clock_seconds = true;
        let (t2, _) = format_clock_for(&cfg);
        assert_eq!(t2.len(), 8, "expected HH:MM:SS, got {t2}");

        cfg.clock_24h = false;
        cfg.clock_seconds = false;
        cfg.clock_show_date = false;
        let (t3, d3) = format_clock_for(&cfg);
        assert!(
            t3.starts_with("上午 ") || t3.starts_with("下午 "),
            "got {t3}"
        );
        assert!(d3.is_empty());
    }
}
