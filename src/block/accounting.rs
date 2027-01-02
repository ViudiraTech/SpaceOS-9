/*
 *       src/block/accounting.rs
 *       Logical block I/O completion statistics
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */
use crate::sync::SpinLock;
use alloc::collections::BTreeMap;
#[derive(Clone, Copy, Default)]
pub struct Stats {
    pub reads: u64,
    pub read_sectors: u64,
    pub read_us: u64,
    pub writes: u64,
    pub write_sectors: u64,
    pub write_us: u64,
    pub inflight: u64,
    last_us: u64,
    pub busy_us: u64,
    pub weighted_us: u64,
}
static STATS: SpinLock<BTreeMap<usize, Stats>> = SpinLock::new(BTreeMap::new());
pub fn stats(id: usize) -> Stats {
    let mut snap = STATS.lock().get(&id).copied().unwrap_or_default();
    snap.advance(crate::time::uptime_micros());
    snap
}

impl Stats {
    fn advance(&mut self, now: u64) {
        let delta = now.saturating_sub(self.last_us);
        if self.inflight != 0 {
            self.busy_us = self.busy_us.saturating_add(delta);
            self.weighted_us = self
                .weighted_us
                .saturating_add(delta.saturating_mul(self.inflight));
        }
        self.last_us = now;
    }
}
pub struct Request {
    id: usize,
    write: bool,
    start: u64,
    bytes: usize,
}
impl Request {
    pub fn start(id: usize, write: bool) -> Self {
        let mut all = STATS.lock();
        let s = all.entry(id).or_default();
        let start = crate::time::uptime_micros();
        s.advance(start);
        s.inflight += 1;
        Self {
            id,
            write,
            start,
            bytes: 0,
        }
    }
    pub fn complete(&mut self, bytes: usize) {
        self.bytes = bytes;
    }
}
impl Drop for Request {
    fn drop(&mut self) {
        let mut all = STATS.lock();
        let s = all.entry(self.id).or_default();
        let now = crate::time::uptime_micros();
        let elapsed = now.saturating_sub(self.start);
        s.advance(now);
        s.inflight = s.inflight.saturating_sub(1);
        if self.bytes != 0 {
            if self.write {
                s.writes += 1;
                s.write_sectors += (self.bytes as u64).div_ceil(512);
                s.write_us += elapsed;
            } else {
                s.reads += 1;
                s.read_sectors += (self.bytes as u64).div_ceil(512);
                s.read_us += elapsed;
            }
        }
    }
}
