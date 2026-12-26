/*
 *
 *       src/main.rs
 *       Kernel entry and subsystem initialization
 *
 *       2026/9/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]
#![cfg_attr(feature = "modules", feature(c_variadic))]
#![allow(dead_code)]
#![cfg_attr(target_arch = "x86_64", feature(abi_x86_interrupt))]

extern crate alloc;

mod arch;
pub mod block;
mod boot;
pub mod bpf;
pub mod cpuid;
mod crc32c;
pub mod device;
pub mod drm;
pub mod fpu;
#[cfg(feature = "modules")]
pub mod hal;
mod hardware;
mod hashmap;
pub mod input;
pub mod ipc;
pub mod irq;
#[cfg(feature = "kallsyms")]
mod kallsyms;
mod mm;
#[cfg(feature = "modules")]
pub mod module;
pub mod net;
pub mod pci;
pub mod printk;
mod random;
pub mod sched;
pub mod seccomp;
#[cfg(feature = "boot-self-test")]
pub mod self_test;
pub mod shell;
pub mod signal;
mod smp;
#[cfg(feature = "sound")]
pub mod sound;
pub mod spk;
mod sync;
pub mod syscall;
mod time;
pub mod tty;
pub mod user;
pub mod verbose;
pub mod vfs;

use core::panic::PanicInfo;

#[unsafe(no_mangle)]
pub extern "C" fn kmain() -> ! {
    arch::disable_interrupts();
    #[cfg(target_arch = "x86_64")]
    arch::serial_init(0);
    let info = boot::read();
    cpuid::init();
    mm::pmm::init(boot::memory_map(), info.hhdm);
    mm::vmm::init();
    #[cfg(not(target_arch = "x86_64"))]
    {
        let uart = mm::vmm::map_device_page(arch::SERIAL_PHYS).expect("UART mapping failed");
        arch::serial_init(uart);
    }
    let prepared_cpus = arch::init_exceptions();
    #[cfg(target_arch = "x86_64")]
    arch::extable::init();
    arch::install_cpu_index(boot::bsp_cpu_index());
    mm::pmm::enable_cpu_caches();
    mm::slab::enable_magazines();
    fpu::init().expect("extended CPU state initialization failed");
    time::init();
    random::init();
    tty::init();
    tty::boot_step_done(tty::BootStep::Console);
    kinfo!("SpaceKernel: Limine entry");
    kinfo!("{}", spk::banner());
    let cpu = cpuid::info().expect("CPU discovery required");
    kinfo!(
        "CPU: {:?} {} {} id={:#x} PA={:?} VA={:?}",
        cpu.architecture,
        cpu.vendor.as_str(),
        cpu.model.as_str(),
        cpu.hardware_id,
        cpu.physical_bits,
        cpu.virtual_bits
    );
    kinfo!("FPU: {:?}", fpu::config());
    kinfo!(
        "paging: {} levels, {} virtual bits",
        arch::paging_geometry().levels,
        arch::paging_geometry().virtual_bits
    );
    kinfo!("exception state prepared for {} CPUs", prepared_cpus);
    kinfo!("kernel_cmdline: {}", boot::cmdline());
    let console = tty::status();
    let had_boot_fbcon = console.framebuffer;
    kinfo!(
        "console: serial={} fbcon={} tty{} {}x{}",
        console.serial,
        console.framebuffer,
        console.active_vt,
        console.columns,
        console.rows
    );
    if console.invalid_argument {
        kwarn!("invalid console= argument ignored");
    }
    kinfo!(
        "HHDM={:#x} kernel={:#x} phys={:#x}",
        info.hhdm,
        info.kernel_virtual,
        info.kernel_physical
    );
    let stats = mm::pmm::stats();
    kinfo!("PMM: {} free / {} frames", stats.free, stats.frames);
    kinfo!("VMM root={:#x}", mm::vmm::root().unwrap());
    kinfo!(
        "RSDP={:?} DTB={:?}",
        boot::rsdp_address(),
        boot::dtb_address()
    );
    hardware::report();
    tty::boot_step_begin(tty::BootStep::Interrupts);
    #[cfg(target_arch = "x86_64")]
    let interrupt_ready = match arch::apic::init_bsp() {
        Ok(()) => true,
        Err(error) => {
            kwarn!("APIC unavailable: {error:?}");
            false
        }
    };
    #[cfg(target_arch = "aarch64")]
    let interrupt_ready = match arch::gic::init_bsp() {
        Ok(()) => true,
        Err(error) => {
            kwarn!("GIC unavailable: {error:?}");
            false
        }
    };
    #[cfg(target_arch = "riscv64")]
    let interrupt_ready = match arch::plic::init_bsp() {
        Ok(()) => {
            let _ = arch::clint::init_bsp();
            true
        }
        Err(error) => {
            kwarn!("PLIC unavailable: {error:?}");
            false
        }
    };
    if interrupt_ready {
        tty::boot_step_done(tty::BootStep::Interrupts);
    } else {
        tty::boot_step_fail(tty::BootStep::Interrupts);
    }
    tty::boot_step_begin(tty::BootStep::Pci);
    match pci::init() {
        Ok(count) => {
            tty::boot_step_done(tty::BootStep::Pci);
            kinfo!(
                "PCI: discovered {} functions in {} ECAM windows",
                count,
                pci::segments().len()
            );
            for device in pci::devices() {
                kinfo!(
                    "PCI {} {:04x}:{:04x} class {:02x}:{:02x}:{:02x}",
                    device.address,
                    device.vendor_id,
                    device.device_id,
                    device.class,
                    device.subclass,
                    device.programming_interface
                );
            }
        }
        Err(error) => {
            tty::boot_step_fail(tty::BootStep::Pci);
            kwarn!("PCI discovery unavailable: {error:?}");
        }
    }

    assert!(interrupt_ready, "scheduler requires interrupt controller");
    use tty::BootStep;
    let step = |step: BootStep, run: &mut dyn FnMut()| {
        tty::boot_step_begin(step);
        run();
        tty::boot_step_done(step);
    };
    arch::serial_enable_irq();
    step(BootStep::Platform, &mut || {
        hardware::ps2::init();
        hardware::acpi::power::init();
    });
    step(BootStep::Block, &mut || block::init());
    step(BootStep::Vfs, &mut || vfs::init());
    step(BootStep::Network, &mut || net::init());
    step(BootStep::Modules, &mut || {
        #[cfg(feature = "modules")]
        module::init();
    });
    step(BootStep::Sound, &mut || {
        #[cfg(feature = "sound")]
        sound::init();
    });
    step(BootStep::Display, &mut || drm::virtio::init());
    let console = tty::status();
    if console.framebuffer_unavailable {
        kwarn!("framebuffer console unavailable; using ttyS0");
    } else if !had_boot_fbcon && console.framebuffer {
        kinfo!(
            "console: fbcon attached via GPU tty{} {}x{}",
            console.active_vt,
            console.columns,
            console.rows
        );
    }
    step(BootStep::Input, &mut || input::init());
    #[cfg(feature = "boot-self-test")]
    self_test::run_early();
    step(BootStep::Scheduler, &mut || sched::init(boot::cpu_count()));
    step(BootStep::Cpus, &mut || smp::start());
    kinfo!("Scheduler: per-CPU EEVDF ready");
    step(BootStep::Services, &mut || vfs::start_services());
    tty::start_splash();
    #[cfg(feature = "modules")]
    module::hw::start_workqueue();
    net::start();
    tty::boot_step_begin(BootStep::Init);
    match boot::init_path() {
        Some(path) => match user::spawn_init(&path) {
            Ok(pid) => {
                tty::boot_step_done(BootStep::Init);
                kinfo!("init started: {} (pid {})", path, pid)
            }
            Err(error) => {
                tty::boot_step_fail(BootStep::Init);
                kwarn!("init {} could not start: {}", path, error)
            }
        },
        None => {
            shell::start();
            tty::boot_step_done(BootStep::Init);
        }
    }
    step(BootStep::DisplayStart, &mut || {
        drm::start();
        drm::virtio::start();
    });
    #[cfg(feature = "boot-self-test")]
    self_test::spawn_late();
    #[cfg(not(feature = "boot-self-test"))]
    kinfo!("BOOT_OK");
    smp::release();
    sched::start_current_cpu();
    sched::idle_loop()
}

#[alloc_error_handler]
fn allocation_error(layout: core::alloc::Layout) -> ! {
    panic!("kernel heap allocation failed: {layout:?}")
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    arch::disable_interrupts();
    printk::emergency(format_args!("PANIC: {info}"));
    loop {
        arch::halt();
    }
}
