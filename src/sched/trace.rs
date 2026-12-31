//! Optional per-CPU scheduler event history. Events are recorded with the
//! runqueue locked. Neither allocation nor formatting occurs on that path.
use alloc::{collections::VecDeque, string::String, vec::Vec};
use core::fmt::Write;

#[derive(Clone, Copy)]
struct Event {
    us: u64,
    name: &'static str,
    tid: u64,
    arg: u64,
}

pub(super) struct Trace(VecDeque<Event>);

impl Trace {
    pub fn new() -> Self {
        let enabled = crate::boot::cmdline()
            .split_whitespace()
            .any(|s| s == "sched_trace");
        Self(VecDeque::with_capacity(if enabled { 512 } else { 0 }))
    }

    pub fn enabled(&self) -> bool {
        self.0.capacity() != 0
    }

    pub fn push(&mut self, us: u64, name: &'static str, tid: u64, arg: u64) {
        if !self.enabled() {
            return;
        }
        if self.0.len() == self.0.capacity() {
            self.0.pop_front();
        }
        self.0.push_back(Event { us, name, tid, arg });
    }
}

pub(crate) fn snapshot() -> String {
    let mut out = String::from("# time_us cpu event tid arg\n");
    let Some(sched) = super::try_scheduler() else {
        return out;
    };
    let mut copy = Vec::with_capacity(512);
    for (idx, cpu) in sched.cpus.iter().enumerate() {
        {
            let rq = cpu.queue.lock();
            let (a, b) = rq.trace.0.as_slices();
            copy.extend_from_slice(a);
            copy.extend_from_slice(b);
        }
        for event in copy.drain(..) {
            let _ = writeln!(
                out,
                "{} {idx} {} {} {}",
                event.us, event.name, event.tid, event.arg
            );
        }
    }
    out
}
