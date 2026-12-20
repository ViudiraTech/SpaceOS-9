/*
 *
 *       user/desktop/src/uxconf/initsys.rs
 *       The one integration layer between SPUI and PID 1 (systemd or systemg)
 *
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! SpaceOS-9 boots either systemd or systemg as PID 1 (menuconfig: General
//! setup -> Init system). Everything in SPUI that needs the service manager
//! (power actions, restarting a service, the settings systemd delegates to
//! hostnamed/timedated/localed, the shutdown log) goes through this module,
//! which detects the running init once and talks to it natively:
//!
//! * systemd is detected the way `sd_booted(3)` does it, by the directory
//!   `/run/systemd/system/`, and driven through its own `systemctl` family.
//! * systemg is detected by its control socket `/run/systemg.sock` and
//!   driven over that socket's line protocol (`CMD [unit]\n` answered by
//!   `OK\n` or `ERR:<reason>\n`), so no systemg tool has to be installed
//!   next to systemd's.
//!
//! Callers ask for an operation, never which init is running.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

const SYSTEMD_RUNTIME: &str = "/run/systemd/system";
const SYSTEMG_SOCKET: &str = "/run/systemg.sock";
const SYSTEMCTL: &str = "/usr/bin/systemctl";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Init {
    Systemd,
    Systemg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Power {
    PowerOff,
    Reboot,
}

impl Power {
    fn systemctl_verb(self) -> &'static str {
        match self {
            Power::PowerOff => "poweroff",
            Power::Reboot => "reboot",
        }
    }

    fn systemg_command(self) -> &'static str {
        match self {
            Power::PowerOff => "POWEROFF",
            Power::Reboot => "REBOOT",
        }
    }
}

fn detect() -> Option<Init> {
    if Path::new(SYSTEMD_RUNTIME).is_dir() {
        Some(Init::Systemd)
    } else if Path::new(SYSTEMG_SOCKET).exists() {
        Some(Init::Systemg)
    } else {
        None
    }
}

/// The running init, detected once per process. `None` when neither is
/// PID 1 (a chroot, a test, or an init SPUI does not know).
pub fn current() -> Option<Init> {
    static CURRENT: OnceLock<Option<Init>> = OnceLock::new();
    *CURRENT.get_or_init(detect)
}

/// Name for messages and logs.
pub fn name() -> &'static str {
    match current() {
        Some(Init::Systemd) => "systemd",
        Some(Init::Systemg) => "systemg",
        None => "PID 1",
    }
}

/// Where the init writes the shutdown log the power splash follows.
pub fn shutdown_log_path() -> &'static str {
    match current() {
        Some(Init::Systemg) => "/run/systemg-shutdown.log",
        _ => "/run/systemd-shutdown.log",
    }
}

/// One request on systemg's control socket.
fn systemg_request(command: &str, unit: Option<&str>) -> Result<String, String> {
    let mut stream = UnixStream::connect(SYSTEMG_SOCKET)
        .map_err(|error| format!("{SYSTEMG_SOCKET}: {error}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let request = match unit {
        Some(unit) => format!("{command} {unit}\n"),
        None => format!("{command}\n"),
    };
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("systemg {command}: {error}"))?;
    let mut reply = String::new();
    // systemg answers one short message and closes the connection.
    let _ = stream.read_to_string(&mut reply);
    match reply.strip_prefix("ERR:") {
        Some(reason) => Err(format!("systemg {command}: {}", reason.trim())),
        None => Ok(reply),
    }
}

fn systemctl(args: &[&str]) -> Result<(), String> {
    let output = Command::new(SYSTEMCTL)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|error| format!("{SYSTEMCTL}: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "systemctl {}: {} ({})",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim(),
            output.status
        ))
    }
}

/// systemg names units by their file name without ".service".
fn systemg_unit(unit: &str) -> &str {
    unit.strip_suffix(".service").unwrap_or(unit)
}

/// Hand a power-off or reboot to PID 1 without waiting for it.
pub fn power(action: Power) -> Result<(), String> {
    match current() {
        Some(Init::Systemd) => systemctl(&["--no-block", action.systemctl_verb()]),
        Some(Init::Systemg) => systemg_request(action.systemg_command(), None).map(|_| ()),
        None => Err("no supported init is running".into()),
    }
}

/// Restart a service unit (`name.service`).
pub fn restart_unit(unit: &str) -> Result<(), String> {
    match current() {
        Some(Init::Systemd) => systemctl(&["restart", unit]),
        Some(Init::Systemg) => systemg_request("RESTART", Some(systemg_unit(unit))).map(|_| ()),
        None => Err("no supported init is running".into()),
    }
}

/// Outcome of a setting systemd delegates to one of its services.
pub enum Delegated {
    Applied,
    /// The service cannot apply it; the caller writes the file itself.
    Unavailable(String),
}

/// Run one of systemd's setting tools (`hostnamectl`, `timedatectl`,
/// `localectl`); they ask hostnamed, timedated or localed, which own
/// /etc/hostname, /etc/localtime, /etc/locale.conf and the X11 keymap.
/// systemg has no such services, so the caller writes those files directly,
/// as systemd-firstboot would.
pub fn delegate_setting(tool: &str, args: &[&str]) -> Delegated {
    if current() != Some(Init::Systemd) {
        return Delegated::Unavailable(format!("{} has no service behind {tool}", name()));
    }
    if !Path::new(tool).is_file() {
        return Delegated::Unavailable(format!("{tool} is not installed"));
    }
    match Command::new(tool)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => Delegated::Applied,
        Ok(output) => Delegated::Unavailable(format!(
            "{tool} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Err(error) => Delegated::Unavailable(format!("{tool}: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemg_unit_names_drop_the_suffix() {
        assert_eq!(systemg_unit("uxconfd.service"), "uxconfd");
        assert_eq!(systemg_unit("ddm"), "ddm");
    }

    #[test]
    fn power_verbs_match_both_inits() {
        assert_eq!(Power::Reboot.systemctl_verb(), "reboot");
        assert_eq!(Power::Reboot.systemg_command(), "REBOOT");
        assert_eq!(Power::PowerOff.systemg_command(), "POWEROFF");
    }
}
