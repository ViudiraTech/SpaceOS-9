/*
 *
 *       user/spui_ui/src/gpu.rs
 *       DRM device queries and the compositor status file
 *
 *       2026/12/25 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! What the GPU can do and whether the shell currently composites on it. The
//! compositor lives in the shell; it publishes its state through a file in the
//! runtime directory so that other programs can report it.

use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::path::Path;

pub const IOC_WRITE: u64 = 1;
pub const IOC_READ: u64 = 2;
pub const IOC_RW: u64 = IOC_READ | IOC_WRITE;

pub const fn drm_ioc(dir: u64, nr: u64, size: u64) -> libc::Ioctl {
    ((dir << 30) | (size << 16) | ((b'd' as u64) << 8) | nr) as u32 as libc::Ioctl
}

pub const DRM_IOCTL_VERSION: libc::Ioctl = drm_ioc(IOC_RW, 0x00, 64);
pub const DRM_IOCTL_VIRTGPU_GETPARAM: libc::Ioctl = drm_ioc(IOC_RW, 0x43, 16);
pub const DRM_IOCTL_VIRTGPU_GET_CAPS: libc::Ioctl = drm_ioc(IOC_RW, 0x49, 24);

pub const VIRTGPU_PARAM_3D_FEATURES: u64 = 1;
pub const VIRTGPU_PARAM_RESOURCE_BLOB: u64 = 3;
pub const VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS: u64 = 7;

pub const VIRTGPU_CAPSET_VIRGL: u32 = 1;
pub const VIRTGPU_CAPSET_VIRGL2: u32 = 2;

#[repr(C)]
#[derive(Default)]
struct DrmVersion {
    major: i32,
    minor: i32,
    patchlevel: i32,
    _pad: u32,
    name_len: u64,
    name: u64,
    date_len: u64,
    date: u64,
    desc_len: u64,
    desc: u64,
}
const _: () = assert!(std::mem::size_of::<DrmVersion>() == 64);

#[repr(C)]
#[derive(Default)]
struct VirtgpuGetParam {
    param: u64,
    value: u64,
}
const _: () = assert!(std::mem::size_of::<VirtgpuGetParam>() == 16);

#[repr(C)]
#[derive(Default)]
struct VirtgpuGetCaps {
    cap_set_id: u32,
    cap_set_ver: u32,
    addr: u64,
    size: u32,
    pad: u32,
}
const _: () = assert!(std::mem::size_of::<VirtgpuGetCaps>() == 24);

/// Fields that could not be determined are empty.
#[derive(Clone, Debug, Default)]
pub struct GpuInfo {
    /// The shell is compositing on this GPU right now.
    pub active: bool,
    /// The GPU can run the 3D compositor.
    pub hw_capable: bool,
    pub driver: String,
    pub renderer: String,
    pub gl_version: String,
    pub max_tex_size: u32,
    pub frame_ms: Option<String>,
}

pub fn ioctl_raw<T>(fd: i32, req: libc::Ioctl, arg: &mut T) -> std::io::Result<()> {
    // SAFETY: `arg` matches the Linux DRM/KMS/VIRTGPU UAPI struct layout for `req`.
    let rc = unsafe { libc::ioctl(fd, req, arg as *mut T) };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn query_driver_name(fd: i32) -> Option<String> {
    let mut name_buf = [0u8; 64];
    let mut ver = DrmVersion {
        name_len: name_buf.len() as u64,
        name: name_buf.as_mut_ptr() as u64,
        ..Default::default()
    };
    ioctl_raw(fd, DRM_IOCTL_VERSION, &mut ver).ok()?;
    let len = (ver.name_len as usize).min(name_buf.len());
    let s = std::str::from_utf8(&name_buf[..len])
        .ok()?
        .trim_end_matches('\0');
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

pub fn query_virtgpu_param(fd: i32, param: u64) -> Option<u64> {
    let mut val = 0u64;
    let mut req = VirtgpuGetParam {
        param,
        value: &mut val as *mut u64 as u64,
    };
    ioctl_raw(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &mut req).ok()?;
    Some(val)
}

#[derive(Default)]
struct VirglCapsSummary {
    capset_id: u32,
    glsl_level: u32,
    max_tex_2d: u32,
    renderer: String,
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    if off + 4 > buf.len() {
        return 0;
    }
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn query_virgl_caps(fd: i32, capset_mask: u64) -> Option<VirglCapsSummary> {
    let capset_id = if capset_mask & (1u64 << VIRTGPU_CAPSET_VIRGL2) != 0 {
        VIRTGPU_CAPSET_VIRGL2
    } else if capset_mask & (1u64 << VIRTGPU_CAPSET_VIRGL) != 0 {
        VIRTGPU_CAPSET_VIRGL
    } else {
        return None;
    };
    let mut buf = vec![0u8; 1408];
    let mut req = VirtgpuGetCaps {
        cap_set_id: capset_id,
        cap_set_ver: if capset_id == VIRTGPU_CAPSET_VIRGL2 {
            2
        } else {
            1
        },
        addr: buf.as_mut_ptr() as u64,
        size: buf.len() as u32,
        pad: 0,
    };
    if ioctl_raw(fd, DRM_IOCTL_VIRTGPU_GET_CAPS, &mut req).is_err() {
        req.cap_set_ver = 1;
        req.size = 308;
        ioctl_raw(fd, DRM_IOCTL_VIRTGPU_GET_CAPS, &mut req).ok()?;
    }
    let glsl_level = read_u32_le(&buf, 264);
    let max_tex_2d = if capset_id == VIRTGPU_CAPSET_VIRGL2 {
        read_u32_le(&buf, 484)
    } else {
        0
    };
    let renderer = if capset_id == VIRTGPU_CAPSET_VIRGL2 && buf.len() >= 696 + 64 {
        let raw = &buf[696..696 + 64];
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        String::from_utf8_lossy(&raw[..end]).trim().to_string()
    } else {
        String::new()
    };
    Some(VirglCapsSummary {
        capset_id,
        glsl_level,
        max_tex_2d,
        renderer,
    })
}

fn format_gl_version(glsl_level: u32) -> String {
    let gl = match glsl_level {
        460.. => "OpenGL 4.6",
        450..=459 => "OpenGL 4.5",
        440..=449 => "OpenGL 4.4",
        430..=439 => "OpenGL 4.3",
        420..=429 => "OpenGL 4.2",
        410..=419 => "OpenGL 4.1",
        400..=409 => "OpenGL 4.0",
        330..=399 => "OpenGL 3.3",
        150..=329 => "OpenGL 3.2",
        140..=149 => "OpenGL 3.1",
        130..=139 => "OpenGL 3.0",
        1..=129 => "OpenGL 2.1",
        0 => "OpenGL",
    };
    if glsl_level > 0 {
        format!("{gl}，GLSL {glsl_level}")
    } else {
        gl.to_string()
    }
}

fn status_file_path() -> String {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.is_empty() && Path::new(&dir).is_dir() {
            return format!("{dir}/spui-gpu3d.status");
        }
    }
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    format!("/tmp/spui-gpu3d-{uid}.status")
}

pub fn write_runtime_status(active: bool, avg_ms: Option<f32>) {
    let body = if active {
        if let Some(ms) = avg_ms {
            format!("active=1\nmode=direct_scanout\nframe_ms={ms:.2}\n")
        } else {
            "active=1\nmode=direct_scanout\n".to_string()
        }
    } else {
        "active=0\nmode=cpu\n".to_string()
    };
    let _ = std::fs::write(status_file_path(), body);
}

fn read_runtime_status() -> (bool, Option<String>) {
    let Ok(text) = std::fs::read_to_string(status_file_path()) else {
        return (false, None);
    };
    let active = text.lines().any(|l| l.trim() == "active=1");
    let ms = text
        .lines()
        .find_map(|l| l.strip_prefix("frame_ms="))
        .map(|s| s.trim().to_string());
    (active, ms)
}

/// Query the GPU and the compositor state. Does not disturb a running
/// compositor.
pub fn probe() -> GpuInfo {
    let mut info = GpuInfo::default();
    let device = ["/dev/dri/renderD128", "/dev/dri/card0"]
        .iter()
        .find_map(|path| OpenOptions::new().read(true).write(true).open(path).ok());
    let Some(file) = device else {
        if Path::new("/dev/dri/card0").exists() {
            info.driver = "simpledrm".to_string();
        }
        return info;
    };
    let fd = file.as_raw_fd();
    info.driver = query_driver_name(fd).unwrap_or_else(|| "drm".to_string());
    if info.driver != "virtio_gpu" {
        return info;
    }

    let has_3d = query_virtgpu_param(fd, VIRTGPU_PARAM_3D_FEATURES).unwrap_or(0) != 0;
    let capsets = query_virtgpu_param(fd, VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS).unwrap_or(0);
    let has_virgl =
        (capsets & ((1u64 << VIRTGPU_CAPSET_VIRGL) | (1u64 << VIRTGPU_CAPSET_VIRGL2))) != 0;
    if !has_3d || !has_virgl {
        return info;
    }

    let caps = query_virgl_caps(fd, capsets).unwrap_or_default();
    info.hw_capable = true;
    (info.active, info.frame_ms) = read_runtime_status();
    info.renderer = if caps.renderer.is_empty() {
        if caps.capset_id == VIRTGPU_CAPSET_VIRGL2 {
            "VirGL 2".to_string()
        } else {
            "VirGL".to_string()
        }
    } else {
        caps.renderer
    };
    info.gl_version = format_gl_version(caps.glsl_level);
    info.max_tex_size = caps.max_tex_2d;
    info
}
