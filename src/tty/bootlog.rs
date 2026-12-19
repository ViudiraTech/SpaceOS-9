//! Plain-text transcript of PID 1 writes to /dev/console. Nothing written to
//! login terminals is recorded. A snapshot survives the handoff to Xorg.
use crate::sync::SpinLock;
use alloc::{collections::VecDeque, string::String};

#[derive(Clone, Copy)]
enum State {
    Text,
    Esc,
    Csi,
    String(bool),
}
struct Log {
    text: VecDeque<u8>,
    state: State,
    partial: bool,
}
static LOG: SpinLock<Log> = SpinLock::new(Log {
    text: VecDeque::new(),
    state: State::Text,
    partial: false,
});

pub(super) fn record(bytes: &[u8]) {
    let mut log = LOG.lock();
    for &b in bytes {
        log.state = match log.state {
            State::Text if b == 27 => State::Esc,
            State::Text => {
                if b == b'\n' || b == b'\t' || (b >= 32 && b != 127) {
                    if log.text.len() == 64 * 1024 {
                        log.partial = log.text.pop_front() != Some(b'\n');
                    }
                    log.text.push_back(b);
                }
                State::Text
            }
            State::Esc if b == b'[' => State::Csi,
            State::Esc if matches!(b, b']' | b'P' | b'^' | b'_') => State::String(false),
            State::Esc => State::Text,
            State::Csi if (0x40..=0x7e).contains(&b) => State::Text,
            State::Csi => State::Csi,
            State::String(esc) if b == 7 || (esc && b == b'\\') => State::Text,
            State::String(_) => State::String(b == 27),
        };
    }
}
pub fn snapshot() -> String {
    let mut log = LOG.lock();
    let partial = log.partial;
    let bytes = log.text.make_contiguous();
    let start = if partial {
        bytes
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |i| i + 1)
    } else {
        0
    };
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}
