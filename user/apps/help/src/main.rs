/*
 *
 *       user/apps/help/src/main.rs
 *       SPUI 4.0 Help & System Manual: offline guide, shortcut index and architecture overview
 *
 *       2026/11/01 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Built-in offline documentation and manual viewer for SpaceOS 9.
//! Provides categorized guide pages covering desktop shortcuts, CLI utility
//! usage, `uxconfd` administration, and SpaceKernel architectural concepts.

use spui_ui::app::{App, UiEvent};
use spui_ui::draw::{Canvas, Rect};
use spui_ui::icons::Icon;
use spui_ui::text::{Face, TextRenderer};
use spui_ui::theme::Theme;
use spui_ui::ui;
use spui_ui::x11::{CursorKind, Result};

const SIDEBAR_W: i32 = 196;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Topic {
    Welcome,
    Shortcuts,
    CommandLine,
    UxConf,
    Architecture,
}

const TOPICS: [(Topic, &str); 5] = [
    (Topic::Welcome, "开始使用"),
    (Topic::Shortcuts, "桌面和快捷键"),
    (Topic::CommandLine, "命令行"),
    (Topic::UxConf, "配置服务"),
    (Topic::Architecture, "内核"),
];

struct Section {
    title: &'static str,
    paragraphs: &'static [&'static str],
    bullets: &'static [&'static str],
    code_snippet: Option<&'static str>,
}

fn topic_content(topic: Topic) -> (&'static str, &'static [Section]) {
    match topic {
        Topic::Welcome => (
            "开始使用",
            &[
                Section {
                    title: "打开应用",
                    paragraphs: &[
                        "点击“开始”按钮，然后点击应用图标，或者直接输入名称搜索。搜索也能找到设置里的各个页面。",
                    ],
                    bullets: &[
                        "右键点击应用，可以把它固定到开始屏幕，或更改磁贴大小。",
                        "右键点击桌面空白处，可以打开终端或更换壁纸。",
                    ],
                    code_snippet: None,
                },
                Section {
                    title: "更改设置",
                    paragraphs: &[
                        "壁纸、主题、字体、网络和声音都在“设置”里，更改后立即生效。",
                    ],
                    bullets: &[],
                    code_snippet: None,
                },
                Section {
                    title: "安装软件",
                    paragraphs: &[
                        "在“商店”里可以安装和更新软件。命令行里对应的工具是 spk。",
                    ],
                    bullets: &[],
                    code_snippet: None,
                },
            ],
        ),
        Topic::Shortcuts => (
            "桌面和快捷键",
            &[
                Section {
                    title: "窗口",
                    paragraphs: &[],
                    bullets: &[
                        "双击标题栏：最大化或还原。可以在“设置”的“窗口”页更改。",
                        "拖动标题栏：移动窗口。",
                        "拖动窗口边缘：调整大小。",
                    ],
                    code_snippet: None,
                },
                Section {
                    title: "图片",
                    paragraphs: &[],
                    bullets: &[
                        "左右方向键：上一张、下一张",
                        "滚轮：缩放",
                        "R：旋转",
                        "0：适应窗口",
                    ],
                    code_snippet: None,
                },
                Section {
                    title: "终端",
                    paragraphs: &[],
                    bullets: &[
                        "Shift+PageUp、Shift+PageDown：翻看之前的输出",
                        "Ctrl+Shift+C、Ctrl+Shift+V：复制、粘贴",
                    ],
                    code_snippet: None,
                },
                Section {
                    title: "音乐",
                    paragraphs: &[],
                    bullets: &[
                        "空格：播放或暂停",
                        "左右方向键：后退、前进 5 秒",
                        "M：静音",
                    ],
                    code_snippet: None,
                },
                Section {
                    title: "扫雷",
                    paragraphs: &[],
                    bullets: &[
                        "H：走一步",
                        "A：自动完成",
                        "P：显示概率",
                        "G：切换无猜模式",
                    ],
                    code_snippet: None,
                },
                Section {
                    title: "计算器",
                    paragraphs: &[],
                    bullets: &[
                        "Enter：计算结果",
                        "Esc：清空",
                    ],
                    code_snippet: None,
                },
            ],
        ),
        Topic::CommandLine => (
            "命令行",
            &[
                Section {
                    title: "常用工具",
                    paragraphs: &[],
                    bullets: &[
                        "fastfetch：显示系统信息",
                        "htop：查看和结束进程",
                        "tree：以树状列出文件夹",
                        "file：识别文件类型",
                        "nano：编辑文本文件",
                    ],
                    code_snippet: Some(
                        "fastfetch\n\
                         tree -L 2 /usr/share/spui",
                    ),
                },
                Section {
                    title: "从终端打开应用",
                    paragraphs: &[
                        "每个桌面应用都是独立的程序，名称以 spui- 开头。",
                    ],
                    bullets: &[
                        "spui-files、spui-term、spui-edit：文件、终端、文本编辑器",
                        "spui-monitor、spui-calc：系统监视器、计算器",
                        "spui-view <图片路径>：打开一张图片",
                        "spui-settings [页面]：打开设置，例如 spui-settings network",
                    ],
                    code_snippet: Some(
                        "spui-view /usr/share/spui/wallpapers/alpine-peaks.jpg &",
                    ),
                },
            ],
        ),
        Topic::UxConf => (
            "配置服务",
            &[
                Section {
                    title: "设置保存在哪里",
                    paragraphs: &[
                        "桌面设置由 uxconfd 服务管理，按频道和属性路径存放。",
                    ],
                    bullets: &[
                        "/etc/uxconf/channels：系统默认值",
                        "/var/lib/uxconf/channels：你更改过的设置",
                    ],
                    code_snippet: None,
                },
                Section {
                    title: "用 uxconf-query 查看和更改",
                    paragraphs: &[],
                    bullets: &[],
                    code_snippet: Some(
                        "# 列出所有频道\n\
                         uxconf-query -l\n\
                         \n\
                         # 查看外观频道的全部属性\n\
                         uxconf-query -c appearance -l -v\n\
                         \n\
                         # 改用浅色\n\
                         uxconf-query -c appearance -p /theme/mode -s light\n\
                         \n\
                         # 持续显示设置的变化\n\
                         uxconf-query -m",
                    ),
                },
            ],
        ),
        Topic::Architecture => (
            "内核",
            &[
                Section {
                    title: "SpaceKernel",
                    paragraphs: &[
                        "SpaceKernel 是宏内核，调度、内存、文件系统、驱动和网络都在内核中运行，并提供与 Linux 兼容的系统调用。",
                    ],
                    bullets: &[
                        "支持 x86_64、AArch64 和 RISC-V 64",
                        "支持带日志的 ext4 文件系统",
                        "系统服务由 systemd 管理",
                    ],
                    code_snippet: Some(
                        "uname -a",
                    ),
                },
            ],
        ),
    }
}

fn run() -> Result<()> {
    let mut app = App::new("帮助", Icon::Help, 760, 500)?;
    app.min_width = 640;
    app.min_height = 420;

    let mut current_topic = Topic::Welcome;
    let mut scroll = ui::SmoothScroll::new("help_scroll");
    let mut hover_topic: Option<usize> = None;

    loop {
        if app.close {
            break;
        }

        if app.needs_redraw {
            let content = app.content();
            let vp_h = (content.h - 1).max(1);
            let total_h = draw_help(
                &mut app.canvas,
                &mut app.text,
                &app.theme,
                current_topic,
                &mut scroll,
                hover_topic,
                content,
            );
            let track = Rect::new(
                content.right() - ui::SCROLLBAR_HIT_W - 2,
                content.y + 5,
                ui::SCROLLBAR_HIT_W,
                (vp_h - 8).max(8),
            );
            scroll.set_bounds(vp_h as f32, total_h as f32, track);
            app.draw_chrome();
            app.present()?;
        }

        for event in app.pump_with_fd(None, 60)?.0 {
            let content = app.content();
            match event {
                UiEvent::Close => app.request_close(),
                UiEvent::Expose | UiEvent::Configure { .. } | UiEvent::ConfigChanged => {
                    app.needs_redraw = true;
                }
                UiEvent::Wheel { x, delta, .. } => {
                    if x >= content.x + SIDEBAR_W && scroll.wheel(delta as f32 * 22.0) {
                        app.needs_redraw = true;
                    }
                }
                UiEvent::Motion { x, y, .. } => {
                    if scroll.handle_motion(x, y) {
                        app.needs_redraw = true;
                    }
                    app.set_content_cursor(if scroll.is_hovered() || scroll.is_dragging() {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Default
                    });
                    if !scroll.is_dragging() {
                        let next_hover =
                            if x >= content.x && x < content.x + SIDEBAR_W && y >= content.y {
                                let idx = ((y - (content.y + 24)) / 38) as usize;
                                if idx < TOPICS.len() {
                                    Some(idx)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                        if next_hover != hover_topic {
                            hover_topic = next_hover;
                            app.needs_redraw = true;
                        }
                    }
                }
                UiEvent::Button {
                    x, y, button, down, ..
                } => {
                    if scroll.handle_button(x, y, button, down) {
                        app.needs_redraw = true;
                    } else if button == 1
                        && down
                        && content.contains(x, y)
                        && x < content.x + SIDEBAR_W
                    {
                        let idx = ((y - (content.y + 24)) / 38) as usize;
                        if idx < TOPICS.len() {
                            current_topic = TOPICS[idx].0;
                            scroll.snap_to(0.0);
                            spui_ui::sound::play(&app.config, spui_ui::sound::SystemSound::Click);
                            app.needs_redraw = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_help(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    theme: &Theme,
    topic: Topic,
    scroll: &mut ui::SmoothScroll,
    hover: Option<usize>,
    content: Rect,
) -> i32 {
    canvas.clear(theme.window);

    // Left navigation sidebar
    ui::sidebar_surface(
        canvas,
        theme,
        Rect::new(content.x, content.y, SIDEBAR_W, content.h),
    );

    text.draw(
        canvas,
        "帮助",
        (content.x + 18) as f32,
        (content.y + 22) as f32,
        11.0,
        theme.text_muted,
        Face::Bold,
    );

    for (i, (t, label)) in TOPICS.iter().enumerate() {
        let ry = content.y + 36 + i as i32 * 38;
        let r = Rect::new(content.x + 10, ry, SIDEBAR_W - 20, 32);
        let active = topic == *t;
        let fg = ui::list_item_bg(canvas, theme, r, active, hover == Some(i));
        text.draw(
            canvas,
            label,
            (r.x + 14) as f32,
            (r.y + 20) as f32,
            12.0,
            fg,
            if active { Face::Bold } else { Face::Ui },
        );
    }

    // Right content viewport
    let content_x = content.x + SIDEBAR_W + 28;
    let content_w = (content.right() - content_x - 30).max(360);
    let vp = Rect::new(
        content.x + SIDEBAR_W,
        content.y,
        (content.w - SIDEBAR_W).max(1),
        content.h,
    );
    let scroll_y = scroll.offset_i32();

    let (heading, sections) = topic_content(topic);
    let mut total_h = 0;

    canvas.with_clip(vp, |c| {
        let mut y = content.y + 28 - scroll_y;

        // Big Heading
        text.draw(
            c,
            heading,
            content_x as f32,
            (y + 18) as f32,
            18.0,
            theme.text,
            Face::Bold,
        );
        y += 36;
        c.fill(Rect::new(content_x, y, content_w, 1), theme.window_border);
        y += 20;

        for sec in sections {
            // Section Title
            text.draw(
                c,
                sec.title,
                content_x as f32,
                (y + 14) as f32,
                14.0,
                theme.text,
                Face::Bold,
            );
            y += 26;

            // Paragraphs
            for p in sec.paragraphs {
                let lines = wrap_text(text, p, content_w as f32, 12.0);
                for line in lines {
                    text.draw(
                        c,
                        &line,
                        content_x as f32,
                        (y + 14) as f32,
                        12.0,
                        theme.text_dim,
                        Face::Ui,
                    );
                    y += 20;
                }
                y += 6;
            }

            // Bullets
            for b in sec.bullets {
                c.circle(
                    (content_x + 6) as f32,
                    (y + 10) as f32,
                    2.5,
                    theme.accent,
                    1.0,
                );
                let lines = wrap_text(text, b, (content_w - 20) as f32, 12.0);
                for (l_idx, line) in lines.into_iter().enumerate() {
                    let bx = if l_idx == 0 {
                        content_x + 18
                    } else {
                        content_x + 18
                    };
                    text.draw(
                        c,
                        &line,
                        bx as f32,
                        (y + 14) as f32,
                        12.0,
                        theme.text,
                        Face::Ui,
                    );
                    y += 20;
                }
                y += 4;
            }

            // Code snippet card
            if let Some(code) = sec.code_snippet {
                y += 6;
                let code_lines: Vec<&str> = code.lines().collect();
                let card_h = code_lines.len() as i32 * 20 + 20;
                let card_r = Rect::new(content_x, y, content_w, card_h);
                ui::input_frame(c, theme, card_r, false);
                for (c_idx, c_line) in code_lines.into_iter().enumerate() {
                    let ly = card_r.y + 18 + c_idx as i32 * 20;
                    let is_comment = c_line.starts_with('#');
                    let fg = if is_comment {
                        theme.text_muted
                    } else {
                        theme.text
                    };
                    text.draw(
                        c,
                        c_line,
                        (card_r.x + 14) as f32,
                        ly as f32,
                        11.5,
                        fg,
                        Face::Mono,
                    );
                }
                y += card_h + 16;
            } else {
                y += 14;
            }
        }

        total_h = (y + scroll_y - (content.y + 28)).max(vp.h);
    });

    // Scrollbar
    let track = Rect::new(
        content.right() - ui::SCROLLBAR_HIT_W - 2,
        vp.y + 4,
        ui::SCROLLBAR_HIT_W,
        (vp.h - 8).max(8),
    );
    scroll.draw_v(canvas, theme, track, vp.h as f32, total_h as f32);

    total_h
}

fn wrap_text(text: &mut TextRenderer, input: &str, max_w: f32, font_size: f32) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();

    for ch in input.chars() {
        cur.push(ch);
        if text.measure(&cur, font_size, Face::Ui) > max_w {
            cur.pop();
            if !cur.is_empty() {
                out.push(cur.clone());
            }
            cur.clear();
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("spui-help: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
