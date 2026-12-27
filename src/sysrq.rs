/*
 *
 *       src/sysrq.rs
 *       Commands of /proc/sysrq-trigger
 *
 *       2026/12/26 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Linux `drivers/tty/sysrq.c`. The keys are commands to a kernel whose user
//! space may no longer work. `kernel.sysrq` restricts only the keyboard, which
//! is not connected here; the trigger file is for root and always works.

use crate::{arch, kinfo, vfs};

/// Run the command of one key.
pub fn handle(key: u8) {
    match key {
        b'b' => {
            kinfo!("sysrq: Resetting");
            arch::system_reset(true)
        }
        b'c' => {
            kinfo!("sysrq: Trigger a crash");
            panic!("sysrq triggered crash")
        }
        b'o' => {
            kinfo!("sysrq: Power Off");
            arch::system_reset(false)
        }
        b's' => {
            kinfo!("sysrq: Emergency Sync");
            vfs::sync_all();
            kinfo!("sysrq: Emergency Sync complete");
        }
        _ => kinfo!("sysrq: HELP : reboot(b) crash(c) poweroff(o) sync(s)"),
    }
}
