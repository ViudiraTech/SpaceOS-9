use crate::net::{
    decode_image_sprite, is_svg_bytes, parse_headers_json, render_svg_sprite, resolve_url_ref,
    serialize_headers_json, AsyncFetchRequest, FetchKind, FetchPool, FetchResponse,
};
use crate::storage::{origin_for_url, BrowserStorage};
use spui_ui::draw::{blend_u8, mix, src_over_u8, Canvas, Rect, Sprite};
use spui_ui::text::{Face, TextRenderer};
use spui_ui::theme::Theme;
use spui_ui::x11::CursorKind;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const SPACE_BORDER_NONE: c_int = 0;
pub const SPACE_BORDER_SOLID: c_int = 1;
pub const SPACE_BORDER_DASHED: c_int = 2;
pub const SPACE_BORDER_DOTTED: c_int = 3;
pub const SPACE_BORDER_DOUBLE: c_int = 4;

const TEXT_DECORATION_UNDERLINE: c_int = 0x01;
const TEXT_DECORATION_OVERLINE: c_int = 0x02;
const TEXT_DECORATION_LINE_THROUGH: c_int = 0x04;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SpaceBorderSide {
    pub width: c_int,
    pub color: u32,
    pub style: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SpaceBorders {
    pub x: c_int,
    pub y: c_int,
    pub w: c_int,
    pub h: c_int,
    pub left: SpaceBorderSide,
    pub top: SpaceBorderSide,
    pub right: SpaceBorderSide,
    pub bottom: SpaceBorderSide,
    pub radius_tl_x: c_int,
    pub radius_tl_y: c_int,
    pub radius_tr_x: c_int,
    pub radius_tr_y: c_int,
    pub radius_br_x: c_int,
    pub radius_br_y: c_int,
    pub radius_bl_x: c_int,
    pub radius_bl_y: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SpaceBoxShadow {
    pub offset_x: c_int,
    pub offset_y: c_int,
    pub blur_radius: c_int,
    pub spread_radius: c_int,
    pub argb: u32,
    pub inset: c_int,
}

#[repr(C)]
pub struct SpacePage {
    _opaque: [u8; 0],
}

#[repr(C)]
pub struct SpaceHostCallbacks {
    pub user_data: *mut c_void,

    pub create_font: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            family: *const c_char,
            size_px: c_int,
            weight: c_int,
            italic: c_int,
            decoration: c_int,
            out_height: *mut c_int,
            out_ascent: *mut c_int,
            out_descent: *mut c_int,
            out_x_height: *mut c_int,
        ) -> u64,
    >,
    pub delete_font: Option<unsafe extern "C" fn(ud: *mut c_void, font_handle: u64)>,
    pub text_width:
        Option<unsafe extern "C" fn(ud: *mut c_void, text: *const c_char, font_handle: u64) -> i32>,
    pub draw_text: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            text: *const c_char,
            font_handle: u64,
            argb: u32,
            x: c_int,
            y: c_int,
            w: c_int,
            h: c_int,
            decoration: c_int,
        ),
    >,

    pub fill_rect: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            x: c_int,
            y: c_int,
            w: c_int,
            h: c_int,
            argb: u32,
            radii8: *const c_int,
        ),
    >,
    pub draw_linear_gradient: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            x: c_int,
            y: c_int,
            w: c_int,
            h: c_int,
            x0: f32,
            y0: f32,
            x1: f32,
            y1: f32,
            colors: *const u32,
            stops: *const f32,
            stop_count: c_int,
            radii8: *const c_int,
        ),
    >,
    pub draw_radial_gradient: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            x: c_int,
            y: c_int,
            w: c_int,
            h: c_int,
            cx: f32,
            cy: f32,
            rx: f32,
            ry: f32,
            colors: *const u32,
            stops: *const f32,
            stop_count: c_int,
            radii8: *const c_int,
        ),
    >,
    pub draw_borders: Option<unsafe extern "C" fn(ud: *mut c_void, borders: *const SpaceBorders)>,
    pub draw_list_marker: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            marker_type: c_int,
            argb: u32,
            x: c_int,
            y: c_int,
            w: c_int,
            h: c_int,
            index: c_int,
        ),
    >,
    pub set_clip: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            x: c_int,
            y: c_int,
            w: c_int,
            h: c_int,
            radii8: *const c_int,
        ),
    >,
    pub del_clip: Option<unsafe extern "C" fn(ud: *mut c_void)>,
    pub draw_rgba_blit: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            pixels_argb: *const u32,
            src_w: c_int,
            src_h: c_int,
            dst_x: c_int,
            dst_y: c_int,
            dst_w: c_int,
            dst_h: c_int,
        ),
    >,

    pub load_image: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            src: *const c_char,
            baseurl: *const c_char,
            redraw_on_ready: c_int,
        ),
    >,
    pub get_image_size: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            src: *const c_char,
            baseurl: *const c_char,
            out_w: *mut c_int,
            out_h: *mut c_int,
        ),
    >,
    pub draw_image: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            src: *const c_char,
            baseurl: *const c_char,
            clip_x: c_int,
            clip_y: c_int,
            clip_w: c_int,
            clip_h: c_int,
            orig_x: c_int,
            orig_y: c_int,
            orig_w: c_int,
            orig_h: c_int,
            pos_x: c_int,
            pos_y: c_int,
            pos_w: c_int,
            pos_h: c_int,
            repeat_mode: c_int,
            opacity: f32,
        ),
    >,

    pub fetch_sync: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            method: *const c_char,
            url: *const c_char,
            headers_json: *const c_char,
            body: *const c_char,
            body_len: c_int,
            out_status: *mut c_int,
            out_body: *mut *mut c_char,
            out_len: *mut c_int,
            out_resolved_url: *mut *mut c_char,
            out_headers_json: *mut *mut c_char,
        ),
    >,
    pub fetch_async: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            method: *const c_char,
            url: *const c_char,
            headers_json: *const c_char,
            body: *const c_char,
            body_len: c_int,
        ) -> u64,
    >,
    pub free_host_buf: Option<unsafe extern "C" fn(ud: *mut c_void, ptr: *mut c_char)>,

    pub set_title: Option<unsafe extern "C" fn(ud: *mut c_void, title: *const c_char)>,
    pub set_base_url: Option<unsafe extern "C" fn(ud: *mut c_void, base_url: *const c_char)>,
    pub set_cursor: Option<unsafe extern "C" fn(ud: *mut c_void, cursor: *const c_char)>,
    pub on_navigate:
        Option<unsafe extern "C" fn(ud: *mut c_void, url: *const c_char, replace: c_int)>,
    pub on_history_op: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            op: c_int,
            delta: c_int,
            url: *const c_char,
            title: *const c_char,
        ),
    >,
    pub on_console:
        Option<unsafe extern "C" fn(ud: *mut c_void, level: c_int, msg: *const c_char)>,
    pub on_alert: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            kind: c_int,
            msg: *const c_char,
            def: *const c_char,
            out_reply: *mut *mut c_char,
        ),
    >,
    pub on_select_popup: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            node_id: u64,
            x: c_int,
            y: c_int,
            w: c_int,
            h: c_int,
            items_tsv: *const c_char,
            selected_idx: c_int,
        ),
    >,
    pub on_dirty: Option<unsafe extern "C" fn(ud: *mut c_void, relayout: c_int, repaint: c_int)>,

    pub storage_get:
        Option<unsafe extern "C" fn(ud: *mut c_void, is_session: c_int, key: *const c_char) -> *mut c_char>,
    pub storage_set: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            is_session: c_int,
            key: *const c_char,
            val: *const c_char,
        ),
    >,
    pub storage_remove:
        Option<unsafe extern "C" fn(ud: *mut c_void, is_session: c_int, key: *const c_char)>,
    pub storage_clear: Option<unsafe extern "C" fn(ud: *mut c_void, is_session: c_int)>,
    pub storage_len: Option<unsafe extern "C" fn(ud: *mut c_void, is_session: c_int) -> c_int>,
    pub storage_key:
        Option<unsafe extern "C" fn(ud: *mut c_void, is_session: c_int, idx: c_int) -> *mut c_char>,

    pub cookies_get: Option<unsafe extern "C" fn(ud: *mut c_void) -> *mut c_char>,
    pub cookies_set: Option<unsafe extern "C" fn(ud: *mut c_void, set_cookie_kv: *const c_char)>,
    pub now_ms: Option<unsafe extern "C" fn(ud: *mut c_void) -> f64>,
    pub prefetch_urls: Option<unsafe extern "C" fn(ud: *mut c_void, urls_nl: *const c_char)>,

    pub draw_box_shadow: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            x: c_int,
            y: c_int,
            w: c_int,
            h: c_int,
            radii8: *const c_int,
            shadows: *const SpaceBoxShadow,
            shadow_count: c_int,
            inset: c_int,
        ),
    >,
    pub draw_svg: Option<
        unsafe extern "C" fn(
            ud: *mut c_void,
            svg_xml: *const c_char,
            svg_len: c_int,
            x: c_int,
            y: c_int,
            w: c_int,
            h: c_int,
            opacity: f32,
        ),
    >,
    pub on_scroll_to: Option<unsafe extern "C" fn(ud: *mut c_void, x: c_int, y: c_int)>,
    pub on_clipboard_write: Option<unsafe extern "C" fn(ud: *mut c_void, text: *const c_char)>,
}

pub const SPACE_THEME_SPUI4: c_int = 0;
pub const SPACE_THEME_WIN98: c_int = 1;
pub const SPACE_THEME_VORTEXGLASS: c_int = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpaceThemePalette {
    pub bg: u32,
    pub text: u32,
    pub text_muted: u32,
    pub link: u32,
    pub accent: u32,
    pub button_bg: u32,
    pub button_bg_active: u32,
    pub button_border: u32,
    pub button_text: u32,
    pub input_bg: u32,
    pub input_border: u32,
    pub input_focus_border: u32,
    pub input_text: u32,
    pub track_bg: u32,
    pub selection_bg: u32,
    pub selection_text: u32,
    pub button_radius: i32,
    pub input_radius: i32,
    pub dark_mode: i32,
    pub theme_style: i32,
}

impl SpaceThemePalette {
    #[inline]
    fn argb(rgb: u32) -> u32 {
        0xff00_0000 | (rgb & 0x00ff_ffff)
    }

    pub fn from_theme(theme: &Theme, theme_style: i32) -> Self {
        let dark = !theme.is_win98() && theme.is_dark();
        let skin_ctrl = theme.skin().map(|s| &s.controls);
        let button_bg = skin_ctrl
            .and_then(|c| c.button_normal.bg.as_ref().map(|b| b.primary_color()))
            .unwrap_or(if theme.is_win98() { 0xc0c0c0 } else { theme.panel_high });
        let button_bg_active = skin_ctrl
            .and_then(|c| c.button_active.bg.as_ref().map(|b| b.primary_color()))
            .unwrap_or_else(|| mix(button_bg, 0x000000, 0.14));
        let button_border = skin_ctrl
            .and_then(|c| c.button_normal.border.map(|(col, _, _)| col))
            .unwrap_or(theme.window_border);
        let button_text = skin_ctrl.map_or(theme.text, |c| c.button_text);
        let input_bg = skin_ctrl.map_or(theme.input_bg, |c| c.input_bg);
        let input_border = skin_ctrl.map_or(theme.window_border, |c| c.input_border);
        let input_focus_border = skin_ctrl.map_or(theme.accent, |c| c.input_focus_border);
        let track_bg = skin_ctrl
            .and_then(|c| c.slider_track.bg.as_ref().map(|b| b.primary_color()))
            .unwrap_or(theme.window_alt);
        let button_radius = if theme.is_win98() {
            0
        } else {
            skin_ctrl.map_or(theme.radius_control(), |c| c.button_radius)
        };
        let input_radius = if theme.is_win98() {
            0
        } else {
            skin_ctrl.map_or(theme.radius_control(), |c| c.input_radius)
        };
        let bg = if theme.is_win98() { 0xffffff } else { theme.window };
        let link = if theme.is_win98() {
            0x0000ee
        } else if dark {
            mix(theme.accent, 0xffffff, 0.35)
        } else {
            theme.accent
        };
        Self {
            bg: Self::argb(bg),
            text: Self::argb(theme.text),
            text_muted: Self::argb(theme.text_muted),
            link: Self::argb(link),
            accent: Self::argb(theme.accent),
            button_bg: Self::argb(button_bg),
            button_bg_active: Self::argb(button_bg_active),
            button_border: Self::argb(button_border),
            button_text: Self::argb(button_text),
            input_bg: Self::argb(input_bg),
            input_border: Self::argb(input_border),
            input_focus_border: Self::argb(input_focus_border),
            input_text: Self::argb(theme.text),
            track_bg: Self::argb(track_bg),
            selection_bg: Self::argb(theme.selection_bg),
            selection_text: Self::argb(theme.selection_text),
            button_radius,
            input_radius,
            dark_mode: i32::from(dark),
            theme_style,
        }
    }
}

unsafe extern "C" {
    pub fn space_page_create(
        cb: *const SpaceHostCallbacks,
        viewport_w: c_int,
        viewport_h: c_int,
        dark_mode: c_int,
        theme_style: c_int,
    ) -> *mut SpacePage;
    pub fn space_page_destroy(page: *mut SpacePage);
    pub fn space_page_set_theme(page: *mut SpacePage, dark_mode: c_int, theme_style: c_int);
    pub fn space_page_set_palette(page: *mut SpacePage, palette: *const SpaceThemePalette);
    pub fn space_page_load_html(
        page: *mut SpacePage,
        html: *const c_char,
        html_len: c_int,
        url: *const c_char,
    );
    pub fn space_page_resize(page: *mut SpacePage, viewport_w: c_int, viewport_h: c_int);
    pub fn space_page_relayout(page: *mut SpacePage, force: c_int) -> c_int;
    pub fn space_page_doc_width(page: *mut SpacePage) -> c_int;
    pub fn space_page_doc_height(page: *mut SpacePage) -> c_int;
    pub fn space_page_draw(
        page: *mut SpacePage,
        scroll_x: c_int,
        scroll_y: c_int,
        clip_w: c_int,
        clip_h: c_int,
    );
    pub fn space_page_mouse_move(
        page: *mut SpacePage,
        x: c_int,
        y: c_int,
        scroll_x: c_int,
        scroll_y: c_int,
    );
    pub fn space_page_mouse_down(
        page: *mut SpacePage,
        x: c_int,
        y: c_int,
        scroll_x: c_int,
        scroll_y: c_int,
        button: c_int,
    );
    pub fn space_page_mouse_up(
        page: *mut SpacePage,
        x: c_int,
        y: c_int,
        scroll_x: c_int,
        scroll_y: c_int,
        button: c_int,
    );
    pub fn space_page_mouse_leave(page: *mut SpacePage);
    pub fn space_page_key_down(
        page: *mut SpacePage,
        key_code: c_int,
        utf8_text: *const c_char,
        mods: c_int,
    ) -> c_int;
    pub fn space_page_select_option(page: *mut SpacePage, node_id: u64, selected_index: c_int);
    pub fn space_page_resolve_fetch(
        page: *mut SpacePage,
        req_id: u64,
        status: c_int,
        resolved_url: *const c_char,
        headers_json: *const c_char,
        body: *const c_char,
        body_len: c_int,
        err: *const c_char,
    );
    pub fn space_page_tick(page: *mut SpacePage, now_ms: f64) -> c_int;
    pub fn space_page_eval(
        page: *mut SpacePage,
        code: *const c_char,
        code_len: c_int,
        out_buf: *mut c_char,
        out_cap: c_int,
    ) -> c_int;
    pub fn space_page_dump_dom(
        page: *mut SpacePage,
        out_buf: *mut c_char,
        out_cap: c_int,
    ) -> c_int;
    pub fn space_page_find_text(
        page: *mut SpacePage,
        query: *const c_char,
        occurrence_idx: c_int,
        out_y: *mut c_int,
    ) -> c_int;
    pub fn space_page_set_focused(page: *mut SpacePage, focused: c_int);
    pub fn space_page_set_ime_preedit(page: *mut SpacePage, preedit: *const c_char);
    pub fn space_page_ime_commit(page: *mut SpacePage, utf8_text: *const c_char) -> c_int;
    pub fn space_page_ime_caret_info(
        page: *mut SpacePage,
        out_x: *mut c_int,
        out_y: *mut c_int,
        out_h: *mut c_int,
    ) -> c_int;
    pub fn space_page_has_viewport_fixed(page: *mut SpacePage) -> c_int;
}

const TEXT_WIDTH_CACHE_LEN: usize = 4096;
const TEXT_WIDTH_CACHE_MASK: usize = TEXT_WIDTH_CACHE_LEN - 1;

#[derive(Clone, Copy)]
struct TextWidthSlot {
    hash: u64,
    face_id: u8,
    has_renderer: bool,
    size_px: i32,
    len: u16,
    width: i32,
    sample: [u8; 32],
}

impl Default for TextWidthSlot {
    fn default() -> Self {
        Self {
            hash: 0,
            face_id: 255,
            has_renderer: false,
            size_px: 0,
            len: 0,
            width: 0,
            sample: [0; 32],
        }
    }
}

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[inline]
fn face_to_id(face: Face) -> u8 {
    match face {
        Face::Ui => 0,
        Face::Bold => 1,
        Face::Italic => 2,
        Face::BoldItalic => 3,
        Face::Serif => 4,
        Face::SerifBold => 5,
        Face::SerifItalic => 6,
        Face::SerifBoldItalic => 7,
        Face::Mono => 8,
        Face::CyberDisplay => 9,
        Face::CyberMono => 10,
        Face::MonoBold => 11,
    }
}

#[derive(Clone, Copy, Debug)]
struct FontEntry {
    face: Face,
    size_px: i32,
    ascent: i32,
    height: i32,
}

#[derive(Clone)]
enum ImageState {
    Loading,
    Ready(Sprite),
    ReadySvg {
        raw: Vec<u8>,
        natural_w: u32,
        natural_h: u32,
    },
    Failed,
}

fn decode_image_state(bytes: &[u8], hint: &str) -> Option<ImageState> {
    if bytes.is_empty() {
        return None;
    }
    if is_svg_bytes(bytes, hint) {
        if let Some(sp) = render_svg_sprite(bytes, 0, 0) {
            return Some(ImageState::ReadySvg {
                raw: bytes.to_vec(),
                natural_w: sp.width,
                natural_h: sp.height,
            });
        }
    }
    decode_image_sprite(bytes, hint).map(ImageState::Ready)
}

#[derive(Clone, Debug)]
pub struct ConsoleEntry {
    pub level: i32,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct AlertRequest {
    pub kind: i32, // 0=alert, 1=confirm, 2=prompt
    pub message: String,
    pub default_value: String,
}

#[derive(Clone, Debug)]
pub struct SelectPopupRequest {
    pub node_id: u64,
    pub viewport_rect: Rect,
    pub items: Vec<String>,
    pub selected_idx: usize,
}

#[derive(Clone, Debug)]
pub enum HistoryCommand {
    Push { url: String, title: String },
    Replace { url: String, title: String },
    Go(i32),
}

struct PaintBinding {
    canvas: *mut Canvas,
    text: *mut TextRenderer,
    origin_x: i32,
    origin_y: i32,
    clip_stack: Vec<Rect>,
}

pub struct HostState {
    pub tab_id: u64,
    pub nav_gen: u64,
    pub storage: Arc<Mutex<BrowserStorage>>,
    pub fetch_pool: Option<Arc<FetchPool>>,
    pub dark_mode: bool,
    pub is_win98: bool,
    pub theme_style: i32,
    pub theme_colors: crate::pages::PageThemeColors,
    pub page_url: String,
    pub base_url: String,
    pub title: String,
    pub cursor: CursorKind,

    start_instant: Instant,
    next_font_id: u64,
    fonts: HashMap<u64, FontEntry>,
    images: HashMap<String, ImageState>,
    scaled_images: HashMap<(String, u32, u32), Sprite>,
    svg_cache: HashMap<(u64, u32, u32), Sprite>,
    text_width_cache: Vec<TextWidthSlot>,
    next_req_id: u64,
    active_image_reqs: HashMap<u64, String>,

    paint: Option<PaintBinding>,
    measure_text_ptr: *mut TextRenderer,

    pub pending_navigations: Vec<(String, bool)>,
    pub pending_history_ops: Vec<HistoryCommand>,
    pub pending_select_popup: Option<SelectPopupRequest>,
    pub pending_alerts: Vec<AlertRequest>,
    pub pending_scroll_to: Option<(i32, i32)>,
    pub pending_clipboard: Option<String>,
    pub console_logs: Vec<ConsoleEntry>,
    pub dirty_relayout: bool,
    pub dirty_repaint: bool,
    pub content_gen: u64,
    pub next_dialog_reply: Option<Option<String>>,
}

impl HostState {
    pub fn new(
        tab_id: u64,
        storage: Arc<Mutex<BrowserStorage>>,
        fetch_pool: Option<Arc<FetchPool>>,
        dark_mode: bool,
        is_win98: bool,
    ) -> Self {
        Self::new_styled(
            tab_id,
            storage,
            fetch_pool,
            dark_mode,
            if is_win98 {
                SPACE_THEME_WIN98
            } else {
                SPACE_THEME_SPUI4
            },
        )
    }

    pub fn new_styled(
        tab_id: u64,
        storage: Arc<Mutex<BrowserStorage>>,
        fetch_pool: Option<Arc<FetchPool>>,
        dark_mode: bool,
        theme_style: i32,
    ) -> Self {
        Self {
            tab_id,
            nav_gen: 0,
            storage,
            fetch_pool,
            dark_mode,
            is_win98: theme_style == SPACE_THEME_WIN98,
            theme_style,
            theme_colors: crate::pages::PageThemeColors::from_legacy(dark_mode, theme_style),
            page_url: String::from("about:blank"),
            base_url: String::from("about:blank"),
            title: String::new(),
            cursor: CursorKind::Default,
            start_instant: Instant::now(),
            next_font_id: 1,
            fonts: HashMap::new(),
            images: HashMap::new(),
            scaled_images: HashMap::new(),
            svg_cache: HashMap::new(),
            text_width_cache: vec![TextWidthSlot::default(); TEXT_WIDTH_CACHE_LEN],
            next_req_id: 1,
            active_image_reqs: HashMap::new(),
            paint: None,
            measure_text_ptr: core::ptr::null_mut(),
            pending_navigations: Vec::new(),
            pending_history_ops: Vec::new(),
            pending_select_popup: None,
            pending_alerts: Vec::new(),
            pending_scroll_to: None,
            pending_clipboard: None,
            console_logs: Vec::new(),
            dirty_relayout: false,
            dirty_repaint: false,
            content_gen: 1,
            next_dialog_reply: None,
        }
    }

    fn alloc_c_bytes(bytes: &[u8]) -> *mut c_char {
        unsafe {
            let ptr = libc::malloc(bytes.len() + 1) as *mut u8;
            if ptr.is_null() {
                return core::ptr::null_mut();
            }
            if !bytes.is_empty() {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            }
            *ptr.add(bytes.len()) = 0;
            ptr as *mut c_char
        }
    }

    fn alloc_c_str(s: &str) -> *mut c_char {
        Self::alloc_c_bytes(s.as_bytes())
    }

    fn effective_origin(&self) -> String {
        let origin = origin_for_url(&self.page_url);
        if origin.is_empty() {
            String::from("local://page")
        } else {
            origin
        }
    }

    fn with_text<R>(&mut self, text: Option<&mut TextRenderer>, f: impl FnOnce() -> R) -> R {
        let prev = self.measure_text_ptr;
        self.measure_text_ptr = match text {
            Some(t) => t as *mut TextRenderer,
            None => core::ptr::null_mut(),
        };
        let out = f();
        self.measure_text_ptr = prev;
        out
    }

    fn cached_scaled_sprite(&mut self, key: &str, w: u32, h: u32) -> Option<&Sprite> {
        enum Kind {
            RasterExact,
            RasterScale,
            Svg { tw: u32, th: u32 },
        }
        let kind = match self.images.get(key) {
            Some(ImageState::Ready(s)) => {
                if w == 0 || h == 0 || (s.width == w && s.height == h) {
                    Kind::RasterExact
                } else {
                    Kind::RasterScale
                }
            }
            Some(ImageState::ReadySvg {
                natural_w,
                natural_h,
                ..
            }) => {
                let tw = if w == 0 { *natural_w } else { w }.clamp(1, 2048);
                let th = if h == 0 { *natural_h } else { h }.clamp(1, 2048);
                Kind::Svg { tw, th }
            }
            _ => return None,
        };
        match kind {
            Kind::RasterExact => match self.images.get(key) {
                Some(ImageState::Ready(s)) => Some(s),
                _ => None,
            },
            Kind::RasterScale => {
                let cache_key = (key.to_string(), w, h);
                if !self.scaled_images.contains_key(&cache_key) {
                    if self.scaled_images.len() >= 96 {
                        self.scaled_images.clear();
                    }
                    let scaled = match self.images.get(key) {
                        Some(ImageState::Ready(s)) => s.scale_bilinear(w, h),
                        _ => return None,
                    };
                    self.scaled_images.insert(cache_key.clone(), scaled);
                }
                self.scaled_images.get(&cache_key)
            }
            Kind::Svg { tw, th } => {
                let cache_key = (key.to_string(), tw, th);
                if !self.scaled_images.contains_key(&cache_key) {
                    if self.scaled_images.len() >= 96 {
                        self.scaled_images.clear();
                    }
                    let rendered = match self.images.get(key) {
                        Some(ImageState::ReadySvg { raw, .. }) => render_svg_sprite(raw, tw, th)?,
                        _ => return None,
                    };
                    self.scaled_images.insert(cache_key.clone(), rendered);
                }
                self.scaled_images.get(&cache_key)
            }
        }
    }

    fn measure_string(&mut self, text: &str, font: FontEntry) -> i32 {
        let bytes = text.as_bytes();
        let has_renderer = !self.measure_text_ptr.is_null();
        let face_id = face_to_id(font.face);
        if bytes.len() <= 32 {
            let h = fnv1a_64(bytes)
                ^ ((font.size_px as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15))
                ^ ((face_id as u64) << 56)
                ^ ((u64::from(has_renderer)) << 59);
            let idx = (h as usize) & TEXT_WIDTH_CACHE_MASK;
            let slot = &self.text_width_cache[idx];
            if slot.len as usize == bytes.len()
                && slot.hash == h
                && slot.face_id == face_id
                && slot.has_renderer == has_renderer
                && slot.size_px == font.size_px
                && &slot.sample[..bytes.len()] == bytes
            {
                return slot.width;
            }
            let width = self.measure_string_uncached(text, font);
            let slot = &mut self.text_width_cache[idx];
            slot.hash = h;
            slot.face_id = face_id;
            slot.has_renderer = has_renderer;
            slot.size_px = font.size_px;
            slot.len = bytes.len() as u16;
            slot.width = width;
            slot.sample[..bytes.len()].copy_from_slice(bytes);
            return width;
        }
        self.measure_string_uncached(text, font)
    }

    fn measure_string_uncached(&mut self, text: &str, font: FontEntry) -> i32 {
        if !self.measure_text_ptr.is_null() {
            let tr = unsafe { &mut *self.measure_text_ptr };
            tr.measure(text, font.size_px as f32, font.face).ceil() as i32
        } else {
            let mut acc = 0.0f32;
            for ch in text.chars() {
                let w = if ch.is_ascii() {
                    if font.face == Face::Mono {
                        0.60
                    } else if ch == 'i' || ch == 'l' || ch == '!' || ch == '.' {
                        0.32
                    } else {
                        0.55
                    }
                } else {
                    1.0
                };
                acc += font.size_px as f32 * w;
            }
            acc.ceil() as i32
        }
    }
}

unsafe fn host_mut<'a>(ud: *mut c_void) -> &'a mut HostState { unsafe {
    &mut *(ud as *mut HostState)
}}

unsafe fn read_c_str(ptr: *const c_char) -> String { unsafe {
    if ptr.is_null() {
        return String::new();
    }
    CStr::from_ptr(ptr).to_string_lossy().into_owned()
}}

fn read_radii8(ptr: *const c_int) -> [i32; 8] {
    if ptr.is_null() {
        return [0; 8];
    }
    let slice = unsafe { core::slice::from_raw_parts(ptr, 8) };
    let mut out = [0i32; 8];
    out.copy_from_slice(slice);
    out
}

fn max_radius(radii: &[i32; 8]) -> i32 {
    radii.iter().copied().max().unwrap_or(0).max(0)
}

fn point_inside_radii(px: f32, py: f32, x0: f32, y0: f32, w: f32, h: f32, r: &[i32; 8]) -> bool {
    let lx = px - x0;
    let ly = py - y0;
    if lx < 0.0 || ly < 0.0 || lx >= w || ly >= h {
        return false;
    }
    let check_corner = |dx: f32, dy: f32, rx: i32, ry: i32| -> bool {
        if rx <= 0 || ry <= 0 {
            return true;
        }
        let fx = dx / (rx as f32);
        let fy = dy / (ry as f32);
        fx * fx + fy * fy <= 1.0
    };
    if (lx as i32) < r[0] && (ly as i32) < r[1] {
        return check_corner(r[0] as f32 - lx, r[1] as f32 - ly, r[0], r[1]);
    }
    if lx > w - r[2] as f32 && (ly as i32) < r[3] {
        return check_corner(lx - (w - r[2] as f32), r[3] as f32 - ly, r[2], r[3]);
    }
    if lx > w - r[4] as f32 && ly > h - r[5] as f32 {
        return check_corner(lx - (w - r[4] as f32), ly - (h - r[5] as f32), r[4], r[5]);
    }
    if (lx as i32) < r[6] && ly > h - r[7] as f32 {
        return check_corner(r[6] as f32 - lx, ly - (h - r[7] as f32), r[6], r[7]);
    }
    true
}

fn interpolate_stops(colors: &[u32], stops: &[f32], t_raw: f32) -> (u32, u8) {
    if colors.is_empty() {
        return (0, 0);
    }
    if colors.len() == 1 || stops.len() != colors.len() {
        let c = colors[0];
        return (c & 0x00FF_FFFF, ((c >> 24) & 0xFF) as u8);
    }
    let t = t_raw.clamp(0.0, 1.0);
    if t <= stops[0] {
        let c = colors[0];
        return (c & 0x00FF_FFFF, ((c >> 24) & 0xFF) as u8);
    }
    for i in 0..colors.len() - 1 {
        let s0 = stops[i];
        let s1 = stops[i + 1];
        if t <= s1 || i == colors.len() - 2 {
            let span = (s1 - s0).max(1e-6);
            let k = ((t - s0) / span).clamp(0.0, 1.0);
            let c0 = colors[i];
            let c1 = colors[i + 1];
            let lerp = |shift: u32| -> u32 {
                let a = ((c0 >> shift) & 0xFF) as f32;
                let b = ((c1 >> shift) & 0xFF) as f32;
                (a + (b - a) * k).round().clamp(0.0, 255.0) as u32
            };
            let a = lerp(24) as u8;
            let rgb = (lerp(16) << 16) | (lerp(8) << 8) | lerp(0);
            return (rgb, a);
        }
    }
    let last = *colors.last().unwrap();
    (last & 0x00FF_FFFF, ((last >> 24) & 0xFF) as u8)
}

unsafe extern "C" fn cb_create_font(
    ud: *mut c_void,
    family: *const c_char,
    size_px: c_int,
    weight: c_int,
    _italic: c_int,
    _decoration: c_int,
    out_height: *mut c_int,
    out_ascent: *mut c_int,
    out_descent: *mut c_int,
    out_x_height: *mut c_int,
) -> u64 { unsafe {
    let host = host_mut(ud);
    let fam = read_c_str(family).to_ascii_lowercase();
    let sz = size_px.max(6);
    let is_bold = weight >= 600;
    let is_italic = _italic != 0;
    let is_mono = fam.contains("mono")
        || fam.contains("courier")
        || fam.contains("consolas")
        || fam.contains("menlo")
        || fam.contains("code");
    let is_serif = !is_mono
        && !fam.contains("sans-serif")
        && (fam.contains("serif")
            || fam.contains("georgia")
            || fam.contains("times")
            || fam.contains("songti")
            || fam.contains("mincho"));
    let face = if is_mono {
        Face::Mono
    } else if is_serif {
        match (is_bold, is_italic) {
            (true, true) => Face::SerifBoldItalic,
            (true, false) => Face::SerifBold,
            (false, true) => Face::SerifItalic,
            (false, false) => Face::Serif,
        }
    } else {
        match (is_bold, is_italic) {
            (true, true) => Face::BoldItalic,
            (true, false) => Face::Bold,
            (false, true) => Face::Italic,
            (false, false) => Face::Ui,
        }
    };
    let ascent = ((sz as f32) * 0.80).round().max(4.0) as i32;
    let descent = ((sz as f32) * 0.24).round().max(2.0) as i32;
    let height = ascent + descent;
    let x_height = ((sz as f32) * 0.54).round().max(3.0) as i32;

    if !out_height.is_null() {
        *out_height = height;
    }
    if !out_ascent.is_null() {
        *out_ascent = ascent;
    }
    if !out_descent.is_null() {
        *out_descent = descent;
    }
    if !out_x_height.is_null() {
        *out_x_height = x_height;
    }

    let id = host.next_font_id;
    host.next_font_id += 1;
    host.fonts.insert(
        id,
        FontEntry {
            face,
            size_px: sz,
            ascent,
            height,
        },
    );
    id
}}

unsafe extern "C" fn cb_delete_font(ud: *mut c_void, font_handle: u64) { unsafe {
    let host = host_mut(ud);
    host.fonts.remove(&font_handle);
}}

unsafe extern "C" fn cb_text_width(ud: *mut c_void, text: *const c_char, font_handle: u64) -> i32 { unsafe {
    if text.is_null() {
        return 0;
    }
    let host = host_mut(ud);
    let cstr = CStr::from_ptr(text);
    if cstr.to_bytes().is_empty() {
        return 0;
    }
    let entry = host.fonts.get(&font_handle).copied().unwrap_or(FontEntry {
        face: Face::Ui,
        size_px: 16,
        ascent: 13,
        height: 17,
    });
    match cstr.to_str() {
        Ok(s) => host.measure_string(s, entry),
        Err(_) => {
            let owned = cstr.to_string_lossy();
            host.measure_string(&owned, entry)
        }
    }
}}

unsafe extern "C" fn cb_draw_text(
    ud: *mut c_void,
    text: *const c_char,
    font_handle: u64,
    argb: u32,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    decoration: c_int,
) { unsafe {
    let host = host_mut(ud);
    let alpha = ((argb >> 24) & 0xFF) as u8;
    if alpha == 0 {
        return;
    }
    let entry = host.fonts.get(&font_handle).copied().unwrap_or(FontEntry {
        face: Face::Ui,
        size_px: 16,
        ascent: 13,
        height: 17,
    });
    let s = read_c_str(text);
    if s.is_empty() {
        return;
    }
    let Some(paint) = host.paint.as_ref() else {
        return;
    };
    if paint.canvas.is_null() || paint.text.is_null() {
        return;
    }
    let dx = paint.origin_x + x;
    let dy = paint.origin_y + y;
    let baseline = dy as f32 + entry.ascent as f32;
    let rgb = argb & 0x00FF_FFFF;
    let clip = *paint.clip_stack.last().unwrap();
    let line_h = h.max(entry.height);
    if dy + line_h + 6 <= clip.y || dy - 6 >= clip.bottom() {
        return;
    }
    let canvas = &mut *paint.canvas;
    let tr = &mut *paint.text;

    canvas.with_clip(clip, |c| {
        let drawn_w = tr.draw(c, &s, dx as f32, baseline, entry.size_px as f32, rgb, entry.face);
        let line_w = (w.max(drawn_w.ceil() as i32)).max(1);
        if (decoration & TEXT_DECORATION_UNDERLINE) != 0 {
            let uy = (dy + entry.ascent + 2).min(dy + h.max(entry.height) - 1);
            c.fill_u8(Rect::new(dx, uy, line_w, 1), rgb, alpha);
        }
        if (decoration & TEXT_DECORATION_LINE_THROUGH) != 0 {
            let ly = dy + (entry.height.max(h) / 2);
            c.fill_u8(Rect::new(dx, ly, line_w, 1), rgb, alpha);
        }
        if (decoration & TEXT_DECORATION_OVERLINE) != 0 {
            c.fill_u8(Rect::new(dx, dy + 1, line_w, 1), rgb, alpha);
        }
    });
}}

unsafe extern "C" fn cb_fill_rect(
    ud: *mut c_void,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    argb: u32,
    radii8: *const c_int,
) { unsafe {
    let host = host_mut(ud);
    let alpha = ((argb >> 24) & 0xFF) as u8;
    if alpha == 0 || w <= 0 || h <= 0 {
        return;
    }
    let Some(paint) = host.paint.as_ref() else {
        return;
    };
    if paint.canvas.is_null() {
        return;
    }
    let r = Rect::new(paint.origin_x + x, paint.origin_y + y, w, h);
    let clip = *paint.clip_stack.last().unwrap();
    if r.intersect(clip).is_empty() {
        return;
    }
    let radii = read_radii8(radii8);
    let max_r = max_radius(&radii);
    let rgb = argb & 0x00FF_FFFF;
    let canvas = &mut *paint.canvas;
    canvas.with_clip(clip, |c| {
        if max_r > 0 {
            c.rounded_rect(r, max_r, rgb, alpha as f32 / 255.0);
        } else if alpha == 255 {
            c.fill(r, rgb);
        } else {
            c.fill_u8(r, rgb, alpha);
        }
    });
}}

unsafe extern "C" fn cb_draw_linear_gradient(
    ud: *mut c_void,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    colors: *const u32,
    stops: *const f32,
    stop_count: c_int,
    radii8: *const c_int,
) { unsafe {
    let host = host_mut(ud);
    if w <= 0 || h <= 0 || colors.is_null() || stops.is_null() || stop_count <= 0 {
        return;
    }
    let Some(paint) = host.paint.as_ref() else {
        return;
    };
    if paint.canvas.is_null() {
        return;
    }
    let colors = core::slice::from_raw_parts(colors, stop_count as usize);
    let stops = core::slice::from_raw_parts(stops, stop_count as usize);
    let radii = read_radii8(radii8);
    let has_radii = max_radius(&radii) > 0;
    let ox = paint.origin_x;
    let oy = paint.origin_y;
    let rect = Rect::new(ox + x, oy + y, w, h);
    let clip = *paint.clip_stack.last().unwrap();
    let canvas = &mut *paint.canvas;
    let vis = rect.intersect(clip).intersect(canvas.bounds());
    if vis.is_empty() {
        return;
    }
    let mut lut = [(0u32, 0u8); 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        *slot = interpolate_stops(colors, stops, (i as f32) / 255.0);
    }
    let dx = x1 - x0;
    let dy = y1 - y0;
    let denom = dx * dx + dy * dy;
    let inv_denom = if denom <= 1e-6 { 0.0 } else { 1.0 / denom };
    let dt_x = dx * inv_denom;
    let tile_repeat = (dx.abs() < 0.5 && dy.abs() > 1.0 && dy.abs() < (h as f32) * 0.6)
        || (dy.abs() < 0.5 && dx.abs() > 1.0 && dx.abs() < (w as f32) * 0.6);
    let top_band = y + radii[1].max(radii[3]);
    let bot_band = y + h - radii[5].max(radii[7]);
    let cw = canvas.width;
    let is_argb = canvas.argb;
    let fb = canvas.pixels_mut();
    let fx = x as f32;
    let fy = y as f32;
    let fw = w as f32;
    let fh = h as f32;
    let x_start_l = (vis.x - ox) as f32;

    for py in vis.y..vis.bottom() {
        let ly_i = py - oy;
        let ly = ly_i as f32;
        let row_needs_radii = has_radii && (ly_i < top_band || ly_i >= bot_band);
        let row_off = (py as usize) * cw;
        let mut t = ((x_start_l - x0) * dx + (ly - y0) * dy) * inv_denom;
        for px in vis.x..vis.right() {
            if row_needs_radii
                && !point_inside_radii((px - ox) as f32, ly, fx, fy, fw, fh, &radii)
            {
                t += dt_x;
                continue;
            }
            let t_eff = if tile_repeat {
                t.rem_euclid(1.0)
            } else {
                t.clamp(0.0, 1.0)
            };
            let idx = (t_eff * 255.0 + 0.5) as usize;
            let (rgb, a) = lut[idx.min(255)];
            if a == 255 {
                fb[row_off + (px as usize)] = if is_argb { 0xff00_0000 | rgb } else { rgb };
            } else if a > 0 {
                let slot = &mut fb[row_off + (px as usize)];
                *slot = if is_argb {
                    src_over_u8(*slot, rgb, a)
                } else {
                    blend_u8(*slot, rgb, a)
                };
            }
            t += dt_x;
        }
    }
    canvas.mark_dirty(vis);
}}

unsafe extern "C" fn cb_draw_radial_gradient(
    ud: *mut c_void,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    colors: *const u32,
    stops: *const f32,
    stop_count: c_int,
    radii8: *const c_int,
) { unsafe {
    let host = host_mut(ud);
    if w <= 0 || h <= 0 || colors.is_null() || stops.is_null() || stop_count <= 0 {
        return;
    }
    let Some(paint) = host.paint.as_ref() else {
        return;
    };
    if paint.canvas.is_null() {
        return;
    }
    let colors = core::slice::from_raw_parts(colors, stop_count as usize);
    let stops = core::slice::from_raw_parts(stops, stop_count as usize);
    let radii = read_radii8(radii8);
    let has_radii = max_radius(&radii) > 0;
    let ox = paint.origin_x;
    let oy = paint.origin_y;
    let rect = Rect::new(ox + x, oy + y, w, h);
    let clip = *paint.clip_stack.last().unwrap();
    let canvas = &mut *paint.canvas;
    let vis = rect.intersect(clip).intersect(canvas.bounds());
    if vis.is_empty() {
        return;
    }
    let mut lut = [(0u32, 0u8); 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        *slot = interpolate_stops(colors, stops, (i as f32) / 255.0);
    }
    let inv_rx = 1.0 / rx.max(1.0);
    let inv_ry = 1.0 / ry.max(1.0);
    let top_band = y + radii[1].max(radii[3]);
    let bot_band = y + h - radii[5].max(radii[7]);
    let cw = canvas.width;
    let is_argb = canvas.argb;
    let fb = canvas.pixels_mut();
    let fx = x as f32;
    let fy = y as f32;
    let fw = w as f32;
    let fh = h as f32;
    let nx_start = ((vis.x - ox) as f32 - cx) * inv_rx;

    for py in vis.y..vis.bottom() {
        let ly_i = py - oy;
        let ly = ly_i as f32;
        let ny = (ly - cy) * inv_ry;
        let ny_sq = ny * ny;
        let row_needs_radii = has_radii && (ly_i < top_band || ly_i >= bot_band);
        let row_off = (py as usize) * cw;
        let mut nx = nx_start;
        for px in vis.x..vis.right() {
            if row_needs_radii
                && !point_inside_radii((px - ox) as f32, ly, fx, fy, fw, fh, &radii)
            {
                nx += inv_rx;
                continue;
            }
            let d2 = nx * nx + ny_sq;
            let idx = if d2 >= 1.0 {
                255usize
            } else {
                (d2.sqrt() * 255.0 + 0.5) as usize
            };
            let (rgb, a) = lut[idx.min(255)];
            if a == 255 {
                fb[row_off + (px as usize)] = if is_argb { 0xff00_0000 | rgb } else { rgb };
            } else if a > 0 {
                let slot = &mut fb[row_off + (px as usize)];
                *slot = if is_argb {
                    src_over_u8(*slot, rgb, a)
                } else {
                    blend_u8(*slot, rgb, a)
                };
            }
            nx += inv_rx;
        }
    }
    canvas.mark_dirty(vis);
}}

fn draw_border_line(
    c: &mut Canvas,
    rect: Rect,
    side: SpaceBorderSide,
    horizontal: bool,
) {
    if side.style == SPACE_BORDER_NONE || side.width <= 0 {
        return;
    }
    let alpha = ((side.color >> 24) & 0xFF) as u8;
    if alpha == 0 {
        return;
    }
    let rgb = side.color & 0x00FF_FFFF;
    match side.style {
        SPACE_BORDER_DASHED => {
            let step = (side.width * 4).max(6);
            let dash = (side.width * 2).max(3);
            if horizontal {
                let mut x = rect.x;
                while x < rect.right() {
                    let dw = dash.min(rect.right() - x);
                    c.fill_u8(Rect::new(x, rect.y, dw, rect.h), rgb, alpha);
                    x += step;
                }
            } else {
                let mut y = rect.y;
                while y < rect.bottom() {
                    let dh = dash.min(rect.bottom() - y);
                    c.fill_u8(Rect::new(rect.x, y, rect.w, dh), rgb, alpha);
                    y += step;
                }
            }
        }
        SPACE_BORDER_DOTTED => {
            let dot = side.width.max(1);
            let step = dot * 2;
            if horizontal {
                let mut x = rect.x;
                while x < rect.right() {
                    let dw = dot.min(rect.right() - x);
                    c.fill_u8(Rect::new(x, rect.y, dw, rect.h), rgb, alpha);
                    x += step;
                }
            } else {
                let mut y = rect.y;
                while y < rect.bottom() {
                    let dh = dot.min(rect.bottom() - y);
                    c.fill_u8(Rect::new(rect.x, y, rect.w, dh), rgb, alpha);
                    y += step;
                }
            }
        }
        SPACE_BORDER_DOUBLE if side.width >= 3 => {
            let bar = (side.width / 3).max(1);
            if horizontal {
                c.fill_u8(Rect::new(rect.x, rect.y, rect.w, bar), rgb, alpha);
                c.fill_u8(Rect::new(rect.x, rect.bottom() - bar, rect.w, bar), rgb, alpha);
            } else {
                c.fill_u8(Rect::new(rect.x, rect.y, bar, rect.h), rgb, alpha);
                c.fill_u8(Rect::new(rect.right() - bar, rect.y, bar, rect.h), rgb, alpha);
            }
        }
        _ => {
            c.fill_u8(rect, rgb, alpha);
        }
    }
}

unsafe extern "C" fn cb_draw_borders(ud: *mut c_void, borders_ptr: *const SpaceBorders) { unsafe {
    let host = host_mut(ud);
    if borders_ptr.is_null() {
        return;
    }
    let b = *borders_ptr;
    if b.w <= 0 || b.h <= 0 {
        return;
    }
    let Some(paint) = host.paint.as_ref() else {
        return;
    };
    if paint.canvas.is_null() {
        return;
    }
    let rect = Rect::new(paint.origin_x + b.x, paint.origin_y + b.y, b.w, b.h);
    let clip = *paint.clip_stack.last().unwrap();
    if rect.intersect(clip).is_empty() {
        return;
    }
    let max_r = [
        b.radius_tl_x,
        b.radius_tl_y,
        b.radius_tr_x,
        b.radius_tr_y,
        b.radius_br_x,
        b.radius_br_y,
        b.radius_bl_x,
        b.radius_bl_y,
    ]
    .into_iter()
    .max()
    .unwrap_or(0)
    .max(0);
    let canvas = &mut *paint.canvas;
    canvas.with_clip(clip, |c| {
        let same_solid = max_r > 0
            && b.top.style == SPACE_BORDER_SOLID
            && b.top.width > 0
            && b.top.width == b.right.width
            && b.top.width == b.bottom.width
            && b.top.width == b.left.width
            && b.top.color == b.right.color
            && b.top.color == b.bottom.color
            && b.top.color == b.left.color;
        if same_solid {
            let alpha = ((b.top.color >> 24) & 0xFF) as f32 / 255.0;
            if alpha > 0.0 {
                c.rounded_border(rect, max_r, b.top.color & 0x00FF_FFFF, alpha, b.top.width);
            }
            return;
        }
        if b.top.width > 0 {
            draw_border_line(
                c,
                Rect::new(rect.x, rect.y, rect.w, b.top.width.min(rect.h)),
                b.top,
                true,
            );
        }
        if b.bottom.width > 0 {
            let bh = b.bottom.width.min(rect.h);
            draw_border_line(
                c,
                Rect::new(rect.x, rect.bottom() - bh, rect.w, bh),
                b.bottom,
                true,
            );
        }
        if b.left.width > 0 {
            draw_border_line(
                c,
                Rect::new(rect.x, rect.y, b.left.width.min(rect.w), rect.h),
                b.left,
                false,
            );
        }
        if b.right.width > 0 {
            let rw = b.right.width.min(rect.w);
            draw_border_line(
                c,
                Rect::new(rect.right() - rw, rect.y, rw, rect.h),
                b.right,
                false,
            );
        }
    });
}}

unsafe extern "C" fn cb_draw_list_marker(
    ud: *mut c_void,
    marker_type: c_int,
    argb: u32,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    index: c_int,
) { unsafe {
    let host = host_mut(ud);
    let alpha = ((argb >> 24) & 0xFF) as u8;
    if alpha == 0 {
        return;
    }
    let Some(paint) = host.paint.as_ref() else {
        return;
    };
    if paint.canvas.is_null() {
        return;
    }
    let dx = paint.origin_x + x;
    let dy = paint.origin_y + y;
    let rgb = argb & 0x00FF_FFFF;
    let af = alpha as f32 / 255.0;
    let clip = *paint.clip_stack.last().unwrap();
    let canvas = &mut *paint.canvas;
    let tr = if paint.text.is_null() {
        None
    } else {
        Some(&mut *paint.text)
    };
    canvas.with_clip(clip, |c| {
        let cx = dx as f32 + w.max(6) as f32 * 0.5;
        let cy = dy as f32 + h.max(6) as f32 * 0.5;
        let r = (w.min(h).max(4) as f32 * 0.42).clamp(2.0, 5.0);
        match marker_type {
            0 => {}
            1 => c.ring(cx, cy, r, 1.2, rgb, af),
            2 => c.circle(cx, cy, r, rgb, af),
            3 => {
                let sz = (r * 2.0).round().max(3.0) as i32;
                c.fill_u8(
                    Rect::new((cx - sz as f32 * 0.5) as i32, (cy - sz as f32 * 0.5) as i32, sz, sz),
                    rgb,
                    alpha,
                );
            }
            _ => {
                if let Some(tr) = tr {
                    let label = format!("{index}.");
                    tr.draw_right(c, &label, (dx + w) as f32, (dy + h - 3) as f32, 13.0, rgb, Face::Ui);
                }
            }
        }
    });
}}

unsafe extern "C" fn cb_set_clip(
    ud: *mut c_void,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    _radii8: *const c_int,
) { unsafe {
    let host = host_mut(ud);
    if let Some(paint) = host.paint.as_mut() {
        let top = *paint.clip_stack.last().unwrap();
        let r = Rect::new(paint.origin_x + x, paint.origin_y + y, w.max(0), h.max(0));
        paint.clip_stack.push(top.intersect(r));
    }
}}

unsafe extern "C" fn cb_del_clip(ud: *mut c_void) { unsafe {
    let host = host_mut(ud);
    if let Some(paint) = host.paint.as_mut() {
        if paint.clip_stack.len() > 1 {
            paint.clip_stack.pop();
        }
    }
}}

unsafe extern "C" fn cb_draw_rgba_blit(
    ud: *mut c_void,
    pixels_argb: *const u32,
    src_w: c_int,
    src_h: c_int,
    dst_x: c_int,
    dst_y: c_int,
    dst_w: c_int,
    dst_h: c_int,
) { unsafe {
    let host = host_mut(ud);
    if pixels_argb.is_null() || src_w <= 0 || src_h <= 0 || dst_w <= 0 || dst_h <= 0 {
        return;
    }
    let Some(paint) = host.paint.as_ref() else {
        return;
    };
    if paint.canvas.is_null() {
        return;
    }
    let dx = paint.origin_x + dst_x;
    let dy = paint.origin_y + dst_y;
    let clip = *paint.clip_stack.last().unwrap();
    let dst_rect = Rect::new(dx, dy, dst_w, dst_h);
    let vis = dst_rect.intersect(clip);
    if vis.is_empty() {
        return;
    }
    let buf = core::slice::from_raw_parts(pixels_argb, (src_w as usize) * (src_h as usize));
    let canvas = &mut *paint.canvas;
    canvas.with_clip(clip, |c| {
        if src_w == dst_w && src_h == dst_h {
            let sw = src_w as usize;
            let cw = c.width as i32;
            let ch = c.height as i32;
            let x0 = vis.x.max(0);
            let y0 = vis.y.max(0);
            let x1 = vis.right().min(cw);
            let y1 = vis.bottom().min(ch);
            let is_argb = c.argb;
            let fb = c.pixels_mut();
            for py in y0..y1 {
                let sy = (py - dy) as usize;
                let row_off = (py as usize) * (cw as usize);
                for px in x0..x1 {
                    let sx = (px - dx) as usize;
                    let argb = buf[sy * sw + sx];
                    let a = ((argb >> 24) & 0xFF) as u8;
                    if a == 255 {
                        let rgb = argb & 0x00FF_FFFF;
                        fb[row_off + (px as usize)] = if is_argb { 0xff00_0000 | rgb } else { rgb };
                    } else if a > 0 {
                        let dst = fb[row_off + (px as usize)];
                        let rgb = argb & 0x00FF_FFFF;
                        fb[row_off + (px as usize)] = if is_argb {
                            src_over_u8(dst, rgb, a)
                        } else {
                            blend_u8(dst, rgb, a)
                        };
                    }
                }
            }
            c.mark_dirty(vis);
        } else {
            let mut rgba = Vec::with_capacity(buf.len() * 4);
            for &px in buf {
                rgba.push(((px >> 16) & 0xFF) as u8);
                rgba.push(((px >> 8) & 0xFF) as u8);
                rgba.push((px & 0xFF) as u8);
                rgba.push(((px >> 24) & 0xFF) as u8);
            }
            let sprite = Sprite::from_rgba_straight(src_w as u32, src_h as u32, &rgba)
                .scale_bilinear(dst_w as u32, dst_h as u32);
            c.blit_sprite(dx, dy, &sprite);
        }
    });
}}

unsafe extern "C" fn cb_load_image(
    ud: *mut c_void,
    src: *const c_char,
    baseurl: *const c_char,
    redraw_on_ready: c_int,
) { unsafe {
    let host = host_mut(ud);
    let src_s = read_c_str(src);
    if src_s.is_empty() {
        return;
    }
    let base_s = read_c_str(baseurl);
    let eff_base = if base_s.is_empty() {
        host.base_url.as_str()
    } else {
        base_s.as_str()
    };
    let resolved = resolve_url_ref(eff_base, &src_s);
    if host.images.contains_key(&resolved) {
        return;
    }

    if resolved.starts_with("data:")
        || resolved.starts_with("file://")
        || resolved.starts_with("space://")
    {
        let resp = crate::net::sync_fetch_themed(
            "GET",
            &resolved,
            &Default::default(),
            &[],
            Some(&host.storage),
            host.theme_colors,
        );
        if resp.status >= 200 && resp.status < 400 {
            if let Some(state) = decode_image_state(&resp.body, &resolved) {
                host.images.insert(resolved, state);
                host.content_gen = host.content_gen.wrapping_add(1);
                if redraw_on_ready != 0 {
                    host.dirty_relayout = true;
                    host.dirty_repaint = true;
                }
                return;
            }
        }
        host.images.insert(resolved, ImageState::Failed);
        return;
    }

    match host.fetch_pool.clone() { Some(pool) => {
        host.images.insert(resolved.clone(), ImageState::Loading);
        let req_id = host.next_req_id;
        host.next_req_id += 1;
        host.active_image_reqs.insert(req_id, resolved.clone());
        pool.enqueue(AsyncFetchRequest {
            tab_id: host.tab_id,
            nav_gen: host.nav_gen,
            req_id,
            is_navigation: false,
            is_image: true,
            method: String::from("GET"),
            url: resolved,
            headers: Default::default(),
            body: Vec::new(),
        });
    } _ => {
        host.images.insert(resolved, ImageState::Failed);
    }}
}}

unsafe extern "C" fn cb_get_image_size(
    ud: *mut c_void,
    src: *const c_char,
    baseurl: *const c_char,
    out_w: *mut c_int,
    out_h: *mut c_int,
) { unsafe {
    let host = host_mut(ud);
    let src_s = read_c_str(src);
    let base_s = read_c_str(baseurl);
    let eff_base = if base_s.is_empty() {
        host.base_url.as_str()
    } else {
        base_s.as_str()
    };
    let resolved = resolve_url_ref(eff_base, &src_s);
    if !host.images.contains_key(&resolved) && !src_s.is_empty() {
        cb_load_image(ud, src, baseurl, 0);
    }
    let (w, h) = match host.images.get(&resolved) {
        Some(ImageState::Ready(s)) => (s.width as c_int, s.height as c_int),
        Some(ImageState::ReadySvg {
            natural_w,
            natural_h,
            ..
        }) => (*natural_w as c_int, *natural_h as c_int),
        _ => (0, 0),
    };
    if !out_w.is_null() {
        *out_w = w;
    }
    if !out_h.is_null() {
        *out_h = h;
    }
}}

unsafe extern "C" fn cb_draw_image(
    ud: *mut c_void,
    src: *const c_char,
    baseurl: *const c_char,
    clip_x: c_int,
    clip_y: c_int,
    clip_w: c_int,
    clip_h: c_int,
    orig_x: c_int,
    orig_y: c_int,
    orig_w: c_int,
    orig_h: c_int,
    _pos_x: c_int,
    _pos_y: c_int,
    _pos_w: c_int,
    _pos_h: c_int,
    repeat_mode: c_int,
    opacity: f32,
) { unsafe {
    let host = host_mut(ud);
    let src_s = read_c_str(src);
    let opacity_u8 = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    if src_s.is_empty() || orig_w <= 0 || orig_h <= 0 || clip_w <= 0 || clip_h <= 0 || opacity_u8 == 0 {
        return;
    }
    let base_s = read_c_str(baseurl);
    let eff_base = if base_s.is_empty() {
        host.base_url.as_str()
    } else {
        base_s.as_str()
    };
    let resolved = resolve_url_ref(eff_base, &src_s);
    let Some(paint) = host.paint.as_ref() else {
        return;
    };
    if paint.canvas.is_null() {
        return;
    }
    let canvas_ptr = paint.canvas;
    let ox = paint.origin_x;
    let oy = paint.origin_y;
    let top_clip = *paint.clip_stack.last().unwrap();
    let img_clip = top_clip.intersect(Rect::new(ox + clip_x, oy + clip_y, clip_w, clip_h));
    if img_clip.is_empty() {
        return;
    }

    let Some(sprite) = host.cached_scaled_sprite(&resolved, orig_w as u32, orig_h as u32) else {
        return;
    };
    let tile_w = sprite.width.max(1) as i32;
    let tile_h = sprite.height.max(1) as i32;
    let canvas = &mut *canvas_ptr;
    canvas.with_clip(img_clip, |c| {
        let dx0 = ox + orig_x;
        let dy0 = oy + orig_y;
        match repeat_mode {
            0 => {
                // repeat both axes
                let mut start_x = dx0;
                while start_x > img_clip.x {
                    start_x -= tile_w;
                }
                let mut start_y = dy0;
                while start_y > img_clip.y {
                    start_y -= tile_h;
                }
                let mut y = start_y;
                while y < img_clip.bottom() {
                    let mut x = start_x;
                    while x < img_clip.right() {
                        c.blit_sprite_opacity(x, y, sprite, opacity_u8);
                        x += tile_w;
                    }
                    y += tile_h;
                }
            }
            1 => {
                // repeat-x
                let mut start_x = dx0;
                while start_x > img_clip.x {
                    start_x -= tile_w;
                }
                let mut x = start_x;
                while x < img_clip.right() {
                    c.blit_sprite_opacity(x, dy0, sprite, opacity_u8);
                    x += tile_w;
                }
            }
            2 => {
                // repeat-y
                let mut start_y = dy0;
                while start_y > img_clip.y {
                    start_y -= tile_h;
                }
                let mut y = start_y;
                while y < img_clip.bottom() {
                    c.blit_sprite_opacity(dx0, y, sprite, opacity_u8);
                    y += tile_h;
                }
            }
            _ => c.blit_sprite_opacity(dx0, dy0, sprite, opacity_u8),
        }
    });
}}

unsafe extern "C" fn cb_fetch_sync(
    ud: *mut c_void,
    method: *const c_char,
    url: *const c_char,
    headers_json: *const c_char,
    body: *const c_char,
    body_len: c_int,
    out_status: *mut c_int,
    out_body: *mut *mut c_char,
    out_len: *mut c_int,
    out_resolved_url: *mut *mut c_char,
    out_headers_json: *mut *mut c_char,
) { unsafe {
    let host = host_mut(ud);
    let m = read_c_str(method);
    let u = read_c_str(url);
    let hj = read_c_str(headers_json);
    let hdrs = parse_headers_json(&hj);
    let req_body = if !body.is_null() && body_len > 0 {
        core::slice::from_raw_parts(body as *const u8, body_len as usize)
    } else {
        &[]
    };
    let fetch_kind = if !headers_json.is_null() {
        FetchKind::Api
    } else {
        FetchKind::Subresource
    };
    let resp = crate::net::sync_fetch_with_kind_themed(
        if m.is_empty() { "GET" } else { &m },
        &u,
        &hdrs,
        req_body,
        Some(&host.storage),
        host.theme_colors,
        fetch_kind,
    );
    if !out_status.is_null() {
        *out_status = resp.status as c_int;
    }
    if !out_body.is_null() {
        *out_body = HostState::alloc_c_bytes(&resp.body);
    }
    if !out_len.is_null() {
        *out_len = resp.body.len() as c_int;
    }
    if !out_resolved_url.is_null() {
        *out_resolved_url = HostState::alloc_c_str(&resp.final_url);
    }
    if !out_headers_json.is_null() {
        *out_headers_json = HostState::alloc_c_str(&serialize_headers_json(&resp.headers));
    }
}}

unsafe extern "C" fn cb_fetch_async(
    ud: *mut c_void,
    method: *const c_char,
    url: *const c_char,
    headers_json: *const c_char,
    body: *const c_char,
    body_len: c_int,
) -> u64 { unsafe {
    let host = host_mut(ud);
    let m = read_c_str(method);
    let u = read_c_str(url);
    let hj = read_c_str(headers_json);
    let hdrs = parse_headers_json(&hj);
    let req_body = if !body.is_null() && body_len > 0 {
        core::slice::from_raw_parts(body as *const u8, body_len as usize).to_vec()
    } else {
        Vec::new()
    };
    let req_id = host.next_req_id;
    host.next_req_id += 1;
    if let Some(pool) = host.fetch_pool.as_ref() {
        pool.enqueue(AsyncFetchRequest {
            tab_id: host.tab_id,
            nav_gen: host.nav_gen,
            req_id,
            is_navigation: false,
            is_image: false,
            method: if m.is_empty() { String::from("GET") } else { m },
            url: resolve_url_ref(&host.base_url, &u),
            headers: hdrs,
            body: req_body,
        });
    }
    req_id
}}

unsafe extern "C" fn cb_prefetch_urls(ud: *mut c_void, urls_nl: *const c_char) { unsafe {
    let host = host_mut(ud);
    let raw = read_c_str(urls_nl);
    if raw.is_empty() {
        return;
    }
    let urls: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    crate::net::prefetch_subresources_themed(
        &urls,
        Some(&host.storage),
        host.theme_colors,
    );
}}

unsafe extern "C" fn cb_free_host_buf(_ud: *mut c_void, ptr: *mut c_char) { unsafe {
    if !ptr.is_null() {
        libc::free(ptr as *mut c_void);
    }
}}

unsafe extern "C" fn cb_set_title(ud: *mut c_void, title: *const c_char) { unsafe {
    let host = host_mut(ud);
    host.title = read_c_str(title);
}}

unsafe extern "C" fn cb_set_base_url(ud: *mut c_void, base_url: *const c_char) { unsafe {
    let host = host_mut(ud);
    let b = read_c_str(base_url);
    if !b.is_empty() {
        host.base_url = b;
    }
}}

unsafe extern "C" fn cb_set_cursor(ud: *mut c_void, cursor: *const c_char) { unsafe {
    let host = host_mut(ud);
    let c = read_c_str(cursor);
    host.cursor = match c.as_str() {
        "pointer" => CursorKind::Pointer,
        "text" => CursorKind::Text,
        _ => CursorKind::Default,
    };
}}

unsafe extern "C" fn cb_on_navigate(ud: *mut c_void, url: *const c_char, replace: c_int) { unsafe {
    let host = host_mut(ud);
    let u = read_c_str(url);
    if !u.is_empty() {
        host.pending_navigations.push((u, replace != 0));
    }
}}

unsafe extern "C" fn cb_on_history_op(
    ud: *mut c_void,
    op: c_int,
    delta: c_int,
    url: *const c_char,
    title: *const c_char,
) { unsafe {
    let host = host_mut(ud);
    let u = read_c_str(url);
    let t = read_c_str(title);
    match op {
        1 => host.pending_history_ops.push(HistoryCommand::Push { url: u, title: t }),
        2 => host.pending_history_ops.push(HistoryCommand::Replace { url: u, title: t }),
        3 => host.pending_history_ops.push(HistoryCommand::Go(delta)),
        _ => {}
    }
}}

unsafe extern "C" fn cb_on_console(ud: *mut c_void, level: c_int, msg: *const c_char) { unsafe {
    let host = host_mut(ud);
    let message = read_c_str(msg);
    if host.console_logs.len() >= 256 {
        host.console_logs.remove(0);
    }
    host.console_logs.push(ConsoleEntry { level, message });
}}

unsafe extern "C" fn cb_on_alert(
    ud: *mut c_void,
    kind: c_int,
    msg: *const c_char,
    def: *const c_char,
    out_reply: *mut *mut c_char,
) { unsafe {
    let host = host_mut(ud);
    let message = read_c_str(msg);
    let default_value = read_c_str(def);
    if let Some(reply) = host.next_dialog_reply.take() {
        if !out_reply.is_null() {
            *out_reply = reply.map(|s| HostState::alloc_c_str(&s)).unwrap_or(core::ptr::null_mut());
        }
        host.pending_alerts.push(AlertRequest {
            kind,
            message,
            default_value,
        });
        return;
    }
    host.pending_alerts.push(AlertRequest {
        kind,
        message,
        default_value: default_value.clone(),
    });
    if !out_reply.is_null() {
        *out_reply = match kind {
            1 => HostState::alloc_c_str("true"),
            2 => HostState::alloc_c_str(&default_value),
            _ => core::ptr::null_mut(),
        };
    }
}}

unsafe extern "C" fn cb_on_select_popup(
    ud: *mut c_void,
    node_id: u64,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    items_tsv: *const c_char,
    selected_idx: c_int,
) { unsafe {
    let host = host_mut(ud);
    let raw = read_c_str(items_tsv);
    let items: Vec<String> = raw.split('\n').map(|s| s.to_string()).collect();
    if items.is_empty() {
        return;
    }
    let idx = (selected_idx.max(0) as usize).min(items.len() - 1);
    host.pending_select_popup = Some(SelectPopupRequest {
        node_id,
        viewport_rect: Rect::new(x, y, w.max(60), h.max(20)),
        items,
        selected_idx: idx,
    });
}}

unsafe extern "C" fn cb_on_dirty(ud: *mut c_void, relayout: c_int, repaint: c_int) { unsafe {
    let host = host_mut(ud);
    if relayout != 0 {
        host.dirty_relayout = true;
    }
    if repaint != 0 {
        host.dirty_repaint = true;
    }
    if relayout != 0 || repaint != 0 {
        host.content_gen = host.content_gen.wrapping_add(1);
    }
}}

unsafe extern "C" fn cb_storage_get(
    ud: *mut c_void,
    is_session: c_int,
    key: *const c_char,
) -> *mut c_char { unsafe {
    let host = host_mut(ud);
    let k = read_c_str(key);
    let origin = host.effective_origin();
    let val = host
        .storage
        .lock()
        .ok()
        .and_then(|s| s.kv_get(is_session != 0, &origin, &k));
    match val {
        Some(v) => HostState::alloc_c_str(&v),
        None => core::ptr::null_mut(),
    }
}}

unsafe extern "C" fn cb_storage_set(
    ud: *mut c_void,
    is_session: c_int,
    key: *const c_char,
    val: *const c_char,
) { unsafe {
    let host = host_mut(ud);
    let k = read_c_str(key);
    let v = read_c_str(val);
    let origin = host.effective_origin();
    if let Ok(mut s) = host.storage.lock() {
        s.kv_set(is_session != 0, &origin, &k, &v);
    }
}}

unsafe extern "C" fn cb_storage_remove(ud: *mut c_void, is_session: c_int, key: *const c_char) { unsafe {
    let host = host_mut(ud);
    let k = read_c_str(key);
    let origin = host.effective_origin();
    if let Ok(mut s) = host.storage.lock() {
        s.kv_remove(is_session != 0, &origin, &k);
    }
}}

unsafe extern "C" fn cb_storage_clear(ud: *mut c_void, is_session: c_int) { unsafe {
    let host = host_mut(ud);
    let origin = host.effective_origin();
    if let Ok(mut s) = host.storage.lock() {
        s.kv_clear(is_session != 0, &origin);
    }
}}

unsafe extern "C" fn cb_storage_len(ud: *mut c_void, is_session: c_int) -> c_int { unsafe {
    let host = host_mut(ud);
    let origin = host.effective_origin();
    host.storage
        .lock()
        .map(|s| s.kv_len(is_session != 0, &origin) as c_int)
        .unwrap_or(0)
}}

unsafe extern "C" fn cb_storage_key(
    ud: *mut c_void,
    is_session: c_int,
    idx: c_int,
) -> *mut c_char { unsafe {
    let host = host_mut(ud);
    if idx < 0 {
        return core::ptr::null_mut();
    }
    let origin = host.effective_origin();
    let val = host
        .storage
        .lock()
        .ok()
        .and_then(|s| s.kv_key(is_session != 0, &origin, idx as usize));
    match val {
        Some(k) => HostState::alloc_c_str(&k),
        None => core::ptr::null_mut(),
    }
}}

unsafe extern "C" fn cb_cookies_get(ud: *mut c_void) -> *mut c_char { unsafe {
    let host = host_mut(ud);
    let val = host
        .storage
        .lock()
        .map(|s| s.js_cookies_for_url(&host.page_url))
        .unwrap_or_default();
    HostState::alloc_c_str(&val)
}}

unsafe extern "C" fn cb_cookies_set(ud: *mut c_void, set_cookie_kv: *const c_char) { unsafe {
    let host = host_mut(ud);
    let kv = read_c_str(set_cookie_kv);
    if let Ok(mut s) = host.storage.lock() {
        s.set_cookie_from_str(&host.page_url, &kv);
    }
}}

unsafe extern "C" fn cb_now_ms(ud: *mut c_void) -> f64 { unsafe {
    let host = host_mut(ud);
    host.start_instant.elapsed().as_secs_f64() * 1000.0
}}

unsafe extern "C" fn cb_draw_box_shadow(
    ud: *mut c_void,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    radii8: *const c_int,
    shadows: *const SpaceBoxShadow,
    shadow_count: c_int,
    inset: c_int,
) { unsafe {
    let host = host_mut(ud);
    if w <= 0 || h <= 0 || shadows.is_null() || shadow_count <= 0 {
        return;
    }
    let Some(paint) = host.paint.as_ref() else {
        return;
    };
    if paint.canvas.is_null() {
        return;
    }
    let slice = core::slice::from_raw_parts(shadows, shadow_count as usize);
    let radii = read_radii8(radii8);
    let max_r = max_radius(&radii);
    let rect = Rect::new(paint.origin_x + x, paint.origin_y + y, w, h);
    let clip = *paint.clip_stack.last().unwrap();
    let canvas = &mut *paint.canvas;
    canvas.with_clip(clip, |c| {
        for sh in slice {
            let alpha = ((sh.argb >> 24) & 0xFF) as f32 / 255.0;
            if alpha <= 0.002 {
                continue;
            }
            let rgb = sh.argb & 0x00FF_FFFF;
            if inset != 0 {
                // Inner shadow clipped to the element's border box (inset by corner radius to avoid whiskers)
                let thickness = sh.spread_radius.max(1).min(8);
                let rad_trim = max_r.min(rect.w / 2).max(0);
                let vrad_trim = max_r.min(rect.h / 2).max(0);
                c.with_clip(rect, |inner| {
                    if sh.offset_y >= 0 {
                        let bh = (sh.offset_y + thickness).min(rect.h);
                        let hw = (rect.w - rad_trim * 2).max(1);
                        if bh > 0 {
                            inner.fill_u8(
                                Rect::new(rect.x + rad_trim, rect.y, hw, bh),
                                rgb,
                                (alpha * 255.0) as u8,
                            );
                        }
                    } else {
                        let bh = (-sh.offset_y + thickness).min(rect.h);
                        let hw = (rect.w - rad_trim * 2).max(1);
                        if bh > 0 {
                            inner.fill_u8(
                                Rect::new(rect.x + rad_trim, rect.bottom() - bh, hw, bh),
                                rgb,
                                (alpha * 255.0) as u8,
                            );
                        }
                    }
                    if sh.offset_x > 0 {
                        let bw = (sh.offset_x + thickness).min(rect.w);
                        let vh = (rect.h - vrad_trim * 2).max(1);
                        inner.fill_u8(
                            Rect::new(rect.x, rect.y + vrad_trim, bw, vh),
                            rgb,
                            (alpha * 255.0) as u8,
                        );
                    } else if sh.offset_x < 0 {
                        let bw = (-sh.offset_x + thickness).min(rect.w);
                        let vh = (rect.h - vrad_trim * 2).max(1);
                        inner.fill_u8(
                            Rect::new(rect.right() - bw, rect.y + vrad_trim, bw, vh),
                            rgb,
                            (alpha * 255.0) as u8,
                        );
                    }
                });
                continue;
            }
            let spread = sh.spread_radius.clamp(-32, 32);
            let base = Rect::new(
                rect.x + sh.offset_x - spread,
                rect.y + sh.offset_y - spread,
                (rect.w + spread * 2).max(1),
                (rect.h + spread * 2).max(1),
            );
            let base_r = (max_r + spread).max(0);
            let blur = sh.blur_radius.clamp(0, 32);
            if blur <= 1 {
                if spread > 0 && sh.offset_x == 0 && sh.offset_y == 0 {
                    c.rounded_border(base, base_r, rgb, alpha, spread.min(16));
                } else if base_r > 0 {
                    c.rounded_rect(base, base_r, rgb, alpha);
                } else {
                    c.fill_u8(base, rgb, (alpha * 255.0).round() as u8);
                }
            } else {
                let s = blur.min(24);
                let step = if s > 10 { 2 } else { 1 };
                let mut ring = s;
                while ring > 0 {
                    let t = (ring as f32) / (s as f32);
                    let ring_alpha = (alpha * (1.0 - t) * (1.0 - t) * 0.55).clamp(0.0, 1.0);
                    let expand = Rect::new(
                        base.x - ring,
                        base.y - ring,
                        base.w + ring * 2,
                        base.h + ring * 2,
                    );
                    if ring_alpha > 0.002 {
                        c.rounded_border(expand, base_r + ring, rgb, ring_alpha, step);
                    }
                    ring -= step;
                }
                if sh.offset_x != 0 || sh.offset_y != 0 {
                    let core_alpha = (alpha * 0.65).clamp(0.0, 1.0);
                    if base_r > 0 {
                        c.rounded_rect(base, base_r, rgb, core_alpha);
                    } else {
                        c.fill_u8(base, rgb, (core_alpha * 255.0).round() as u8);
                    }
                }
            }
        }
    });
}}

unsafe extern "C" fn cb_draw_svg(
    ud: *mut c_void,
    svg_xml: *const c_char,
    svg_len: c_int,
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
    opacity: f32,
) { unsafe {
    let host = host_mut(ud);
    if svg_xml.is_null() || svg_len <= 0 || w <= 0 || h <= 0 || opacity <= 0.001 {
        return;
    }
    let Some(paint) = host.paint.as_ref() else {
        return;
    };
    if paint.canvas.is_null() {
        return;
    }
    let dx = paint.origin_x + x;
    let dy = paint.origin_y + y;
    let clip = *paint.clip_stack.last().unwrap();
    if Rect::new(dx, dy, w, h).intersect(clip).is_empty() {
        return;
    }
    let canvas_ptr = paint.canvas;
    let bytes = core::slice::from_raw_parts(svg_xml as *const u8, svg_len as usize);
    let tw = (w as u32).clamp(1, 2048);
    let th = (h as u32).clamp(1, 2048);
    let key = (fnv1a_64(bytes), tw, th);
    if !host.svg_cache.contains_key(&key) {
        if host.svg_cache.len() >= 256 {
            host.svg_cache.clear();
        }
        let Some(sprite) = render_svg_sprite(bytes, tw, th) else {
            return;
        };
        host.svg_cache.insert(key, sprite);
    }
    let Some(sprite) = host.svg_cache.get(&key) else {
        return;
    };
    let opacity_u8 = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    let canvas = &mut *canvas_ptr;
    canvas.with_clip(clip, |c| {
        c.blit_sprite_opacity(dx, dy, sprite, opacity_u8);
    });
}}

unsafe extern "C" fn cb_on_scroll_to(ud: *mut c_void, x: c_int, y: c_int) { unsafe {
    let host = host_mut(ud);
    host.pending_scroll_to = Some((x.max(0), y.max(0)));
}}

unsafe extern "C" fn cb_on_clipboard_write(ud: *mut c_void, text: *const c_char) { unsafe {
    let host = host_mut(ud);
    host.pending_clipboard = Some(read_c_str(text));
}}

pub struct SpacePageHandle {
    page: *mut SpacePage,
    host: Box<HostState>,
}

impl Drop for SpacePageHandle {
    fn drop(&mut self) {
        if !self.page.is_null() {
            unsafe { space_page_destroy(self.page) };
            self.page = core::ptr::null_mut();
        }
    }
}

impl SpacePageHandle {
    pub fn new(
        tab_id: u64,
        storage: Arc<Mutex<BrowserStorage>>,
        fetch_pool: Option<Arc<FetchPool>>,
        viewport_w: i32,
        viewport_h: i32,
        dark_mode: bool,
        is_win98: bool,
    ) -> Self {
        Self::new_styled(
            tab_id,
            storage,
            fetch_pool,
            viewport_w,
            viewport_h,
            dark_mode,
            if is_win98 {
                SPACE_THEME_WIN98
            } else {
                SPACE_THEME_SPUI4
            },
        )
    }

    pub fn new_styled(
        tab_id: u64,
        storage: Arc<Mutex<BrowserStorage>>,
        fetch_pool: Option<Arc<FetchPool>>,
        viewport_w: i32,
        viewport_h: i32,
        dark_mode: bool,
        theme_style: i32,
    ) -> Self {
        let mut host = Box::new(HostState::new_styled(
            tab_id,
            storage,
            fetch_pool,
            dark_mode,
            theme_style,
        ));
        let ud = (&mut *host as *mut HostState) as *mut c_void;
        let cb = SpaceHostCallbacks {
            user_data: ud,
            create_font: Some(cb_create_font),
            delete_font: Some(cb_delete_font),
            text_width: Some(cb_text_width),
            draw_text: Some(cb_draw_text),
            fill_rect: Some(cb_fill_rect),
            draw_linear_gradient: Some(cb_draw_linear_gradient),
            draw_radial_gradient: Some(cb_draw_radial_gradient),
            draw_borders: Some(cb_draw_borders),
            draw_list_marker: Some(cb_draw_list_marker),
            set_clip: Some(cb_set_clip),
            del_clip: Some(cb_del_clip),
            draw_rgba_blit: Some(cb_draw_rgba_blit),
            load_image: Some(cb_load_image),
            get_image_size: Some(cb_get_image_size),
            draw_image: Some(cb_draw_image),
            fetch_sync: Some(cb_fetch_sync),
            fetch_async: Some(cb_fetch_async),
            free_host_buf: Some(cb_free_host_buf),
            set_title: Some(cb_set_title),
            set_base_url: Some(cb_set_base_url),
            set_cursor: Some(cb_set_cursor),
            on_navigate: Some(cb_on_navigate),
            on_history_op: Some(cb_on_history_op),
            on_console: Some(cb_on_console),
            on_alert: Some(cb_on_alert),
            on_select_popup: Some(cb_on_select_popup),
            on_dirty: Some(cb_on_dirty),
            storage_get: Some(cb_storage_get),
            storage_set: Some(cb_storage_set),
            storage_remove: Some(cb_storage_remove),
            storage_clear: Some(cb_storage_clear),
            storage_len: Some(cb_storage_len),
            storage_key: Some(cb_storage_key),
            cookies_get: Some(cb_cookies_get),
            cookies_set: Some(cb_cookies_set),
            now_ms: Some(cb_now_ms),
            prefetch_urls: Some(cb_prefetch_urls),
            draw_box_shadow: Some(cb_draw_box_shadow),
            draw_svg: Some(cb_draw_svg),
            on_scroll_to: Some(cb_on_scroll_to),
            on_clipboard_write: Some(cb_on_clipboard_write),
        };
        let page = unsafe {
            space_page_create(
                &cb,
                viewport_w.max(64),
                viewport_h.max(64),
                i32::from(dark_mode),
                theme_style,
            )
        };
        Self { page, host }
    }

    pub fn host(&self) -> &HostState {
        &self.host
    }

    pub fn host_mut(&mut self) -> &mut HostState {
        &mut self.host
    }

    pub fn set_theme(&mut self, dark_mode: bool, is_win98: bool, text: Option<&mut TextRenderer>) {
        self.set_theme_style(
            dark_mode,
            if is_win98 {
                SPACE_THEME_WIN98
            } else {
                SPACE_THEME_SPUI4
            },
            text,
        );
    }

    pub fn set_theme_style(
        &mut self,
        dark_mode: bool,
        theme_style: i32,
        text: Option<&mut TextRenderer>,
    ) {
        self.host.dark_mode = dark_mode;
        self.host.is_win98 = theme_style == SPACE_THEME_WIN98;
        self.host.theme_style = theme_style;
        self.host.theme_colors = crate::pages::PageThemeColors::from_legacy(dark_mode, theme_style);
        self.host.content_gen = self.host.content_gen.wrapping_add(1);
        let page = self.page;
        self.host.with_text(text, || unsafe {
            space_page_set_theme(page, i32::from(dark_mode), theme_style);
        });
    }

    pub fn set_theme_palette(
        &mut self,
        palette: SpaceThemePalette,
        colors: crate::pages::PageThemeColors,
        text: Option<&mut TextRenderer>,
    ) {
        self.host.dark_mode = palette.dark_mode != 0;
        self.host.is_win98 = palette.theme_style == SPACE_THEME_WIN98;
        self.host.theme_style = palette.theme_style;
        self.host.theme_colors = colors;
        self.host.content_gen = self.host.content_gen.wrapping_add(1);
        let page = self.page;
        self.host.with_text(text, || unsafe {
            space_page_set_palette(page, &palette);
        });
    }

    pub fn load_html(&mut self, html: &str, url: &str, text: Option<&mut TextRenderer>) {
        self.host.page_url = url.to_string();
        self.host.base_url = url.to_string();
        self.host.title.clear();
        self.host.cursor = CursorKind::Default;
        self.host.images.clear();
        self.host.scaled_images.clear();
        self.host.active_image_reqs.clear();
        self.host.pending_navigations.clear();
        self.host.pending_history_ops.clear();
        self.host.pending_select_popup = None;
        self.host.pending_alerts.clear();
        self.host.pending_scroll_to = None;
        self.host.dirty_relayout = false;
        self.host.dirty_repaint = false;
        self.host.content_gen = self.host.content_gen.wrapping_add(1);

        let url_c = CString::new(url.as_bytes()).unwrap_or_else(|_| CString::new("about:blank").unwrap());
        let page = self.page;
        let bytes = html.as_bytes();
        self.host.with_text(text, || unsafe {
            space_page_load_html(
                page,
                bytes.as_ptr() as *const c_char,
                bytes.len() as c_int,
                url_c.as_ptr(),
            );
        });
    }

    pub fn resize(&mut self, w: i32, h: i32, text: Option<&mut TextRenderer>) {
        self.host.content_gen = self.host.content_gen.wrapping_add(1);
        let page = self.page;
        self.host.with_text(text, || unsafe {
            space_page_resize(page, w.max(64), h.max(64));
        });
    }

    pub fn content_gen(&self) -> u64 {
        self.host.content_gen
    }

    pub fn has_viewport_fixed(&self) -> bool {
        unsafe { space_page_has_viewport_fixed(self.page) != 0 }
    }

    pub fn relayout(&mut self, force: bool, text: Option<&mut TextRenderer>) -> bool {
        let page = self.page;
        self.host.dirty_relayout = false;
        let r = self
            .host
            .with_text(text, || unsafe { space_page_relayout(page, i32::from(force)) });
        r != 0
    }

    pub fn doc_width(&self) -> i32 {
        unsafe { space_page_doc_width(self.page) }
    }

    pub fn doc_height(&self) -> i32 {
        unsafe { space_page_doc_height(self.page) }
    }

    pub fn draw(
        &mut self,
        canvas: &mut Canvas,
        text: Option<&mut TextRenderer>,
        viewport: Rect,
        scroll_x: i32,
        scroll_y: i32,
    ) {
        self.draw_clipped(canvas, text, viewport, viewport, scroll_x, scroll_y);
    }

    pub fn draw_clipped(
        &mut self,
        canvas: &mut Canvas,
        text: Option<&mut TextRenderer>,
        viewport: Rect,
        clip_rect: Rect,
        scroll_x: i32,
        scroll_y: i32,
    ) {
        let eff_clip = viewport.intersect(clip_rect);
        if viewport.w <= 0 || viewport.h <= 0 || eff_clip.is_empty() {
            return;
        }
        self.host.dirty_repaint = false;
        let text_ptr = text.map_or(core::ptr::null_mut(), |t| t as *mut TextRenderer);
        let prev_measure = self.host.measure_text_ptr;
        self.host.measure_text_ptr = text_ptr;
        self.host.paint = Some(PaintBinding {
            canvas: canvas as *mut Canvas,
            text: text_ptr,
            origin_x: viewport.x,
            origin_y: viewport.y,
            clip_stack: vec![eff_clip],
        });
        unsafe {
            space_page_draw(self.page, scroll_x, scroll_y, viewport.w, viewport.h);
        }
        self.host.paint = None;
        self.host.measure_text_ptr = prev_measure;
    }

    pub fn mouse_move(
        &mut self,
        x: i32,
        y: i32,
        scroll_x: i32,
        scroll_y: i32,
        text: Option<&mut TextRenderer>,
    ) {
        let page = self.page;
        self.host.with_text(text, || unsafe {
            space_page_mouse_move(page, x, y, scroll_x, scroll_y);
        });
    }

    pub fn mouse_down(
        &mut self,
        x: i32,
        y: i32,
        scroll_x: i32,
        scroll_y: i32,
        button: i32,
        text: Option<&mut TextRenderer>,
    ) {
        let page = self.page;
        self.host.with_text(text, || unsafe {
            space_page_mouse_down(page, x, y, scroll_x, scroll_y, button);
        });
    }

    pub fn mouse_up(
        &mut self,
        x: i32,
        y: i32,
        scroll_x: i32,
        scroll_y: i32,
        button: i32,
        text: Option<&mut TextRenderer>,
    ) {
        let page = self.page;
        self.host.with_text(text, || unsafe {
            space_page_mouse_up(page, x, y, scroll_x, scroll_y, button);
        });
    }

    pub fn mouse_leave(&mut self, text: Option<&mut TextRenderer>) {
        let page = self.page;
        self.host.with_text(text, || unsafe {
            space_page_mouse_leave(page);
        });
    }

    pub fn key_down(
        &mut self,
        key_code: i32,
        utf8_text: &str,
        mods: i32,
        text: Option<&mut TextRenderer>,
    ) -> bool {
        let c_txt = CString::new(utf8_text.as_bytes()).unwrap_or_default();
        let page = self.page;
        let r = self.host.with_text(text, || unsafe {
            space_page_key_down(page, key_code, c_txt.as_ptr(), mods)
        });
        r != 0
    }

    pub fn select_option(
        &mut self,
        node_id: u64,
        selected_idx: usize,
        text: Option<&mut TextRenderer>,
    ) {
        let page = self.page;
        self.host.with_text(text, || unsafe {
            space_page_select_option(page, node_id, selected_idx as c_int);
        });
    }

    pub fn resolve_fetch_or_image(
        &mut self,
        req_id: u64,
        is_image: bool,
        resp: &FetchResponse,
        text: Option<&mut TextRenderer>,
    ) -> bool {
        if is_image {
            if let Some(url_key) = self.host.active_image_reqs.remove(&req_id) {
                if resp.status >= 200 && resp.status < 400 {
                    if let Some(state) = decode_image_state(&resp.body, &resp.final_url) {
                        self.host.images.insert(url_key, state);
                        self.host.dirty_relayout = true;
                        self.host.dirty_repaint = true;
                        self.host.content_gen = self.host.content_gen.wrapping_add(1);
                        return true;
                    }
                }
                self.host.images.insert(url_key, ImageState::Failed);
            }
            return false;
        }
        let url_c = CString::new(resp.final_url.as_bytes()).unwrap_or_default();
        let hdr_c = CString::new(serialize_headers_json(&resp.headers).as_bytes()).unwrap_or_default();
        let err_c = resp
            .error
            .as_ref()
            .and_then(|e| CString::new(e.as_bytes()).ok());
        let page = self.page;
        self.host.with_text(text, || unsafe {
            space_page_resolve_fetch(
                page,
                req_id,
                resp.status as c_int,
                url_c.as_ptr(),
                hdr_c.as_ptr(),
                resp.body.as_ptr() as *const c_char,
                resp.body.len() as c_int,
                err_c.as_ref().map_or(core::ptr::null(), |c| c.as_ptr()),
            );
        });
        true
    }

    pub fn tick(&mut self, text: Option<&mut TextRenderer>) -> bool {
        let now = self.host.start_instant.elapsed().as_secs_f64() * 1000.0;
        let force_relayout = self.host.dirty_relayout;
        self.host.dirty_relayout = false;
        let page = self.page;
        let ticked = self.host.with_text(text, || unsafe {
            if force_relayout {
                space_page_relayout(page, 1);
            }
            space_page_tick(page, now) != 0
        });
        if force_relayout || ticked {
            self.host.content_gen = self.host.content_gen.wrapping_add(1);
        }
        ticked
    }

    pub fn eval(&mut self, code: &str, text: Option<&mut TextRenderer>) -> String {
        let mut buf = vec![0u8; 32 * 1024];
        let page = self.page;
        let bytes = code.as_bytes();
        let written = self.host.with_text(text, || unsafe {
            space_page_eval(
                page,
                bytes.as_ptr() as *const c_char,
                bytes.len() as c_int,
                buf.as_mut_ptr() as *mut c_char,
                buf.len() as c_int,
            )
        });
        if written <= 0 {
            return String::new();
        }
        String::from_utf8_lossy(&buf[..(written as usize).min(buf.len())]).into_owned()
    }

    pub fn dump_dom(&mut self) -> String {
        let mut buf = vec![0u8; 64 * 1024];
        let written = unsafe {
            space_page_dump_dom(self.page, buf.as_mut_ptr() as *mut c_char, buf.len() as c_int)
        };
        if written <= 0 {
            return String::new();
        }
        String::from_utf8_lossy(&buf[..(written as usize).min(buf.len())]).into_owned()
    }

    pub fn find_text(&mut self, query: &str, occurrence_idx: i32) -> (i32, Option<i32>) {
        let q = match CString::new(query.as_bytes()) {
            Ok(c) => c,
            Err(_) => return (0, None),
        };
        let mut y = -1i32;
        let total = unsafe { space_page_find_text(self.page, q.as_ptr(), occurrence_idx, &mut y) };
        if total > 0 && y >= 0 {
            (total, Some(y))
        } else {
            (total, None)
        }
    }

    pub fn set_focused(&mut self, focused: bool) {
        unsafe { space_page_set_focused(self.page, i32::from(focused)) };
    }

    pub fn set_ime_preedit(&mut self, preedit: &str) {
        let c = CString::new(preedit.as_bytes()).unwrap_or_default();
        unsafe { space_page_set_ime_preedit(self.page, c.as_ptr()) };
    }

    pub fn ime_commit(&mut self, utf8_text: &str, text: Option<&mut TextRenderer>) -> bool {
        let c = match CString::new(utf8_text.as_bytes()) {
            Ok(s) => s,
            Err(_) => return false,
        };
        let page = self.page;
        self.host.with_text(text, || unsafe {
            space_page_ime_commit(page, c.as_ptr()) != 0
        })
    }

    pub fn ime_caret_info(&self) -> Option<(i32, i32, i32)> {
        let (mut x, mut y, mut h) = (0, 0, 0);
        let ok = unsafe { space_page_ime_caret_info(self.page, &mut x, &mut y, &mut h) };
        if ok != 0 {
            Some((x, y, h))
        } else {
            None
        }
    }
}
