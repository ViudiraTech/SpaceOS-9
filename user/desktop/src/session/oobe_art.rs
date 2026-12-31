/*
 *
 *       user/desktop/src/session/oobe_art.rs
 *       Monoline SVG icons, flat world map and locale/timezone tables for OOBE
 *
 *       2026/12/31 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Minimalist monoline vector glyphs and regional lookup tables for OOBE.
//! Every SVG uses flat strokes (no gradients, glows, or `<text>` elements) so
//! `resvg` produces razor-sharp output on light and dark matte surfaces.

use crate::draw::Sprite;
use crate::icons::render_svg_xml;
use std::collections::HashMap;
use uxconf::localtime::{LocalTime, PosixTz};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StepIcon {
    Welcome = 0,
    Locale = 1,
    Timezone = 2,
    Appearance = 3,
    Account = 4,
    Ready = 5,
}

impl StepIcon {
    pub fn from_step(step: usize) -> Self {
        match step {
            0 => Self::Welcome,
            1 => Self::Locale,
            2 => Self::Timezone,
            3 => Self::Appearance,
            4 => Self::Account,
            _ => Self::Ready,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiGlyph {
    Eye,
    EyeOff,
    Search,
    Check,
    ChevronLeft,
    ChevronRight,
    Alert,
}

#[derive(Clone, Copy, Debug)]
pub struct LanguageEntry {
    pub code: &'static str,
    pub native: &'static str,
    pub tag: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub struct KeyboardEntry {
    pub code: &'static str,
    pub label_zh: &'static str,
    pub label_en: &'static str,
    pub badge: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub struct TimezoneEntry {
    pub zone: &'static str,
    pub city_zh: &'static str,
    pub city_en: &'static str,
    pub region_zh: &'static str,
    pub region_en: &'static str,
    pub lon: f32,
    pub lat: f32,
    pub fallback_posix: &'static str,
}

pub const LANGUAGES: [LanguageEntry; 8] = [
    LanguageEntry { code: "zh_CN", native: "简体中文", tag: "CN" },
    LanguageEntry { code: "zh_TW", native: "繁體中文", tag: "TW" },
    LanguageEntry { code: "en_US", native: "English (US)", tag: "US" },
    LanguageEntry { code: "en_GB", native: "English (UK)", tag: "GB" },
    LanguageEntry { code: "ja_JP", native: "日本語", tag: "JP" },
    LanguageEntry { code: "ko_KR", native: "한국어", tag: "KR" },
    LanguageEntry { code: "de_DE", native: "Deutsch", tag: "DE" },
    LanguageEntry { code: "fr_FR", native: "Français", tag: "FR" },
];

pub const KEYBOARDS: [KeyboardEntry; 8] = [
    KeyboardEntry { code: "us", label_zh: "美式英语", label_en: "US English", badge: "US" },
    KeyboardEntry { code: "gb", label_zh: "英式英语", label_en: "UK English", badge: "GB" },
    KeyboardEntry { code: "de", label_zh: "德语", label_en: "German", badge: "DE" },
    KeyboardEntry { code: "fr", label_zh: "法语", label_en: "French", badge: "FR" },
    KeyboardEntry { code: "jp", label_zh: "日语", label_en: "Japanese", badge: "JP" },
    KeyboardEntry { code: "kr", label_zh: "韩语", label_en: "Korean", badge: "KR" },
    KeyboardEntry { code: "es", label_zh: "西班牙语", label_en: "Spanish", badge: "ES" },
    KeyboardEntry { code: "ru", label_zh: "俄语", label_en: "Russian", badge: "RU" },
];

pub const TIMEZONES: [TimezoneEntry; 19] = [
    TimezoneEntry {
        zone: "America/Los_Angeles",
        city_zh: "洛杉矶",
        city_en: "Los Angeles",
        region_zh: "北美 · 太平洋",
        region_en: "North America",
        lon: -118.2,
        lat: 34.0,
        fallback_posix: "PST8PDT,M3.2.0,M11.1.0",
    },
    TimezoneEntry {
        zone: "America/Denver",
        city_zh: "丹佛",
        city_en: "Denver",
        region_zh: "北美 · 山地",
        region_en: "North America",
        lon: -105.0,
        lat: 39.7,
        fallback_posix: "MST7MDT,M3.2.0,M11.1.0",
    },
    TimezoneEntry {
        zone: "America/Chicago",
        city_zh: "芝加哥",
        city_en: "Chicago",
        region_zh: "北美 · 中部",
        region_en: "North America",
        lon: -87.6,
        lat: 41.9,
        fallback_posix: "CST6CDT,M3.2.0,M11.1.0",
    },
    TimezoneEntry {
        zone: "America/New_York",
        city_zh: "纽约",
        city_en: "New York",
        region_zh: "北美 · 东部",
        region_en: "North America",
        lon: -74.0,
        lat: 40.7,
        fallback_posix: "EST5EDT,M3.2.0,M11.1.0",
    },
    TimezoneEntry {
        zone: "America/Sao_Paulo",
        city_zh: "圣保罗",
        city_en: "São Paulo",
        region_zh: "南美 · 巴西",
        region_en: "South America",
        lon: -46.6,
        lat: -23.5,
        fallback_posix: "<-03>3",
    },
    TimezoneEntry {
        zone: "UTC",
        city_zh: "协调世界时",
        city_en: "UTC",
        region_zh: "全球基准",
        region_en: "Prime Meridian",
        lon: 0.0,
        lat: 2.0,
        fallback_posix: "UTC0",
    },
    TimezoneEntry {
        zone: "Europe/London",
        city_zh: "伦敦",
        city_en: "London",
        region_zh: "欧洲 · 英国",
        region_en: "Europe · UK",
        lon: -0.1,
        lat: 51.5,
        fallback_posix: "GMT0BST,M3.5.0/1,M10.5.0",
    },
    TimezoneEntry {
        zone: "Europe/Paris",
        city_zh: "巴黎",
        city_en: "Paris",
        region_zh: "欧洲 · 法国",
        region_en: "Europe · France",
        lon: 2.3,
        lat: 48.9,
        fallback_posix: "CET-1CEST,M3.5.0,M10.5.0/3",
    },
    TimezoneEntry {
        zone: "Europe/Berlin",
        city_zh: "柏林",
        city_en: "Berlin",
        region_zh: "欧洲 · 德国",
        region_en: "Europe · Germany",
        lon: 13.4,
        lat: 52.5,
        fallback_posix: "CET-1CEST,M3.5.0,M10.5.0/3",
    },
    TimezoneEntry {
        zone: "Africa/Cairo",
        city_zh: "开罗",
        city_en: "Cairo",
        region_zh: "非洲 · 埃及",
        region_en: "Africa · Egypt",
        lon: 31.2,
        lat: 30.0,
        fallback_posix: "EET-2",
    },
    TimezoneEntry {
        zone: "Europe/Moscow",
        city_zh: "莫斯科",
        city_en: "Moscow",
        region_zh: "欧洲 · 俄罗斯",
        region_en: "Europe · Russia",
        lon: 37.6,
        lat: 55.8,
        fallback_posix: "MSK-3",
    },
    TimezoneEntry {
        zone: "Asia/Dubai",
        city_zh: "迪拜",
        city_en: "Dubai",
        region_zh: "西亚 · 阿联酋",
        region_en: "Middle East",
        lon: 55.3,
        lat: 25.2,
        fallback_posix: "<+04>-4",
    },
    TimezoneEntry {
        zone: "Asia/Kolkata",
        city_zh: "加尔各答",
        city_en: "Kolkata",
        region_zh: "南亚 · 印度",
        region_en: "South Asia",
        lon: 88.4,
        lat: 22.6,
        fallback_posix: "IST-5:30",
    },
    TimezoneEntry {
        zone: "Asia/Bangkok",
        city_zh: "曼谷",
        city_en: "Bangkok",
        region_zh: "东南亚 · 泰国",
        region_en: "SE Asia",
        lon: 100.5,
        lat: 13.8,
        fallback_posix: "<+07>-7",
    },
    TimezoneEntry {
        zone: "Asia/Singapore",
        city_zh: "新加坡",
        city_en: "Singapore",
        region_zh: "东南亚 · 新加坡",
        region_en: "SE Asia",
        lon: 103.8,
        lat: 1.3,
        fallback_posix: "<+08>-8",
    },
    TimezoneEntry {
        zone: "Asia/Shanghai",
        city_zh: "上海 / 北京",
        city_en: "Shanghai",
        region_zh: "东亚 · 中国",
        region_en: "East Asia",
        lon: 121.5,
        lat: 31.2,
        fallback_posix: "CST-8",
    },
    TimezoneEntry {
        zone: "Asia/Tokyo",
        city_zh: "东京",
        city_en: "Tokyo",
        region_zh: "东亚 · 日本",
        region_en: "East Asia",
        lon: 139.7,
        lat: 35.7,
        fallback_posix: "JST-9",
    },
    TimezoneEntry {
        zone: "Australia/Sydney",
        city_zh: "悉尼",
        city_en: "Sydney",
        region_zh: "大洋洲 · 澳大利亚",
        region_en: "Oceania",
        lon: 151.2,
        lat: -33.9,
        fallback_posix: "AEST-10AEDT,M10.1.0,M4.1.0/3",
    },
    TimezoneEntry {
        zone: "Pacific/Auckland",
        city_zh: "奥克兰",
        city_en: "Auckland",
        region_zh: "大洋洲 · 新西兰",
        region_en: "Oceania",
        lon: 174.8,
        lat: -36.8,
        fallback_posix: "NZST-12NZDT,M9.5.0,M4.1.0/3",
    },
];

pub const MAP_LAT_TOP: f32 = 74.0;
pub const MAP_LAT_BOTTOM: f32 = -55.0;
pub const MAP_HEIGHT: f32 = MAP_LAT_TOP - MAP_LAT_BOTTOM;

pub fn find_language(code: &str) -> &'static LanguageEntry {
    LANGUAGES.iter().find(|e| e.code == code).unwrap_or(&LANGUAGES[0])
}

pub fn find_keyboard(code: &str) -> &'static KeyboardEntry {
    KEYBOARDS.iter().find(|e| e.code == code).unwrap_or(&KEYBOARDS[0])
}

pub fn find_timezone(zone: &str) -> &'static TimezoneEntry {
    TIMEZONES.iter().find(|e| e.zone == zone).unwrap_or(&TIMEZONES[5])
}

pub fn zone_posix_tz(zone: &str) -> Option<PosixTz> {
    let from_sys = uxconf::posix_tz_for_zone(zone);
    if let Some(parsed) = PosixTz::parse(&from_sys) {
        return Some(parsed);
    }
    let entry = TIMEZONES.iter().find(|item| item.zone == zone)?;
    PosixTz::parse(entry.fallback_posix)
}

pub fn zone_time_and_offset(zone: &str, unix: i64) -> (LocalTime, String) {
    let tz = zone_posix_tz(zone).unwrap_or_else(|| PosixTz::parse("UTC0").unwrap());
    let local = tz.local(unix);
    let offset = tz.offset_at(unix);
    let sign = if offset >= 0 { '+' } else { '-' };
    let abs = offset.abs();
    let hours = abs / 3600;
    let minutes = (abs % 3600) / 60;
    let label = if minutes == 0 {
        format!("UTC{sign}{hours}")
    } else {
        format!("UTC{sign}{hours}:{minutes:02}")
    };
    (local, label)
}

fn hex(color: u32) -> String {
    format!("#{:06x}", color & 0x00ff_ffff)
}

pub struct ArtCache {
    steps: HashMap<(StepIcon, u32, u32, bool), Sprite>,
    glyphs: HashMap<(UiGlyph, u32, u32), Sprite>,
    maps: HashMap<(u32, u32, bool), Sprite>,
}

impl Default for ArtCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ArtCache {
    pub fn new() -> Self {
        Self {
            steps: HashMap::new(),
            glyphs: HashMap::new(),
            maps: HashMap::new(),
        }
    }

    pub fn step_icon(&mut self, icon: StepIcon, size: u32, color: u32, dark: bool) -> Option<&Sprite> {
        let key = (icon, size, color & 0x00ff_ffff, dark);
        if !self.steps.contains_key(&key) {
            let xml = build_step_icon_svg(icon, color, dark);
            let sprite = render_svg_xml(&xml, size, size)?;
            self.steps.insert(key, sprite);
        }
        self.steps.get(&key)
    }

    pub fn glyph(&mut self, glyph: UiGlyph, size: u32, color: u32) -> Option<&Sprite> {
        let key = (glyph, size, color & 0x00ff_ffff);
        if !self.glyphs.contains_key(&key) {
            let xml = build_glyph_svg(glyph, color);
            let sprite = render_svg_xml(&xml, size, size)?;
            self.glyphs.insert(key, sprite);
        }
        self.glyphs.get(&key)
    }

    pub fn world_map(&mut self, width: u32, height: u32, dark: bool) -> Option<&Sprite> {
        let key = (width, height, dark);
        if !self.maps.contains_key(&key) {
            let xml = build_world_map_svg(dark);
            let sprite = render_svg_xml(&xml, width, height)?;
            self.maps.insert(key, sprite);
        }
        self.maps.get(&key)
    }
}

/// Restrained SF-Symbols / Lucide style monoline-duotone step icons (`viewBox="0 0 48 48"`).
fn build_step_icon_svg(icon: StepIcon, accent: u32, dark: bool) -> String {
    let c = hex(accent);
    let tint_a = if dark { "0.16" } else { "0.10" };
    let body = match icon {
        StepIcon::Welcome => format!(
            r#"<circle cx="24" cy="24" r="20" fill="{c}" fill-opacity="{tint_a}"/>
<ellipse cx="24" cy="24" rx="15" ry="6.2" transform="rotate(-24 24 24)" fill="none" stroke="{c}" stroke-width="2" stroke-linecap="round"/>
<path d="M24 12.5 29.8 24 24 35.5 18.2 24Z" fill="{c}" fill-opacity="0.18" stroke="{c}" stroke-width="2" stroke-linejoin="round"/>
<circle cx="24" cy="24" r="2.2" fill="{c}"/>"#
        ),
        StepIcon::Locale => format!(
            r#"<circle cx="24" cy="24" r="20" fill="{c}" fill-opacity="{tint_a}"/>
<circle cx="24" cy="24" r="11.5" fill="none" stroke="{c}" stroke-width="1.9"/>
<ellipse cx="24" cy="24" rx="5.2" ry="11.5" fill="none" stroke="{c}" stroke-width="1.6"/>
<line x1="13" y1="20" x2="35" y2="20" stroke="{c}" stroke-width="1.5"/>
<line x1="13" y1="28" x2="35" y2="28" stroke="{c}" stroke-width="1.5"/>"#
        ),
        StepIcon::Timezone => format!(
            r#"<circle cx="24" cy="24" r="20" fill="{c}" fill-opacity="{tint_a}"/>
<circle cx="24" cy="24" r="11.5" fill="none" stroke="{c}" stroke-width="1.9"/>
<path d="M24 16.5V24l5 3.2" fill="none" stroke="{c}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>
<circle cx="24" cy="24" r="1.4" fill="{c}"/>"#
        ),
        StepIcon::Appearance => format!(
            r#"<circle cx="24" cy="24" r="20" fill="{c}" fill-opacity="{tint_a}"/>
<circle cx="24" cy="24" r="11.5" fill="none" stroke="{c}" stroke-width="1.9"/>
<path d="M24 12.5A11.5 11.5 0 0 1 24 35.5Z" fill="{c}" fill-opacity="0.85"/>"#
        ),
        StepIcon::Account => format!(
            r#"<circle cx="24" cy="24" r="20" fill="{c}" fill-opacity="{tint_a}"/>
<circle cx="24" cy="19.5" r="4.8" fill="none" stroke="{c}" stroke-width="1.9"/>
<path d="M15.2 32.8c1.2-4.6 4.7-6.8 8.8-6.8s7.6 2.2 8.8 6.8" fill="none" stroke="{c}" stroke-width="1.9" stroke-linecap="round"/>"#
        ),
        StepIcon::Ready => {
            let ok = hex(if dark { 0x34d399 } else { 0x059669 });
            format!(
                r#"<circle cx="24" cy="24" r="20" fill="{ok}" fill-opacity="{tint_a}"/>
<circle cx="24" cy="24" r="12" fill="none" stroke="{ok}" stroke-width="1.9"/>
<path d="M18.6 24.4 22.3 28.1 29.8 20.2" fill="none" stroke="{ok}" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/>"#
            )
        }
    };
    format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 48 48">{body}</svg>"#)
}

fn build_glyph_svg(glyph: UiGlyph, color: u32) -> String {
    let c = hex(color);
    let body = match glyph {
        UiGlyph::Eye => format!(
            r#"<path d="M2.2 12s3.5-6.2 9.8-6.2S21.8 12 21.8 12s-3.5 6.2-9.8 6.2S2.2 12 2.2 12Z" fill="none" stroke="{c}" stroke-width="1.8" stroke-linejoin="round"/><circle cx="12" cy="12" r="2.8" fill="none" stroke="{c}" stroke-width="1.8"/>"#
        ),
        UiGlyph::EyeOff => format!(
            r#"<path d="M3.5 3.5 20.5 20.5" stroke="{c}" stroke-width="1.8" stroke-linecap="round"/><path d="M10.4 6.1A9.8 9.8 0 0 1 12 5.9c6.2 0 9.8 6.1 9.8 6.1a16 16 0 0 1-3.1 3.7M6.6 7C4.2 8.5 2.2 12 2.2 12s3.5 6.1 9.8 6.1c1.6 0 3.1-.4 4.4-1" fill="none" stroke="{c}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#
        ),
        UiGlyph::Search => format!(
            r#"<circle cx="11" cy="11" r="6.2" fill="none" stroke="{c}" stroke-width="1.9"/><path d="m15.8 15.8 4.4 4.4" stroke="{c}" stroke-width="1.9" stroke-linecap="round"/>"#
        ),
        UiGlyph::Check => format!(
            r#"<path d="M5.2 12.6 9.8 17.2 19 7.8" fill="none" stroke="{c}" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/>"#
        ),
        UiGlyph::ChevronLeft => format!(
            r#"<path d="M14.4 6.6 8.8 12l5.6 5.4" fill="none" stroke="{c}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#
        ),
        UiGlyph::ChevronRight => format!(
            r#"<path d="M9.6 6.6 15.2 12l-5.6 5.4" fill="none" stroke="{c}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#
        ),
        UiGlyph::Alert => format!(
            r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="{c}" stroke-width="1.8"/><path d="M12 7.9v4.6M12 16h.01" stroke="{c}" stroke-width="2" stroke-linecap="round"/>"#
        ),
    };
    format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">{body}</svg>"#)
}

/// Matte flat equirectangular world map (`viewBox="0 0 360 129"`, lat 74°N..-55°S).
fn build_world_map_svg(dark: bool) -> String {
    let ocean = if dark { "#1a1d24" } else { "#e9edf3" };
    let grid = if dark { "#ffffff" } else { "#0f172a" };
    let grid_a = if dark { "0.06" } else { "0.06" };
    let land = if dark { "#3a3f4a" } else { "#c3cbd6" };
    let land_stroke = if dark { "#4b5260" } else { "#aeb8c6" };

    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 360 129" preserveAspectRatio="none">
  <rect x="0" y="0" width="360" height="129" fill="{ocean}"/>
  <g stroke="{grid}" stroke-opacity="{grid_a}" stroke-width="0.5">
    <line x1="60" y1="0" x2="60" y2="129"/>
    <line x1="120" y1="0" x2="120" y2="129"/>
    <line x1="180" y1="0" x2="180" y2="129"/>
    <line x1="240" y1="0" x2="240" y2="129"/>
    <line x1="300" y1="0" x2="300" y2="129"/>
    <line x1="0" y1="44" x2="360" y2="44"/>
    <line x1="0" y1="74" x2="360" y2="74"/>
    <line x1="0" y1="104" x2="360" y2="104"/>
  </g>
  <g fill="{land}" stroke="{land_stroke}" stroke-width="0.45" stroke-linejoin="round">
    <path d="M 12 11 L 26 6 L 46 6 L 68 9 L 86 12 L 98 20 L 106 17 L 118 22 L 125 28 L 116 32 L 110 33 L 106 36 L 100 47 L 97 49 L 95 44 L 84 45 L 82 53 L 88 60 L 98 66 L 95 69 L 84 62 L 74 56 L 65 50 L 58 40 L 54 30 L 49 21 L 37 16 L 24 18 L 13 17 Z"/>
    <path d="M 132 3 L 148 1 L 164 3 L 160 12 L 146 16 L 134 12 Z"/>
    <path d="M 98 66 L 108 63 L 122 64 L 134 71 L 146 79 L 143 91 L 138 98 L 132 104 L 123 112 L 116 126 L 109 127 L 107 114 L 105 98 L 100 84 L 98 74 Z"/>
    <path d="M 157 9 L 165 8 L 166 12 L 158 12 Z"/>
    <path d="M 174 18 L 180 15 L 183 22 L 180 25 L 174 24 Z"/>
    <path d="M 169 20 L 173 19.5 L 173 23 L 169 23 Z"/>
    <path d="M 170 36 L 171 31 L 177 31 L 180 28 L 180 25 L 185 22 L 189 20 L 191 18 L 193 20 L 187 13 L 192 6 L 203 4 L 212 6 L 210 14 L 204 16 L 200 19 L 196 17 L 193 20 L 205 15 L 214 13 L 222 7 L 242 4 L 268 3 L 296 4 L 324 5 L 348 9 L 356 12 L 346 16 L 339 23 L 335 20 L 326 21 L 320 25 L 314 30 L 309 32 L 308 38 L 305 36 L 302 38 L 300 42 L 302 44 L 300 49 L 294 53 L 289 53 L 289 56 L 286 62 L 281 64 L 285 72 L 282 74 L 278 68 L 278 61 L 273 57 L 270 52 L 266 54 L 260 64 L 257 66 L 252 58 L 248 50 L 241 49 L 238 46 L 233 45 L 228 43 L 231 46 L 237 47 L 240 52 L 236 58 L 229 62 L 223 60 L 219 53 L 215 44 L 212 43 L 212 40 L 214 36 L 208 35 L 206 38 L 201 37 L 199 34 L 196 35 L 194 30 L 192 35 L 188 30 L 184 32 L 179 32 L 178 37 L 171 36 Z"/>
    <path d="M 321 29 L 327 29 L 327 32.5 L 321 32.5 Z"/>
    <path d="M 313 39 L 318 35 L 322 31.5 L 325 34 L 322.5 40.5 L 315 42 Z"/>
    <path d="M 309.5 42 L 313.5 42 L 313.5 44.5 L 309.5 44.5 Z"/>
    <path d="M 300.5 49 L 302.5 49 L 302 52.5 L 300.5 52 Z"/>
    <path d="M 260 67.5 L 264 67.5 L 263.5 72 L 259.5 71.5 Z"/>
    <path d="M 301 55 L 304 55 L 306 65 L 302 65 Z"/>
    <path d="M 276 69 L 282 75 L 286 79 L 283 80 L 275 72 Z"/>
    <path d="M 286 80 L 296 81 L 296 83 L 286 82 Z"/>
    <path d="M 289 70 L 296 68 L 298 75 L 291 76 Z"/>
    <path d="M 314 75 L 329 77 L 330 83 L 316 80 Z"/>
    <path d="M 170 40 L 182 38 L 192 40 L 201 42 L 213 44 L 220 56 L 230 62 L 226 73 L 221 82 L 215 96 L 206 108 L 198 108 L 193 95 L 190 82 L 182 70 L 168 68 L 163 60 L 166 49 Z"/>
    <path d="M 224 88 L 229 87 L 228 99 L 223 98 Z"/>
    <path d="M 294 97 L 306 88 L 321 86 L 333 91 L 336 103 L 332 112 L 321 114 L 310 108 L 296 106 Z"/>
    <path d="M 325 115 L 329 115 L 328 118 L 325 118 Z"/>
    <path d="M 350 106.5 L 357 109 L 357 115 L 351 114 Z"/>
    <path d="M 346 116 L 352 115 L 350 122 L 345.5 120 Z"/>
  </g>
</svg>"##
    )
}
