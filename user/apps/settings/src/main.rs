/*
 *
 *       user/apps/settings/src/main.rs
 *       SPUI 4.0 System Settings: 11-category preferences & shared settings view
 *
 *       2026/11/01 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Settings window. This file holds the state, input handling and changes sent
//! to `uxconfd`; the content of each page is in `pages`.

mod pages;

use spui_ui::app::{App, UiEvent};
use spui_ui::draw::{Canvas, Rect, Sprite};
use spui_ui::icons::{self, Icon};
use spui_ui::text::{Face, TextRenderer};
use spui_ui::theme::Theme;
use spui_ui::ui;
use spui_ui::x11::{CursorKind, Key, Result};
use std::ffi::CStr;
use std::fs;
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uxconf::{
    format_hex_rgb, wallpaper_dir, BackdropStyle, ButtonLayout, CompositorQuality,
    CursorStyle, DesktopConfig, DoubleClickAction, FocusMode, NetMode, PanelPosition, ThemeMode,
    ThemePreset, Value, WindowPlacement, ACCENT_PRESETS, RESOLUTIONS, SOLID_BG_PRESETS,
    THEME_PRESETS, TIMEZONES,
};
use x11rb::protocol::xproto::ConnectionExt;

const SIDEBAR_W: i32 = 196;
const HEADER_H: i32 = 52;
const ROW_H: i32 = 56;
const THUMB_W: usize = 112;
const THUMB_H: usize = 66;
const MAX_CONTENT_W: i32 = 820;

/// Width of the cards on a page in a window of width `w`.
fn content_width(w: i32) -> i32 {
    (w - SIDEBAR_W - 48).clamp(320, MAX_CONTENT_W)
}

fn root_resolution(app: &App) -> (u16, u16) {
    app.x
        .conn
        .get_geometry(app.x.root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map_or((app.x.width, app.x.height), |g| (g.width, g.height))
}

/// What the main loop has to do after a mouse button event.
#[derive(Clone, Copy, Debug, Default)]
struct ClickOutcome {
    redraw: bool,
    cursor: Option<CursorKind>,
}

const FONT_SCALES: [(i64, &str); 3] = [(90, "小"), (100, "标准"), (115, "大")];
const DESKTOP_ICON_SIZES: [(i64, &str); 3] = [(32, "小"), (40, "标准"), (48, "大")];
const PANEL_SIZES: [(i64, &str); 3] = [(38, "小"), (46, "标准"), (54, "大")];
const BLANK_TIMEOUTS: [(i64, &str); 4] = [
    (0, "从不"),
    (300, "5 分钟"),
    (600, "10 分钟"),
    (900, "15 分钟"),
];
const MOUSE_SPEEDS: [(i64, &str); 5] =
    [(1, "慢"), (2, "较慢"), (3, "适中"), (4, "较快"), (5, "快")];
const DOUBLE_CLICK_SPEEDS: [(i64, &str); 3] = [(250, "快"), (380, "适中"), (550, "慢")];
const KEY_DELAYS: [(i64, &str); 3] = [(250, "短"), (400, "适中"), (600, "长")];
const KEY_RATES: [(i64, &str); 3] = [(15, "慢"), (30, "适中"), (45, "快")];
const IME_SCHEMES: [(&str, &str); 6] = [
    ("full", "全拼"),
    ("xiaohe", "小鹤双拼"),
    ("ziranma", "自然码双拼"),
    ("microsoft", "微软双拼"),
    ("sogou", "搜狗双拼"),
    ("abc", "智能 ABC 双拼"),
];
const IME_PAGE_SIZES: [(i64, &str); 5] = [(5, "5"), (6, "6"), (7, "7"), (8, "8"), (9, "9")];
const CODE_FONT_SIZES: [(i64, &str); 4] = [(12, "12"), (14, "14"), (16, "16"), (18, "18")];
const SCROLLBACK_PRESETS: [(i64, &str); 3] =
    [(500, "500 行"), (1000, "1000 行"), (3000, "3000 行")];
const TAB_WIDTHS: [(i64, &str); 3] = [(2, "2 空格"), (4, "4 空格"), (8, "8 空格")];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Page {
    Appearance,
    Fonts,
    Network,
    DesktopPanel,
    Windows,
    Display,
    Sound,
    Input,
    Applications,
    DateTime,
    Logs,
    About,
}

impl Page {
    pub const fn title(self) -> &'static str {
        match self {
            Self::Appearance => "外观",
            Self::Fonts => "字体",
            Self::Network => "网络",
            Self::DesktopPanel => "桌面和面板",
            Self::Windows => "窗口",
            Self::Display => "显示",
            Self::Sound => "声音",
            Self::Input => "键盘和鼠标",
            Self::Applications => "应用",
            Self::DateTime => "日期和时间",
            Self::Logs => "日志",
            Self::About => "关于",
        }
    }

    pub const fn channels(self) -> &'static [&'static str] {
        match self {
            Self::Appearance => &["appearance"],
            Self::Fonts => &["font"],
            Self::Network => &["network"],
            Self::DesktopPanel => &["desktop", "panel"],
            Self::Windows => &["wm"],
            Self::Display => &["display"],
            Self::Sound => &["sound"],
            Self::Input => &["input"],
            Self::Applications => &["terminal", "files", "editor"],
            Self::DateTime => &["datetime"],
            Self::Logs => &[],
            Self::About => &[],
        }
    }
}

/// A setting that can be found through the search field.
pub struct SettingSearchItem {
    pub page: Page,
    pub title: &'static str,
    pub keywords: &'static str,
}

const fn item(page: Page, title: &'static str, keywords: &'static str) -> SettingSearchItem {
    SettingSearchItem {
        page,
        title,
        keywords,
    }
}

const SETTING_ITEMS: &[SettingSearchItem] = &[
    item(Page::Appearance, "浅色和深色", "dark light mode theme 深色模式 夜间 暗色"),
    item(Page::Appearance, "强调色", "accent color 颜色 主题色"),
    item(Page::Appearance, "文字大小", "font scale size 字号 缩放 界面大小"),
    item(Page::Appearance, "主题", "theme win98 windows classic aero glass 皮肤 风格 复古 毛玻璃"),
    item(Page::Fonts, "界面字体", "font ui family 字体"),
    item(Page::Fonts, "文档字体", "font document serif 字体"),
    item(Page::Fonts, "等宽字体", "font mono code 终端字体 代码"),
    item(Page::Network, "以太网", "ethernet lan wired 有线 网卡 联网 断网"),
    item(Page::Network, "IP 地址分配", "ip ipv4 dhcp static 静态 手动 自动 网关 子网掩码"),
    item(Page::Network, "DNS 服务器", "dns 域名"),
    item(Page::Network, "测试网络连接", "ping gateway 网关 诊断 上不了网"),
    item(Page::Network, "MAC 地址", "mac 物理地址 硬件地址"),
    item(Page::DesktopPanel, "壁纸", "wallpaper background 背景 图片 桌面背景"),
    item(Page::DesktopPanel, "背景颜色", "solid color 纯色"),
    item(Page::DesktopPanel, "桌面图标", "desktop icons 图标大小"),
    item(Page::DesktopPanel, "面板位置和高度", "panel taskbar 任务栏 顶部 底部"),
    item(Page::DesktopPanel, "全屏开始屏幕", "start screen menu fullscreen 开始菜单 磁贴"),
    item(Page::Windows, "标题栏按钮位置", "titlebar button 关闭按钮 左侧 右侧"),
    item(Page::Windows, "双击标题栏", "double click titlebar 最大化 最小化"),
    item(Page::Windows, "激活窗口", "focus hover 焦点 悬停"),
    item(Page::Windows, "新窗口位置", "placement cascade center 居中"),
    item(Page::Windows, "透明和模糊", "blur effect compositor performance 特效 性能 毛玻璃 卡顿"),
    item(Page::Display, "分辨率", "resolution screen 屏幕 大小"),
    item(Page::Display, "关闭屏幕", "blank timeout power 节能 熄屏 休眠"),
    item(Page::Display, "硬件加速", "gpu 3d opengl virgl 显卡 驱动"),
    item(Page::Sound, "音量", "volume master 声音大小"),
    item(Page::Sound, "静音", "mute"),
    item(Page::Sound, "输出设备", "sound card alsa 声卡 扬声器"),
    item(Page::Sound, "提示音", "sound event 音效 铃声 通知音"),
    item(Page::Input, "鼠标主按键", "mouse left handed 左手 右键"),
    item(Page::Input, "指针速度", "mouse speed pointer 光标 灵敏度"),
    item(Page::Input, "双击速度", "double click mouse"),
    item(Page::Input, "自然滚动", "natural scroll wheel 滚轮"),
    item(Page::Input, "按键重复", "keyboard repeat 键盘 连发 延迟"),
    item(Page::Input, "中文输入法", "ime pinyin 拼音 输入法 候选词 中英文"),
    item(Page::Input, "拼音方案", "shuangpin 双拼 全拼 小鹤 自然码"),
    item(Page::Input, "模糊音", "fuzzy pinyin 拼音"),
    item(Page::Applications, "终端", "terminal font color cursor 字号 配色 光标"),
    item(Page::Applications, "文件", "files hidden 隐藏文件 单击打开 文件夹"),
    item(Page::Applications, "文本编辑器", "editor tab line number 行号 缩进"),
    item(Page::DateTime, "自动设置时间", "ntp sync 同步 校准"),
    item(Page::DateTime, "24 小时制", "clock 12 24 时间格式"),
    item(Page::DateTime, "时区", "timezone utc"),
    item(Page::DateTime, "面板时钟", "clock seconds date 秒 日期"),
    item(Page::Logs, "系统日志", "log journal kernel error 内核 错误 警告 诊断"),
    item(Page::Logs, "启动日志框", "boot log overlay 开机"),
    item(Page::About, "设备名称", "hostname computer name 主机名 电脑名称"),
    item(Page::About, "处理器和内存", "cpu memory ram disk 硬件 配置 磁盘"),
    item(Page::About, "系统版本", "version kernel os 内核 版本"),
    item(Page::About, "恢复出厂设置", "factory reset 重置 还原 清除数据"),
];

/// Settings matching `query`, those with a matching name first.
pub fn search_settings(query: &str) -> Vec<&'static SettingSearchItem> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<(u8, &SettingSearchItem)> = SETTING_ITEMS
        .iter()
        .filter_map(|item| {
            let rank = if item.title.to_lowercase().contains(&q) {
                0
            } else if item.page.title().contains(&q) {
                1
            } else if item.keywords.contains(&q) {
                2
            } else {
                return None;
            };
            Some((rank, item))
        })
        .collect();
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, item)| item).collect()
}

const NAV: [(Page, &str, Icon); 12] = [
    (Page::Appearance, "外观", Icon::Appearance),
    (Page::Fonts, "字体", Icon::Editor),
    (Page::Network, "网络", Icon::Network),
    (Page::DesktopPanel, "桌面和面板", Icon::Panel),
    (Page::Windows, "窗口", Icon::WindowManager),
    (Page::Display, "显示", Icon::Display),
    (Page::Sound, "声音", Icon::Sound),
    (Page::Input, "键盘和鼠标", Icon::InputDevices),
    (Page::Applications, "应用", Icon::Applications),
    (Page::DateTime, "日期和时间", Icon::DateTime),
    (Page::Logs, "日志", Icon::FileText),
    (Page::About, "关于", Icon::About),
];

/// Every page must appear in the sidebar; a page that is missing from `NAV`
/// can only be reached by search or by slug, which is easy to miss.
#[cfg(test)]
mod nav_tests {
    use super::*;

    #[test]
    fn nav_lists_every_page() {
        let pages = [
            Page::Appearance,
            Page::Fonts,
            Page::Network,
            Page::DesktopPanel,
            Page::Windows,
            Page::Display,
            Page::Sound,
            Page::Input,
            Page::Applications,
            Page::DateTime,
            Page::Logs,
            Page::About,
        ];
        for page in pages {
            assert!(
                NAV.iter().any(|(candidate, _, _)| *candidate == page),
                "{page:?} is missing from NAV"
            );
        }
        assert_eq!(NAV.len(), pages.len(), "NAV has a duplicate or extra entry");
    }
}

/// Installed families, scanned once per settings process.
fn font_family_choices() -> &'static [String] {
    static CACHE: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        spui_ui::fonts::scan(std::path::Path::new("/"))
            .into_iter()
            .map(|family| family.name)
            .collect()
    })
}

/// Next family in the cycle, starting at "system default".
fn next_font_family(current: &str) -> String {
    let families = font_family_choices();
    if families.is_empty() {
        return String::new();
    }
    let mut index = 0usize;
    if !current.is_empty() {
        match families.iter().position(|name| name == current) {
            Some(pos) => index = pos + 1,
            None => index = 0,
        }
    }
    if index >= families.len() {
        String::new()
    } else {
        families[index].clone()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum HitTarget {
    Nav(usize),
    ResetPage,
    ThemePreset(usize),
    ExternalTheme(usize),
    ThemeFilter(ThemeFilter),
    ThemeSearchInput,
    ThemeSearchClear,
    ThemeRefresh,
    ThemeStore,
    FontRole(u8),
    FontReset,
    ThemePagePrev,
    ThemePageNext,
    ThemeExpandToggle,
    ThemeMode(ThemeMode),
    Accent(usize),
    FontScale(usize),
    NetEnabled,
    NetMode(usize),
    NetInput(usize),
    NetApply,
    NetRenew,
    NetRefresh,
    NetPingGateway,
    BackdropStyle(usize),
    Wallpaper(usize),
    SolidColor(usize),
    DesktopIconsVisible,
    DesktopIconSize(usize),
    PanelPosition(usize),
    PanelSize(usize),
    PanelShowPinned,
    PanelStartFullscreen,
    SearchInput,
    /// Index into the results of the current query.
    SearchResult(usize),
    WmButtonLayout(usize),
    WmDoubleClick(usize),
    WmFocusMode(usize),
    WmAutoRaise,
    WmPlacement(usize),
    WmCompositorQuality(usize),
    Resolution(usize),
    BlankTimeout(usize),
    SoundMuted,
    SoundMasterSlider,
    SoundEnabled,
    SoundEventStartup,
    SoundEventUi,
    SoundEventNotify,
    SoundEventAlert,
    SoundEventVolume,
    SoundPreview(usize),
    MouseHandedness(usize),
    MouseSpeed(usize),
    DoubleClickSpeed(usize),
    NaturalScroll,
    KeyRepeatEnabled,
    KeyRepeatDelay(usize),
    KeyRepeatRate(usize),
    ImeEnabled,
    ImeScheme(usize),
    ImeLayout(usize),
    ImePageSize(usize),
    ImeToggleKey(usize),
    ImeFuzzyPinyin,
    ImeCnPunct,
    ImeMixedEnglish,
    TermFontSize(usize),
    TermPalette(usize),
    TermCursorStyle(usize),
    TermScrollback(usize),
    FilesShowHidden,
    FilesFoldersFirst,
    FilesSingleClick,
    EditorFontSize(usize),
    EditorLineNumbers,
    EditorHighlightLine,
    EditorTabWidth(usize),
    Clock24h,
    ClockSeconds,
    ClockShowDate,
    ClockNtp,
    LogOverlay,
    Timezone(usize),
    FactoryReset,
    LogFilter(usize),
    LogRefresh,
    LogSelect(usize),
    JumpToLogs,
    CopySystemInfo,
}

static FACTORY_RESET_ARMED: Mutex<Option<std::time::Instant>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogFilterType {
    All,
    Kernel,
    Services,
    ErrorsWarns,
}

#[derive(Clone, Debug)]
struct SystemLogEntry {
    #[allow(dead_code)]
    seq: u64,
    mono_us: u64,
    prio: u8,
    unit: String,
    tag: String,
    message: String,
}

struct LogViewerState {
    entries: Vec<SystemLogEntry>,
    filter: LogFilterType,
    selected: Option<usize>,
    total_count: usize,
    error_count: usize,
    warn_count: usize,
    uptime_str: String,
}

/// The last `limit` journal entries of this boot as field maps, from
/// `journalctl --output=json` (one flat JSON object per line).
fn journal_records(limit: usize) -> Vec<std::collections::HashMap<String, String>> {
    let Ok(output) = Command::new("/usr/bin/journalctl")
        .args(["--boot", "--output=json", "--no-pager", "--quiet"])
        .arg(format!("--lines={limit}"))
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(parse_journal_json)
        .collect()
}

/// Parse one journalctl JSON object. Values are strings, `null`, numbers,
/// byte arrays (fields that are not valid UTF-8) or arrays of strings (a
/// field set more than once, of which the first is kept).
fn parse_journal_json(line: &str) -> Option<std::collections::HashMap<String, String>> {
    struct Parser<'a> {
        bytes: &'a [u8],
        at: usize,
    }
    impl Parser<'_> {
        fn skip_space(&mut self) {
            while self.bytes.get(self.at).is_some_and(|b| b.is_ascii_whitespace()) {
                self.at += 1;
            }
        }
        fn eat(&mut self, byte: u8) -> Option<()> {
            self.skip_space();
            (self.bytes.get(self.at) == Some(&byte)).then(|| self.at += 1)
        }
        fn hex4(&mut self) -> Option<u32> {
            let digits = std::str::from_utf8(self.bytes.get(self.at..self.at + 4)?).ok()?;
            self.at += 4;
            u32::from_str_radix(digits, 16).ok()
        }
        fn string(&mut self) -> Option<String> {
            self.eat(b'"')?;
            let mut out = Vec::new();
            loop {
                let byte = *self.bytes.get(self.at)?;
                self.at += 1;
                match byte {
                    b'"' => return Some(String::from_utf8_lossy(&out).into_owned()),
                    b'\\' => {
                        let escaped = *self.bytes.get(self.at)?;
                        self.at += 1;
                        let ch = match escaped {
                            b'n' => '\n',
                            b'r' => '\r',
                            b't' => '\t',
                            b'b' => '\u{8}',
                            b'f' => '\u{c}',
                            b'u' => {
                                let high = self.hex4()?;
                                let code = if (0xd800..0xdc00).contains(&high)
                                    && self.bytes.get(self.at..self.at + 2) == Some(b"\\u")
                                {
                                    self.at += 2;
                                    let low = self.hex4()?;
                                    0x10000 + ((high - 0xd800) << 10) + (low.wrapping_sub(0xdc00) & 0x3ff)
                                } else {
                                    high
                                };
                                char::from_u32(code).unwrap_or('\u{fffd}')
                            }
                            other => other as char,
                        };
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    other => out.push(other),
                }
            }
        }
        fn scalar(&mut self) -> Option<String> {
            self.skip_space();
            let start = self.at;
            while self
                .bytes
                .get(self.at)
                .is_some_and(|b| !matches!(b, b',' | b']' | b'}') && !b.is_ascii_whitespace())
            {
                self.at += 1;
            }
            let text = std::str::from_utf8(&self.bytes[start..self.at]).ok()?;
            Some(if text == "null" { String::new() } else { text.to_string() })
        }
        fn value(&mut self) -> Option<String> {
            self.skip_space();
            match self.bytes.get(self.at)? {
                b'"' => self.string(),
                b'[' => {
                    self.at += 1;
                    let mut bytes = Vec::new();
                    let mut first = None;
                    loop {
                        self.skip_space();
                        if self.eat(b']').is_some() {
                            break;
                        }
                        let item = self.value()?;
                        match item.parse::<u8>() {
                            Ok(byte) if first.is_none() => bytes.push(byte),
                            _ => {
                                first.get_or_insert(item);
                            }
                        }
                        self.skip_space();
                        if self.eat(b',').is_none() {
                            self.eat(b']')?;
                            break;
                        }
                    }
                    Some(first.unwrap_or_else(|| String::from_utf8_lossy(&bytes).into_owned()))
                }
                _ => self.scalar(),
            }
        }
    }
    let mut parser = Parser {
        bytes: line.as_bytes(),
        at: 0,
    };
    parser.eat(b'{')?;
    let mut fields = std::collections::HashMap::new();
    if parser.eat(b'}').is_some() {
        return Some(fields);
    }
    loop {
        let key = parser.string()?;
        parser.eat(b':')?;
        let value = parser.value()?;
        fields.insert(key, value);
        if parser.eat(b',').is_none() {
            parser.eat(b'}')?;
            return Some(fields);
        }
    }
}

impl LogViewerState {
    fn load() -> Self {
        use std::io::Read;
        use std::os::unix::fs::OpenOptionsExt;

        let mut entries = Vec::new();

        // 1. Ingest from /dev/kmsg
        if let Ok(mut nb_file) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0o4000)
            .open("/dev/kmsg")
        {
            let mut buf = [0u8; 2048];
            while let Ok(n) = nb_file.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if let Ok(s) = std::str::from_utf8(&buf[..n]) {
                    if let Some(comma1) = s.find(',') {
                        let pnum: u32 = s[..comma1].parse().unwrap_or(6);
                        let prio = (pnum & 7) as u8;
                        let rem = &s[comma1 + 1..];
                        if let Some(comma2) = rem.find(',') {
                            let seq: u64 = rem[..comma2].parse().unwrap_or(0);
                            let rem2 = &rem[comma2 + 1..];
                            if let Some(comma3) = rem2.find(',') {
                                let usec: u64 = rem2[..comma3].parse().unwrap_or(0);
                                if let Some(semi) = rem2.find(';') {
                                    let msg = rem2[semi + 1..].trim();
                                    entries.push(SystemLogEntry {
                                        seq,
                                        mono_us: usec,
                                        prio,
                                        unit: "kernel".to_string(),
                                        tag: "kernel".to_string(),
                                        message: msg.to_string(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        // 2. systemd-journald, through journalctl's JSON output (the stable
        //    interface journald offers; members of wheel may read it).
        for record in journal_records(2000) {
            let field = |key: &str| record.get(key).cloned().unwrap_or_default();
            let mono_us: u64 = field("__MONOTONIC_TIMESTAMP").parse().unwrap_or(0);
            let unit = if field("_TRANSPORT") == "kernel" {
                "kernel".to_string()
            } else {
                field("_SYSTEMD_UNIT")
            };
            // /dev/kmsg already supplied the kernel's own records.
            if unit == "kernel" && entries.iter().any(|e| e.mono_us == mono_us) {
                continue;
            }
            let ident = field("SYSLOG_IDENTIFIER");
            let comm = field("_COMM");
            let tag = if !ident.is_empty() {
                ident
            } else if !comm.is_empty() {
                comm
            } else {
                unit.clone()
            };
            entries.push(SystemLogEntry {
                seq: field("__SEQNUM").parse().unwrap_or(0),
                mono_us,
                prio: field("PRIORITY").parse().unwrap_or(6),
                unit,
                tag,
                message: field("MESSAGE").replace(['\n', '\r'], " "),
            });
        }

        entries.sort_by_key(|e| e.mono_us);

        let total_count = entries.len();
        let mut error_count = 0;
        let mut warn_count = 0;

        for e in &entries {
            if e.prio <= 3 {
                error_count += 1;
            } else if e.prio == 4 {
                warn_count += 1;
            }
        }

        let uptime_str = fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| s.split('.').next()?.parse().ok())
            .map_or_else(|| "未知".to_string(), pages::duration_label);

        Self {
            entries,
            filter: LogFilterType::All,
            selected: None,
            total_count,
            error_count,
            warn_count,
            uptime_str,
        }
    }
}

struct HitBox {
    rect: Rect,
    target: HitTarget,
}

struct SystemInfo {
    hostname: String,
    os_name: String,
    kernel: String,
    /// Word size and machine name.
    machine: String,
    cpu: String,
    memory: String,
    disk: String,
}

impl SystemInfo {
    /// Plain text for a problem report.
    fn report(&self) -> String {
        format!(
            "操作系统：{}\n桌面：SPUI 4.0\n内核：{}\n系统类型：{}\n处理器：{}\n内存：{}\n磁盘：{}\n",
            self.os_name, self.kernel, self.machine, self.cpu, self.memory, self.disk
        )
    }

    fn gather() -> Self {
        let hostname = fs::read_to_string("/etc/hostname")
            .ok()
            .and_then(|s| s.lines().next().map(str::trim).map(str::to_string))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "spaceos".to_string());

        let os_raw = fs::read_to_string("/etc/os-release").unwrap_or_default();
        let os_name = os_raw
            .lines()
            .find_map(|l| l.strip_prefix("PRETTY_NAME="))
            .map(|v| v.trim_matches('"').to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "SpaceOS 9".to_string());

        let (kernel, arch) = read_uname();
        let machine = if arch.contains("64") {
            format!("64 位，{arch}")
        } else {
            arch
        };

        Self {
            hostname,
            os_name,
            kernel,
            machine,
            cpu: read_cpu_summary(),
            memory: read_mem_capacity(),
            disk: read_disk_capacity(),
        }
    }
}

fn read_uname() -> (String, String) {
    // SAFETY: `uts` is stack-allocated and zero-initialized before `libc::uname` populates its NUL-terminated fields.
    unsafe {
        let mut uts: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut uts) == 0 {
            let sys = CStr::from_ptr(uts.sysname.as_ptr()).to_string_lossy();
            let rel = CStr::from_ptr(uts.release.as_ptr()).to_string_lossy();
            let mach = CStr::from_ptr(uts.machine.as_ptr()).to_string_lossy();
            return (format!("{sys} {rel}"), mach.into_owned());
        }
    }
    ("SpaceKernel".to_string(), "x86_64".to_string())
}

fn read_cpu_summary() -> String {
    let raw = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let mut model = String::new();
    let mut cores = 0usize;
    for line in raw.lines() {
        if line.starts_with("processor") {
            cores += 1;
        } else if model.is_empty() {
            if let Some((k, val)) = line.split_once(':') {
                if matches!(k.trim(), "model name" | "Hardware" | "Processor" | "uarch") {
                    model = val.trim().to_string();
                }
            }
        }
    }
    let cores = cores.max(1);
    if model.is_empty() {
        format!("{cores} 核处理器")
    } else {
        format!("{model} × {cores}")
    }
}

fn format_capacity_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: u64 = 1024 * 1024;
    if bytes >= (1024 * 1024 * 1024) {
        format!("{:.1} GiB", bytes as f64 / GIB)
    } else if bytes >= MIB {
        format!("{} MiB", bytes / MIB)
    } else {
        "未知".to_string()
    }
}

fn read_mem_capacity() -> String {
    let raw = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let total_kib = raw.lines().find_map(|line| {
        let rest = line.strip_prefix("MemTotal:")?;
        rest.split_whitespace().next()?.parse::<u64>().ok()
    });
    match total_kib {
        Some(kib) if kib > 0 => format_capacity_bytes(kib.saturating_mul(1024)),
        _ => "未知".to_string(),
    }
}

fn read_disk_capacity() -> String {
    // SAFETY: `c"/"` is a static NUL-terminated path and `vfs` is a valid writable `libc::statvfs` struct.
    unsafe {
        let mut vfs: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c"/".as_ptr(), &mut vfs) == 0 {
            let bsize = if vfs.f_frsize > 0 {
                vfs.f_frsize as u64
            } else {
                vfs.f_bsize as u64
            };
            let total = (vfs.f_blocks as u64).saturating_mul(bsize);
            if total > 0 {
                return format_capacity_bytes(total);
            }
        }
    }
    "未知".to_string()
}

fn apply_local_timezone(tz: &str) {
    if tz.is_empty() || tz.contains("..") || tz.starts_with('/') {
        return;
    }
    // Evaluated in Rust: setting `TZ` would race with this process's threads.
    uxconf::localtime::set_desktop_zone(tz);
}

fn format_datetime_preview(cfg: &DesktopConfig) -> (String, String) {
    let (year, mon, mday, hour, min, sec, wday) = {
        let t = uxconf::localtime::now();
        (t.year, t.month, t.day, t.hour, t.minute, t.second, t.weekday)
    };
    let time_str = if cfg.clock_24h {
        if cfg.clock_seconds {
            format!("{hour:02}:{min:02}:{sec:02}")
        } else {
            format!("{hour:02}:{min:02}")
        }
    } else {
        let period = if hour < 12 { "上午" } else { "下午" };
        let h12 = match hour % 12 {
            0 => 12,
            h => h,
        };
        if cfg.clock_seconds {
            format!("{period} {h12:02}:{min:02}:{sec:02}")
        } else {
            format!("{period} {h12:02}:{min:02}")
        }
    };
    let weekday = match wday {
        0 => "星期日",
        1 => "星期一",
        2 => "星期二",
        3 => "星期三",
        4 => "星期四",
        5 => "星期五",
        _ => "星期六",
    };
    let tz_label = TIMEZONES
        .iter()
        .find_map(|(id, name)| (*id == cfg.timezone).then_some(*name))
        .unwrap_or(cfg.timezone.as_str());
    let date_str = format!("{year}年{mon}月{mday}日 {weekday}，{tz_label}");
    (time_str, date_str)
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

fn aspect_ratio_label(w: u16, h: u16) -> String {
    if w == 0 || h == 0 {
        return String::new();
    }
    let g = gcd_u32(u32::from(w), u32::from(h));
    let rw = u32::from(w) / g;
    let rh = u32::from(h) / g;
    match (rw, rh) {
        (8, 5) => "16:10".to_string(),
        _ => format!("{rw}:{rh}"),
    }
}

fn scroll_viewport_in(bounds: Rect) -> Rect {
    Rect::new(
        bounds.x + SIDEBAR_W,
        bounds.y + HEADER_H,
        (bounds.w - SIDEBAR_W - 1).max(1),
        (bounds.h - HEADER_H - 1).max(1),
    )
}

fn load_wallpaper_thumbnails(
    wallpapers: &[spui_ui::theme::DiscoveredWallpaper],
) -> Vec<Option<Sprite>> {
    let dir = wallpaper_dir();
    wallpapers
        .iter()
        .map(|wp| {
            let path = format!("{dir}/{}", wp.file);
            let decoded = icons::decode_jpeg(Path::new(&path))
                .or_else(|| icons::decode_png(Path::new(&path)))?;
            let opaque = decoded.scale_cover_opaque(THUMB_W, THUMB_H);
            let pixels = opaque.into_iter().map(|px| 0xff00_0000 | px).collect();
            Some(Sprite {
                width: THUMB_W as u32,
                height: THUMB_H as u32,
                pixels,
            })
        })
        .collect()
}

fn push_clipped_hit(hits: &mut Vec<HitBox>, viewport: Rect, rect: Rect, target: HitTarget) {
    let clipped = rect.intersect(viewport);
    if !clipped.is_empty() {
        hits.push(HitBox {
            rect: clipped,
            target,
        });
    }
}

fn find_hit(hits: &[HitBox], x: i32, y: i32) -> Option<HitTarget> {
    hits.iter()
        .rev()
        .find_map(|h| h.rect.contains(x, y).then_some(h.target))
}

fn nearest_preset_index(presets: &[(i64, &str)], value: i64) -> usize {
    presets
        .iter()
        .enumerate()
        .min_by_key(|(_, (v, _))| (*v - value).abs())
        .map_or(0, |(idx, _)| idx)
}

struct NetPageState {
    status: uxconf::net::NetStatus,
    inputs: [String; 4],
    focused: Option<usize>,
    ping_note: String,
    last_refresh: Instant,
}

impl NetPageState {
    fn new(cfg: &DesktopConfig) -> Self {
        Self {
            status: uxconf::net::query_status(),
            inputs: [
                cfg.net_address.clone(),
                cfg.net_prefixlen.to_string(),
                cfg.net_gateway.clone(),
                cfg.net_dns.clone(),
            ],
            focused: None,
            ping_note: String::new(),
            last_refresh: Instant::now(),
        }
    }

    fn sync_from_config(&mut self, cfg: &DesktopConfig) {
        self.inputs = [
            cfg.net_address.clone(),
            cfg.net_prefixlen.to_string(),
            cfg.net_gateway.clone(),
            cfg.net_dns.clone(),
        ];
    }

    fn refresh(&mut self) {
        self.status = uxconf::net::query_status();
        self.last_refresh = Instant::now();
    }
}

/// Parse a category slug or identifier into a concrete [`Page`].
pub fn parse_initial_page(arg: Option<&str>) -> Page {
    match arg.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("font" | "fonts" | "字体") => Page::Fonts,
        Some("network" | "net") => Page::Network,
        Some("desktop" | "panel") => Page::DesktopPanel,
        Some("windows" | "wm") => Page::Windows,
        Some("display") => Page::Display,
        Some("sound" | "audio" | "volume") => Page::Sound,
        Some("input") => Page::Input,
        Some("apps" | "applications") => Page::Applications,
        Some("datetime" | "time") => Page::DateTime,
        Some("logs" | "journal") => Page::Logs,
        Some("about") => Page::About,
        _ => Page::Appearance,
    }
}

fn apply_static_network_settings(
    host: &mut App,
    net_state: &mut NetPageState,
    status: &mut String,
) {
    let addr_raw = net_state.inputs[0].trim();
    if addr_raw.parse::<Ipv4Addr>().is_err() {
        *status = "IP 地址不正确，例如 10.0.2.15".to_string();
        return;
    }
    let Some(prefixlen) = uxconf::net::parse_prefix_or_netmask(&net_state.inputs[1]) else {
        *status = "子网掩码不正确，例如 255.255.255.0 或 24".to_string();
        return;
    };
    let gw_raw = net_state.inputs[2].trim();
    if !gw_raw.is_empty() && gw_raw.parse::<Ipv4Addr>().is_err() {
        *status = "网关不正确，例如 10.0.2.2".to_string();
        return;
    }
    let dns_raw = net_state.inputs[3].trim();
    if !dns_raw.is_empty() && dns_raw.parse::<Ipv4Addr>().is_err() {
        *status = "DNS 服务器不正确，例如 10.0.2.3".to_string();
        return;
    }

    let next_serial = host.config.net_apply_serial.wrapping_add(1);
    host.set_config_property("network", "/address", Value::String(addr_raw.to_string()));
    host.set_config_property("network", "/prefixlen", Value::Int(i64::from(prefixlen)));
    host.set_config_property("network", "/gateway", Value::String(gw_raw.to_string()));
    host.set_config_property("network", "/dns", Value::String(dns_raw.to_string()));
    host.set_config_property("network", "/apply-serial", Value::Int(next_serial));
    net_state.inputs[1] = prefixlen.to_string();

    match uxconf::net::request_apply(&host.config) {
        Ok(msg) => *status = msg,
        Err(err) => *status = err,
    }
    net_state.refresh();
}

fn scrollbar_track_in(bounds: Rect) -> Rect {
    let vp = scroll_viewport_in(bounds);
    Rect::new(
        bounds.right() - ui::SCROLLBAR_HIT_W - 2,
        vp.y + 4,
        ui::SCROLLBAR_HIT_W,
        (vp.h - 8).max(8),
    )
}

fn volume_from_slider_x(rect: Rect, x: i32) -> i32 {
    let frac = ((x - rect.x) as f32 / rect.w.max(1) as f32).clamp(0.0, 1.0);
    (frac * 100.0).round() as i32
}

/// Apply the master volume to the hardware mixer immediately. While a slider
/// drag is in progress (`persist == false`) the value is only staged locally;
/// `commit_master_volume` persists it once on release so dragging does not
/// fsync the config file and broadcast to every client per motion event.
fn apply_master_volume(host: &mut App, vol: i32, persist: bool) {
    let clamped = vol.clamp(0, 100);
    if clamped != host.config.sound_master_volume {
        let value = Value::Int(i64::from(clamped));
        if persist {
            host.set_config_property("sound", "/master-volume", value);
        } else {
            host.stage_config_property("sound", "/master-volume", value);
        }
    }
    if host.config.sound_muted && clamped > 0 {
        if persist {
            host.set_config_property("sound", "/muted", Value::Bool(false));
        } else {
            host.stage_config_property("sound", "/muted", Value::Bool(false));
        }
    }
    let muted_effective = host.config.sound_muted && clamped == 0;
    spui_ui::sound::apply_mixer_volume(clamped, muted_effective);
}

/// Persist the staged drag value (volume and the implied unmute) to `uxconfd`.
fn commit_master_volume(host: &mut App) {
    let vol = host.config.sound_master_volume;
    let muted = host.config.sound_muted;
    host.set_config_property("sound", "/master-volume", Value::Int(i64::from(vol)));
    host.set_config_property("sound", "/muted", Value::Bool(muted));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ThemeFilter {
    All,
    Builtin,
    External,
}

impl ThemeFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Builtin => "内置",
            Self::External => "扩展包",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GalleryThemeItem {
    Builtin(usize),
    External(usize),
}

fn filter_theme_gallery(
    external_themes: &[spui_ui::theme::InstalledThemeInfo],
    filter: ThemeFilter,
    query: &str,
) -> Vec<GalleryThemeItem> {
    let q = query.trim().to_ascii_lowercase();
    let matches_query = |id: &str, name: &str, sub: &str| -> bool {
        if q.is_empty() {
            return true;
        }
        id.to_ascii_lowercase().contains(&q)
            || name.to_ascii_lowercase().contains(&q)
            || sub.to_ascii_lowercase().contains(&q)
    };
    let mut out = Vec::new();
    if matches!(filter, ThemeFilter::All | ThemeFilter::Builtin) {
        for (idx, preset) in THEME_PRESETS.iter().enumerate() {
            if matches_query(preset.id(), preset.name(), preset.subtitle()) {
                out.push(GalleryThemeItem::Builtin(idx));
            }
        }
    }
    if matches!(filter, ThemeFilter::All | ThemeFilter::External) {
        for (idx, pack) in external_themes.iter().enumerate() {
            if matches_query(&pack.id, &pack.name, &pack.subtitle) {
                out.push(GalleryThemeItem::External(idx));
            }
        }
    }
    out
}

fn paginate_theme_gallery(
    total: usize,
    page: usize,
    per_page: usize,
    expanded: bool,
) -> (usize, usize, std::ops::Range<usize>) {
    let per_page = per_page.max(1);
    let total_pages = (total.max(1) + per_page - 1) / per_page;
    let clamped_page = page.min(total_pages.saturating_sub(1));
    if expanded || total <= per_page {
        return (0, total_pages, 0..total);
    }
    let start = clamped_page * per_page;
    let end = (start + per_page).min(total);
    (clamped_page, total_pages, start..end)
}

fn gallery_cols_for_card_w(card_w: i32) -> i32 {
    if card_w >= 620 {
        3
    } else {
        2
    }
}

/// State of the settings window.
pub struct SettingsState {
    pub page: Page,
    pub scroll: ui::SmoothScroll,
    vol_slider_rect: Option<Rect>,
    dragging_volume: bool,
    hover: Option<HitTarget>,
    hits: Vec<HitBox>,
    status: String,
    screen_size: (u16, u16),
    gpu_info: spui_ui::gpu::GpuInfo,
    sound_card: String,
    last_clock_preview: String,
    external_themes: Vec<spui_ui::theme::InstalledThemeInfo>,
    last_themes_fp: u64,
    last_themes_check: Instant,
    theme_filter: ThemeFilter,
    theme_search: String,
    theme_search_focused: bool,
    theme_page: usize,
    theme_expanded: bool,
    wallpapers: Vec<spui_ui::theme::DiscoveredWallpaper>,
    thumbnails: Vec<Option<Sprite>>,
    thumbnail_job: Option<std::sync::mpsc::Receiver<Vec<Option<Sprite>>>>,
    thumbnails_loaded: bool,
    sys_info: SystemInfo,
    log_state: LogViewerState,
    net_state: NetPageState,
    last_bounds: Rect,
    search_focused: bool,
    search_query: String,
}

impl SettingsState {
    pub fn new(host: &App, initial_page: Option<&str>) -> Self {
        apply_local_timezone(&host.config.timezone);
        let cfg = &host.config;
        let page = parse_initial_page(initial_page);
        let external_themes = spui_ui::theme::discover_installed_themes();
        let last_themes_fp = spui_ui::theme::installed_themes_fingerprint();
        let wallpapers = spui_ui::theme::discover_wallpapers();
        Self {
            page,
            scroll: ui::SmoothScroll::new("settings_scroll"),
            vol_slider_rect: None,
            dragging_volume: false,
            hover: None,
            hits: Vec::with_capacity(64),
            status: String::new(),
            screen_size: root_resolution(host),
            gpu_info: spui_ui::gpu::probe(),
            sound_card: spui_ui::sound::detected_card_name(),
            last_clock_preview: String::new(),
            external_themes,
            last_themes_fp,
            last_themes_check: Instant::now(),
            theme_filter: ThemeFilter::All,
            theme_search: String::new(),
            theme_search_focused: false,
            theme_page: 0,
            theme_expanded: false,
            wallpapers,
            thumbnails: Vec::new(),
            thumbnail_job: None,
            thumbnails_loaded: false,
            sys_info: SystemInfo::gather(),
            log_state: LogViewerState::load(),
            net_state: NetPageState::new(cfg),
            last_bounds: Rect::new(0, 0, 840, 580),
            search_focused: false,
            search_query: String::new(),
        }
    }

    pub fn set_page(&mut self, host: &App, next_page: Page) {
        if self.page != next_page {
            self.page = next_page;
            self.scroll.snap_to(0.0);
        }
        self.net_state.focused = None;
        self.theme_search_focused = false;
        match next_page {
            Page::Appearance => {
                self.external_themes = spui_ui::theme::discover_installed_themes();
                self.last_themes_fp = spui_ui::theme::installed_themes_fingerprint();
                self.last_themes_check = Instant::now();
            }
            Page::DesktopPanel => self.refresh_wallpapers(),
            Page::Display => {
                self.screen_size = root_resolution(host);
                self.gpu_info = spui_ui::gpu::probe();
            }
            Page::Windows => self.gpu_info = spui_ui::gpu::probe(),
            Page::Network => self.net_state.refresh(),
            Page::Sound => self.sound_card = spui_ui::sound::detected_card_name(),
            _ => {}
        }
    }

    fn type_search(&mut self, typed: &str) -> bool {
        let room = 32usize.saturating_sub(self.search_query.chars().count());
        let before = self.search_query.len();
        self.search_query
            .extend(typed.chars().filter(|c| !c.is_control()).take(room));
        self.search_query.len() != before
    }

    fn open_search_result(&mut self, host: &App, index: usize) {
        if let Some(item) = search_settings(&self.search_query).get(index) {
            self.search_query.clear();
            self.search_focused = false;
            self.set_page(host, item.page);
        }
    }

    pub fn on_commit_text(&mut self, committed: &str) -> bool {
        if self.page == Page::Appearance && self.theme_search_focused {
            let room = 32usize.saturating_sub(self.theme_search.chars().count());
            let before = self.theme_search.len();
            self.theme_search
                .extend(committed.chars().filter(|c| !c.is_control()).take(room));
            self.theme_page = 0;
            return self.theme_search.len() != before;
        }
        if self.net_state.focused.is_some() {
            return false;
        }
        self.search_focused = true;
        self.type_search(committed)
    }

    pub fn refresh_net_now(&mut self) -> bool {
        self.net_state.refresh();
        self.page == Page::Network
    }

    pub fn on_config_changed(&mut self, host: &App) {
        let cfg = &host.config;
        apply_local_timezone(&cfg.timezone);
        self.screen_size = root_resolution(host);
        self.gpu_info = spui_ui::gpu::probe();
        self.sound_card = spui_ui::sound::detected_card_name();
        self.external_themes = spui_ui::theme::discover_installed_themes();
        self.last_themes_fp = spui_ui::theme::installed_themes_fingerprint();
        self.last_themes_check = Instant::now();
        if self.net_state.focused.is_none() {
            self.net_state.sync_from_config(cfg);
        }
        self.net_state.refresh();
    }

    fn refresh_wallpapers(&mut self) {
        let wallpapers = spui_ui::theme::discover_wallpapers();
        if wallpapers != self.wallpapers {
            self.wallpapers = wallpapers;
            self.thumbnails.clear();
            self.thumbnail_job = None;
            self.thumbnails_loaded = false;
        }
    }

    fn poll_thumbnails(&mut self) -> bool {
        use std::sync::mpsc::{self, TryRecvError};

        if self.thumbnails_loaded {
            return false;
        }
        if let Some(job) = &self.thumbnail_job {
            match job.try_recv() {
                Ok(thumbnails) => self.thumbnails = thumbnails,
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => {}
            }
            self.thumbnail_job = None;
            self.thumbnails_loaded = true;
            return true;
        }
        let wallpapers = self.wallpapers.clone();
        let (tx, rx) = mpsc::channel();
        if std::thread::Builder::new()
            .name("wallpaper-thumbnails".into())
            .spawn(move || {
                let _ = tx.send(load_wallpaper_thumbnails(&wallpapers));
            })
            .is_ok()
        {
            self.thumbnail_job = Some(rx);
        } else {
            self.thumbnails_loaded = true;
        }
        false
    }

    /// Periodic tick for live clock preview, network status, and low-frequency theme pack polling.
    pub fn tick(&mut self, cfg: &DesktopConfig) -> bool {
        let mut dirty = self.page == Page::DesktopPanel && self.poll_thumbnails();
        if self.last_themes_check.elapsed() >= Duration::from_secs(2) {
            self.last_themes_check = Instant::now();
            let fp = spui_ui::theme::installed_themes_fingerprint();
            if fp != self.last_themes_fp {
                self.last_themes_fp = fp;
                self.external_themes = spui_ui::theme::discover_installed_themes();
                if self.page == Page::DesktopPanel {
                    self.refresh_wallpapers();
                }
                dirty = true;
            }
        }
        if self.page == Page::DateTime {
            let (now_str, _) = format_datetime_preview(cfg);
            if now_str != self.last_clock_preview {
                self.last_clock_preview = now_str;
                dirty = true;
            }
        } else if self.page == Page::Network
            && self.net_state.last_refresh.elapsed() >= Duration::from_millis(1800)
        {
            self.net_state.refresh();
            dirty = true;
        }
        dirty
    }

    pub fn on_wheel(&mut self, x: i32, y: i32, delta: i32) -> bool {
        let vp = scroll_viewport_in(self.last_bounds);
        vp.contains(x, y) && self.scroll.wheel(delta as f32 * 22.0)
    }

    pub fn on_motion(
        &mut self,
        host: &mut App,
        x: i32,
        y: i32,
    ) -> (bool, CursorKind) {
        if self.dragging_volume {
            if let Some(sr) = self.vol_slider_rect {
                let vol = volume_from_slider_x(sr, x);
                let mut changed = false;
                if vol != host.config.sound_master_volume || host.config.sound_muted {
                    apply_master_volume(host, vol, false);
                    changed = true;
                }
                return (changed, CursorKind::Pointer);
            }
            return (false, CursorKind::Pointer);
        }
        let mut redraw = self.scroll.handle_motion(x, y);
        let next = if !self.scroll.is_dragging() && self.last_bounds.contains(x, y) {
            find_hit(&self.hits, x, y)
        } else {
            None
        };
        let cursor = if self.scroll.is_hovered() || self.scroll.is_dragging() {
            CursorKind::Pointer
        } else {
            match next {
                Some(
                    HitTarget::NetInput(_) | HitTarget::ThemeSearchInput | HitTarget::SearchInput,
                ) => {
                    CursorKind::Text
                }
                Some(_) => CursorKind::Pointer,
                None => CursorKind::Default,
            }
        };
        if next != self.hover {
            self.hover = next;
            redraw = true;
        }
        (redraw, cursor)
    }

    fn on_button(
        &mut self,
        host: &mut App,
        x: i32,
        y: i32,
        button: u8,
        down: bool,
    ) -> ClickOutcome {
        let mut action = ClickOutcome::default();
        if button == 1 && !down && self.dragging_volume {
            self.dragging_volume = false;
            commit_master_volume(host);
            spui_ui::sound::play(&host.config, spui_ui::sound::SystemSound::Volume);
            action.redraw = true;
            return action;
        }
        if self.scroll.handle_button(x, y, button, down) {
            action.cursor = Some(if self.scroll.is_hovered() || self.scroll.is_dragging() {
                CursorKind::Pointer
            } else {
                CursorKind::Default
            });
            action.redraw = true;
            return action;
        }
        if button == 1 && down && self.last_bounds.contains(x, y) {
            let hit = find_hit(&self.hits, x, y);
            if !matches!(hit, Some(HitTarget::NetInput(_))) && self.net_state.focused.is_some() {
                self.net_state.focused = None;
                action.redraw = true;
            }
            if !matches!(hit, Some(HitTarget::ThemeSearchInput)) && self.theme_search_focused {
                self.theme_search_focused = false;
                action.redraw = true;
            }
            if hit != Some(HitTarget::SearchInput) && self.search_focused {
                self.search_focused = false;
                action.redraw = true;
            }
            if matches!(hit, Some(HitTarget::SoundMasterSlider)) {
                if let Some(sr) = self.vol_slider_rect {
                    self.dragging_volume = true;
                    apply_master_volume(host, volume_from_slider_x(sr, x), false);
                    action.cursor = Some(CursorKind::Pointer);
                    action.redraw = true;
                }
            } else if let Some(target) = hit {
                self.handle_click(host, target, &mut action);
            }
        }
        action
    }

    pub fn on_key(&mut self, host: &mut App, key: Key) -> bool {
        if key.ctrl_byte() == Some(6) {
            self.net_state.focused = None;
            self.theme_search_focused = false;
            self.search_focused = true;
            return true;
        }
        if self.search_focused {
            if key.is_escape() {
                self.search_query.clear();
                self.search_focused = false;
                return true;
            }
            if key.is_enter() {
                self.open_search_result(host, 0);
                return true;
            }
            if key.is_backspace() {
                return self.search_query.pop().is_some();
            }
            if key.ctrl_byte() == Some(21) {
                self.search_query.clear();
                return true;
            }
        }
        if self.page == Page::Appearance && self.theme_search_focused {
            if key.is_escape() {
                self.theme_search_focused = false;
                return true;
            } else if key.is_backspace() {
                if self.theme_search.pop().is_some() {
                    self.theme_page = 0;
                    return true;
                }
                return false;
            } else if key.ctrl_byte() == Some(21) {
                if !self.theme_search.is_empty() {
                    self.theme_search.clear();
                    self.theme_page = 0;
                    return true;
                }
                return false;
            } else if !key.control() && !key.alt() {
                if let Some(ch) = key.text().filter(|c| !c.is_control()) {
                    if self.theme_search.chars().count() < 32 {
                        self.theme_search.push(ch);
                        self.theme_page = 0;
                        return true;
                    }
                }
            }
            return false;
        }
        let Some(idx) = self.net_state.focused.filter(|_| self.page == Page::Network) else {
            // Typing anywhere starts a search.
            if key.control() || key.alt() {
                return false;
            }
            let Some(ch) = key.text().filter(|c| !c.is_control()) else {
                return false;
            };
            self.search_focused = true;
            return self.type_search(ch.encode_utf8(&mut [0; 4]));
        };
        if key.is_escape() {
            self.net_state.focused = None;
            return true;
        } else if key.is_tab() {
            self.net_state.focused = Some(if key.shift() {
                (idx + 3) % 4
            } else {
                (idx + 1) % 4
            });
            return true;
        } else if key.is_backspace() {
            self.net_state.inputs[idx].pop();
            return true;
        } else if key.ctrl_byte() == Some(21) {
            self.net_state.inputs[idx].clear();
            return true;
        } else if key.is_enter() {
            apply_static_network_settings(host, &mut self.net_state, &mut self.status);
            return true;
        } else if !key.control() && !key.alt() {
            if let Some(ch) = key.text() {
                if (ch.is_ascii_digit() || matches!(ch, '.' | '/'))
                    && self.net_state.inputs[idx].len() < 31
                {
                    self.net_state.inputs[idx].push(ch);
                    return true;
                }
            }
        }
        false
    }

    pub fn draw(
        &mut self,
        canvas: &mut Canvas,
        text: &mut TextRenderer,
        theme: &Theme,
        cfg: &DesktopConfig,
        bounds: Rect,
    ) {
        self.last_bounds = bounds;
        let prev_scroll = self.scroll.offset_i32();
        self.draw_pass(canvas, text, theme, cfg, bounds);
        if self.scroll.offset_i32() != prev_scroll {
            self.draw_pass(canvas, text, theme, cfg, bounds);
        }
    }
}

fn run(initial_page: Option<&str>) -> Result<()> {
    let mut app = App::new("设置", Icon::Settings, 840, 580)?;
    app.min_width = 760;
    app.min_height = 500;

    let mut state = SettingsState::new(&app, initial_page);
    let net_fd = uxconf::net::open_event_socket();

    loop {
        if state.tick(&app.config) {
            app.needs_redraw = true;
        }

        if app.needs_redraw {
            let bounds = app.content();
            state.draw(
                &mut app.canvas,
                &mut app.text,
                &app.theme,
                &app.config,
                bounds,
            );
            app.draw_chrome();
            app.present()?;
        }

        if app.close {
            break;
        }

        let timeout_ms = if ui::has_active_animations() {
            16
        } else if state.page == Page::DateTime && app.config.clock_seconds {
            250
        } else {
            500
        };
        let (events, net_ready) = app.pump_with_fd(net_fd, timeout_ms)?;
        if net_ready {
            if let Some(fd) = net_fd {
                let _ = uxconf::net::drain_events(fd);
            }
            if state.refresh_net_now() {
                app.needs_redraw = true;
            }
        }
        for event in events {
            match event {
                UiEvent::Close => app.request_close(),
                UiEvent::Expose | UiEvent::Configure { .. } => {
                    state.screen_size = root_resolution(&app);
                    app.needs_redraw = true;
                }
                UiEvent::ConfigChanged => {
                    state.on_config_changed(&app);
                    app.needs_redraw = true;
                }
                UiEvent::CommitText(s) => {
                    if state.on_commit_text(&s) {
                        app.needs_redraw = true;
                    }
                }
                UiEvent::Preedit(_) => {}
                UiEvent::Key(key) => {
                    if state.on_key(&mut app, key) {
                        app.needs_redraw = true;
                    }
                }
                UiEvent::Wheel { x, y, delta } => {
                    if state.on_wheel(x, y, delta) {
                        app.needs_redraw = true;
                    }
                }
                UiEvent::Motion { x, y, .. } => {
                    let (redraw, cursor) = state.on_motion(&mut app, x, y);
                    app.set_content_cursor(cursor);
                    if redraw {
                        app.needs_redraw = true;
                    }
                }
                UiEvent::Button {
                    x, y, button, down, ..
                } => {
                    let action = state.on_button(&mut app, x, y, button, down);
                    if let Some(c) = action.cursor {
                        app.set_content_cursor(c);
                    }
                    if action.redraw {
                        app.needs_redraw = true;
                    }
                }
            }
        }
    }

    if let Some(fd) = net_fd {
        // SAFETY: Owned Netlink event descriptor closed once on exit.
        unsafe {
            libc::close(fd);
        }
    }
    Ok(())
}

impl SettingsState {
    fn handle_click(
        &mut self,
        host: &mut App,
        target: HitTarget,
        action: &mut ClickOutcome,
    ) {
        self.status.clear();
        let mut play_click = true;
        match target {
            HitTarget::SearchInput => self.search_focused = true,
            HitTarget::SearchResult(i) => self.open_search_result(host, i),
            HitTarget::Nav(i) => {
                let next_page = NAV[i].0;
                self.set_page(host, next_page);
            }
            HitTarget::ResetPage => {
                for ch in self.page.channels() {
                    host.reset_config_channel(ch);
                }
                match self.page {
                    Page::Display => {
                        if let Some(index) = RESOLUTIONS
                            .iter()
                            .position(|(mode, _)| *mode == host.config.display_resolution)
                        {
                            host.x.preview_resolution(index);
                        }
                        self.screen_size = root_resolution(host);
                    }
                    Page::DateTime => apply_local_timezone(&host.config.timezone),
                    Page::Network => {
                        self.net_state.focused = None;
                        self.net_state.sync_from_config(&host.config);
                        let _ = uxconf::net::request_apply(&host.config);
                        self.net_state.refresh();
                    }
                    Page::Sound => {
                        self.sound_card = spui_ui::sound::detected_card_name();
                        spui_ui::sound::apply_mixer_volume(
                            host.config.sound_master_volume,
                            host.config.sound_muted,
                        );
                    }
                    _ => {}
                }
                self.status = "已恢复默认设置".to_string();
            }
            HitTarget::ThemePreset(i) => {
                let preset = THEME_PRESETS[i];
                for (channel, property, value) in preset.properties() {
                    host.set_config_property(channel, property, value);
                }
                self.status = format!("已启用主题 {}", preset.name());
            }
            HitTarget::ExternalTheme(i) => {
                if let Some(pack) = self.external_themes.get(i).cloned() {
                    host.set_config_property(
                        "appearance",
                        "/theme/id",
                        Value::String(pack.id.clone()),
                    );
                    host.set_config_property(
                        "appearance",
                        "/theme/style",
                        Value::String(pack.base_style.as_str().to_string()),
                    );
                    host.set_config_property(
                        "appearance",
                        "/theme/mode",
                        Value::String(pack.mode.as_str().to_string()),
                    );
                    host.set_config_property(
                        "appearance",
                        "/theme/accent",
                        Value::String(format_hex_rgb(pack.accent)),
                    );
                    if let Some(wp) = pack.wallpaper.as_deref().filter(|s| !s.is_empty()) {
                        let wp_exists = std::path::Path::new(&wallpaper_dir()).join(wp).exists();
                        if wp_exists {
                            host.set_config_property(
                                "desktop",
                                "/backdrop/wallpaper",
                                Value::String(wp.to_string()),
                            );
                            host.set_config_property(
                                "desktop",
                                "/backdrop/style",
                                Value::String(BackdropStyle::Cover.as_str().to_string()),
                            );
                        } else {
                            host.set_config_property(
                                "desktop",
                                "/backdrop/style",
                                Value::String(BackdropStyle::Solid.as_str().to_string()),
                            );
                        }
                    } else if pack.solid_color.is_some() {
                        host.set_config_property(
                            "desktop",
                            "/backdrop/style",
                            Value::String(BackdropStyle::Solid.as_str().to_string()),
                        );
                    }
                    if let Some(sc) = pack.solid_color {
                        host.set_config_property(
                            "desktop",
                            "/backdrop/solid-color",
                            Value::String(format_hex_rgb(sc)),
                        );
                    }
                    host.set_config_property(
                        "panel",
                        "/position",
                        Value::String(
                            pack.panel_position
                                .unwrap_or(PanelPosition::Bottom)
                                .as_str()
                                .to_string(),
                        ),
                    );
                    if let Some(sz) = pack.panel_size {
                        host.set_config_property("panel", "/size", Value::Int(sz as i64));
                    }
                    if let Some(fs) = pack.start_fullscreen {
                        host.set_config_property("panel", "/start-fullscreen", Value::Bool(fs));
                    }
                    host.set_config_property(
                        "wm",
                        "/button-layout",
                        Value::String(
                            pack.button_layout
                                .unwrap_or(ButtonLayout::Right)
                                .as_str()
                                .to_string(),
                        ),
                    );
                    self.status = format!("已启用主题 {}", pack.name);
                }
            }
            HitTarget::ThemeFilter(filter) => {
                self.theme_filter = filter;
                self.theme_page = 0;
            }
            HitTarget::ThemeSearchInput => {
                self.theme_search_focused = true;
            }
            HitTarget::ThemeSearchClear => {
                self.theme_search.clear();
                self.theme_page = 0;
            }
            HitTarget::ThemeRefresh => {
                self.external_themes = spui_ui::theme::discover_installed_themes();
                self.last_themes_fp = spui_ui::theme::installed_themes_fingerprint();
                self.last_themes_check = Instant::now();
                self.theme_page = 0;
                self.status = format!("找到 {} 个已安装的主题", self.external_themes.len());
            }
            HitTarget::FontRole(role) => {
                let (property, current) = match role {
                    0 => ("/ui-family", host.config.font_ui_family.clone()),
                    1 => (
                        "/document-family",
                        host.config.font_document_family.clone(),
                    ),
                    _ => ("/monospace-family", host.config.font_mono_family.clone()),
                };
                let next = next_font_family(&current);
                host.set_config_property("font", property, Value::String(next.clone()));
                self.status = if next.is_empty() {
                    "已恢复默认字体".to_string()
                } else {
                    format!("已改用 {next}")
                };
            }
            HitTarget::FontReset => {
                for property in ["/ui-family", "/document-family", "/monospace-family"] {
                    host.set_config_property("font", property, Value::String(String::new()));
                }
                self.status = "已恢复默认字体".to_string();
            }
            HitTarget::ThemeStore => {
                let mut launched = false;
                for path in ["/usr/bin/space-store", "/bin/space-store"] {
                    if std::path::Path::new(path).is_file() {
                        let _ = std::process::Command::new(path)
                            .args(["--category", "themes"])
                            .spawn();
                        launched = true;
                        break;
                    }
                }
                self.status = if launched {
                    "正在打开商店".into()
                } else {
                    "没有安装商店".into()
                };
            }
            HitTarget::ThemePagePrev => {
                self.theme_page = self.theme_page.saturating_sub(1);
            }
            HitTarget::ThemePageNext => {
                let filtered = filter_theme_gallery(
                    &self.external_themes,
                    self.theme_filter,
                    &self.theme_search,
                );
                let card_w = content_width(self.last_bounds.w);
                let per_page = (gallery_cols_for_card_w(card_w) as usize) * 2;
                let total_pages = (filtered.len().max(1) + per_page - 1) / per_page;
                if self.theme_page + 1 < total_pages {
                    self.theme_page += 1;
                }
            }
            HitTarget::ThemeExpandToggle => {
                self.theme_expanded = !self.theme_expanded;
                if self.theme_expanded {
                    self.theme_page = 0;
                }
            }
            HitTarget::ThemeMode(mode) => {
                host.set_config_property(
                    "appearance",
                    "/theme/mode",
                    Value::String(mode.as_str().to_string()),
                );
            }
            HitTarget::Accent(i) => {
                let (rgb, _) = ACCENT_PRESETS[i];
                host.set_config_property(
                    "appearance",
                    "/theme/accent",
                    Value::String(format_hex_rgb(rgb)),
                );
            }
            HitTarget::FontScale(i) => {
                host.set_config_property("appearance", "/font/scale", Value::Int(FONT_SCALES[i].0));
            }
            HitTarget::NetEnabled => {
                let next = !host.config.net_enabled;
                host.set_config_property("network", "/enabled", Value::Bool(next));
                match uxconf::net::request_connect(None, next) {
                    Ok(msg) => self.status = msg,
                    Err(err) => self.status = err,
                }
                self.net_state.refresh();
            }
            HitTarget::NetMode(i) => {
                let mode = if i == 0 {
                    NetMode::Dhcp
                } else {
                    NetMode::Static
                };
                if host.config.net_mode != mode {
                    host.set_config_property(
                        "network",
                        "/mode",
                        Value::String(mode.as_str().to_string()),
                    );
                    if mode == NetMode::Dhcp {
                        self.net_state.focused = None;
                        match uxconf::net::request_apply(&host.config) {
                            Ok(msg) => self.status = msg,
                            Err(err) => self.status = err,
                        }
                        self.net_state.refresh();
                    } else {
                        if let Some((ip, plen)) = self.net_state.status.ipv4 {
                            self.net_state.inputs[0] = ip.to_string();
                            self.net_state.inputs[1] = plen.to_string();
                        }
                        if let Some(gw) = self.net_state.status.gateway {
                            self.net_state.inputs[2] = gw.to_string();
                        }
                        if let Some(dns) = self.net_state.status.dns {
                            self.net_state.inputs[3] = dns.to_string();
                        }
                        self.net_state.focused = Some(0);
                        self.status = "填写地址后点击“应用”".to_string();
                    }
                }
            }
            HitTarget::NetInput(i) => {
                self.net_state.focused = Some(i.min(3));
            }
            HitTarget::NetApply => {
                self.net_state.focused = None;
                apply_static_network_settings(host, &mut self.net_state, &mut self.status);
            }
            HitTarget::NetRenew => {
                match uxconf::net::request_renew(None) {
                    Ok(msg) => self.status = msg,
                    Err(err) => self.status = err,
                }
                self.net_state.refresh();
            }
            HitTarget::NetRefresh => {
                self.net_state.refresh();
                self.status = "已刷新".to_string();
            }
            HitTarget::NetPingGateway => {
                let target = self
                    .net_state
                    .status
                    .gateway
                    .unwrap_or_else(|| Ipv4Addr::new(10, 0, 2, 2));
                match uxconf::net::ping_once(target, 1000) {
                    Ok(rtt) => {
                        let msg = format!("网关 {target} 有响应，用时 {rtt:.1} 毫秒");
                        self.net_state.ping_note = msg.clone();
                        self.status = msg;
                    }
                    Err(err) => {
                        self.net_state.ping_note = err.clone();
                        self.status = err;
                    }
                }
                self.net_state.refresh();
            }
            HitTarget::BackdropStyle(i) => {
                let style = [
                    BackdropStyle::Cover,
                    BackdropStyle::Contain,
                    BackdropStyle::Stretch,
                    BackdropStyle::Solid,
                ][i];
                host.set_config_property(
                    "desktop",
                    "/backdrop/style",
                    Value::String(style.as_str().to_string()),
                );
            }
            HitTarget::Wallpaper(i) => {
                if let Some(wp) = self.wallpapers.get(i) {
                    host.set_config_property(
                        "desktop",
                        "/backdrop/wallpaper",
                        Value::String(wp.file.clone()),
                    );
                    if host.config.backdrop_style == BackdropStyle::Solid {
                        host.set_config_property(
                            "desktop",
                            "/backdrop/style",
                            Value::String(BackdropStyle::Cover.as_str().to_string()),
                        );
                    }
                }
            }
            HitTarget::SolidColor(i) => {
                let (rgb, _) = SOLID_BG_PRESETS[i];
                host.set_config_property(
                    "desktop",
                    "/backdrop/solid-color",
                    Value::String(format_hex_rgb(rgb)),
                );
            }
            HitTarget::DesktopIconsVisible => {
                let next = !host.config.desktop_icons_visible;
                host.set_config_property("desktop", "/icons/visible", Value::Bool(next));
            }
            HitTarget::DesktopIconSize(i) => {
                host.set_config_property(
                    "desktop",
                    "/icons/size",
                    Value::Int(DESKTOP_ICON_SIZES[i].0),
                );
            }
            HitTarget::PanelPosition(i) => {
                let pos = if i == 0 {
                    PanelPosition::Bottom
                } else {
                    PanelPosition::Top
                };
                host.set_config_property(
                    "panel",
                    "/position",
                    Value::String(pos.as_str().to_string()),
                );
            }
            HitTarget::PanelSize(i) => {
                host.set_config_property("panel", "/size", Value::Int(PANEL_SIZES[i].0));
            }
            HitTarget::PanelShowPinned => {
                let next = !host.config.panel_show_pinned;
                host.set_config_property("panel", "/show-pinned", Value::Bool(next));
            }
            HitTarget::PanelStartFullscreen => {
                let next = !host.config.panel_start_fullscreen;
                host.set_config_property("panel", "/start-fullscreen", Value::Bool(next));
            }
            HitTarget::WmButtonLayout(i) => {
                let layout = if i == 0 {
                    ButtonLayout::Right
                } else {
                    ButtonLayout::Left
                };
                host.set_config_property(
                    "wm",
                    "/button-layout",
                    Value::String(layout.as_str().to_string()),
                );
            }
            HitTarget::WmDoubleClick(i) => {
                let act = [
                    DoubleClickAction::Maximize,
                    DoubleClickAction::Minimize,
                    DoubleClickAction::None,
                ][i];
                host.set_config_property(
                    "wm",
                    "/double-click-action",
                    Value::String(act.as_str().to_string()),
                );
            }
            HitTarget::WmFocusMode(i) => {
                let fm = if i == 0 {
                    FocusMode::Click
                } else {
                    FocusMode::Sloppy
                };
                host.set_config_property(
                    "wm",
                    "/focus-mode",
                    Value::String(fm.as_str().to_string()),
                );
            }
            HitTarget::WmAutoRaise => {
                let next = !host.config.wm_auto_raise;
                host.set_config_property("wm", "/auto-raise", Value::Bool(next));
            }
            HitTarget::WmPlacement(i) => {
                let pl = if i == 0 {
                    WindowPlacement::Cascade
                } else {
                    WindowPlacement::Center
                };
                host.set_config_property(
                    "wm",
                    "/placement",
                    Value::String(pl.as_str().to_string()),
                );
            }
            HitTarget::WmCompositorQuality(i) => {
                let q = match i {
                    1 => CompositorQuality::Balanced,
                    2 => CompositorQuality::Fast,
                    _ => CompositorQuality::Quality,
                };
                host.set_config_property(
                    "wm",
                    "/compositor-quality",
                    Value::String(q.as_str().to_string()),
                );
                self.status.clear();
            }
            HitTarget::Resolution(i) => {
                self.status = if host.x.preview_resolution(i) {
                    "请在屏幕右上角确认，否则 15 秒后还原"
                } else {
                    "桌面没有响应，无法更改分辨率"
                }
                .to_string();
            }
            HitTarget::BlankTimeout(i) => {
                host.set_config_property(
                    "display",
                    "/blank-timeout-sec",
                    Value::Int(BLANK_TIMEOUTS[i].0),
                );
            }
            HitTarget::MouseHandedness(i) => {
                host.set_config_property("input", "/mouse/left-handed", Value::Bool(i == 1));
            }
            HitTarget::MouseSpeed(i) => {
                host.set_config_property("input", "/mouse/speed", Value::Int(MOUSE_SPEEDS[i].0));
            }
            HitTarget::DoubleClickSpeed(i) => {
                host.set_config_property(
                    "input",
                    "/mouse/double-click-ms",
                    Value::Int(DOUBLE_CLICK_SPEEDS[i].0),
                );
            }
            HitTarget::NaturalScroll => {
                let next = !host.config.mouse_natural_scroll;
                host.set_config_property("input", "/mouse/natural-scroll", Value::Bool(next));
            }
            HitTarget::KeyRepeatEnabled => {
                let next = !host.config.key_repeat_enabled;
                host.set_config_property("input", "/keyboard/repeat-enabled", Value::Bool(next));
            }
            HitTarget::KeyRepeatDelay(i) => {
                host.set_config_property(
                    "input",
                    "/keyboard/repeat-delay-ms",
                    Value::Int(KEY_DELAYS[i].0),
                );
            }
            HitTarget::KeyRepeatRate(i) => {
                host.set_config_property(
                    "input",
                    "/keyboard/repeat-rate-hz",
                    Value::Int(KEY_RATES[i].0),
                );
            }
            HitTarget::ImeEnabled => {
                let next = !host.config.ime_enabled;
                host.set_config_property("input", "/ime/enabled", Value::Bool(next));
            }
            HitTarget::ImeScheme(i) => {
                if let Some((scheme, _)) = IME_SCHEMES.get(i) {
                    host.set_config_property(
                        "input",
                        "/ime/scheme",
                        Value::String((*scheme).to_string()),
                    );
                }
            }
            HitTarget::ImeLayout(i) => {
                let layout = if i == 1 { "vertical" } else { "horizontal" };
                host.set_config_property("input", "/ime/layout", Value::String(layout.to_string()));
            }
            HitTarget::ImePageSize(i) => {
                if let Some(&(ps, _)) = IME_PAGE_SIZES.get(i) {
                    host.set_config_property("input", "/ime/page-size", Value::Int(ps));
                }
            }
            HitTarget::ImeToggleKey(i) => {
                let tk = if i == 1 { "ctrl-space" } else { "shift" };
                host.set_config_property("input", "/ime/toggle-key", Value::String(tk.to_string()));
            }
            HitTarget::ImeFuzzyPinyin => {
                let next = !host.config.ime_fuzzy_pinyin;
                host.set_config_property("input", "/ime/fuzzy-pinyin", Value::Bool(next));
            }
            HitTarget::ImeCnPunct => {
                let next = !host.config.ime_cn_punct;
                host.set_config_property("input", "/ime/cn-punct", Value::Bool(next));
            }
            HitTarget::ImeMixedEnglish => {
                let next = !host.config.ime_mixed_english;
                host.set_config_property("input", "/ime/mixed-english", Value::Bool(next));
            }
            HitTarget::TermPalette(i) => {
                let palette = uxconf::TerminalPalette::ALL[i];
                host.set_config_property("terminal", "/palette", Value::String(palette.key().into()));
            }
            HitTarget::TermFontSize(i) => {
                host.set_config_property(
                    "terminal",
                    "/font-size",
                    Value::Int(CODE_FONT_SIZES[i].0),
                );
            }
            HitTarget::TermCursorStyle(i) => {
                let cs = [
                    CursorStyle::Block,
                    CursorStyle::Beam,
                    CursorStyle::Underline,
                ][i];
                host.set_config_property(
                    "terminal",
                    "/cursor-style",
                    Value::String(cs.as_str().to_string()),
                );
            }
            HitTarget::TermScrollback(i) => {
                host.set_config_property(
                    "terminal",
                    "/scrollback-lines",
                    Value::Int(SCROLLBACK_PRESETS[i].0),
                );
            }
            HitTarget::FilesShowHidden => {
                let next = !host.config.files_show_hidden;
                host.set_config_property("files", "/show-hidden", Value::Bool(next));
            }
            HitTarget::FilesFoldersFirst => {
                let next = !host.config.files_folders_first;
                host.set_config_property("files", "/folders-first", Value::Bool(next));
            }
            HitTarget::FilesSingleClick => {
                let next = !host.config.files_single_click;
                host.set_config_property("files", "/single-click-open", Value::Bool(next));
            }
            HitTarget::EditorFontSize(i) => {
                host.set_config_property("editor", "/font-size", Value::Int(CODE_FONT_SIZES[i].0));
            }
            HitTarget::EditorLineNumbers => {
                let next = !host.config.editor_show_line_numbers;
                host.set_config_property("editor", "/show-line-numbers", Value::Bool(next));
            }
            HitTarget::EditorHighlightLine => {
                let next = !host.config.editor_highlight_active_line;
                host.set_config_property("editor", "/highlight-active-line", Value::Bool(next));
            }
            HitTarget::EditorTabWidth(i) => {
                host.set_config_property("editor", "/tab-width", Value::Int(TAB_WIDTHS[i].0));
            }
            HitTarget::Clock24h => {
                let next = !host.config.clock_24h;
                host.set_config_property("datetime", "/clock-24h", Value::Bool(next));
            }
            HitTarget::ClockSeconds => {
                let next = !host.config.clock_seconds;
                host.set_config_property("datetime", "/clock-seconds", Value::Bool(next));
            }
            HitTarget::ClockShowDate => {
                let next = !host.config.clock_show_date;
                host.set_config_property("datetime", "/clock-show-date", Value::Bool(next));
            }
            HitTarget::LogOverlay => {
                // uxconfd (root) writes /sys/kernel/log_overlay.
                let next = !host.config.display_log_overlay;
                host.set_config_property("display", "/log-overlay", Value::Bool(next));
            }
            HitTarget::ClockNtp => {
                // uxconfd applies this through the init's time service.
                let next = !host.config.ntp;
                host.set_config_property("datetime", "/ntp", Value::Bool(next));
            }
            HitTarget::Timezone(i) => {
                let (tz_id, _) = TIMEZONES[i];
                apply_local_timezone(tz_id);
                host.set_config_property("datetime", "/timezone", Value::String(tz_id.to_string()));
            }
            HitTarget::FactoryReset => {
                let now = std::time::Instant::now();
                let confirmed = {
                    let mut armed = FACTORY_RESET_ARMED.lock().unwrap();
                    let confirm = armed.is_some_and(|at| {
                        now.duration_since(at) < std::time::Duration::from_secs(15)
                    });
                    *armed = if confirm { None } else { Some(now) };
                    confirm
                };
                if !confirmed {
                    self.status = "15 秒内再次点击“重置…”即可确认".to_string();
                } else {
                    match host.uxconf.as_mut().map(|client| client.factory_reset()) {
                        Some(Ok(())) => {
                            self.status =
                                "恢复出厂设置已登记；重启后清除本地账户并进入首次设置向导"
                                    .to_string();
                        }
                        Some(Err(error)) => {
                            self.status = format!("无法重置：{error}");
                        }
                        None => {
                            self.status = "配置服务没有运行，无法重置".to_string();
                        }
                    }
                }
            }
            HitTarget::CopySystemInfo => {
                self.status = match host.offer_selection(self.sys_info.report(), true) {
                    Ok(()) => "已复制".to_string(),
                    Err(error) => format!("无法复制：{error}"),
                };
            }
            HitTarget::JumpToLogs => {
                self.page = Page::Logs;
                self.scroll.snap_to(0.0);
            }
            HitTarget::LogFilter(idx) => {
                self.log_state.filter = match idx {
                    1 => LogFilterType::Kernel,
                    2 => LogFilterType::Services,
                    3 => LogFilterType::ErrorsWarns,
                    _ => LogFilterType::All,
                };
                self.scroll.snap_to(0.0);
            }
            HitTarget::LogRefresh => {
                self.log_state = LogViewerState::load();
                self.status = "已刷新".to_string();
            }
            HitTarget::LogSelect(idx) => {
                if self.log_state.selected == Some(idx) {
                    self.log_state.selected = None;
                } else {
                    self.log_state.selected = Some(idx);
                }
            }
            HitTarget::SoundMuted => {
                let next = !host.config.sound_muted;
                host.set_config_property("sound", "/muted", Value::Bool(next));
                spui_ui::sound::apply_mixer_volume(host.config.sound_master_volume, next);
                if !next {
                    spui_ui::sound::play(&host.config, spui_ui::sound::SystemSound::Volume);
                }
                play_click = false;
            }
            HitTarget::SoundMasterSlider => {
                play_click = false;
            }
            HitTarget::SoundEnabled => {
                let next = !host.config.sound_enabled;
                host.set_config_property("sound", "/system-sounds-enabled", Value::Bool(next));
            }
            HitTarget::SoundEventStartup => {
                let next = !host.config.sound_event_startup;
                host.set_config_property("sound", "/event-startup", Value::Bool(next));
            }
            HitTarget::SoundEventUi => {
                let next = !host.config.sound_event_ui;
                host.set_config_property("sound", "/event-ui", Value::Bool(next));
            }
            HitTarget::SoundEventNotify => {
                let next = !host.config.sound_event_notify;
                host.set_config_property("sound", "/event-notify", Value::Bool(next));
            }
            HitTarget::SoundEventAlert => {
                let next = !host.config.sound_event_alert;
                host.set_config_property("sound", "/event-alert", Value::Bool(next));
            }
            HitTarget::SoundEventVolume => {
                let next = !host.config.sound_event_volume;
                host.set_config_property("sound", "/event-volume", Value::Bool(next));
            }
            HitTarget::SoundPreview(idx) => {
                let sfx = match idx {
                    0 => spui_ui::sound::SystemSound::Startup,
                    1 => spui_ui::sound::SystemSound::Click,
                    2 => spui_ui::sound::SystemSound::Notify,
                    3 => spui_ui::sound::SystemSound::Alert,
                    _ => spui_ui::sound::SystemSound::Volume,
                };
                if spui_ui::sound::preview(&host.config, sfx) {
                    self.status.clear();
                } else if host.config.sound_muted || host.config.sound_master_volume <= 0 {
                    self.status = "已静音，无法试听".to_string();
                } else {
                    self.status = "没有找到声音设备或提示音文件".to_string();
                }
                play_click = false;
            }
        }
        if play_click {
            spui_ui::sound::play(&host.config, spui_ui::sound::SystemSound::Click);
        }
        action.redraw = true;
    }
}

fn draw_section_heading(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    theme: &Theme,
    x: i32,
    y: i32,
    title: &str,
) -> i32 {
    text.draw(
        canvas,
        title,
        (x + 2) as f32,
        (y + 16) as f32,
        11.5,
        theme.text_muted,
        Face::Bold,
    );
    y + 24
}

fn draw_row_divider(canvas: &mut Canvas, theme: &Theme, card_x: i32, card_w: i32, y: i32) {
    let line = Rect::new(card_x + 16, y, (card_w - 32).max(1), 1);
    canvas.fill_alpha(line, theme.text, 0.10);
}

fn draw_theme_mini_preview(
    canvas: &mut Canvas,
    theme: &Theme,
    mini: Rect,
    item: GalleryThemeItem,
    external_themes: &[spui_ui::theme::InstalledThemeInfo],
) {
    match item {
        GalleryThemeItem::Builtin(idx) => match THEME_PRESETS[idx] {
            ThemePreset::VortexGlass => {
                canvas.vertical_gradient(mini, 0x103b66, 0x2f88ca);
                canvas.line(
                    mini.x + 8,
                    mini.y + 4,
                    mini.right() - 24,
                    mini.bottom() - 10,
                    0xbbe4ff,
                    0.26,
                );
                let win_m = Rect::new(mini.x + 11, mini.y + 7, mini.w - 22, mini.h - 22);
                canvas.rounded_drop_shadow(win_m, 4, 4, 1, 0.45);
                canvas.rounded_rect(win_m, 4, 0x8cc6f2, 0.88);
                canvas.rounded_border(win_m, 4, 0xffffff, 0.65, 1);
                canvas.fill(
                    Rect::new(win_m.x + 3, win_m.y + 9, win_m.w - 6, (win_m.h - 12).max(4)),
                    0xf4f8fc,
                );
                canvas.fill(Rect::new(win_m.right() - 12, win_m.y + 2, 9, 4), 0xd94336);
                canvas.fill_gradient_v(
                    Rect::new(mini.x + 1, mini.bottom() - 9, mini.w - 2, 8),
                    0x2d6699,
                    0x183d62,
                    0.92,
                    0.92,
                );
                canvas.circle(
                    (mini.x + 8) as f32,
                    (mini.bottom() - 5) as f32,
                    4.0,
                    0x5ecfff,
                    1.0,
                );
                canvas.rounded_border(mini, 4, 0xffffff, 0.55, 1);
            }
            ThemePreset::Spui4 => {
                canvas.rounded_rect(mini, 4, 0x0f172a, 1.0);
                let win_m = Rect::new(mini.x + 10, mini.y + 8, mini.w - 20, mini.h - 24);
                canvas.rounded_rect(win_m, 3, 0x1e293b, 1.0);
                canvas.fill(
                    Rect::new(win_m.x + 1, win_m.y + 1, win_m.w - 2, 7),
                    0x2563eb,
                );
                canvas.fill(
                    Rect::new(mini.x + 2, mini.bottom() - 9, mini.w - 4, 7),
                    0x111827,
                );
                canvas.rounded_border(mini, 4, theme.panel_border, 1.0, 1);
            }
            ThemePreset::Win98 => {
                canvas.fill(mini, 0x008080);
                let win_m = Rect::new(mini.x + 8, mini.y + 7, mini.w - 16, mini.h - 23);
                canvas.fill(win_m, 0xc0c0c0);
                canvas.bevel_1px(win_m, 0xffffff, 0x404040);
                canvas.horizontal_gradient(
                    Rect::new(win_m.x + 2, win_m.y + 2, win_m.w - 4, 8),
                    0x000080,
                    0x1084d0,
                );
                canvas.fill(
                    Rect::new(mini.x + 1, mini.bottom() - 9, mini.w - 2, 8),
                    0xc0c0c0,
                );
                canvas.fill(Rect::new(mini.x + 3, mini.bottom() - 7, 16, 5), 0xdfdfdf);
                canvas.bevel_1px(mini, 0x808080, 0xffffff);
            }
        },
        GalleryThemeItem::External(ext_idx) => {
            let pack = &external_themes[ext_idx];
            let pv = &pack.preview;
            let top_panel = pack.panel_position == Some(PanelPosition::Top);
            let left_btns = pack.button_layout == Some(ButtonLayout::Left);
            canvas.vertical_gradient(mini, pv.desktop_top, pv.desktop_bottom);

            let win_y = if top_panel { mini.y + 12 } else { mini.y + 6 };
            let win_m = Rect::new(mini.x + 9, win_y, mini.w - 18, (mini.h - 22).max(20));
            let wr = pv.window_top_radius.clamp(0, 6);
            canvas.rounded_rect_corners(win_m, [wr, wr, 0, 0], pv.window_border, 1.0);
            canvas.fill(
                Rect::new(win_m.x + 2, win_m.y + 9, win_m.w - 4, (win_m.h - 11).max(6)),
                pv.window_bg,
            );
            canvas.horizontal_gradient(
                Rect::new(win_m.x + 2, win_m.y + 2, win_m.w - 4, 7),
                pv.titlebar_left,
                pv.titlebar_right,
            );
            canvas.fill_alpha(
                Rect::new(win_m.x + 2, win_m.y + 1, win_m.w - 4, 1),
                0xffffff,
                0.55,
            );
            if left_btns {
                for (di, col) in [pv.close_btn, pv.min_btn, pv.max_btn]
                    .into_iter()
                    .enumerate()
                {
                    canvas.rounded_rect(
                        Rect::new(win_m.x + 4 + di as i32 * 6, win_m.y + 3, 4, 4),
                        2,
                        col,
                        1.0,
                    );
                }
            } else {
                canvas.rounded_rect(
                    Rect::new(win_m.right() - 9, win_m.y + 2, 6, 6),
                    1,
                    pv.close_btn,
                    1.0,
                );
            }

            let tb_y = if top_panel {
                mini.y + 1
            } else {
                mini.bottom() - 9
            };
            let tb_m = Rect::new(mini.x + 1, tb_y, mini.w - 2, 8);
            canvas.vertical_gradient(tb_m, pv.taskbar_top, pv.taskbar_bottom);
            canvas.fill_alpha(
                Rect::new(
                    tb_m.x,
                    if top_panel { tb_m.bottom() - 1 } else { tb_m.y },
                    tb_m.w,
                    1,
                ),
                if top_panel {
                    pv.window_border
                } else {
                    0xffffff
                },
                0.40,
            );
            canvas.rounded_rect_corners(
                Rect::new(tb_m.x, tb_m.y, 20, tb_m.h),
                if top_panel {
                    [0, 0, 0, 0]
                } else {
                    [0, 4, 4, 0]
                },
                pv.start_btn,
                1.0,
            );
            canvas.fill(Rect::new(tb_m.right() - 16, tb_m.y, 16, tb_m.h), pv.tray_bg);
            canvas.rounded_border(mini, 4, theme.panel_border, 1.0, 1);
        }
    }
}

impl SettingsState {
    fn draw_pass(
        &mut self,
        canvas: &mut Canvas,
        text: &mut TextRenderer,
        theme: &Theme,
        cfg: &DesktopConfig,
        bounds: Rect,
    ) {
        self.hits.clear();
        self.vol_slider_rect = None;


        canvas.fill(bounds, theme.window);
        self.draw_sidebar(canvas, text, theme, bounds);

        let pane_x = bounds.x + SIDEBAR_W;
        let pane_w = bounds.w - SIDEBAR_W;
        let card_w = content_width(bounds.w);
        let content_x = pane_x + ((pane_w - card_w) / 2).max(24);
        self.draw_header(canvas, text, theme, bounds, content_x, card_w);

        let scroll_y = self.scroll.offset_i32().max(0);
        let viewport = scroll_viewport_in(bounds);
        if scroll_y > 0 {
            let line = Rect::new(pane_x, viewport.y - 1, pane_w, 1);
            canvas.fill(line, theme.window_border);
        }

        let start_y = viewport.y + 6 - scroll_y;
        let mut end_y = start_y;
        let mut slider = None;
        canvas.with_clip(viewport, |canvas| {
            let mut p = pages::PageUi {
                canvas,
                text,
                theme,
                viewport,
                hits: &mut self.hits,
                hover: self.hover,
                x: content_x,
                w: card_w,
                y: start_y,
                slider: None,
            };
            match self.page {
                Page::Appearance => {
                    let gallery = pages::Gallery {
                        packs: &self.external_themes,
                        filter: self.theme_filter,
                        search: &self.theme_search,
                        search_focused: self.theme_search_focused,
                        page: self.theme_page,
                        expanded: self.theme_expanded,
                    };
                    pages::appearance(&mut p, cfg, &gallery);
                }
                Page::Fonts => pages::fonts(&mut p, cfg),
                Page::Network => pages::network(&mut p, cfg, &self.net_state),
                Page::DesktopPanel => {
                    pages::desktop_panel(&mut p, cfg, &self.wallpapers, &self.thumbnails);
                }
                Page::Windows => pages::windows(&mut p, cfg, &self.gpu_info),
                Page::Display => pages::display(&mut p, cfg, self.screen_size, &self.gpu_info),
                Page::Sound => pages::sound(&mut p, cfg, &self.sound_card, self.dragging_volume),
                Page::Input => pages::input(&mut p, cfg),
                Page::Applications => pages::applications(&mut p, cfg),
                Page::DateTime => pages::date_time(&mut p, cfg),
                Page::Logs => pages::logs(&mut p, cfg, &self.log_state),
                Page::About => pages::about(&mut p, &self.sys_info),
            }
            end_y = p.y;
            slider = p.slider;
        });
        self.vol_slider_rect = slider;

        let total_h = (end_y - start_y + 6).max(viewport.h);
        self.scroll.draw_v(
            canvas,
            theme,
            scrollbar_track_in(bounds),
            viewport.h as f32,
            total_h as f32,
        );
    }

    /// Search field above either the page list or the search results.
    fn draw_sidebar(
        &mut self,
        canvas: &mut Canvas,
        text: &mut TextRenderer,
        theme: &Theme,
        bounds: Rect,
    ) {
        let side = Rect::new(bounds.x, bounds.y, SIDEBAR_W, bounds.h);
        ui::sidebar_surface(canvas, theme, side);
        let search = Rect::new(side.x + 10, side.y + 10, side.w - 20, 32);
        ui::text_input(
            canvas,
            text,
            theme,
            search,
            &self.search_query,
            "搜索设置",
            self.search_focused,
            Some(Icon::Search),
        );
        self.hits.push(HitBox {
            rect: search,
            target: HitTarget::SearchInput,
        });

        let top = search.bottom() + 10;
        if self.search_query.trim().is_empty() {
            for (i, (page, label, icon)) in NAV.iter().enumerate() {
                let r = Rect::new(side.x + 10, top + i as i32 * 34, side.w - 20, 32);
                let active = self.page == *page;
                let target = HitTarget::Nav(i);
                let ink = ui::list_item_bg(canvas, theme, r, active, self.hover == Some(target));
                icons::draw(canvas, *icon, r.x + 10, r.y + 7, 18, None);
                let face = if active { Face::Bold } else { Face::Ui };
                let (x, baseline) = ((r.x + 38) as f32, (r.y + 21) as f32);
                text.draw(canvas, label, x, baseline, 13.0, ink, face);
                self.hits.push(HitBox { rect: r, target });
            }
            return;
        }

        let results = search_settings(&self.search_query);
        if results.is_empty() {
            let (x, baseline) = ((side.x + 20) as f32, (top + 20) as f32);
            let dim = theme.text_muted;
            text.draw(canvas, "没有匹配的设置", x, baseline, 12.5, dim, Face::Ui);
        }
        let row_h = 46;
        let room = ((side.bottom() - top) / row_h).max(0) as usize;
        for (i, item) in results.into_iter().take(room).enumerate() {
            let r = Rect::new(side.x + 10, top + i as i32 * row_h, side.w - 20, row_h - 2);
            let target = HitTarget::SearchResult(i);
            // Enter opens the first result.
            let ink = ui::list_item_bg(canvas, theme, r, i == 0, self.hover == Some(target));
            let x = (r.x + 10) as f32;
            let max_w = (r.w - 20) as f32;
            let title = text.truncate(item.title, max_w, 12.5, Face::Ui);
            text.draw(canvas, &title, x, (r.y + 19) as f32, 12.5, ink, Face::Ui);
            let page = item.page.title();
            text.draw_alpha(canvas, page, x, (r.y + 35) as f32, 11.0, ink, 0.7, Face::Ui);
            self.hits.push(HitBox { rect: r, target });
        }
    }

    fn draw_header(
        &mut self,
        canvas: &mut Canvas,
        text: &mut TextRenderer,
        theme: &Theme,
        bounds: Rect,
        x: i32,
        w: i32,
    ) {
        let title = self.page.title();
        let baseline = (bounds.y + 35) as f32;
        text.draw(canvas, title, x as f32, baseline, 20.0, theme.text, Face::Bold);
        let title_end = x + text.measure(title, 20.0, Face::Bold).ceil() as i32;

        let mut right = x + w;
        if !self.page.channels().is_empty() {
            let r = Rect::new(right - 88, bounds.y + 13, 88, 30);
            let target = HitTarget::ResetPage;
            let hovered = self.hover == Some(target);
            ui::button(canvas, text, theme, r, "恢复默认", None, false, hovered);
            self.hits.push(HitBox { rect: r, target });
            right = r.x - 14;
        }
        if !self.status.is_empty() {
            let room = (right - title_end - 20).max(60) as f32;
            let shown = text.truncate(&self.status, room, 12.0, Face::Ui);
            let baseline = (bounds.y + 32) as f32;
            let dim = theme.text_dim;
            text.draw_right(canvas, &shown, right as f32, baseline, 12.0, dim, Face::Ui);
        }
    }
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match run(args.get(1).map(String::as_str)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("spui-settings: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_index_covers_every_page() {
        for (page, title, _) in NAV {
            assert!(
                SETTING_ITEMS.iter().any(|item| item.page == page),
                "missing searchable settings entry for page {title}"
            );
        }
        let hits = search_settings("全屏");
        assert!(hits.iter().any(|item| item.page == Page::DesktopPanel));
        let net_hits = search_settings("DHCP");
        assert!(net_hits.iter().any(|item| item.page == Page::Network));
    }

    #[test]
    fn journal_json_lines_parse_into_fields() {
        let line = r#"{"__MONOTONIC_TIMESTAMP":"1234","PRIORITY":"3","_SYSTEMD_UNIT":"ddm.service","MESSAGE":"Xorg \"started\" \u00e9","_TRANSPORT":"stdout","BIN":[104,105],"MULTI":["a","b"],"NIL":null}"#;
        let fields = parse_journal_json(line).expect("valid journal JSON");
        assert_eq!(fields["__MONOTONIC_TIMESTAMP"], "1234");
        assert_eq!(fields["_SYSTEMD_UNIT"], "ddm.service");
        assert_eq!(fields["MESSAGE"], "Xorg \"started\" \u{e9}");
        assert_eq!(fields["BIN"], "hi");
        assert_eq!(fields["MULTI"], "a");
        assert_eq!(fields["NIL"], "");
        assert!(parse_journal_json("not json").is_none());
    }

    #[test]
    fn parse_initial_page_handles_slugs() {
        assert_eq!(parse_initial_page(Some("network")), Page::Network);
        assert_eq!(parse_initial_page(Some("audio")), Page::Sound);
        assert_eq!(parse_initial_page(Some("logs")), Page::Logs);
        assert_eq!(parse_initial_page(Some("about")), Page::About);
        assert_eq!(parse_initial_page(None), Page::Appearance);
    }

    #[test]
    fn theme_gallery_filters_searches_and_paginates_cleanly() {
        let mk_ext = |idx: usize| spui_ui::theme::InstalledThemeInfo {
            id: format!("ext-{idx}"),
            name: format!("Custom Pack {idx}"),
            subtitle: if idx % 2 == 0 {
                "顶栏 玻璃".to_string()
            } else {
                "复古 暗色".to_string()
            },
            base_style: uxconf::ThemeStyle::Spui,
            mode: ThemeMode::Light,
            accent: 0x0054e3,
            wallpaper: None,
            solid_color: None,
            panel_position: Some(PanelPosition::Top),
            panel_size: Some(32),
            start_fullscreen: Some(false),
            button_layout: Some(ButtonLayout::Left),
            preview: spui_ui::theme::ThemePreviewSpec {
                desktop_top: 0,
                desktop_bottom: 0,
                window_bg: 0,
                window_border: 0,
                window_top_radius: 4,
                titlebar_left: 0,
                titlebar_right: 0,
                close_btn: 0,
                min_btn: 0,
                max_btn: 0,
                taskbar_top: 0,
                taskbar_bottom: 0,
                start_btn: 0,
                tray_bg: 0,
            },
        };
        let exts: Vec<_> = (0..10).map(mk_ext).collect();
        let all = filter_theme_gallery(&exts, ThemeFilter::All, "");
        assert_eq!(all.len(), THEME_PRESETS.len() + 10);

        let builtin_only = filter_theme_gallery(&exts, ThemeFilter::Builtin, "");
        assert_eq!(builtin_only.len(), THEME_PRESETS.len());

        let ext_only = filter_theme_gallery(&exts, ThemeFilter::External, "");
        assert_eq!(ext_only.len(), 10);

        let searched_all = filter_theme_gallery(&exts, ThemeFilter::All, "玻璃");
        assert_eq!(searched_all.len(), 6);
        let searched_ext = filter_theme_gallery(&exts, ThemeFilter::External, "玻璃");
        assert_eq!(searched_ext.len(), 5);

        let (p0, tp, r0) = paginate_theme_gallery(all.len(), 0, 6, false);
        assert_eq!((p0, tp, r0), (0, 3, 0..6));
        let (p2, _, r2) = paginate_theme_gallery(all.len(), 99, 6, false);
        assert_eq!((p2, r2), (2, 12..13));
        let (pe, _, re) = paginate_theme_gallery(all.len(), 1, 6, true);
        assert_eq!((pe, re), (0, 0..13));
    }
}
