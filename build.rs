/*
 *
 *       build.rs
 *       Locate module artifacts for boot self-tests
 *
 *       2026/11/6 By JiTianyu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The Makefile builds `hello.ko` and `hello-rust.ko` before invoking Cargo.
//! `cargo check` in a clean tree has no build directory, so an empty object in
//! OUT_DIR keeps the crate compiling while a misbuilt boot image fails its
//! self-test loudly instead of silently skipping the check.

use std::{env, fs, path::PathBuf, process::Command};

fn build_x86_64_vdso(manifest: &PathBuf, out: &PathBuf) {
    let vdso_dir = manifest.join("arch/x86_64/vdso");
    let src = vdso_dir.join("vclock_gettime.c");
    let hdr = vdso_dir.join("vvar.h");
    let lds = vdso_dir.join("vdso.lds");
    for file in [&src, &hdr, &lds] {
        println!("cargo:rerun-if-changed={}", file.display());
    }
    println!("cargo:rerun-if-env-changed=CC");

    let output = out.join("vdso-x86_64.so");
    let cc = env::var("CC").unwrap_or_else(|_| String::from("clang"));
    let status = Command::new(&cc)
        .args([
            "-target",
            "x86_64-unknown-linux-gnu",
            "-ffreestanding",
            "-fno-builtin",
            "-fPIC",
            "-shared",
            "-nostdlib",
            "-fno-stack-protector",
            "-fno-sanitize=all",
            "-fno-common",
            "-O2",
            "-fasynchronous-unwind-tables",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fuse-ld=lld",
            "-Wl,-soname=linux-vdso.so.1",
            "-Wl,--hash-style=both",
            "-Wl,-Bsymbolic",
            "-Wl,--no-undefined",
            "-Wl,--build-id=none",
            "-Wl,-z,max-page-size=4096",
            "-Wl,-z,common-page-size=4096",
        ])
        .arg(format!("-Wl,-T,{}", lds.display()))
        .arg("-o")
        .arg(&output)
        .arg(&src)
        .status()
        .unwrap_or_else(|err| panic!("failed to run {cc} to build x86_64 vDSO: {err}"));
    assert!(status.success(), "building x86_64 vDSO failed: {status}");

    let image = fs::read(&output).expect("read compiled vdso-x86_64.so");
    assert!(image.len() >= 64, "vDSO ELF smaller than header");
    assert_eq!(&image[0..4], b"\x7fELF", "vDSO missing ELF magic");
    assert_eq!(image[4], 2, "vDSO must be ELFCLASS64");
    assert_eq!(image[5], 1, "vDSO must be ELFDATA2LSB");
    let e_type = u16::from_le_bytes([image[16], image[17]]);
    let e_machine = u16::from_le_bytes([image[18], image[19]]);
    assert_eq!(e_type, 3, "vDSO must be ET_DYN");
    assert_eq!(e_machine, 62, "vDSO must be EM_X86_64");
    assert!(
        image.len() <= 2 * 4096,
        "vDSO image ({} bytes) exceeds reserved 2-page window",
        image.len()
    );
    println!("cargo:rustc-env=SPK_VDSO_SO={}", output.display());
}

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let out = PathBuf::from(env::var("OUT_DIR").expect("out dir"));
    if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64")
        && env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none")
    {
        build_x86_64_vdso(&manifest, &out);
    }
    let modules = env::var("SPK_MODULE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| manifest.join("build/modules/unknown"));
    let stub = out.join("missing-module.ko");
    if !stub.is_file() {
        fs::write(&stub, []).expect("write module stub");
    }
    let want_self_test = env::var_os("CARGO_FEATURE_BOOT_SELF_TEST").is_some();
    println!("cargo:rerun-if-env-changed=SPK_MODULE_DIR");
    for (variable, file) in [
        ("SPK_HELLO_KO", "hello.ko"),
        ("SPK_HELLO_RUST_KO", "hello-rust.ko"),
        ("SPK_SPFS_KO", "spfs.ko"),
        ("SPK_E1000_KO", "e1000.ko"),
        ("SPK_E1000E_KO", "e1000e.ko"),
        ("SPK_SB16_KO", "sb16.ko"),
        ("SPK_HDA_KO", "hda.ko"),
        ("SPK_USB_KO", "usb.ko"),
        ("SPK_SIMPLEFB_KO", "simplefb.ko"),
    ] {
        let candidate = modules.join(file);
        let path = if want_self_test && candidate.is_file() {
            candidate
        } else {
            stub.clone()
        };
        println!("cargo:rerun-if-changed={}", path.display());
        println!("cargo:rustc-env={}={}", variable, path.display());
    }
}
