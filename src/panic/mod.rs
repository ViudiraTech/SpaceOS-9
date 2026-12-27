/*
 *
 *       src/panic/mod.rs
 *       Kernel panic: stop the machine, then report on serial and screen
 *
 *       2026/12/26 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! What happens after an unrecoverable error (Linux `vpanic`).
//!
//! The first CPU to get here owns the panic and stops the others. It then
//! reports in steps: the serial port first, as that needs the least, and the
//! screen last. The kernel can be broken in any way at this point, so nothing
//! here allocates, sleeps or waits for a lock, and a fault in one step ends
//! only that step: it comes back to `enter`, which goes on with the next.

mod qr;
pub mod screen;
#[cfg(feature = "boot-self-test")]
pub mod self_test;
mod trace;

use crate::{arch, boot, printk, smp, spk, time};
use core::{
    cell::UnsafeCell,
    fmt::{self, Write},
    panic::{Location, PanicInfo},
    sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
};

/// Time for the others to finish what they do with interrupts off and stop at
/// an ordinary interrupt, as long as Linux gives them. After that x86 sends an
/// NMI.
const STOP_MICROS: u64 = 1_000_000;
const NMI_MICROS: u64 = 20_000;

/// Registers at the point of the error, by name.
#[derive(Clone, Copy)]
pub struct Registers {
    list: [(&'static str, u64); 36],
    count: usize,
    pub pc: u64,
    pub fp: u64,
}

impl Registers {
    pub const fn new(pc: u64, fp: u64) -> Self {
        Self {
            list: [("", 0); 36],
            count: 0,
            pc,
            fp,
        }
    }

    pub fn push(&mut self, name: &'static str, value: u64) {
        if let Some(slot) = self.list.get_mut(self.count) {
            *slot = (name, value);
            self.count += 1;
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        self.list[..self.count].iter().copied()
    }
}

/// Text that is cut off where the buffer ends.
pub struct Text<const N: usize> {
    bytes: [u8; N],
    length: usize,
}

impl<const N: usize> Text<N> {
    pub const fn new() -> Self {
        Self {
            bytes: [0; N],
            length: 0,
        }
    }

    pub fn as_str(&self) -> &str {
        // Only whole characters are ever added.
        core::str::from_utf8(&self.bytes[..self.length]).unwrap_or("")
    }

    pub fn clear(&mut self) {
        self.length = 0;
    }

    pub fn is_full(&self) -> bool {
        self.length == N
    }
}

impl<const N: usize> Write for Text<N> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for character in text.chars() {
            let mut buffer = [0; 4];
            let encoded = character.encode_utf8(&mut buffer).as_bytes();
            if self.length + encoded.len() > N {
                self.length = self.length.max(N - encoded.len() + 1).min(N);
                return Err(fmt::Error);
            }
            self.bytes[self.length..][..encoded.len()].copy_from_slice(encoded);
            self.length += encoded.len();
        }
        Ok(())
    }
}

/// Everything the steps tell, gathered by the owner.
struct Report {
    message: Text<256>,
    location: Option<&'static Location<'static>>,
    registers: Registers,
    trace: trace::Trace,
    cpu: usize,
    running: usize,
    uptime_seconds: u64,
    task: Text<48>,
}

struct Shared<T>(UnsafeCell<T>);
// SAFETY: only the CPU that owns the panic touches it, with interrupts off.
unsafe impl<T> Sync for Shared<T> {}

static REPORT: Shared<Report> = Shared(UnsafeCell::new(Report {
    message: Text::new(),
    location: None,
    registers: Registers::new(0, 0),
    trace: trace::Trace::new(),
    cpu: 0,
    running: 1,
    uptime_seconds: 0,
    task: Text::new(),
}));

/// CPU that owns the panic, plus one.
static OWNER: AtomicUsize = AtomicUsize::new(0);
static STEP: AtomicU8 = AtomicU8::new(0);
static STOPPED: [AtomicBool; smp::MAX_CPUS] = [const { AtomicBool::new(false) }; smp::MAX_CPUS];

/// Whether the kernel has panicked: every other CPU has to stop.
#[inline]
pub fn active() -> bool {
    OWNER.load(Ordering::Acquire) != 0
}

/// Stop `cpu` for good.
pub fn park(cpu: usize) -> ! {
    arch::disable_interrupts();
    if let Some(stopped) = STOPPED.get(cpu) {
        stopped.store(true, Ordering::Release);
    }
    loop {
        arch::halt();
    }
}

/// From the NMI handler, where CPU-local data may not be reachable: stop the
/// CPU with this hardware ID, unless it is the one that reports.
pub fn stop_from_nmi(hardware_id: u64) {
    let owner = OWNER.load(Ordering::Acquire);
    if owner == 0 {
        return;
    }
    let cpu = (0..boot::cpu_count()).find(|&cpu| boot::cpu_hardware_id(cpu) == Some(hardware_id));
    if let Some(cpu) = cpu
        && cpu + 1 != owner
    {
        park(cpu);
    }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    let registers = arch::current_registers();
    // SAFETY: panics are always raised at a location that lives forever.
    let location = info
        .location()
        .map(|location| unsafe { &*core::ptr::from_ref(location).cast::<Location<'static>>() });
    enter(format_args!("{}", info.message()), location, registers)
}

/// End the kernel because of an error that is not a Rust panic.
#[track_caller]
pub fn fatal(message: fmt::Arguments<'_>) -> ! {
    enter(message, Some(Location::caller()), arch::current_registers())
}

/// End the kernel because of an exception; `registers` are from its frame.
pub fn exception(message: fmt::Arguments<'_>, registers: Registers) -> ! {
    enter(message, None, registers)
}

fn enter(
    message: fmt::Arguments<'_>,
    location: Option<&'static Location<'static>>,
    registers: Registers,
) -> ! {
    arch::disable_interrupts();
    let cpu = arch::current_cpu_index().unwrap_or(0);
    match OWNER.compare_exchange(0, cpu + 1, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => {
            // SAFETY: this CPU just became the owner.
            let report = unsafe { &mut *REPORT.0.get() };
            let _ = report.message.write_fmt(message);
            report.location = location;
            report.registers = registers;
            report.cpu = cpu;
        }
        Err(owner) if owner == cpu + 1 => {
            // A step went wrong; the report keeps the original error.
            let step = STEP.load(Ordering::Relaxed);
            printk::emergency(format_args!("panic: step {step} failed: {message}"));
        }
        Err(_) => park(cpu),
    }
    loop {
        // SAFETY: only the owner gets here. A step that failed never resumes,
        // so its borrow is gone.
        let report = unsafe { &mut *REPORT.0.get() };
        let step = STEP.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "boot-self-test")]
        self_test::before_step();
        match step {
            0 => headline(report),
            1 => stop_others(report),
            2 => describe(report),
            3 => registers_to_serial(report),
            4 => trace::collect(&report.registers, &mut report.trace),
            5 => trace_to_serial(report),
            6 => screen::show(report),
            7 => printk::emergency(format_args!("---[ end Kernel panic ]---")),
            _ => loop {
                arch::halt();
            },
        }
    }
}

fn headline(report: &Report) {
    let message = report.message.as_str();
    match report.location {
        Some(at) => printk::emergency(format_args!(
            "Kernel panic - not syncing: {message} at {}:{}:{}",
            at.file(),
            at.line(),
            at.column()
        )),
        None => printk::emergency(format_args!("Kernel panic - not syncing: {message}")),
    }
}

fn others(cpu: usize) -> impl Iterator<Item = usize> {
    (0..boot::cpu_count())
        .filter(move |&other| other != cpu && smp::online(other))
        .filter(|&other| !STOPPED[other].load(Ordering::Acquire))
}

fn wait_for_others(cpu: usize, micros: u64) {
    let deadline = time::uptime_micros().saturating_add(micros);
    while others(cpu).next().is_some() && time::uptime_micros() < deadline {
        core::hint::spin_loop();
    }
}

/// Linux `panic_other_cpus_shutdown`.
fn stop_others(report: &mut Report) {
    let cpu = report.cpu;
    report.uptime_seconds = time::uptime_micros() / 1_000_000;
    for other in others(cpu) {
        let _ = arch::send_reschedule(other);
    }
    wait_for_others(cpu, STOP_MICROS);
    if others(cpu).next().is_some() {
        for other in others(cpu) {
            arch::send_stop_nmi(other);
        }
        wait_for_others(cpu, NMI_MICROS);
    }
    report.running = 1 + others(cpu).count();
}

fn describe(report: &mut Report) {
    if let Some(task) = crate::sched::current_for_panic() {
        let _ = write!(report.task, "{} (pid {})", task.0.as_str(), task.1);
    } else {
        let _ = report.task.write_str("no task");
    }
    printk::emergency(format_args!(
        "CPU: {} of {} ({} still running) Task: {} {} {} {} {}",
        report.cpu,
        boot::cpu_count(),
        report.running - 1,
        report.task.as_str(),
        spk::NAME,
        spk::VERSION,
        spk::BUILD_COMMIT,
        spk::UTS_MACHINE
    ));
}

fn registers_to_serial(report: &Report) {
    let mut line = Text::<96>::new();
    for (index, (name, value)) in report.registers.iter().enumerate() {
        let _ = write!(line, "{name:>4} {value:016x} ");
        if index % 4 == 3 {
            printk::emergency(format_args!("{}", line.as_str()));
            line.clear();
        }
    }
    if !line.as_str().is_empty() {
        printk::emergency(format_args!("{}", line.as_str()));
    }
}

fn trace_to_serial(report: &Report) {
    printk::emergency(format_args!("Call trace:"));
    for address in report.trace.iter() {
        let mut name = Text::<160>::new();
        trace::describe(address, &mut name);
        printk::emergency(format_args!(" [{address:016x}] {}", name.as_str()));
    }
}
