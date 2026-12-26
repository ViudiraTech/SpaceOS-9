/*
 *
 *       user/apps/settings/src/pages.rs
 *       Settings page content, built from rows
 *
 *       2026/12/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! A page is a column of groups, a group is a card of rows, and a row is a
//! label with one control at its right edge. Pages describe rows; only
//! [`PageUi`] deals with coordinates.

use super::*;
use spui_ui::gpu::GpuInfo;

const PAD: i32 = 16;
const PLAIN_ROW_H: i32 = 46;

pub enum Control<'a> {
    /// Read-only text.
    Value(&'a str),
    Toggle(bool, HitTarget),
    Button(&'a str, HitTarget),
    /// Current value followed by a button that changes it.
    ValueButton(&'a str, &'a str, HitTarget),
    ButtonToggle(&'a str, HitTarget, bool, HitTarget),
    /// Labels, selected index.
    Segments(&'a [&'a str], usize, fn(usize) -> HitTarget),
    /// Segments for a numeric setting; the nearest preset is selected.
    Preset(&'a [(i64, &'a str)], i64, fn(usize) -> HitTarget),
    /// Position from 0 to 1, its label, whether it is being dragged.
    Slider(f32, &'a str, HitTarget, bool),
    /// Text, placeholder, whether it has the keyboard focus.
    Input(&'a str, &'a str, bool, HitTarget),
    Swatches(&'a [(u32, &'a str)], u32, fn(usize) -> HitTarget),
    /// The whole row opens another page.
    Link(HitTarget),
    /// The whole row is one option of a list, with a note at the right.
    Choice(&'a str, bool, HitTarget),
}

pub struct Row<'a> {
    title: &'a str,
    detail: &'a str,
    control: Control<'a>,
    danger: bool,
}

impl<'a> Row<'a> {
    pub fn new(title: &'a str, detail: &'a str, control: Control<'a>) -> Self {
        Self {
            title,
            detail,
            control,
            danger: false,
        }
    }

    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    fn height(&self) -> i32 {
        if self.detail.is_empty() {
            PLAIN_ROW_H
        } else {
            ROW_H
        }
    }
}

pub struct PageUi<'a> {
    pub canvas: &'a mut Canvas,
    pub text: &'a mut TextRenderer,
    pub theme: &'a Theme,
    pub viewport: Rect,
    pub hits: &'a mut Vec<HitBox>,
    pub hover: Option<HitTarget>,
    pub x: i32,
    pub w: i32,
    pub y: i32,
    /// Track of the slider drawn last, for dragging.
    pub slider: Option<Rect>,
}

impl PageUi<'_> {
    /// An empty card for content that is not made of rows.
    pub fn surface(&mut self, title: &str, h: i32) -> Rect {
        if !title.is_empty() {
            self.y =
                draw_section_heading(self.canvas, self.text, self.theme, self.x, self.y, title);
        }
        let card = Rect::new(self.x, self.y, self.w, h);
        ui::card(self.canvas, self.theme, card);
        self.y += h + 18;
        card
    }

    pub fn group(&mut self, title: &str, rows: &[Row<'_>]) {
        let card = self.surface(title, rows.iter().map(Row::height).sum());
        let mut y = card.y;
        for (i, row) in rows.iter().enumerate() {
            if i > 0 {
                draw_row_divider(self.canvas, self.theme, card.x, card.w, y);
            }
            self.row(Rect::new(card.x, y, card.w, row.height()), row);
            y += row.height();
        }
    }

    fn hit(&mut self, rect: Rect, target: HitTarget) {
        push_clipped_hit(self.hits, self.viewport, rect, target);
    }

    fn row(&mut self, r: Rect, row: &Row<'_>) {
        let right = r.right() - PAD;
        let baseline = (r.y + r.h / 2) as f32 + 4.5;
        let mut ink = if row.danger {
            self.theme.danger
        } else {
            self.theme.text
        };
        let mut face = Face::Ui;
        // Left edge of the control; the labels end before it.
        let edge = match row.control {
            Control::Value(value) => {
                let label_w = self.text.measure(row.title, 13.0, Face::Ui).ceil() as i32;
                let room = (r.w - PAD * 2 - label_w - 24).max(60);
                let ink = self.theme.text_dim;
                self.right_text(value, right, baseline, room, ink)
            }
            Control::Toggle(on, target) => {
                self.hit(r, target);
                self.switch(r, on, target)
            }
            Control::ButtonToggle(label, action, on, target) => {
                self.hit(r, target);
                let edge = self.switch(r, on, target);
                let rest = Rect::new(r.x, r.y, edge + 4 - r.x, r.h);
                self.row_button(rest, label, action)
            }
            Control::Segments(labels, selected, target) => {
                self.segments(r, labels, selected, target)
            }
            Control::Preset(presets, value, target) => {
                let labels: Vec<&str> = presets.iter().map(|(_, label)| *label).collect();
                self.segments(r, &labels, nearest_preset_index(presets, value), target)
            }
            Control::Slider(position, label, target, dragging) => {
                let ink = self.theme.text_dim;
                self.right_text(label, right, baseline, 48, ink);
                let w = (r.w / 2 - 48).clamp(120, 280);
                let track = Rect::new(right - 48 - w, r.y + (r.h - 22) / 2, w, 22);
                let hovered = self.hover == Some(target);
                ui::slider(self.canvas, self.theme, track, position, hovered, dragging);
                self.slider = Some(track);
                self.hit(track, target);
                track.x
            }
            Control::Input(value, placeholder, focused, target) => {
                let input = Rect::new(right - 224, r.y + (r.h - 32) / 2, 224, 32);
                ui::text_input(
                    self.canvas,
                    self.text,
                    self.theme,
                    input,
                    value,
                    placeholder,
                    focused,
                    None,
                );
                self.hit(input, target);
                input.x
            }
            Control::Swatches(colors, selected, target) => {
                let first = right - (colors.len() as i32 * 34 - 6);
                for (i, (color, _)) in colors.iter().enumerate() {
                    let swatch = Rect::new(first + i as i32 * 34, r.y + (r.h - 28) / 2, 28, 28);
                    let target = target(i);
                    let hovered = self.hover == Some(target);
                    let on = *color == selected;
                    ui::color_swatch(self.canvas, self.theme, swatch, *color, on, hovered);
                    self.hit(swatch, target);
                }
                first
            }
            Control::Button(label, target) => self.row_button(r, label, target),
            Control::ValueButton(value, label, target) => {
                let edge = self.row_button(r, label, target);
                let ink = self.theme.text_dim;
                self.right_text(value, edge - 12, baseline, r.w / 3, ink)
            }
            Control::Link(target) => {
                let hovered = self.hover == Some(target);
                ink = ui::list_item_bg(self.canvas, self.theme, r.inset(4), false, hovered);
                let (x, y) = (right - 6, r.y + r.h / 2);
                self.canvas.line(x, y - 4, x + 4, y, ink, 0.7);
                self.canvas.line(x + 4, y, x, y + 4, ink, 0.7);
                self.hit(r, target);
                x
            }
            Control::Choice(note, selected, target) => {
                let hovered = self.hover == Some(target);
                ink = ui::list_item_bg(self.canvas, self.theme, r.inset(4), selected, hovered);
                if selected {
                    face = Face::Bold;
                }
                let note_ink = if selected { ink } else { self.theme.text_muted };
                self.hit(r, target);
                self.right_text(note, right, baseline, r.w / 2, note_ink)
            }
        };

        let x = (r.x + PAD) as f32;
        let max_w = (edge - r.x - PAD * 2).max(60) as f32;
        let title = self.text.truncate(row.title, max_w, 13.0, face);
        if row.detail.is_empty() {
            self.text
                .draw(self.canvas, &title, x, baseline, 13.0, ink, face);
            return;
        }
        let mid = (r.y + r.h / 2) as f32;
        self.text
            .draw(self.canvas, &title, x, mid - 4.0, 13.0, ink, face);
        let detail = self.text.truncate(row.detail, max_w, 11.5, Face::Ui);
        let dim = self.theme.text_muted;
        self.text
            .draw(self.canvas, &detail, x, mid + 14.0, 11.5, dim, Face::Ui);
    }

    fn switch(&mut self, r: Rect, on: bool, target: HitTarget) -> i32 {
        let sw = Rect::new(r.right() - PAD - 42, r.y + (r.h - 22) / 2, 42, 22);
        let hovered = self.hover == Some(target);
        ui::toggle_switch_with_id(self.canvas, self.theme, target, sw, on, hovered);
        sw.x
    }

    fn segments(
        &mut self,
        r: Rect,
        labels: &[&str],
        selected: usize,
        target: fn(usize) -> HitTarget,
    ) -> i32 {
        let widest = labels
            .iter()
            .map(|label| self.text.measure(label, 12.0, Face::Ui).ceil() as i32)
            .max()
            .unwrap_or(0);
        let w = (labels.len() as i32 * (widest + 24).max(52)).min(r.w * 2 / 3);
        let control = Rect::new(r.right() - PAD - w, r.y + (r.h - 30) / 2, w, 30);
        let hovered = (0..labels.len()).find(|&i| self.hover == Some(target(i)));
        ui::segmented_control_with_id(
            self.canvas,
            self.text,
            self.theme,
            target(0),
            control,
            labels,
            selected,
            hovered,
        );
        for i in 0..labels.len() {
            let item = ui::segmented_item_rect(control, labels.len(), i);
            self.hit(item, target(i));
        }
        control.x
    }

    /// Draw right-aligned text and return its left edge.
    fn right_text(&mut self, value: &str, right: i32, baseline: f32, room: i32, ink: u32) -> i32 {
        let shown = self.text.truncate(value, room as f32, 12.5, Face::Ui);
        let x = right as f32 - self.text.measure(&shown, 12.5, Face::Ui);
        self.text
            .draw(self.canvas, &shown, x, baseline, 12.5, ink, Face::Ui);
        x as i32
    }

    fn row_button(&mut self, r: Rect, label: &str, target: HitTarget) -> i32 {
        let label_w = self.text.measure(label, 12.5, Face::Ui).ceil() as i32;
        let w = (label_w + 32).max(76);
        let button = Rect::new(r.right() - PAD - w, r.y + (r.h - 30) / 2, w, 30);
        let hovered = self.hover == Some(target);
        ui::button(
            self.canvas,
            self.text,
            self.theme,
            button,
            label,
            None,
            false,
            hovered,
        );
        self.hit(button, target);
        button.x
    }
}

pub fn date_time(p: &mut PageUi<'_>, cfg: &DesktopConfig) {
    let (time, date) = format_datetime_preview(cfg);
    let card = p.surface("", 92);
    let x = (card.x + PAD) as f32;
    let (ink, dim) = (p.theme.text, p.theme.text_dim);
    p.text
        .draw(p.canvas, &time, x, (card.y + 46) as f32, 30.0, ink, Face::Ui);
    p.text
        .draw(p.canvas, &date, x, (card.y + 72) as f32, 12.5, dim, Face::Ui);

    let ntp = match uxconf::initsys::current() {
        Some(uxconf::initsys::Init::Systemg) => "systemg 没有网络时间服务，此选项不起作用",
        _ => "从网络时间服务器校准时钟",
    };
    p.group(
        "时钟",
        &[
            Row::new(
                "自动设置时间",
                ntp,
                Control::Toggle(cfg.ntp, HitTarget::ClockNtp),
            ),
            Row::new(
                "24 小时制",
                "",
                Control::Toggle(cfg.clock_24h, HitTarget::Clock24h),
            ),
            Row::new(
                "在面板上显示日期",
                "",
                Control::Toggle(cfg.clock_show_date, HitTarget::ClockShowDate),
            ),
            Row::new(
                "在面板上显示秒",
                "",
                Control::Toggle(cfg.clock_seconds, HitTarget::ClockSeconds),
            ),
        ],
    );

    let zones: Vec<Row<'_>> = TIMEZONES
        .iter()
        .enumerate()
        .map(|(i, (id, name))| {
            let control = Control::Choice(id, cfg.timezone == *id, HitTarget::Timezone(i));
            Row::new(name, "", control)
        })
        .collect();
    p.group("时区", &zones);
}

pub fn fonts(p: &mut PageUi<'_>, cfg: &DesktopConfig) {
    let shown = |family: &str| match family.trim() {
        "" => "系统默认".to_string(),
        family => family.to_string(),
    };
    let ui_font = shown(&cfg.font_ui_family);
    let document = shown(&cfg.font_document_family);
    let mono = shown(&cfg.font_mono_family);
    let count = format!("已安装 {} 种字体", font_family_choices().len());
    p.group(
        "",
        &[
            Row::new(
                "界面",
                "窗口、菜单和对话框",
                Control::ValueButton(&ui_font, "更改", HitTarget::FontRole(0)),
            ),
            Row::new(
                "文档",
                "文档应用里的正文",
                Control::ValueButton(&document, "更改", HitTarget::FontRole(1)),
            ),
            Row::new(
                "等宽",
                "终端和代码",
                Control::ValueButton(&mono, "更改", HitTarget::FontRole(2)),
            ),
        ],
    );

    let card = p.surface("预览", 116);
    let samples = [
        (Face::Ui, "落霞与孤鹜齐飞 The quick brown fox 0123"),
        (Face::Serif, "落霞与孤鹜齐飞 The quick brown fox 0123"),
        (Face::Mono, "let answer = 0x2a; // 0O 1lI"),
    ];
    for (i, (face, sample)) in samples.into_iter().enumerate() {
        let baseline = (card.y + 32 + i as i32 * 30) as f32;
        let x = (card.x + PAD) as f32;
        let ink = p.theme.text;
        p.text
            .draw(p.canvas, sample, x, baseline, 15.0, ink, face);
    }

    p.group(
        "",
        &[Row::new(
            "恢复默认字体",
            &count,
            Control::Button("恢复", HitTarget::FontReset),
        )],
    );
}

pub fn about(p: &mut PageUi<'_>, info: &SystemInfo) {
    let cx = p.x + p.w / 2;
    icons::draw(p.canvas, Icon::SpaceLogo, cx - 40, p.y + 12, 80, None);
    let (ink, dim) = (p.theme.text, p.theme.text_dim);
    let name_y = (p.y + 124) as f32;
    p.text
        .draw_centered(p.canvas, &info.os_name, cx as f32, name_y, 24.0, ink, Face::Bold);
    p.text.draw_centered(
        p.canvas,
        "ViudiraTech",
        cx as f32,
        name_y + 24.0,
        13.0,
        dim,
        Face::Ui,
    );
    p.y += 172;

    p.group(
        "",
        &[Row::new("设备名称", "", Control::Value(&info.hostname))],
    );
    p.group(
        "硬件",
        &[
            Row::new("处理器", "", Control::Value(&info.cpu)),
            Row::new("内存", "", Control::Value(&info.memory)),
            Row::new("磁盘", "", Control::Value(&info.disk)),
        ],
    );
    p.group(
        "软件",
        &[
            Row::new("桌面", "", Control::Value("SPUI 4.0")),
            Row::new("内核", "", Control::Value(&info.kernel)),
            Row::new("系统类型", "", Control::Value(&info.machine)),
        ],
    );
    p.group(
        "",
        &[
            Row::new(
                "复制系统信息",
                "反馈问题时可以一并附上",
                Control::Button("复制", HitTarget::CopySystemInfo),
            ),
            Row::new("系统日志", "", Control::Link(HitTarget::JumpToLogs)),
            Row::new(
                "恢复出厂设置",
                "删除所有账户、个人文件和设置，保留已安装的软件",
                Control::Button("重置…", HitTarget::FactoryReset),
            )
            .danger(),
        ],
    );
}

pub fn desktop_panel(
    p: &mut PageUi<'_>,
    cfg: &DesktopConfig,
    wallpapers: &[spui_ui::theme::DiscoveredWallpaper],
    thumbnails: &[Option<Sprite>],
) {
    let fill = match cfg.backdrop_style {
        BackdropStyle::Cover => 0,
        BackdropStyle::Contain => 1,
        BackdropStyle::Stretch => 2,
        BackdropStyle::Solid => 3,
    };
    p.group(
        "背景",
        &[
            Row::new(
                "显示方式",
                "",
                Control::Segments(
                    &["填充", "适应", "拉伸", "纯色"],
                    fill,
                    HitTarget::BackdropStyle,
                ),
            ),
            Row::new(
                "背景颜色",
                "",
                Control::Swatches(&SOLID_BG_PRESETS, cfg.solid_color, HitTarget::SolidColor),
            ),
        ],
    );

    let (thumb_w, thumb_h) = (THUMB_W as i32, THUMB_H as i32);
    let cols = ((p.w - PAD) / (thumb_w + PAD)).max(1);
    let col_w = (p.w - PAD) / cols;
    let cell_h = thumb_h + 34;
    let rows = (wallpapers.len() as i32 + cols - 1) / cols;
    if rows > 0 {
        let card = p.surface("壁纸", rows * cell_h + PAD);
        for (i, wallpaper) in wallpapers.iter().enumerate() {
            let (col, row) = (i as i32 % cols, i as i32 / cols);
            let thumb = Rect::new(
                card.x + PAD / 2 + col * col_w + (col_w - thumb_w) / 2,
                card.y + PAD + row * cell_h,
                thumb_w,
                thumb_h,
            );
            let target = HitTarget::Wallpaper(i);
            let selected =
                cfg.backdrop_style != BackdropStyle::Solid && cfg.wallpaper == wallpaper.file;
            if let Some(sprite) = thumbnails.get(i).and_then(|t| t.as_ref()) {
                p.canvas.blit_sprite(thumb.x, thumb.y, sprite);
            } else {
                p.canvas.fill(thumb, p.theme.bg_bottom);
            }
            if selected {
                let ring = thumb.expand(3);
                p.canvas.rounded_border(ring, 3, p.theme.accent, 1.0, 2);
            } else if p.hover == Some(target) {
                let ring = thumb.expand(2);
                p.canvas.rounded_border(ring, 2, p.theme.text_dim, 1.0, 1);
            } else {
                p.canvas.border_1px(thumb, p.theme.window_border);
            }
            let max_w = (col_w - 8) as f32;
            let name = p.text.truncate(&wallpaper.label, max_w, 11.5, Face::Ui);
            let ink = if selected {
                p.theme.text
            } else {
                p.theme.text_dim
            };
            let cx = (thumb.x + thumb_w / 2) as f32;
            let baseline = (thumb.bottom() + 19) as f32;
            p.text
                .draw_centered(p.canvas, &name, cx, baseline, 11.5, ink, Face::Ui);
            p.hit(Rect::new(thumb.x, thumb.y, thumb_w, cell_h - 8), target);
        }
    }

    p.group(
        "桌面图标",
        &[
            Row::new(
                "显示桌面图标",
                "",
                Control::Toggle(cfg.desktop_icons_visible, HitTarget::DesktopIconsVisible),
            ),
            Row::new(
                "图标大小",
                "",
                Control::Preset(
                    &DESKTOP_ICON_SIZES,
                    i64::from(cfg.desktop_icon_size),
                    HitTarget::DesktopIconSize,
                ),
            ),
        ],
    );
    p.group(
        "面板",
        &[
            Row::new(
                "位置",
                "",
                Control::Segments(
                    &["底部", "顶部"],
                    usize::from(cfg.panel_position != PanelPosition::Bottom),
                    HitTarget::PanelPosition,
                ),
            ),
            Row::new(
                "高度",
                "",
                Control::Preset(
                    &PANEL_SIZES,
                    i64::from(cfg.panel_size),
                    HitTarget::PanelSize,
                ),
            ),
            Row::new(
                "显示固定的应用",
                "",
                Control::Toggle(cfg.panel_show_pinned, HitTarget::PanelShowPinned),
            ),
            Row::new(
                "全屏开始屏幕",
                "关闭后使用弹出式开始菜单",
                Control::Toggle(cfg.panel_start_fullscreen, HitTarget::PanelStartFullscreen),
            ),
        ],
    );
}

pub fn windows(p: &mut PageUi<'_>, cfg: &DesktopConfig, gpu: &GpuInfo) {
    let double_click = match cfg.wm_double_click {
        DoubleClickAction::Maximize => 0,
        DoubleClickAction::Minimize => 1,
        DoubleClickAction::None => 2,
    };
    p.group(
        "标题栏",
        &[
            Row::new(
                "按钮位置",
                "",
                Control::Segments(
                    &["右侧", "左侧"],
                    usize::from(cfg.wm_button_layout != ButtonLayout::Right),
                    HitTarget::WmButtonLayout,
                ),
            ),
            Row::new(
                "双击标题栏",
                "",
                Control::Segments(
                    &["最大化", "最小化", "无操作"],
                    double_click,
                    HitTarget::WmDoubleClick,
                ),
            ),
        ],
    );
    p.group(
        "行为",
        &[
            Row::new(
                "激活窗口",
                "",
                Control::Segments(
                    &["点击时", "指针悬停时"],
                    usize::from(cfg.wm_focus_mode != FocusMode::Click),
                    HitTarget::WmFocusMode,
                ),
            ),
            Row::new(
                "悬停激活时移到最前",
                "",
                Control::Toggle(cfg.wm_auto_raise, HitTarget::WmAutoRaise),
            ),
            Row::new(
                "新窗口位置",
                "",
                Control::Segments(
                    &["依次错开", "屏幕中央"],
                    usize::from(cfg.wm_placement != WindowPlacement::Cascade),
                    HitTarget::WmPlacement,
                ),
            ),
        ],
    );
    let quality = match cfg.wm_compositor_quality {
        CompositorQuality::Quality => 0,
        CompositorQuality::Balanced => 1,
        CompositorQuality::Fast => 2,
    };
    let detail = if gpu.active {
        "正在使用硬件加速，此选项不起作用"
    } else {
        "窗口移动不流畅时，可以降低效果"
    };
    p.group(
        "效果",
        &[Row::new(
            "透明和模糊",
            detail,
            Control::Segments(
                &["完整", "均衡", "流畅优先"],
                quality,
                HitTarget::WmCompositorQuality,
            ),
        )],
    );
}

pub fn display(p: &mut PageUi<'_>, cfg: &DesktopConfig, size: (u16, u16), gpu: &GpuInfo) {
    let active = format!("{}x{}", size.0, size.1);
    let modes: Vec<(String, String)> = RESOLUTIONS
        .iter()
        .map(|(mode, _)| {
            let ratio = mode
                .split_once('x')
                .and_then(|(w, h)| Some(aspect_ratio_label(w.parse().ok()?, h.parse().ok()?)));
            (mode.replace('x', " × "), ratio.unwrap_or_default())
        })
        .collect();
    let rows: Vec<Row<'_>> = modes
        .iter()
        .enumerate()
        .map(|(i, (name, ratio))| {
            let selected = RESOLUTIONS[i].0 == active;
            Row::new(
                name,
                "",
                Control::Choice(ratio, selected, HitTarget::Resolution(i)),
            )
        })
        .collect();
    // The screen may run at a size that is not offered here.
    if !RESOLUTIONS.iter().any(|(mode, _)| *mode == active) {
        let current = active.replace('x', " × ");
        p.group("", &[Row::new("当前分辨率", "", Control::Value(&current))]);
    }
    p.group("分辨率", &rows);

    p.group(
        "节能",
        &[Row::new(
            "关闭屏幕",
            "没有操作达到这段时间后",
            Control::Preset(
                &BLANK_TIMEOUTS,
                i64::from(cfg.display_blank_timeout_sec),
                HitTarget::BlankTimeout,
            ),
        )],
    );

    let (acceleration, detail) = if gpu.active {
        ("已启用", "")
    } else if gpu.hw_capable {
        ("未启用", "显卡支持硬件加速，但桌面目前由处理器绘制")
    } else {
        ("不可用", "桌面由处理器绘制")
    };
    let mut rows = vec![Row::new("硬件加速", detail, Control::Value(acceleration))];
    for (title, value) in [
        ("渲染器", &gpu.renderer),
        ("图形接口", &gpu.gl_version),
        ("驱动程序", &gpu.driver),
    ] {
        if !value.is_empty() {
            rows.push(Row::new(title, "", Control::Value(value)));
        }
    }
    p.group("显卡", &rows);
}

pub fn sound(p: &mut PageUi<'_>, cfg: &DesktopConfig, card: &str, dragging: bool) {
    let volume = cfg.sound_master_volume.clamp(0, 100);
    let level = format!("{volume}%");
    p.group(
        "输出",
        &[
            Row::new("设备", "", Control::Value(card)),
            Row::new(
                "音量",
                "",
                Control::Slider(
                    volume as f32 / 100.0,
                    &level,
                    HitTarget::SoundMasterSlider,
                    dragging,
                ),
            ),
            Row::new(
                "静音",
                "",
                Control::Toggle(cfg.sound_muted, HitTarget::SoundMuted),
            ),
        ],
    );
    let events = [
        ("登录", cfg.sound_event_startup, HitTarget::SoundEventStartup),
        ("点击和切换", cfg.sound_event_ui, HitTarget::SoundEventUi),
        ("通知", cfg.sound_event_notify, HitTarget::SoundEventNotify),
        ("警告和终端响铃", cfg.sound_event_alert, HitTarget::SoundEventAlert),
        ("调节音量", cfg.sound_event_volume, HitTarget::SoundEventVolume),
    ];
    let mut rows = vec![Row::new(
        "播放提示音",
        "",
        Control::Toggle(cfg.sound_enabled, HitTarget::SoundEnabled),
    )];
    rows.extend(events.into_iter().enumerate().map(|(i, (name, on, target))| {
        Row::new(
            name,
            "",
            Control::ButtonToggle("试听", HitTarget::SoundPreview(i), on, target),
        )
    }));
    p.group("提示音", &rows);
}

pub fn input(p: &mut PageUi<'_>, cfg: &DesktopConfig) {
    p.group(
        "鼠标",
        &[
            Row::new(
                "主按键",
                "",
                Control::Segments(
                    &["左键", "右键"],
                    usize::from(cfg.mouse_left_handed),
                    HitTarget::MouseHandedness,
                ),
            ),
            Row::new(
                "指针速度",
                "",
                Control::Preset(
                    &MOUSE_SPEEDS,
                    i64::from(cfg.mouse_speed),
                    HitTarget::MouseSpeed,
                ),
            ),
            Row::new(
                "双击速度",
                "",
                Control::Preset(
                    &DOUBLE_CLICK_SPEEDS,
                    cfg.mouse_double_click_ms as i64,
                    HitTarget::DoubleClickSpeed,
                ),
            ),
            Row::new(
                "自然滚动",
                "内容跟随手指移动的方向",
                Control::Toggle(cfg.mouse_natural_scroll, HitTarget::NaturalScroll),
            ),
        ],
    );
    p.group(
        "键盘",
        &[
            Row::new(
                "按住按键时重复输入",
                "",
                Control::Toggle(cfg.key_repeat_enabled, HitTarget::KeyRepeatEnabled),
            ),
            Row::new(
                "重复前的延迟",
                "",
                Control::Preset(
                    &KEY_DELAYS,
                    i64::from(cfg.key_repeat_delay_ms),
                    HitTarget::KeyRepeatDelay,
                ),
            ),
            Row::new(
                "重复速度",
                "",
                Control::Preset(
                    &KEY_RATES,
                    i64::from(cfg.key_repeat_rate_hz),
                    HitTarget::KeyRepeatRate,
                ),
            ),
        ],
    );
    p.group(
        "中文输入",
        &[
            Row::new(
                "启用中文输入法",
                "",
                Control::Toggle(cfg.ime_enabled, HitTarget::ImeEnabled),
            ),
            Row::new(
                "切换中英文",
                "",
                Control::Segments(
                    &["左 Shift", "Ctrl+空格"],
                    usize::from(cfg.ime_toggle_key == "ctrl-space"),
                    HitTarget::ImeToggleKey,
                ),
            ),
            Row::new(
                "候选词排列",
                "",
                Control::Segments(
                    &["横排", "竖排"],
                    usize::from(cfg.ime_layout == "vertical"),
                    HitTarget::ImeLayout,
                ),
            ),
            Row::new(
                "每页候选词",
                "",
                Control::Preset(
                    &IME_PAGE_SIZES,
                    i64::from(cfg.ime_page_size),
                    HitTarget::ImePageSize,
                ),
            ),
            Row::new(
                "模糊音",
                "不区分 z 和 zh、c 和 ch、s 和 sh，以及前后鼻音",
                Control::Toggle(cfg.ime_fuzzy_pinyin, HitTarget::ImeFuzzyPinyin),
            ),
            Row::new(
                "中文标点",
                "输入中文时使用全角标点，并自动补全引号和括号",
                Control::Toggle(cfg.ime_cn_punct, HitTarget::ImeCnPunct),
            ),
            Row::new(
                "候选词包含英文单词",
                "",
                Control::Toggle(cfg.ime_mixed_english, HitTarget::ImeMixedEnglish),
            ),
        ],
    );
    let schemes: Vec<Row<'_>> = IME_SCHEMES
        .iter()
        .enumerate()
        .map(|(i, (id, name))| {
            let control = Control::Choice("", cfg.ime_scheme == *id, HitTarget::ImeScheme(i));
            Row::new(name, "", control)
        })
        .collect();
    p.group("拼音方案", &schemes);
}

pub fn applications(p: &mut PageUi<'_>, cfg: &DesktopConfig) {
    let cursor = match cfg.term_cursor_style {
        CursorStyle::Block => 0,
        CursorStyle::Beam => 1,
        CursorStyle::Underline => 2,
    };
    let palette = uxconf::TerminalPalette::ALL
        .iter()
        .position(|p| *p == cfg.term_palette)
        .unwrap_or(0);
    p.group(
        "终端",
        &[
            Row::new(
                "字号",
                "",
                Control::Preset(
                    &CODE_FONT_SIZES,
                    i64::from(cfg.term_font_size),
                    HitTarget::TermFontSize,
                ),
            ),
            Row::new(
                "配色",
                "",
                Control::Segments(
                    &["跟随桌面", "石墨青", "米白", "经典黑"],
                    palette,
                    HitTarget::TermPalette,
                ),
            ),
            Row::new(
                "光标",
                "",
                Control::Segments(
                    &["方块", "竖线", "下划线"],
                    cursor,
                    HitTarget::TermCursorStyle,
                ),
            ),
            Row::new(
                "保留的输出",
                "",
                Control::Preset(
                    &SCROLLBACK_PRESETS,
                    cfg.term_scrollback_lines as i64,
                    HitTarget::TermScrollback,
                ),
            ),
        ],
    );
    p.group(
        "文件",
        &[
            Row::new(
                "显示隐藏文件",
                "",
                Control::Toggle(cfg.files_show_hidden, HitTarget::FilesShowHidden),
            ),
            Row::new(
                "文件夹排在前面",
                "",
                Control::Toggle(cfg.files_folders_first, HitTarget::FilesFoldersFirst),
            ),
            Row::new(
                "单击打开",
                "关闭后需要双击",
                Control::Toggle(cfg.files_single_click, HitTarget::FilesSingleClick),
            ),
        ],
    );
    p.group(
        "文本编辑器",
        &[
            Row::new(
                "字号",
                "",
                Control::Preset(
                    &CODE_FONT_SIZES,
                    i64::from(cfg.editor_font_size),
                    HitTarget::EditorFontSize,
                ),
            ),
            Row::new(
                "Tab 宽度",
                "",
                Control::Preset(
                    &TAB_WIDTHS,
                    cfg.editor_tab_width as i64,
                    HitTarget::EditorTabWidth,
                ),
            ),
            Row::new(
                "显示行号",
                "",
                Control::Toggle(cfg.editor_show_line_numbers, HitTarget::EditorLineNumbers),
            ),
            Row::new(
                "突出显示当前行",
                "",
                Control::Toggle(
                    cfg.editor_highlight_active_line,
                    HitTarget::EditorHighlightLine,
                ),
            ),
        ],
    );
}

/// What the theme gallery currently shows.
pub struct Gallery<'a> {
    pub packs: &'a [spui_ui::theme::InstalledThemeInfo],
    pub filter: ThemeFilter,
    pub search: &'a str,
    pub search_focused: bool,
    pub page: usize,
    pub expanded: bool,
}

pub fn appearance(p: &mut PageUi<'_>, cfg: &DesktopConfig, gallery: &Gallery<'_>) {
    let card = p.surface("", 148);
    for (i, (mode, label)) in [(ThemeMode::Light, "浅色"), (ThemeMode::Dark, "深色")]
        .into_iter()
        .enumerate()
    {
        let (w, h) = (148, 88);
        let x = card.x + card.w / 2 - w - 14 + i as i32 * (w + 28);
        let preview = Rect::new(x, card.y + 18, w, h);
        let target = HitTarget::ThemeMode(mode);
        draw_mode_preview(p, preview, mode, cfg.accent);
        let selected = cfg.mode == mode;
        if selected {
            p.canvas
                .rounded_border(preview.expand(3), 9, p.theme.accent, 1.0, 2);
        } else if p.hover == Some(target) {
            p.canvas
                .rounded_border(preview.expand(2), 8, p.theme.text_dim, 1.0, 1);
        }
        let face = if selected { Face::Bold } else { Face::Ui };
        let cx = (x + w / 2) as f32;
        let baseline = (preview.bottom() + 25) as f32;
        let ink = p.theme.text;
        p.text
            .draw_centered(p.canvas, label, cx, baseline, 13.0, ink, face);
        p.hit(Rect::new(x, preview.y, w, h + 32), target);
    }

    p.group(
        "",
        &[
            Row::new(
                "强调色",
                "",
                Control::Swatches(&ACCENT_PRESETS, cfg.accent, HitTarget::Accent),
            ),
            Row::new(
                "文字大小",
                "",
                Control::Segments(
                    &["小", "标准", "大"],
                    nearest_preset_index(&FONT_SCALES, i64::from(cfg.font_scale)),
                    HitTarget::FontScale,
                ),
            ),
        ],
    );

    theme_gallery(p, cfg, gallery);

    let mut rows = Vec::new();
    if spui_ui::launch::resolve_binary("space-store").is_some() {
        rows.push(Row::new(
            "从商店获取主题",
            "",
            Control::Link(HitTarget::ThemeStore),
        ));
    }
    rows.push(Row::new(
        "重新读取已安装的主题",
        "",
        Control::Button("刷新", HitTarget::ThemeRefresh),
    ));
    p.group("", &rows);
}

/// A small window on a desktop, in the colours of `mode`.
fn draw_mode_preview(p: &mut PageUi<'_>, r: Rect, mode: ThemeMode, accent: u32) {
    let (desk, window, bar, line) = if mode == ThemeMode::Dark {
        (0x101114, 0x26272c, 0x34353b, 0x8b8d96)
    } else {
        (0xd5dae3, 0xffffff, 0xeceef2, 0xa3a7b1)
    };
    p.canvas.rounded_rect(r, 6, desk, 1.0);
    let w = Rect::new(r.x + 22, r.y + 14, r.w - 44, r.h - 28);
    p.canvas.rounded_rect(w, 4, window, 1.0);
    p.canvas
        .rounded_rect(Rect::new(w.x, w.y, w.w, 12), 4, bar, 1.0);
    p.canvas
        .rounded_rect(Rect::new(w.x + 10, w.y + 22, 34, 6), 3, accent, 1.0);
    for (i, len) in [70, 52].into_iter().enumerate() {
        let y = w.y + 35 + i as i32 * 9;
        p.canvas
            .rounded_rect(Rect::new(w.x + 10, y, len, 4), 2, line, 1.0);
    }
}

fn theme_gallery(p: &mut PageUi<'_>, cfg: &DesktopConfig, gallery: &Gallery<'_>) {
    let packs = gallery.packs;
    let external = packs.iter().position(|pack| pack.id == cfg.theme_id);
    let builtin = external.is_none().then(|| {
        let fallback = ThemePreset::from_style(cfg.theme_style);
        THEME_PRESETS
            .iter()
            .position(|preset| preset.id() == cfg.theme_id)
            .or_else(|| THEME_PRESETS.iter().position(|preset| *preset == fallback))
            .unwrap_or(0)
    });

    let items = filter_theme_gallery(packs, gallery.filter, gallery.search);
    let cols = gallery_cols_for_card_w(p.w);
    let per_page = cols as usize * 2;
    let (page, pages, range) =
        paginate_theme_gallery(items.len(), gallery.page, per_page, gallery.expanded);
    let shown = &items[range];
    let paged = items.len() > per_page;

    let (gap, toolbar_h, preview_h) = (12, 52, 78);
    let cell_h = preview_h + 46;
    let rows = (shown.len() as i32 + cols - 1) / cols;
    let grid_h = if rows == 0 {
        80
    } else {
        rows * (cell_h + gap) + 4
    };
    let footer_h = if paged { 46 } else { 0 };
    let card = p.surface("主题", toolbar_h + grid_h + footer_h);

    let search_w = if packs.is_empty() { card.w - PAD * 2 } else { 210 };
    let search = Rect::new(card.right() - PAD - search_w, card.y + 12, search_w, 30);
    ui::text_input(
        p.canvas,
        p.text,
        p.theme,
        search,
        gallery.search,
        "搜索主题",
        gallery.search_focused,
        Some(Icon::Search),
    );
    p.hit(search, HitTarget::ThemeSearchInput);
    if !gallery.search.is_empty() {
        let clear = Rect::new(search.right() - 28, search.y + 3, 24, 24);
        if p.hover == Some(HitTarget::ThemeSearchClear) {
            p.canvas.rounded_rect(clear, 4, p.theme.text, 0.10);
        }
        let (cx, cy) = (clear.x + 12, clear.y + 12);
        let ink = p.theme.text_dim;
        p.canvas.line(cx - 4, cy - 4, cx + 4, cy + 4, ink, 1.0);
        p.canvas.line(cx - 4, cy + 4, cx + 4, cy - 4, ink, 1.0);
        p.hit(clear, HitTarget::ThemeSearchClear);
    }
    // Without extension packs there is nothing to tell apart.
    if !packs.is_empty() {
        let mut x = card.x + PAD;
        for filter in [ThemeFilter::All, ThemeFilter::Builtin, ThemeFilter::External] {
            let label = filter.label();
            let w = p.text.measure(label, 12.0, Face::Ui).ceil() as i32 + 24;
            let pill = Rect::new(x, card.y + 13, w, 28);
            let target = HitTarget::ThemeFilter(filter);
            let active = gallery.filter == filter;
            let hovered = p.hover == Some(target);
            let ink = ui::filter_pill(p.canvas, p.theme, pill, active, hovered);
            let (cx, baseline) = ((x + w / 2) as f32, (pill.y + 18) as f32);
            p.text
                .draw_centered(p.canvas, label, cx, baseline, 12.0, ink, Face::Ui);
            p.hit(pill, target);
            x += w + 6;
        }
    }

    let top = card.y + toolbar_h;
    if shown.is_empty() {
        let cx = (card.x + card.w / 2) as f32;
        let dim = p.theme.text_muted;
        let baseline = (top + 40) as f32;
        p.text
            .draw_centered(p.canvas, "没有匹配的主题", cx, baseline, 13.0, dim, Face::Ui);
    }
    let cell_w = (card.w - PAD * 2 - gap * (cols - 1)) / cols;
    for (slot, &item) in shown.iter().enumerate() {
        let (col, row) = (slot as i32 % cols, slot as i32 / cols);
        let cell = Rect::new(
            card.x + PAD + col * (cell_w + gap),
            top + row * (cell_h + gap),
            cell_w,
            cell_h,
        );
        let (name, selected, target) = match item {
            GalleryThemeItem::Builtin(i) => (
                THEME_PRESETS[i].name(),
                builtin == Some(i),
                HitTarget::ThemePreset(i),
            ),
            GalleryThemeItem::External(i) => (
                packs[i].name.as_str(),
                external == Some(i),
                HitTarget::ExternalTheme(i),
            ),
        };
        let hovered = p.hover == Some(target);
        ui::selectable_card(p.canvas, p.theme, cell, selected, hovered);
        let preview_w = (cell_w - 20).min(150);
        let preview = Rect::new(
            cell.x + (cell_w - preview_w) / 2,
            cell.y + 10,
            preview_w,
            preview_h,
        );
        draw_theme_mini_preview(p.canvas, p.theme, preview, item, packs);
        let (ink, face) = if selected {
            (p.theme.accent, Face::Bold)
        } else {
            (p.theme.text, Face::Ui)
        };
        let name = p.text.truncate(name, (cell_w - 16) as f32, 12.5, face);
        let cx = (cell.x + cell_w / 2) as f32;
        let baseline = (cell.bottom() - 13) as f32;
        p.text
            .draw_centered(p.canvas, &name, cx, baseline, 12.5, ink, face);
        p.hit(cell, target);
    }

    if !paged {
        return;
    }
    let footer = Rect::new(card.x, card.bottom() - footer_h, card.w, footer_h);
    draw_row_divider(p.canvas, p.theme, card.x, card.w, footer.y);
    let label = if gallery.expanded { "分页显示" } else { "全部显示" };
    p.row_button(footer, label, HitTarget::ThemeExpandToggle);
    if gallery.expanded {
        return;
    }
    let y = footer.y + (footer_h - 30) / 2;
    let previous = Rect::new(card.x + PAD, y, 76, 30);
    let next = Rect::new(previous.right() + 68, y, 76, 30);
    for (r, label, enabled, target) in [
        (previous, "上一页", page > 0, HitTarget::ThemePagePrev),
        (next, "下一页", page + 1 < pages, HitTarget::ThemePageNext),
    ] {
        if enabled {
            let hovered = p.hover == Some(target);
            ui::button(p.canvas, p.text, p.theme, r, label, None, false, hovered);
            p.hit(r, target);
        }
    }
    let position = format!("{} / {pages}", page + 1);
    let cx = (previous.right() + 34) as f32;
    let dim = p.theme.text_dim;
    p.text
        .draw_centered(p.canvas, &position, cx, (y + 19) as f32, 12.0, dim, Face::Ui);
}

pub fn network(p: &mut PageUi<'_>, cfg: &DesktopConfig, net: &NetPageState) {
    let st = &net.status;
    let state = if !st.has_device {
        "没有检测到有线网卡"
    } else if !st.daemon_running {
        "网络服务没有运行"
    } else if !cfg.net_enabled {
        "已关闭"
    } else if !st.carrier {
        "网线未插入"
    } else {
        st.device_state.label_zh()
    };
    p.group(
        "",
        &[Row::new(
            "以太网",
            state,
            Control::Toggle(cfg.net_enabled, HitTarget::NetEnabled),
        )],
    );

    let manual = cfg.net_mode == NetMode::Static;
    let mut rows = vec![Row::new(
        "IP 地址分配",
        "",
        Control::Segments(&["自动", "手动"], usize::from(manual), HitTarget::NetMode),
    )];
    if manual {
        for (i, (title, example)) in [
            ("IP 地址", "10.0.2.15"),
            ("子网掩码", "255.255.255.0 或 24"),
            ("网关", "可以留空"),
            ("DNS 服务器", "10.0.2.3"),
        ]
        .into_iter()
        .enumerate()
        {
            let focused = net.focused == Some(i);
            let control =
                Control::Input(&net.inputs[i], example, focused, HitTarget::NetInput(i));
            rows.push(Row::new(title, "", control));
        }
        rows.push(Row::new(
            "更改在应用后生效",
            "",
            Control::Button("应用", HitTarget::NetApply),
        ));
    }
    p.group("IPv4", &rows);
    if !st.has_device {
        return;
    }

    let or_none = |value: Option<String>| value.unwrap_or_else(|| "无".to_string());
    let address = or_none(st.ipv4.map(|(ip, prefix)| format!("{ip}/{prefix}")));
    let gateway = or_none(st.gateway.map(|ip| ip.to_string()));
    let dns = or_none(st.dns.map(|ip| ip.to_string()));
    let ipv6 = or_none(st.ipv6_ll.map(|(ip, prefix)| format!("{ip}/{prefix}")));
    let mac = st.mac.to_string();
    let received = uxconf::net::NetStatus::format_bytes(st.rx_bytes);
    let sent = uxconf::net::NetStatus::format_bytes(st.tx_bytes);
    p.group(
        "连接信息",
        &[
            Row::new("IPv4 地址", "", Control::Value(&address)),
            Row::new("网关", "", Control::Value(&gateway)),
            Row::new("DNS 服务器", "", Control::Value(&dns)),
            Row::new("IPv6 地址", "", Control::Value(&ipv6)),
            Row::new("MAC 地址", "", Control::Value(&mac)),
            Row::new("接口名称", "", Control::Value(&st.ifname)),
            Row::new("已接收", "", Control::Value(&received)),
            Row::new("已发送", "", Control::Value(&sent)),
        ],
    );

    let lease = if st.lease_secs > 0 {
        format!("当前地址的剩余有效时间：{}", duration_label(st.lease_remaining_secs.into()))
    } else {
        String::new()
    };
    let mut rows = vec![Row::new(
        "测试到网关的连接",
        &net.ping_note,
        Control::Button("测试", HitTarget::NetPingGateway),
    )];
    if cfg.net_enabled && !manual {
        rows.push(Row::new(
            "重新获取 IP 地址",
            &lease,
            Control::Button("续订", HitTarget::NetRenew),
        ));
    }
    rows.push(Row::new(
        "重新读取网络状态",
        "",
        Control::Button("刷新", HitTarget::NetRefresh),
    ));
    p.group("疑难解答", &rows);
}

pub fn duration_label(secs: u64) -> String {
    match (secs / 3600, secs % 3600 / 60) {
        (0, 0) => "不到 1 分钟".to_string(),
        (0, minutes) => format!("{minutes} 分钟"),
        (hours, 0) => format!("{hours} 小时"),
        (hours, minutes) => format!("{hours} 小时 {minutes} 分钟"),
    }
}

pub fn logs(p: &mut PageUi<'_>, cfg: &DesktopConfig, log: &LogViewerState) {
    let filter = match log.filter {
        LogFilterType::All => 0,
        LogFilterType::Kernel => 1,
        LogFilterType::Services => 2,
        LogFilterType::ErrorsWarns => 3,
    };
    let count = format!("本次启动共 {} 条记录", log.total_count);
    let problems = match (log.error_count, log.warn_count) {
        (0, 0) => "没有错误或警告".to_string(),
        (errors, 0) => format!("{errors} 个错误"),
        (0, warnings) => format!("{warnings} 个警告"),
        (errors, warnings) => format!("{errors} 个错误，{warnings} 个警告"),
    };
    p.group(
        "",
        &[
            Row::new(
                &count,
                &problems,
                Control::Button("刷新", HitTarget::LogRefresh),
            ),
            Row::new("已运行", "", Control::Value(&log.uptime_str)),
            Row::new(
                "保留启动日志框",
                "启动后继续在屏幕右下角显示",
                Control::Toggle(cfg.display_log_overlay, HitTarget::LogOverlay),
            ),
            Row::new(
                "显示",
                "",
                Control::Segments(
                    &["全部", "内核", "服务", "错误和警告"],
                    filter,
                    HitTarget::LogFilter,
                ),
            ),
        ],
    );

    let shown: Vec<(usize, &SystemLogEntry)> = log
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| match log.filter {
            LogFilterType::All => true,
            LogFilterType::Kernel => entry.unit == "kernel",
            LogFilterType::Services => entry.unit != "kernel",
            LogFilterType::ErrorsWarns => entry.prio <= 4,
        })
        .collect();
    if shown.is_empty() {
        let card = p.surface("", 72);
        let (cx, baseline) = ((card.x + card.w / 2) as f32, (card.y + 41) as f32);
        let dim = p.theme.text_muted;
        p.text
            .draw_centered(p.canvas, "没有记录", cx, baseline, 13.0, dim, Face::Ui);
        return;
    }

    let (row_h, line_h) = (28, 18);
    // The selected entry unfolds to its full message.
    let message: Vec<String> = log
        .selected
        .filter(|selected| shown.iter().any(|(i, _)| i == selected))
        .map(|selected| wrap_text(p.text, &log.entries[selected].message, p.w - PAD * 2))
        .unwrap_or_default();
    let detail_h = if message.is_empty() {
        0
    } else {
        (message.len() as i32 + 1) * line_h + 16
    };
    let card = p.surface("", shown.len() as i32 * row_h + detail_h + 12);
    let mut y = card.y + 6;
    for (index, entry) in shown {
        let selected = log.selected == Some(index);
        let r = Rect::new(card.x + 4, y, card.w - 8, row_h);
        y += row_h + if selected { detail_h } else { 0 };
        if y < p.viewport.y || r.y > p.viewport.bottom() {
            continue;
        }
        let target = HitTarget::LogSelect(index);
        let hovered = p.hover == Some(target);
        let ink = ui::list_item_bg(p.canvas, p.theme, r, selected, hovered);
        p.hit(r, target);
        let mark = match entry.prio {
            0..=3 => Some(p.theme.danger),
            4 => Some(p.theme.warning),
            _ => None,
        };
        let baseline = (r.y + 18) as f32;
        if let Some(color) = mark {
            let (cx, cy) = ((r.x + 11) as f32, (r.y + row_h / 2) as f32);
            p.canvas.circle(cx, cy, 3.0, color, 1.0);
        }
        let time = format!("{:.3}", entry.mono_us as f64 / 1e6);
        p.text.draw_alpha(
            p.canvas,
            &time,
            (r.x + 22) as f32,
            baseline,
            11.0,
            ink,
            0.65,
            Face::Mono,
        );
        let tag = p.text.truncate(&entry.tag, 104.0, 11.5, Face::Ui);
        p.text.draw_alpha(
            p.canvas,
            &tag,
            (r.x + 96) as f32,
            baseline,
            11.5,
            ink,
            0.8,
            Face::Ui,
        );
        let first_line = entry.message.lines().next().unwrap_or_default();
        let room = (r.w - 208 - 8) as f32;
        let line = p.text.truncate(first_line, room, 11.5, Face::Ui);
        p.text.draw(
            p.canvas,
            &line,
            (r.x + 208) as f32,
            baseline,
            11.5,
            ink,
            Face::Ui,
        );

        if selected {
            let level = match entry.prio {
                0..=3 => "错误",
                4 => "警告",
                5 | 6 => "信息",
                _ => "调试",
            };
            let x = (card.x + PAD) as f32;
            let mut baseline = (r.bottom() + 20) as f32;
            let (ink, dim) = (p.theme.text, p.theme.text_dim);
            let origin = format!("{level}，来自 {}", entry.unit);
            p.text
                .draw(p.canvas, &origin, x, baseline, 11.5, dim, Face::Ui);
            for line in &message {
                baseline += line_h as f32;
                p.text
                    .draw(p.canvas, line, x, baseline, 11.5, ink, Face::Mono);
            }
        }
    }
}

/// Break monospaced text into lines no wider than `width`.
fn wrap_text(text: &mut TextRenderer, message: &str, width: i32) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in message.lines() {
        let mut line = String::new();
        let mut used = 0.0;
        for ch in paragraph.chars() {
            let advance = text.measure(ch.encode_utf8(&mut [0; 4]), 11.5, Face::Mono);
            if used + advance > width as f32 && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                used = 0.0;
            }
            line.push(ch);
            used += advance;
        }
        lines.push(line);
    }
    lines
}
