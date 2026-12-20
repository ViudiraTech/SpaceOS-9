/*
 *
 *       user/desktop/src/uxconf/system.rs
 *       Settings owned by systemd services rather than by uxconf
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! A few settings describe the system, not the desktop. Under systemd the
//! time zone and network time synchronization belong to systemd-timedated
//! (and through it systemd-timesyncd), exactly as `timedatectl` changes them;
//! under systemg, which has no such service, the zone is the /etc/localtime
//! link itself and there is no network time service. The kernel log overlay
//! is /sys/kernel/log_overlay. uxconfd runs as root, so it applies these
//! (reaching PID 1 only through `initsys`) and takes the place of polkit's
//! administrator check (the image ships no polkit): only root and members of
//! `wheel` may change them. At startup uxconfd adopts the system's values, so
//! a change made with `timedatectl` shows up in the desktop.

use super::Value;
use super::initsys::{self, Init};
use std::path::Path;
use std::process::{Command, Stdio};

const TIMEDATECTL: &str = "/usr/bin/timedatectl";
const ZONEINFO: &str = "/usr/share/zoneinfo";
const LOCALTIME: &str = "/etc/localtime";
const LOG_OVERLAY: &str = "/sys/kernel/log_overlay";

/// Whether `(channel, property)` is applied to the system by uxconfd.
pub fn is_system_property(channel: &str, property: &str) -> bool {
    matches!(
        (channel, property),
        ("datetime", "/timezone") | ("datetime", "/ntp") | ("display", "/log-overlay")
    )
}

/// A zone name timedated accepts: relative, no `..`, present in zoneinfo.
fn valid_zone(zone: &str) -> bool {
    !zone.is_empty()
        && !zone.starts_with('/')
        && !zone.split('/').any(|part| part.is_empty() || part == "." || part == "..")
        && zone
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
        && Path::new(ZONEINFO).join(zone).is_file()
}

fn timedatectl(args: &[&str]) -> Result<String, String> {
    let output = Command::new(TIMEDATECTL)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{TIMEDATECTL}: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if message.is_empty() {
            format!("timedatectl {} failed: {}", args.join(" "), output.status)
        } else {
            message
        })
    }
}

/// Point /etc/localtime at `zone` the way timedated does: a relative
/// symlink into zoneinfo, replaced atomically through a rename.
fn link_localtime(zone: &str) -> Result<(), String> {
    let target = format!("../usr/share/zoneinfo/{zone}");
    let staging = format!("{LOCALTIME}.uxconf-new");
    let _ = std::fs::remove_file(&staging);
    std::os::unix::fs::symlink(&target, &staging).map_err(|error| format!("{staging}: {error}"))?;
    std::fs::rename(&staging, LOCALTIME).map_err(|error| {
        let _ = std::fs::remove_file(&staging);
        format!("{LOCALTIME}: {error}")
    })
}

/// Apply one system property through the running init's services.
pub fn apply(channel: &str, property: &str, value: &Value) -> Result<(), String> {
    match (channel, property) {
        ("datetime", "/timezone") => {
            let zone = value.as_str().ok_or("time zone must be a string")?;
            if !valid_zone(zone) {
                return Err(format!("unknown time zone {zone:?}"));
            }
            match initsys::current() {
                Some(Init::Systemd) => timedatectl(&["set-timezone", zone]).map(drop),
                _ => link_localtime(zone),
            }
        }
        ("datetime", "/ntp") => {
            let enabled = value.as_bool().ok_or("ntp must be a boolean")?;
            match initsys::current() {
                Some(Init::Systemd) => {
                    timedatectl(&["set-ntp", if enabled { "true" } else { "false" }]).map(drop)
                }
                _ if !enabled => Ok(()),
                _ => Err(format!("{} provides no network time service", initsys::name())),
            }
        }
        ("display", "/log-overlay") => {
            let enabled = value.as_bool().ok_or("log-overlay must be a boolean")?;
            std::fs::write(LOG_OVERLAY, if enabled { "1\n" } else { "0\n" })
                .map_err(|error| format!("{LOG_OVERLAY}: {error}"))
        }
        _ => Err(format!("{channel}{property} is not a system setting")),
    }
}

/// The time zone /etc/localtime names (timedated's source of truth).
fn system_zone() -> Option<String> {
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let target = target.to_str()?;
    let zone = target
        .rsplit_once("zoneinfo/")
        .map(|(_, zone)| zone.to_string())?;
    valid_zone(&zone).then_some(zone)
}

/// Current system values of the system properties that can be read.
pub fn current() -> Vec<(&'static str, &'static str, Value)> {
    let mut values = Vec::new();
    if let Some(zone) = system_zone() {
        values.push(("datetime", "/timezone", Value::String(zone)));
    }
    match initsys::current() {
        Some(Init::Systemd) => {
            if let Ok(ntp) = timedatectl(&["show", "--property=NTP", "--value"]) {
                match ntp.as_str() {
                    "yes" => values.push(("datetime", "/ntp", Value::Bool(true))),
                    "no" => values.push(("datetime", "/ntp", Value::Bool(false))),
                    _ => {}
                }
            }
        }
        Some(Init::Systemg) => values.push(("datetime", "/ntp", Value::Bool(false))),
        None => {}
    }
    if let Ok(text) = std::fs::read_to_string(LOG_OVERLAY) {
        match text.trim() {
            "1" => values.push(("display", "/log-overlay", Value::Bool(true))),
            "0" => values.push(("display", "/log-overlay", Value::Bool(false))),
            _ => {}
        }
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_system_owned_settings_are_system_properties() {
        assert!(is_system_property("datetime", "/timezone"));
        assert!(is_system_property("datetime", "/ntp"));
        assert!(is_system_property("display", "/log-overlay"));
        assert!(!is_system_property("display", "/resolution"));
        assert!(!is_system_property("datetime", "/clock-24h"));
        assert!(!is_system_property("appearance", "/timezone"));
    }

    #[test]
    fn zone_names_are_validated_before_reaching_timedated() {
        assert!(!valid_zone(""));
        assert!(!valid_zone("/etc/passwd"));
        assert!(!valid_zone("../../etc/passwd"));
        assert!(!valid_zone("Asia//Shanghai"));
        assert!(!valid_zone("Asia/Shang hai"));
    }
}
