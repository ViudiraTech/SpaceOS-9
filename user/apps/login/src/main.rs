/*
 *
 *       user/apps/login/src/main.rs
 *       SPUI 4.0 local session and Unix account manager
 *
 *       2026/10/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Displays active local session identity (`uid`/`gid` and `/etc/passwd`
//! accounts) in a compact native dialog without dark-navy splash gradients.

use spui_ui::launch;
use spui_ui::app::{App, UiEvent};
use spui_ui::draw::{Canvas, Rect};
use spui_ui::icons::{self, Icon};
use spui_ui::text::{Face, TextRenderer};
use spui_ui::theme::Theme;
use spui_ui::ui;
use spui_ui::x11::Result;
use std::fs;

struct AccountInfo {
    name: String,
    uid: u32,
    home: String,
    shell: String,
}

fn read_accounts() -> Vec<AccountInfo> {
    let raw = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let mut out = Vec::new();
    for line in raw.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 7 {
            if let Ok(uid) = parts[2].parse::<u32>() {
                out.push(AccountInfo {
                    name: parts[0].to_string(),
                    uid,
                    home: parts[5].to_string(),
                    shell: parts[6].to_string(),
                });
            }
        }
    }
    if out.is_empty() {
        out.push(AccountInfo {
            name: "root".to_string(),
            uid: 0,
            home: "/root".to_string(),
            shell: "/bin/sh".to_string(),
        });
    }
    out
}

fn input_rect(content: Rect) -> Rect {
    Rect::new(content.x + 22, content.y + 194, content.w - 134, 32)
}

fn action_btn_rect(content: Rect) -> Rect {
    Rect::new(content.right() - 102, content.y + 194, 80, 32)
}

fn run() -> Result<()> {
    let mut app = App::new("会话账户", Icon::Login, 500, 340)?;
    app.min_width = 440;
    app.min_height = 320;

    let euid = unsafe { libc::geteuid() };
    let accounts = read_accounts();
    let current_user = accounts
        .iter()
        .find(|a| a.uid == euid)
        .map(|a| a.name.clone())
        .unwrap_or_else(|| format!("uid:{euid}"));

    let mut query = current_user.clone();
    let mut focused = true;
    let mut btn_hover = false;
    let mut status = format!("当前登录的是 {current_user}，UID {euid}");

    loop {
        if app.close {
            break;
        }
        for event in app.pump()? {
            let content = app.content();
            match event {
                UiEvent::Close => app.request_close(),
                UiEvent::Expose | UiEvent::Configure { .. } | UiEvent::ConfigChanged => {
                    app.needs_redraw = true;
                }
                UiEvent::Motion { x, y, .. } => {
                    let h = action_btn_rect(content).contains(x, y);
                    if h != btn_hover {
                        btn_hover = h;
                        app.needs_redraw = true;
                    }
                }
                UiEvent::Button {
                    x,
                    y,
                    button: 1,
                    down: true,
                    ..
                } if content.contains(x, y) => {
                    focused = input_rect(content).contains(x, y);
                    app.set_ime_focus(focused);
                    if action_btn_rect(content).contains(x, y) {
                        status = inspect_or_open(&accounts, query.trim(), euid);
                    }
                    app.needs_redraw = true;
                }
                UiEvent::CommitText(s) if focused => {
                    query.push_str(&s);
                    app.needs_redraw = true;
                }
                UiEvent::Preedit(_) => app.needs_redraw = true,
                UiEvent::Key(key) => {
                    if key.is_backspace() && focused {
                        query.pop();
                        app.needs_redraw = true;
                    } else if key.is_enter() {
                        status = inspect_or_open(&accounts, query.trim(), euid);
                        app.needs_redraw = true;
                    } else if focused {
                        if let Some(ch) = key.text().filter(|c| !c.is_control()) {
                            query.push(ch);
                            app.needs_redraw = true;
                        }
                    }
                }
                _ => {}
            }
        }

        if app.needs_redraw {
            let caret = draw_login(
                &mut app.canvas,
                &mut app.text,
                &app.theme,
                &accounts,
                euid,
                &query,
                &app.ime_preedit,
                focused,
                btn_hover,
                &status,
            );
            app.set_ime_spot(caret);
            app.draw_chrome();
            app.present()?;
        }
    }
    Ok(())
}

fn inspect_or_open(accounts: &[AccountInfo], target: &str, euid: u32) -> String {
    if target.is_empty() {
        return "请输入账户名".to_string();
    }
    if let Some(acc) = accounts.iter().find(|a| a.name == target) {
        if acc.uid == euid {
            match launch::open("spui-term", &[&acc.home]) {
                Ok(()) => format!("已在 {} 打开终端", acc.home),
                Err(e) => format!("无法打开终端：{e}"),
            }
        } else {
            format!(
                "{}：UID {}，主目录 {}，Shell {}",
                acc.name, acc.uid, acc.home, acc.shell
            )
        }
    } else {
        format!("没有名为 {target} 的账户")
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_login(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    theme: &Theme,
    accounts: &[AccountInfo],
    euid: u32,
    query: &str,
    ime_preedit: &str,
    focused: bool,
    btn_hover: bool,
    status: &str,
) -> Rect {
    let w = canvas.width as i32;
    canvas.clear(theme.window);
    let bw = theme.window_border_width();
    let th = theme.titlebar_height();
    let content = Rect::new(
        bw,
        th,
        (w - bw * 2).max(1),
        (canvas.height as i32 - th - bw).max(1),
    );

    let card = Rect::new(content.x + 18, content.y + 16, content.w - 36, 152);
    ui::card(canvas, theme, card);
    icons::draw(canvas, Icon::Login, card.x + 16, card.y + 16, 36, None);
    text.draw(
        canvas,
        "本地会话账户",
        (card.x + 64) as f32,
        (card.y + 32) as f32,
        15.0,
        theme.text,
        Face::Bold,
    );
    text.draw(
        canvas,
        "这台电脑上的账户",
        (card.x + 64) as f32,
        (card.y + 52) as f32,
        11.5,
        theme.text_muted,
        Face::Ui,
    );

    for (idx, acc) in accounts.iter().take(3).enumerate() {
        let ry = card.y + 68 + idx as i32 * 26;
        let is_cur = acc.uid == euid;
        let row_fg = if theme.is_vortexglass() && is_cur {
            ui::list_item_bg(
                canvas,
                theme,
                Rect::new(card.x + 12, ry + 1, card.w - 24, 24),
                true,
                false,
            )
        } else if is_cur {
            theme.text
        } else {
            theme.text_dim
        };
        let line = format!(
            "{}    UID {}    {}    {}",
            acc.name, acc.uid, acc.home, acc.shell
        );
        text.draw(
            canvas,
            &line,
            (card.x + 18) as f32,
            (ry + 16) as f32,
            12.0,
            row_fg,
            Face::Mono,
        );
        if is_cur {
            text.draw_right(
                canvas,
                "当前会话",
                (card.right() - 16) as f32,
                (ry + 16) as f32,
                11.0,
                theme.accent,
                Face::Bold,
            );
        }
    }

    text.draw(
        canvas,
        "查询账户或打开终端",
        (content.x + 22) as f32,
        (content.y + 186) as f32,
        11.5,
        theme.text_muted,
        Face::Ui,
    );
    let caret = ui::text_input_ime(
        canvas,
        text,
        theme,
        input_rect(content),
        query,
        ime_preedit,
        "账户名",
        focused,
        None,
    );
    ui::button(
        canvas,
        text,
        theme,
        action_btn_rect(content),
        "打开",
        None,
        true,
        btn_hover,
    );

    let shown = text.truncate(status, (content.w - 44) as f32, 11.5, Face::Ui);
    text.draw(
        canvas,
        &shown,
        (content.x + 22) as f32,
        (content.y + 252) as f32,
        11.5,
        theme.text_dim,
        Face::Ui,
    );
    caret
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("spui-login: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
