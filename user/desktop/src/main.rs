/*
 *
 *       user/desktop/src/main.rs
 *       SPUI 4.0 desktop shell and display manager entry point
 *
 *       2026/10/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Hosts the shell (`shell`), the display manager (`ddm`) and the full-screen
//! session screens the display manager starts (`greeter`, `oobe`,
//! `power-splash`). Applications are programs of their own under `user/apps`;
//! the shell finds them through their `.desktop` files.

mod compositor;
mod ddm;
mod desktop_entries;
mod gpu3d;
mod session;
mod shell;
mod start_screen;
mod xprobe;

use spui_ui::{draw, icons, sound, text, theme, ui, vortex, x11};
use uxconf::initsys;

use std::process::ExitCode;

fn run_external_helper(helper: &str, pkg: &str, args: &[String]) -> ExitCode {
    if !std::path::Path::new(helper).is_file() {
        eprintln!("spui: {helper} 未安装，请先安装 {pkg} 软件包");
        return ExitCode::FAILURE;
    }
    match std::process::Command::new(helper).args(args).status() {
        Ok(status) => ExitCode::from(status.code().unwrap_or(1) as u8),
        Err(error) => {
            eprintln!("spui: 无法启动 {helper}: {error}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().collect();
    let mode = arguments.get(1).map(String::as_str).unwrap_or("shell");
    if matches!(mode, "auth" | "askpass") {
        return run_external_helper(
            "/usr/bin/spui-askpass",
            "spui-askpass",
            arguments.get(2..).unwrap_or(&[]),
        );
    }
    let result = match mode {
        "shell" => shell::Shell::run(),
        "greeter" => session::greeter::run(arguments.get(2..).unwrap_or(&[])),
        "oobe" => session::oobe::run(arguments.get(2..).unwrap_or(&[])),
        "power-splash" => session::power_splash::run(arguments.get(2..).unwrap_or(&[])),
        "ddm" => ddm::run(arguments.get(2..).unwrap_or(&[])).map_err(|error| {
            Box::new(std::io::Error::new(std::io::ErrorKind::Other, error))
                as Box<dyn std::error::Error>
        }),
        "xprobe" => xprobe::run(arguments.get(2..).unwrap_or(&[])),
        "gpu-probe" => gpu3d::run_probe_cli(),
        "version" => {
            println!("SPUI 4.0 (SpaceOS-9)");
            Ok(())
        }
        other => {
            eprintln!("spui: unknown mode {other:?}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("spui: {error}");
            ExitCode::FAILURE
        }
    }
}
