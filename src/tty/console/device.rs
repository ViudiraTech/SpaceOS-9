/*
 *
 *       src/tty/console/device.rs
 *       TTY device routing and termios access
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Named TTY I/O and line discipline dispatch.

use super::{CONSOLE, write_serial};
use crate::tty::{
    fbcon::VT_COUNT,
    line::{InputEvent, ReadError, Termios},
};
use crate::{arch, sync::SpinLock};
use core::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtyDevice {
    Serial0,
    Foreground,
    Virtual(usize),
}

/// Raw write to a named TTY. This path deliberately bypasses printk metadata.
pub fn write(device: TtyDevice, bytes: &[u8]) -> bool {
    super::DIRTY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let mut state = CONSOLE.lock();
    match device {
        TtyDevice::Serial0 => {
            write_serial(bytes);
            true
        }
        TtyDevice::Foreground => state
            .framebuffer
            .as_mut()
            .is_some_and(|fb| fb.write(0, bytes)),
        TtyDevice::Virtual(number) => state
            .framebuffer
            .as_mut()
            .is_some_and(|fb| fb.write(number, bytes)),
    }
}

pub fn receive(device: TtyDevice, byte: u8) -> InputEvent {
    let mut state = CONSOLE.lock();
    let number = match device {
        TtyDevice::Serial0 => None,
        TtyDevice::Foreground => Some(state.active_vt),
        TtyDevice::Virtual(number) if (1..=VT_COUNT).contains(&number) => Some(number),
        _ => return InputEvent::Overflow,
    };
    let line = match number {
        None => &mut state.serial_line,
        Some(number) => &mut state.virtual_lines[number - 1],
    };
    let echo = line.termios().echo;
    let normalized = if line.termios().icrnl && byte == b'\r' {
        b'\n'
    } else {
        byte
    };
    let event = line.feed(byte);
    let echo_bytes = match event {
        InputEvent::Echo { bytes, length } => Some((bytes, length)),
        InputEvent::LineReady if echo && normalized == b'\n' => Some(([b'\n', 0, 0], 1)),
        _ => None,
    };
    if let Some((bytes, length)) = echo_bytes {
        let active = state.active_vt;
        match device {
            TtyDevice::Serial0 => {
                write_serial(&bytes[..length]);
                if let Some(framebuffer) = state.framebuffer.as_mut() {
                    framebuffer.write(active, &bytes[..length]);
                }
            }
            TtyDevice::Foreground => {
                if state.serial {
                    write_serial(&bytes[..length]);
                }
                if let Some(framebuffer) = state.framebuffer.as_mut() {
                    framebuffer.write(active, &bytes[..length]);
                }
            }
            _ => {
                if let Some(number) = number
                    && let Some(framebuffer) = state.framebuffer.as_mut()
                {
                    framebuffer.write(number, &bytes[..length]);
                }
            }
        }
    }
    let control_signal = match event {
        InputEvent::Interrupt => Some(crate::signal::SIGINT),
        InputEvent::Quit => Some(crate::signal::SIGQUIT),
        InputEvent::Suspend => Some(crate::signal::SIGTSTP),
        _ => None,
    };
    let foreground = state.jobs[number.unwrap_or(0)].1;
    let active = state.active_vt;
    drop(state);
    notify_input(number, active);
    if let Some(number) = control_signal
        && foreground != 0
    {
        let _ = crate::signal::send_to_pgrp(foreground, number);
    }
    event
}

/// How often any console got input, for edge-triggered epoll.
static INPUTS: AtomicU64 = AtomicU64::new(0);

pub fn input_generation() -> u64 {
    INPUTS.load(Ordering::Acquire)
}

fn notify_input(number: Option<usize>, active: usize) {
    use crate::ipc::pollwait::wake_object;
    INPUTS.fetch_add(1, Ordering::AcqRel);
    wake_object(
        number
            .map_or(TtyDevice::Serial0, TtyDevice::Virtual)
            .input_key(),
    );
    if number == Some(active) {
        wake_object(TtyDevice::Foreground.input_key())
    }
}

pub fn read(device: TtyDevice, output: &mut [u8]) -> Result<usize, ReadError> {
    let mut state = CONSOLE.lock();
    // Someone wants input from a virtual terminal (a getty, a rescue shell):
    // it needs to see that terminal, so the boot splash gives way.
    if device != TtyDevice::Serial0
        && crate::tty::fbcon::splash::active()
        && let Some(framebuffer) = state.framebuffer.as_mut()
    {
        super::DIRTY.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        framebuffer.end_splash();
    }
    match device {
        TtyDevice::Serial0 => state.serial_line.read(output),
        TtyDevice::Foreground => {
            let active = state.active_vt;
            state.virtual_lines[active - 1].read(output)
        }
        TtyDevice::Virtual(number) if (1..=VT_COUNT).contains(&number) => {
            state.virtual_lines[number - 1].read(output)
        }
        _ => Err(ReadError::NoDevice),
    }
}

pub fn termios(device: TtyDevice) -> Result<Termios, ReadError> {
    let state = CONSOLE.lock();
    match device {
        TtyDevice::Serial0 => Ok(state.serial_line.termios()),
        TtyDevice::Foreground => {
            let active = state.active_vt;
            Ok(state.virtual_lines[active - 1].termios())
        }
        TtyDevice::Virtual(number) if (1..=VT_COUNT).contains(&number) => {
            Ok(state.virtual_lines[number - 1].termios())
        }
        _ => Err(ReadError::NoDevice),
    }
}

pub fn set_termios(device: TtyDevice, termios: Termios) -> Result<(), ReadError> {
    let mut state = CONSOLE.lock();
    let active = state.active_vt;
    let index = device.index(&state);
    let result = match device {
        TtyDevice::Serial0 => state.serial_line.set_termios(termios),
        TtyDevice::Foreground => {
            let active = state.active_vt;
            state.virtual_lines[active - 1].set_termios(termios)
        }
        TtyDevice::Virtual(number) if (1..=VT_COUNT).contains(&number) => {
            state.virtual_lines[number - 1].set_termios(termios)
        }
        _ => Err(ReadError::NoDevice),
    };
    drop(state);
    notify_input((index != 0).then_some(index), active);
    result
}

/// Take in what the serial port received. Called by its interrupt handler and by
/// readers, in case the interrupt does not work.
pub fn poll_serial() {
    /// Taking a byte from the port and feeding it to the line is one step.
    /// Otherwise two CPUs, or a reader and the interrupt handler, could deliver
    /// bytes in the wrong order.
    static PORT: SpinLock<()> = SpinLock::new(());
    loop {
        let _port = PORT.lock();
        let Some(byte) = arch::serial_try_read() else {
            break;
        };
        receive(TtyDevice::Serial0, byte);
    }
}

pub fn readable(device: TtyDevice) -> bool {
    let state = CONSOLE.lock();
    match device {
        TtyDevice::Serial0 => state.serial_line.readable(),
        TtyDevice::Foreground => {
            let active = state.active_vt;
            state.virtual_lines[active - 1].readable()
        }
        TtyDevice::Virtual(number) if (1..=VT_COUNT).contains(&number) => {
            state.virtual_lines[number - 1].readable()
        }
        _ => false,
    }
}
