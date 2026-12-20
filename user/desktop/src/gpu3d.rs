/*
 *
 *       user/desktop/src/gpu3d.rs
 *       Zero-readback Direct-Scanout VirGL 3D GPU compositor for SPUI Aero
 *
 *       2026/12/14 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Mature zero-readback VirGL 3D hardware compositor for SPUI 4.0 Aero.
//!
//! Architecture (standard Linux RandR 1.6 DRM Lease + Direct KMS Scanout):
//! 1. Acquires the active CRTC+output DRM master fd from Xorg via RandR 1.6
//!    `RRCreateLease` (Xorg keeps X11 apps, libinput, XComposite, XDamage, and
//!    XFixes alive while yielding KMS scanout ownership to `spui`).
//! 2. Uses that leased DRM fd for both VirGL 3D rendering (`VIRTGPU_*`) and
//!    double-buffered KMS direct scanout (`MODE_ADDFB2` + `MODE_SETCRTC` /
//!    `MODE_PAGE_FLIP` on `VIRGL_BIND_SCANOUT` 3D FBO textures).
//! 3. Keeps all window, desktop, reflection, and shell textures resident in
//!    host GPU VRAM; uploads ONLY `XDamage` / dirty sub-rects one-way via
//!    `TRANSFER_TO_HOST`. **Zero `TRANSFER_FROM_HOST` / `glReadPixels`**,
//!    **zero `XShmPutImage`**, **zero ShadowFB memcpy** in the frame loop.
//! 4. Executes the entire full-blooded Aero scene in ONE `EXECBUFFER`:
//!    Dual-Kawase GPU blur pyramid (`1/2 -> 1/4 -> 1/2`), screen-anchored
//!    `reflection.png` diagonal glass shader, analytical SDF soft shadows,
//!    hardware-bilinear window/animation/ghost/thumbnail scaling, and
//!    perspective-correct Flip 3D.
//! 5. Drives the 64x64 hardware cursor plane via `DRM_IOCTL_MODE_CURSOR2`
//!    synchronized from `XFixesGetCursorImage` + `XInput2 XI_RawMotion`.

use crate::draw::Rect;
use crate::theme::Theme;
use crate::vortex::VortexAssets;
use crate::x11::X;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as RandrExt};
use x11rb::protocol::xfixes::{self, ConnectionExt as XFixesExt};
use x11rb::protocol::xinput::{self, ConnectionExt as XInputExt};

// ---- Linux DRM / KMS / VIRTGPU ioctl numbers (x86_64 UAPI) ----

const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;
const IOC_RW: u64 = IOC_READ | IOC_WRITE;

const fn drm_ioc(dir: u64, nr: u64, size: u64) -> libc::Ioctl {
    ((dir << 30) | (size << 16) | ((b'd' as u64) << 8) | nr) as u32 as libc::Ioctl
}

const DRM_IOCTL_VERSION: libc::Ioctl = drm_ioc(IOC_RW, 0x00, 64);
const DRM_IOCTL_GEM_CLOSE: libc::Ioctl = drm_ioc(IOC_WRITE, 0x09, 8);
const DRM_IOCTL_VIRTGPU_MAP: libc::Ioctl = drm_ioc(IOC_RW, 0x41, 16);
const DRM_IOCTL_VIRTGPU_EXECBUFFER: libc::Ioctl = drm_ioc(IOC_RW, 0x42, 64);
const DRM_IOCTL_VIRTGPU_GETPARAM: libc::Ioctl = drm_ioc(IOC_RW, 0x43, 16);
const DRM_IOCTL_VIRTGPU_RESOURCE_CREATE: libc::Ioctl = drm_ioc(IOC_RW, 0x44, 56);
const DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST: libc::Ioctl = drm_ioc(IOC_RW, 0x47, 44);
const DRM_IOCTL_VIRTGPU_WAIT: libc::Ioctl = drm_ioc(IOC_RW, 0x48, 8);
const DRM_IOCTL_VIRTGPU_GET_CAPS: libc::Ioctl = drm_ioc(IOC_RW, 0x49, 24);
const DRM_IOCTL_VIRTGPU_CONTEXT_INIT: libc::Ioctl = drm_ioc(IOC_RW, 0x4b, 16);

const DRM_IOCTL_MODE_GETRESOURCES: libc::Ioctl = drm_ioc(IOC_RW, 0xa0, 64);
const DRM_IOCTL_MODE_GETCRTC: libc::Ioctl = drm_ioc(IOC_RW, 0xa1, 104);
const DRM_IOCTL_MODE_SETCRTC: libc::Ioctl = drm_ioc(IOC_RW, 0xa2, 104);
const DRM_IOCTL_MODE_GETCONNECTOR: libc::Ioctl = drm_ioc(IOC_RW, 0xa7, 80);
const DRM_IOCTL_MODE_RMFB: libc::Ioctl = drm_ioc(IOC_RW, 0xaf, 4);
const DRM_IOCTL_MODE_PAGE_FLIP: libc::Ioctl = drm_ioc(IOC_RW, 0xb0, 24);
const DRM_IOCTL_MODE_CREATE_DUMB: libc::Ioctl = drm_ioc(IOC_RW, 0xb2, 32);
const DRM_IOCTL_MODE_CURSOR2: libc::Ioctl = drm_ioc(IOC_RW, 0xbb, 36);
const DRM_IOCTL_MODE_ADDFB2: libc::Ioctl = drm_ioc(IOC_RW, 0xb8, 104);

const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258; // 'XR24'
const CURSOR_SIZE: u32 = 64;

const VIRTGPU_PARAM_3D_FEATURES: u64 = 1;
const VIRTGPU_PARAM_RESOURCE_BLOB: u64 = 3;
const VIRTGPU_PARAM_CONTEXT_INIT: u64 = 6;
const VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS: u64 = 7;

const VIRTGPU_CAPSET_VIRGL: u32 = 1;
const VIRTGPU_CAPSET_VIRGL2: u32 = 2;

// ---- VirGL protocol constants (virgl_protocol.h / virgl_hw.h / p_defines.h) ----

const VIRGL_OBJECT_BLEND: u32 = 1;
const VIRGL_OBJECT_RASTERIZER: u32 = 2;
const VIRGL_OBJECT_DSA: u32 = 3;
const VIRGL_OBJECT_SHADER: u32 = 4;
const VIRGL_OBJECT_VERTEX_ELEMENTS: u32 = 5;
const VIRGL_OBJECT_SAMPLER_VIEW: u32 = 6;
const VIRGL_OBJECT_SAMPLER_STATE: u32 = 7;
const VIRGL_OBJECT_SURFACE: u32 = 8;

const VIRGL_CCMD_CREATE_OBJECT: u32 = 1;
const VIRGL_CCMD_BIND_OBJECT: u32 = 2;
const VIRGL_CCMD_DESTROY_OBJECT: u32 = 3;
const VIRGL_CCMD_SET_VIEWPORT_STATE: u32 = 4;
const VIRGL_CCMD_SET_FRAMEBUFFER_STATE: u32 = 5;
const VIRGL_CCMD_SET_VERTEX_BUFFERS: u32 = 6;
const VIRGL_CCMD_DRAW_VBO: u32 = 8;
const VIRGL_CCMD_SET_SAMPLER_VIEWS: u32 = 10;
const VIRGL_CCMD_SET_CONSTANT_BUFFER: u32 = 12;
const VIRGL_CCMD_BIND_SAMPLER_STATES: u32 = 18;
const VIRGL_CCMD_BIND_SHADER: u32 = 31;

const PIPE_BUFFER: u32 = 0;
const PIPE_TEXTURE_2D: u32 = 2;

const VIRGL_FORMAT_B8G8R8A8_UNORM: u32 = 1;
const VIRGL_FORMAT_R32G32B32A32_FLOAT: u32 = 31;
const VIRGL_FORMAT_R8_UNORM: u32 = 64;

const VIRGL_BIND_RENDER_TARGET: u32 = 1 << 1;
const VIRGL_BIND_SAMPLER_VIEW: u32 = 1 << 3;
const VIRGL_BIND_VERTEX_BUFFER: u32 = 1 << 4;
const VIRGL_BIND_SCANOUT: u32 = 1 << 18;

const PIPE_SHADER_VERTEX: u32 = 0;
const PIPE_SHADER_FRAGMENT: u32 = 1;
const PIPE_PRIM_TRIANGLE_STRIP: u32 = 5;

const PIPE_TEX_WRAP_REPEAT: u32 = 0;
const PIPE_TEX_WRAP_CLAMP_TO_EDGE: u32 = 2;
const PIPE_TEX_FILTER_LINEAR: u32 = 1;
const PIPE_TEX_MIPFILTER_NONE: u32 = 2;
const PIPE_MASK_RGBA: u32 = 0xf;
const PIPE_BLEND_ADD: u32 = 0;
const PIPE_BLENDFACTOR_ONE: u32 = 1;
const PIPE_BLENDFACTOR_INV_SRC_ALPHA: u32 = 0x13;

// Fixed VirGL pipeline object handles (1..64 reserved; dynamic textures start at 100)
const H_BLEND_REPLACE: u32 = 1;
const H_BLEND_PREMUL: u32 = 2;
const H_RS: u32 = 3;
const H_DSA: u32 = 4;
const H_VE: u32 = 5;
const H_SAMPLER_CLAMP: u32 = 6;
const H_SAMPLER_REPEAT_X: u32 = 7;
const H_VS_QUAD: u32 = 10;
const H_FS_TEXTURE: u32 = 11;
const H_FS_KAWASE_DOWN: u32 = 12;
const H_FS_KAWASE_UP: u32 = 13;
const H_FS_AERO_GLASS: u32 = 14;
const H_FS_SHADOW: u32 = 15;
const H_FS_SOLID_ROUND: u32 = 16;
const H_FS_FLIP3D: u32 = 17;

/// Full-blooded Aero Dual-Kawase blur halo radius when 3D hardware is active.
pub const FULL_AERO_BLUR_RADIUS: i32 = 16;

/// Max vertices per frame VBO (4096 vertices = 1024 quads = 128 KiB).
const MAX_FRAME_VERTS: usize = 4096;
const VBO_BYTES: u32 = (MAX_FRAME_VERTS * 32) as u32;

// ---- TGSI Shaders ----

const VS_QUAD_TGSI: &str = "\
VERT
DCL IN[0]
DCL IN[1]
DCL OUT[0], POSITION
DCL OUT[1], GENERIC[0]
MOV OUT[0], IN[0]
MOV OUT[1], IN[1]
END
";

// Textured quad shader (supports opaque XRGB via force_opaque=1 and premul ARGB via 0).
// CONST[0] = (opacity, force_opaque, 0.0, 0.0)
const FS_TEXTURE_TGSI: &str = "\
FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL OUT[0], COLOR
DCL SAMP[0]
DCL SVIEW[0], 2D, FLOAT
DCL CONST[0]
DCL TEMP[0]
TEX TEMP[0], IN[0], SAMP[0], 2D
MAX TEMP[0].w, TEMP[0].wwww, CONST[0].yyyy
MUL TEMP[0], TEMP[0], CONST[0].xxxx
MOV OUT[0], TEMP[0]
END
";

// Dual-Kawase 5-tap downsample (exact KWin / Picom blur pass).
// CONST[0] = (dx, dy, u_min, v_min)
// CONST[1] = (u_max, v_max, -dx, -dy)
const FS_KAWASE_DOWN_TGSI: &str = "\
FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL OUT[0], COLOR
DCL SAMP[0]
DCL SVIEW[0], 2D, FLOAT
DCL CONST[0..1]
DCL TEMP[0..2]
IMM[0] FLT32 { 0.5, 0.125, 1.0, 0.0 }
MAX TEMP[1].xy, IN[0].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[0], TEMP[1], SAMP[0], 2D
MUL TEMP[0], TEMP[0], IMM[0].xxxx
ADD TEMP[1].xy, IN[0].xyyy, CONST[0].xyyy
MAX TEMP[1].xy, TEMP[1].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[2], TEMP[1], SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].yyyy, TEMP[0]
ADD TEMP[1].xy, IN[0].xyyy, CONST[1].zwww
MAX TEMP[1].xy, TEMP[1].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[2], TEMP[1], SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].yyyy, TEMP[0]
MOV TEMP[2].x, CONST[0].xxxx
MOV TEMP[2].y, CONST[1].wwww
ADD TEMP[1].xy, IN[0].xyyy, TEMP[2].xyyy
MAX TEMP[1].xy, TEMP[1].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[2], TEMP[1], SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].yyyy, TEMP[0]
MOV TEMP[2].x, CONST[1].zzzz
MOV TEMP[2].y, CONST[0].yyyy
ADD TEMP[1].xy, IN[0].xyyy, TEMP[2].xyyy
MAX TEMP[1].xy, TEMP[1].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[2], TEMP[1], SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].yyyy, TEMP[0]
MOV TEMP[0].w, IMM[0].zzzz
MOV OUT[0], TEMP[0]
END
";

// Dual-Kawase 8-tap diamond upsample (exact KWin / Picom blur pass).
// CONST[0] = (dx, dy, u_min, v_min)
// CONST[1] = (u_max, v_max, 2*dx, 2*dy)
const FS_KAWASE_UP_TGSI: &str = "\
FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL OUT[0], COLOR
DCL SAMP[0]
DCL SVIEW[0], 2D, FLOAT
DCL CONST[0..1]
DCL TEMP[0..2]
IMM[0] FLT32 { 0.083333336, 0.16666667, 1.0, 0.0 }
MOV TEMP[2].x, CONST[1].zzzz
MOV TEMP[2].y, IMM[0].wwww
ADD TEMP[1].xy, IN[0].xyyy, TEMP[2].xyyy
MAX TEMP[1].xy, TEMP[1].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[0], TEMP[1], SAMP[0], 2D
MUL TEMP[0], TEMP[0], IMM[0].xxxx
SUB TEMP[1].xy, IN[0].xyyy, TEMP[2].xyyy
MAX TEMP[1].xy, TEMP[1].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[2], TEMP[1], SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].xxxx, TEMP[0]
MOV TEMP[2].x, IMM[0].wwww
MOV TEMP[2].y, CONST[1].wwww
ADD TEMP[1].xy, IN[0].xyyy, TEMP[2].xyyy
MAX TEMP[1].xy, TEMP[1].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[2], TEMP[1], SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].xxxx, TEMP[0]
MOV TEMP[2].x, IMM[0].wwww
MOV TEMP[2].y, CONST[1].wwww
SUB TEMP[1].xy, IN[0].xyyy, TEMP[2].xyyy
MAX TEMP[1].xy, TEMP[1].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[2], TEMP[1], SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].xxxx, TEMP[0]
ADD TEMP[1].xy, IN[0].xyyy, CONST[0].xyyy
MAX TEMP[1].xy, TEMP[1].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[2], TEMP[1], SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].yyyy, TEMP[0]
SUB TEMP[1].xy, IN[0].xyyy, CONST[0].xyyy
MAX TEMP[1].xy, TEMP[1].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[2], TEMP[1], SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].yyyy, TEMP[0]
MOV TEMP[2].x, CONST[0].xxxx
MOV TEMP[2].y, IMM[0].wwww
SUB TEMP[2].y, TEMP[2].yyyy, CONST[0].yyyy
ADD TEMP[1].xy, IN[0].xyyy, TEMP[2].xyyy
MAX TEMP[1].xy, TEMP[1].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[2], TEMP[1], SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].yyyy, TEMP[0]
MOV TEMP[2].x, CONST[0].xxxx
MOV TEMP[2].y, IMM[0].wwww
SUB TEMP[2].y, TEMP[2].yyyy, CONST[0].yyyy
SUB TEMP[1].xy, IN[0].xyyy, TEMP[2].xyyy
MAX TEMP[1].xy, TEMP[1].xyyy, CONST[0].zwww
MIN TEMP[1].xy, TEMP[1].xyyy, CONST[1].xyyy
TEX TEMP[2], TEMP[1], SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].yyyy, TEMP[0]
MOV TEMP[0].w, IMM[0].zzzz
MOV OUT[0], TEMP[0]
END
";

// Full-blooded Windows 7 / VortexGlass Aero shader:
// SAMP[0]  = Dual-Kawase blurred backdrop
// SAMP[1]  = screen-anchored reflection.png (REPEAT on S, CLAMP on T)
// IN[0]    = (blur_u, blur_v, px - cx, py - cy)
// CONST[0] = (inner_hw, inner_hh, corner_r, sheen_opacity)
// CONST[1] = (tint_r, tint_g, tint_b, tint_a)
// CONST[2] = (outer_r, outer_g, outer_b, outer_a)
// CONST[3] = (refl_u_origin, refl_v_origin, inv_refl_w, inv_refl_h)
// CONST[4] = (inner_r, inner_g, inner_b, inner_a)
// CONST[5] = (gloss_strength, opacity, inv_rect_h, half_h)
const FS_AERO_GLASS_TGSI: &str = "\
FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL OUT[0], COLOR
DCL SAMP[0]
DCL SAMP[1]
DCL SVIEW[0], 2D, FLOAT
DCL SVIEW[1], 2D, FLOAT
DCL CONST[0..5]
DCL TEMP[0..4]
IMM[0] FLT32 { 0.0, 1.0, 0.5, 0.000001 }
IMM[1] FLT32 { 1.0, 2.0, -2.2, 0.0 }
ABS TEMP[1].xy, IN[0].zwww
SUB TEMP[1].xy, TEMP[1].xyyy, CONST[0].xyyy
MAX TEMP[2].xy, TEMP[1].xyyy, IMM[0].xxxx
MUL TEMP[2].z, TEMP[2].xxxx, TEMP[2].xxxx
MAD TEMP[2].z, TEMP[2].yyyy, TEMP[2].yyyy, TEMP[2].zzzz
MAX TEMP[2].z, TEMP[2].zzzz, IMM[0].wwww
RSQ TEMP[2].w, TEMP[2].zzzz
MUL TEMP[2].z, TEMP[2].zzzz, TEMP[2].wwww
MAX TEMP[1].z, TEMP[1].xxxx, TEMP[1].yyyy
MIN TEMP[1].z, TEMP[1].zzzz, IMM[0].xxxx
ADD TEMP[1].z, TEMP[2].zzzz, TEMP[1].zzzz
SUB TEMP[1].z, TEMP[1].zzzz, CONST[0].zzzz
SUB TEMP[1].w, IMM[0].zzzz, TEMP[1].zzzz
MAX TEMP[1].w, TEMP[1].wwww, IMM[0].xxxx
MIN TEMP[1].w, TEMP[1].wwww, IMM[0].yyyy
TEX TEMP[0], IN[0], SAMP[0], 2D
LRP TEMP[0].xyz, CONST[1].wwww, CONST[1].xyzz, TEMP[0].xyzz
ADD TEMP[3].x, IN[0].wwww, CONST[5].wwww
MUL TEMP[3].x, TEMP[3].xxxx, CONST[5].zzzz
MAD TEMP[3].x, TEMP[3].xxxx, IMM[1].zzzz, IMM[0].yyyy
MAX TEMP[3].x, TEMP[3].xxxx, IMM[0].xxxx
MUL TEMP[3].x, TEMP[3].xxxx, CONST[5].xxxx
ADD TEMP[0].xyz, TEMP[0].xyzz, TEMP[3].xxxx
MAD TEMP[3].xy, IN[0].zwww, CONST[3].zwww, CONST[3].xyyy
TEX TEMP[4], TEMP[3], SAMP[1], 2D
MUL TEMP[4], TEMP[4], CONST[0].wwww
SUB TEMP[3].z, IMM[0].yyyy, TEMP[4].wwww
MAD TEMP[0].xyz, TEMP[0].xyzz, TEMP[3].zzzz, TEMP[4].xyzz
ADD TEMP[3].x, TEMP[1].zzzz, IMM[1].xxxx
SUB TEMP[3].x, IMM[0].zzzz, TEMP[3].xxxx
MAX TEMP[3].x, TEMP[3].xxxx, IMM[0].xxxx
MIN TEMP[3].x, TEMP[3].xxxx, IMM[0].yyyy
ADD TEMP[3].y, TEMP[1].zzzz, IMM[1].yyyy
SUB TEMP[3].y, IMM[0].zzzz, TEMP[3].yyyy
MAX TEMP[3].y, TEMP[3].yyyy, IMM[0].xxxx
MIN TEMP[3].y, TEMP[3].yyyy, IMM[0].yyyy
SUB TEMP[3].z, TEMP[3].xxxx, TEMP[3].yyyy
MAX TEMP[3].z, TEMP[3].zzzz, IMM[0].xxxx
MUL TEMP[3].z, TEMP[3].zzzz, CONST[4].wwww
LRP TEMP[0].xyz, TEMP[3].zzzz, CONST[4].xyzz, TEMP[0].xyzz
SUB TEMP[3].w, TEMP[1].wwww, TEMP[3].xxxx
MAX TEMP[3].w, TEMP[3].wwww, IMM[0].xxxx
MUL TEMP[3].w, TEMP[3].wwww, CONST[2].wwww
LRP TEMP[0].xyz, TEMP[3].wwww, CONST[2].xyzz, TEMP[0].xyzz
MIN TEMP[0].xyz, TEMP[0].xyzz, IMM[0].yyyy
MAX TEMP[0].xyz, TEMP[0].xyzz, IMM[0].xxxx
MUL TEMP[1].w, TEMP[1].wwww, CONST[5].yyyy
MUL TEMP[0].xyz, TEMP[0].xyzz, TEMP[1].wwww
MOV TEMP[0].w, TEMP[1].wwww
MOV OUT[0], TEMP[0]
END
";

// Analytical SDF soft rounded-rect drop shadow in 1 quad.
// IN[0].zw = (px - cx, py - cy)
// CONST[0] = (inner_hw, inner_hh, corner_r, inv_blur)
// CONST[1] = (0.0, 0.0, 0.0, max_alpha)
const FS_SHADOW_TGSI: &str = "\
FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL OUT[0], COLOR
DCL CONST[0..1]
DCL TEMP[0..1]
IMM[0] FLT32 { 0.0, 1.0, 0.000001, 3.0 }
IMM[1] FLT32 { -2.0, 0.0, 0.0, 0.0 }
ABS TEMP[0].xy, IN[0].zwww
SUB TEMP[0].xy, TEMP[0].xyyy, CONST[0].xyyy
MAX TEMP[0].xy, TEMP[0].xyyy, IMM[0].xxxx
MUL TEMP[0].z, TEMP[0].xxxx, TEMP[0].xxxx
MAD TEMP[0].z, TEMP[0].yyyy, TEMP[0].yyyy, TEMP[0].zzzz
MAX TEMP[0].z, TEMP[0].zzzz, IMM[0].zzzz
RSQ TEMP[0].w, TEMP[0].zzzz
MUL TEMP[0].z, TEMP[0].zzzz, TEMP[0].wwww
SUB TEMP[0].z, TEMP[0].zzzz, CONST[0].zzzz
MAX TEMP[0].z, TEMP[0].zzzz, IMM[0].xxxx
MUL TEMP[0].z, TEMP[0].zzzz, CONST[0].wwww
MIN TEMP[0].z, TEMP[0].zzzz, IMM[0].yyyy
SUB TEMP[0].w, IMM[0].yyyy, TEMP[0].zzzz
MUL TEMP[1].x, TEMP[0].wwww, TEMP[0].wwww
MAD TEMP[1].y, TEMP[0].wwww, IMM[1].xxxx, IMM[0].wwww
MUL TEMP[1].x, TEMP[1].xxxx, TEMP[1].yyyy
MUL TEMP[1].x, TEMP[1].xxxx, TEMP[0].wwww
MUL TEMP[1].w, TEMP[1].xxxx, CONST[1].wwww
MOV TEMP[1].xyz, IMM[0].xxxx
MOV OUT[0], TEMP[1]
END
";

// Analytical anti-aliased rounded-rect fill + border.
// IN[0].zw = (px - cx, py - cy)
// CONST[0] = (inner_hw, inner_hh, corner_r, border_w)
// CONST[1] = (fill_r, fill_g, fill_b, fill_a)
// CONST[2] = (border_r, border_g, border_b, border_a)
const FS_SOLID_ROUND_TGSI: &str = "\
FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL OUT[0], COLOR
DCL CONST[0..2]
DCL TEMP[0..2]
IMM[0] FLT32 { 0.0, 1.0, 0.5, 0.000001 }
ABS TEMP[0].xy, IN[0].zwww
SUB TEMP[0].xy, TEMP[0].xyyy, CONST[0].xyyy
MAX TEMP[1].xy, TEMP[0].xyyy, IMM[0].xxxx
MUL TEMP[1].z, TEMP[1].xxxx, TEMP[1].xxxx
MAD TEMP[1].z, TEMP[1].yyyy, TEMP[1].yyyy, TEMP[1].zzzz
MAX TEMP[1].z, TEMP[1].zzzz, IMM[0].wwww
RSQ TEMP[1].w, TEMP[1].zzzz
MUL TEMP[1].z, TEMP[1].zzzz, TEMP[1].wwww
MAX TEMP[0].z, TEMP[0].xxxx, TEMP[0].yyyy
MIN TEMP[0].z, TEMP[0].zzzz, IMM[0].xxxx
ADD TEMP[0].z, TEMP[1].zzzz, TEMP[0].zzzz
SUB TEMP[0].z, TEMP[0].zzzz, CONST[0].zzzz
SUB TEMP[0].w, IMM[0].zzzz, TEMP[0].zzzz
MAX TEMP[0].w, TEMP[0].wwww, IMM[0].xxxx
MIN TEMP[0].w, TEMP[0].wwww, IMM[0].yyyy
ADD TEMP[1].x, TEMP[0].zzzz, CONST[0].wwww
SUB TEMP[1].x, IMM[0].zzzz, TEMP[1].xxxx
MAX TEMP[1].x, TEMP[1].xxxx, IMM[0].xxxx
MIN TEMP[1].x, TEMP[1].xxxx, IMM[0].yyyy
SUB TEMP[1].y, TEMP[0].wwww, TEMP[1].xxxx
MAX TEMP[1].y, TEMP[1].yyyy, IMM[0].xxxx
MUL TEMP[1].z, TEMP[1].xxxx, CONST[1].wwww
MUL TEMP[1].w, TEMP[1].yyyy, CONST[2].wwww
MUL TEMP[2].xyz, CONST[1].xyzz, TEMP[1].zzzz
MAD TEMP[2].xyz, CONST[2].xyzz, TEMP[1].wwww, TEMP[2].xyzz
ADD TEMP[2].w, TEMP[1].zzzz, TEMP[1].wwww
MIN TEMP[2].w, TEMP[2].wwww, IMM[0].yyyy
MOV OUT[0], TEMP[2]
END
";

// Perspective-correct 3D textured Aero Flip 3D card fragment shader.
// IN[0]    = (u_tex, v_tex, u_norm, v_norm)
// CONST[0] = (border_u, border_v, opacity, -shade_strength)
// CONST[1] = (border_r, border_g, border_b, border_a)
// CONST[2] = (1 - border_u, 1 - border_v, sheen_strength, has_tex)
const FS_FLIP3D_TGSI: &str = "\
FRAG
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL OUT[0], COLOR
DCL SAMP[0]
DCL SVIEW[0], 2D, FLOAT
DCL CONST[0..2]
DCL TEMP[0..2]
IMM[0] FLT32 { 1.0, 0.0, 0.72, 0.28 }
IMM[1] FLT32 { 0.14, 0.24, 0.36, 1.0 }
IMM[2] FLT32 { 0.46, -4.5, 0.0, 0.0 }
TEX TEMP[0], IN[0], SAMP[0], 2D
SUB TEMP[1].x, IMM[0].xxxx, TEMP[0].wwww
MAD TEMP[0].xyz, IMM[1].xyzz, TEMP[1].xxxx, TEMP[0].xyzz
LRP TEMP[0].xyz, CONST[2].wwww, TEMP[0].xyzz, IMM[1].xyzz
MAD TEMP[1].x, IN[0].zzzz, CONST[0].wwww, IMM[0].xxxx
MUL TEMP[0].xyz, TEMP[0].xyzz, TEMP[1].xxxx
MUL TEMP[1].x, IN[0].zzzz, IMM[0].zzzz
MAD TEMP[1].x, IN[0].wwww, IMM[0].wwww, TEMP[1].xxxx
SUB TEMP[1].x, TEMP[1].xxxx, IMM[2].xxxx
ABS TEMP[1].x, TEMP[1].xxxx
MAD TEMP[1].x, TEMP[1].xxxx, IMM[2].yyyy, IMM[0].xxxx
MAX TEMP[1].x, TEMP[1].xxxx, IMM[0].yyyy
MUL TEMP[1].x, TEMP[1].xxxx, CONST[2].zzzz
ADD TEMP[0].xyz, TEMP[0].xyzz, TEMP[1].xxxx
SLT TEMP[2].x, IN[0].zzzz, CONST[0].xxxx
SLT TEMP[2].y, IN[0].wwww, CONST[0].yyyy
SGE TEMP[2].z, IN[0].zzzz, CONST[2].xxxx
SGE TEMP[2].w, IN[0].wwww, CONST[2].yyyy
MAX TEMP[2].x, TEMP[2].xxxx, TEMP[2].yyyy
MAX TEMP[2].z, TEMP[2].zzzz, TEMP[2].wwww
MAX TEMP[2].x, TEMP[2].xxxx, TEMP[2].zzzz
MUL TEMP[2].y, TEMP[2].xxxx, CONST[1].wwww
LRP TEMP[0].xyz, TEMP[2].yyyy, CONST[1].xyzz, TEMP[0].xyzz
MIN TEMP[0].xyz, TEMP[0].xyzz, IMM[0].xxxx
MAX TEMP[0].xyz, TEMP[0].xyzz, IMM[0].yyyy
MUL TEMP[0].xyz, TEMP[0].xyzz, CONST[0].zzzz
MOV TEMP[0].w, CONST[0].zzzz
MOV OUT[0], TEMP[0]
END
";

// ---- Linux DRM / KMS / VIRTGPU UAPI structs ----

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
struct DrmGemClose {
    handle: u32,
    pad: u32,
}
const _: () = assert!(std::mem::size_of::<DrmGemClose>() == 8);

#[repr(C)]
#[derive(Default)]
struct DrmModeCardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}
const _: () = assert!(std::mem::size_of::<DrmModeCardRes>() == 64);

#[repr(C)]
#[derive(Clone, Copy)]
struct DrmModeModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    kind: u32,
    name: [u8; 32],
}
const _: () = assert!(std::mem::size_of::<DrmModeModeInfo>() == 68);

impl Default for DrmModeModeInfo {
    fn default() -> Self {
        Self {
            clock: 0,
            hdisplay: 0,
            hsync_start: 0,
            hsync_end: 0,
            htotal: 0,
            hskew: 0,
            vdisplay: 0,
            vsync_start: 0,
            vsync_end: 0,
            vtotal: 0,
            vscan: 0,
            vrefresh: 0,
            flags: 0,
            kind: 0,
            name: [0; 32],
        }
    }
}

impl DrmModeModeInfo {
    fn synthetic(w: u16, h: u16) -> Self {
        let htotal = w.saturating_add(160);
        let vtotal = h.saturating_add(45);
        let clock = (u32::from(htotal) * u32::from(vtotal) * 60).div_ceil(1000);
        let mut name = [0u8; 32];
        let s = format!("{w}x{h}");
        let n = s.len().min(31);
        name[..n].copy_from_slice(&s.as_bytes()[..n]);
        Self {
            clock,
            hdisplay: w,
            hsync_start: w.saturating_add(48),
            hsync_end: w.saturating_add(80),
            htotal,
            hskew: 0,
            vdisplay: h,
            vsync_start: h.saturating_add(3),
            vsync_end: h.saturating_add(8),
            vtotal,
            vscan: 0,
            vrefresh: 60,
            flags: 2 | 8,
            kind: (1 << 6) | (1 << 3),
            name,
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct DrmModeCrtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: DrmModeModeInfo,
}
const _: () = assert!(std::mem::size_of::<DrmModeCrtc>() == 104);

#[repr(C)]
#[derive(Default)]
struct DrmModeGetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}
const _: () = assert!(std::mem::size_of::<DrmModeGetConnector>() == 80);

#[repr(C)]
#[derive(Default)]
struct DrmModeFbCmd2 {
    fb_id: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    modifier: [u64; 4],
}
const _: () = assert!(std::mem::size_of::<DrmModeFbCmd2>() == 104);

#[repr(C)]
#[derive(Default)]
struct DrmModePageFlip {
    crtc_id: u32,
    fb_id: u32,
    flags: u32,
    reserved: u32,
    user_data: u64,
}
const _: () = assert!(std::mem::size_of::<DrmModePageFlip>() == 24);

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

#[repr(C)]
#[derive(Default)]
struct VirtgpuContextSetParam {
    param: u64,
    value: u64,
}

#[repr(C)]
#[derive(Default)]
struct VirtgpuContextInit {
    num_params: u32,
    pad: u32,
    ctx_set_params: u64,
}
const _: () = assert!(std::mem::size_of::<VirtgpuContextInit>() == 16);

#[repr(C)]
#[derive(Default)]
struct VirtgpuResourceCreate {
    target: u32,
    format: u32,
    bind: u32,
    width: u32,
    height: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    flags: u32,
    bo_handle: u32,
    res_handle: u32,
    size: u32,
    stride: u32,
}
const _: () = assert!(std::mem::size_of::<VirtgpuResourceCreate>() == 56);

#[repr(C)]
#[derive(Default)]
struct VirtgpuMap {
    offset: u64,
    handle: u32,
    pad: u32,
}
const _: () = assert!(std::mem::size_of::<VirtgpuMap>() == 16);

#[repr(C)]
#[derive(Default)]
struct VirtgpuTransfer3d {
    bo_handle: u32,
    x: u32,
    y: u32,
    z: u32,
    w: u32,
    h: u32,
    d: u32,
    level: u32,
    offset: u32,
    stride: u32,
    layer_stride: u32,
}
const _: () = assert!(std::mem::size_of::<VirtgpuTransfer3d>() == 44);

#[repr(C)]
#[derive(Default)]
struct VirtgpuExecbuffer {
    flags: u32,
    size: u32,
    command: u64,
    bo_handles: u64,
    num_bo_handles: u32,
    fence_fd: i32,
    ring_idx: u32,
    syncobj_stride: u32,
    num_in_syncobjs: u32,
    num_out_syncobjs: u32,
    in_syncobjs: u64,
    out_syncobjs: u64,
}
const _: () = assert!(std::mem::size_of::<VirtgpuExecbuffer>() == 64);

#[repr(C)]
#[derive(Default)]
struct VirtgpuWait {
    handle: u32,
    flags: u32,
}
const _: () = assert!(std::mem::size_of::<VirtgpuWait>() == 8);

// ---- Public status descriptor (consumed by Settings -> Display and Shell) ----

static IS_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn is_active() -> bool {
    IS_ACTIVE.load(Ordering::Acquire)
}

#[derive(Clone, Debug)]
pub struct Gpu3dInfo {
    pub active: bool,
    pub hw_capable: bool,
    pub driver: String,
    pub backend: String,
    pub renderer: String,
    pub gl_version: String,
    pub max_tex_size: u32,
    pub aero_mode: String,
    pub features: String,
}

impl Default for Gpu3dInfo {
    fn default() -> Self {
        Self {
            active: false,
            hw_capable: false,
            driver: "未检测到".to_string(),
            backend: "软件光栅化 (CPU)".to_string(),
            renderer: "CPU 2D 合成器".to_string(),
            gl_version: "无".to_string(),
            max_tex_size: 0,
            aero_mode: "标准模式 (CPU)".to_string(),
            features: "2D 盒式模糊 · CPU 透视投影".to_string(),
        }
    }
}

// ---- Low-level ioctl helpers ----

fn ioctl_raw<T>(fd: i32, req: libc::Ioctl, arg: &mut T) -> std::io::Result<()> {
    // SAFETY: `arg` matches the Linux DRM/KMS/VIRTGPU UAPI struct layout for `req`.
    let rc = unsafe { libc::ioctl(fd, req, arg as *mut T) };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn query_driver_name(fd: i32) -> Option<String> {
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

fn query_virtgpu_param(fd: i32, param: u64) -> Option<u64> {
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
    max_version: u32,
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
    let max_version = read_u32_le(&buf, 0);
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
        max_version,
        glsl_level,
        max_tex_2d,
        renderer,
    })
}

fn format_gl_version(_capset_ver: u32, glsl_level: u32) -> String {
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
        0 => "OpenGL (VirGL)",
    };
    if glsl_level > 0 {
        format!("{gl} · GLSL {glsl_level}")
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

fn write_runtime_status(active: bool, avg_ms: Option<f32>) {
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

/// Probe current DRM / VirGL 3D hardware acceleration state (fast, non-invasive).
pub fn probe_status() -> Gpu3dInfo {
    let mut info = Gpu3dInfo::default();
    let render_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/dri/renderD128")
        .or_else(|_| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/dri/card0")
        });
    let Ok(file) = render_file else {
        if Path::new("/dev/dri/card0").exists() {
            info.driver = "drm/simpledrm".to_string();
            info.backend = "2D 帧缓冲 (无 3D 渲染节点)".to_string();
        }
        return info;
    };
    let fd = file.as_raw_fd();
    let driver = query_driver_name(fd).unwrap_or_else(|| "drm".to_string());
    info.driver = driver.clone();

    if driver != "virtio_gpu" {
        info.backend = format!("{driver} (2D / 软件渲染)");
        return info;
    }

    let has_3d = query_virtgpu_param(fd, VIRTGPU_PARAM_3D_FEATURES).unwrap_or(0) != 0;
    let capsets = query_virtgpu_param(fd, VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS).unwrap_or(0);
    let has_virgl =
        (capsets & ((1u64 << VIRTGPU_CAPSET_VIRGL) | (1u64 << VIRTGPU_CAPSET_VIRGL2))) != 0;

    if !has_3d || !has_virgl {
        info.backend = "VirtIO-GPU 2D (未开启 VirGL 3D)".to_string();
        info.renderer = "CPU 2D 合成器".to_string();
        info.aero_mode = "标准模式 (CPU 软件合成)".to_string();
        return info;
    }

    let caps = query_virgl_caps(fd, capsets).unwrap_or_default();
    info.hw_capable = true;
    let (rt_active, rt_ms) = read_runtime_status();
    info.active = IS_ACTIVE.load(Ordering::Acquire) || rt_active;
    let cap_tag = if caps.capset_id == VIRTGPU_CAPSET_VIRGL2 {
        "VirGL2"
    } else {
        "VirGL"
    };
    let blob_tag = if query_virtgpu_param(fd, VIRTGPU_PARAM_RESOURCE_BLOB).unwrap_or(0) != 0 {
        " + Blob"
    } else {
        ""
    };
    info.backend = if info.active {
        format!("VirtIO-GPU {cap_tag}{blob_tag} (DRM 直通扫描输出)")
    } else {
        format!("VirtIO-GPU {cap_tag}{blob_tag} (3D 硬件就绪)")
    };
    info.renderer = if !caps.renderer.is_empty() {
        caps.renderer
    } else {
        format!("VirtIO-GPU {cap_tag} 宿主 GPU")
    };
    info.gl_version = format_gl_version(caps.max_version, caps.glsl_level);
    info.max_tex_size = caps.max_tex_2d;
    if info.active {
        info.aero_mode = "满血版 Aero (3D 零回读直通合成)".to_string();
        info.features = if let Some(ms) = rt_ms {
            format!("Dual-Kawase 模糊 · 零回读直通 · ~{ms}ms/帧")
        } else {
            "Dual-Kawase 模糊 · 零回读翻页 · 硬件 Flip 3D".to_string()
        };
    } else {
        info.aero_mode = "硬件就绪 · 当前回退 CPU 合成".to_string();
    }
    info
}

/// Quick read-only check whether VirGL 3D is present on this VM before requesting a DRM lease.
fn hardware_supports_virgl3d() -> bool {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/dri/renderD128")
    else {
        return false;
    };
    let fd = file.as_raw_fd();
    if query_driver_name(fd).as_deref() != Some("virtio_gpu") {
        return false;
    }
    if query_virtgpu_param(fd, VIRTGPU_PARAM_3D_FEATURES).unwrap_or(0) == 0 {
        return false;
    }
    let capsets = query_virtgpu_param(fd, VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS).unwrap_or(0);
    (capsets & ((1u64 << VIRTGPU_CAPSET_VIRGL) | (1u64 << VIRTGPU_CAPSET_VIRGL2))) != 0
}

// ---- VirGL command stream builder ----

#[inline]
const fn cmd0(cmd: u32, obj: u32, len: u32) -> u32 {
    (cmd & 0xff) | ((obj & 0xff) << 8) | ((len & 0xffff) << 16)
}

struct CmdBuf {
    words: Vec<u32>,
}

impl CmdBuf {
    fn new() -> Self {
        Self {
            words: Vec::with_capacity(2048),
        }
    }

    fn clear(&mut self) {
        self.words.clear();
    }

    #[inline]
    fn push(&mut self, w: u32) {
        self.words.push(w);
    }

    #[inline]
    fn push_f32(&mut self, v: f32) {
        self.words.push(v.to_bits());
    }

    fn create_blend(&mut self, handle: u32, premul_over: bool) {
        self.push(cmd0(VIRGL_CCMD_CREATE_OBJECT, VIRGL_OBJECT_BLEND, 11));
        self.push(handle);
        self.push(0); // S0
        self.push(0); // S1
        let rt0 = if premul_over {
            1u32 | (PIPE_BLEND_ADD << 1)
                | (PIPE_BLENDFACTOR_ONE << 4)
                | (PIPE_BLENDFACTOR_INV_SRC_ALPHA << 9)
                | (PIPE_BLEND_ADD << 14)
                | (PIPE_BLENDFACTOR_ONE << 17)
                | (PIPE_BLENDFACTOR_INV_SRC_ALPHA << 22)
                | (PIPE_MASK_RGBA << 27)
        } else {
            PIPE_MASK_RGBA << 27
        };
        self.push(rt0);
        for _ in 1..8 {
            self.push(0);
        }
    }

    fn create_rasterizer(&mut self, handle: u32) {
        self.push(cmd0(VIRGL_CCMD_CREATE_OBJECT, VIRGL_OBJECT_RASTERIZER, 9));
        self.push(handle);
        // S0: half_pixel_center (bit 29) | bottom_edge_rule (bit 30), no culling, solid fill
        self.push((1 << 29) | (1 << 30));
        self.push_f32(1.0);
        self.push(0);
        self.push(0);
        self.push_f32(1.0);
        self.push_f32(0.0);
        self.push_f32(0.0);
        self.push_f32(0.0);
    }

    fn create_dsa(&mut self, handle: u32) {
        self.push(cmd0(VIRGL_CCMD_CREATE_OBJECT, VIRGL_OBJECT_DSA, 5));
        self.push(handle);
        for _ in 0..4 {
            self.push(0);
        }
    }

    fn create_vertex_elements(&mut self, handle: u32) {
        self.push(cmd0(
            VIRGL_CCMD_CREATE_OBJECT,
            VIRGL_OBJECT_VERTEX_ELEMENTS,
            9,
        ));
        self.push(handle);
        // IN[0] @ 0 (vec4 f32)
        self.push(0);
        self.push(0);
        self.push(0);
        self.push(VIRGL_FORMAT_R32G32B32A32_FLOAT);
        // IN[1] @ 16 (vec4 f32)
        self.push(16);
        self.push(0);
        self.push(0);
        self.push(VIRGL_FORMAT_R32G32B32A32_FLOAT);
    }

    fn create_sampler_state(&mut self, handle: u32, wrap_s: u32, wrap_t: u32) {
        self.push(cmd0(
            VIRGL_CCMD_CREATE_OBJECT,
            VIRGL_OBJECT_SAMPLER_STATE,
            9,
        ));
        self.push(handle);
        let s0 = wrap_s
            | (wrap_t << 3)
            | (PIPE_TEX_WRAP_CLAMP_TO_EDGE << 6)
            | (PIPE_TEX_FILTER_LINEAR << 9)
            | (PIPE_TEX_MIPFILTER_NONE << 11)
            | (PIPE_TEX_FILTER_LINEAR << 13);
        self.push(s0);
        self.push_f32(0.0);
        self.push_f32(0.0);
        self.push_f32(0.0);
        for _ in 0..4 {
            self.push(0);
        }
    }

    fn create_shader(&mut self, handle: u32, shader_type: u32, tgsi_text: &str) {
        let mut bytes = tgsi_text.as_bytes().to_vec();
        bytes.push(0);
        let offlen = bytes.len() as u32;
        while bytes.len() % 4 != 0 {
            bytes.push(0);
        }
        let text_dwords = (bytes.len() / 4) as u32;
        self.push(cmd0(
            VIRGL_CCMD_CREATE_OBJECT,
            VIRGL_OBJECT_SHADER,
            5 + text_dwords,
        ));
        self.push(handle);
        self.push(shader_type);
        self.push(offlen);
        self.push(512);
        self.push(0);
        for chunk in bytes.chunks_exact(4) {
            self.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
    }

    fn create_surface(&mut self, handle: u32, res_id: u32, format: u32) {
        self.push(cmd0(VIRGL_CCMD_CREATE_OBJECT, VIRGL_OBJECT_SURFACE, 5));
        self.push(handle);
        self.push(res_id);
        self.push(format);
        self.push(0);
        self.push(0);
    }

    fn create_sampler_view(&mut self, handle: u32, res_id: u32, format: u32) {
        self.push(cmd0(VIRGL_CCMD_CREATE_OBJECT, VIRGL_OBJECT_SAMPLER_VIEW, 6));
        self.push(handle);
        self.push(res_id);
        self.push((format & 0x00ff_ffff) | (PIPE_TEXTURE_2D << 24));
        self.push(0);
        self.push(0);
        self.push(0 | (1 << 3) | (2 << 6) | (3 << 9));
    }

    fn destroy_object(&mut self, obj_type: u32, handle: u32) {
        self.push(cmd0(VIRGL_CCMD_DESTROY_OBJECT, obj_type, 1));
        self.push(handle);
    }

    fn bind_object(&mut self, obj_type: u32, handle: u32) {
        self.push(cmd0(VIRGL_CCMD_BIND_OBJECT, obj_type, 1));
        self.push(handle);
    }

    fn bind_shader(&mut self, handle: u32, shader_type: u32) {
        self.push(cmd0(VIRGL_CCMD_BIND_SHADER, 0, 2));
        self.push(handle);
        self.push(shader_type);
    }

    fn set_framebuffer(&mut self, surf_handle: u32) {
        self.push(cmd0(VIRGL_CCMD_SET_FRAMEBUFFER_STATE, 0, 3));
        self.push(1);
        self.push(0);
        self.push(surf_handle);
    }

    fn set_viewport(&mut self, w: u32, h: u32) {
        self.push(cmd0(VIRGL_CCMD_SET_VIEWPORT_STATE, 0, 7));
        self.push(0);
        let hw = w as f32 * 0.5;
        let hh = h as f32 * 0.5;
        self.push_f32(hw);
        self.push_f32(hh);
        self.push_f32(0.5);
        self.push_f32(hw);
        self.push_f32(hh);
        self.push_f32(0.5);
    }

    fn set_sampler_views(&mut self, sviews: &[u32]) {
        self.push(cmd0(
            VIRGL_CCMD_SET_SAMPLER_VIEWS,
            0,
            2 + sviews.len() as u32,
        ));
        self.push(PIPE_SHADER_FRAGMENT);
        self.push(0);
        for &sv in sviews {
            self.push(sv);
        }
    }

    fn bind_sampler_states(&mut self, samplers: &[u32]) {
        self.push(cmd0(
            VIRGL_CCMD_BIND_SAMPLER_STATES,
            0,
            2 + samplers.len() as u32,
        ));
        self.push(PIPE_SHADER_FRAGMENT);
        self.push(0);
        for &s in samplers {
            self.push(s);
        }
    }

    fn set_vertex_buffer(&mut self, res_id: u32, stride: u32, offset: u32) {
        self.push(cmd0(VIRGL_CCMD_SET_VERTEX_BUFFERS, 0, 3));
        self.push(stride);
        self.push(offset);
        self.push(res_id);
    }

    fn set_fragment_constants(&mut self, floats: &[f32]) {
        self.push(cmd0(
            VIRGL_CCMD_SET_CONSTANT_BUFFER,
            0,
            2 + floats.len() as u32,
        ));
        self.push(PIPE_SHADER_FRAGMENT);
        self.push(0);
        for &f in floats {
            self.push_f32(f);
        }
    }

    fn draw_quad(&mut self, start_vertex: u32) {
        self.push(cmd0(VIRGL_CCMD_DRAW_VBO, 0, 12));
        self.push(start_vertex);
        self.push(4);
        self.push(PIPE_PRIM_TRIANGLE_STRIP);
        self.push(0);
        self.push(1);
        self.push(0);
        self.push(0);
        self.push(0);
        self.push(0);
        self.push(start_vertex);
        self.push(start_vertex + 3);
        self.push(0);
    }

    fn as_bytes(&self) -> &[u8] {
        // SAFETY: `words` is a contiguous `Vec<u32>` interpreted as little-endian bytes.
        unsafe {
            std::slice::from_raw_parts(self.words.as_ptr() as *const u8, self.words.len() * 4)
        }
    }
}

// ---- GPU resource & persistent VRAM texture wrappers ----

struct GpuResource {
    bo_handle: u32,
    res_id: u32,
    width: u32,
    height: u32,
    stride: u32,
    map_ptr: *mut u8,
    map_len: usize,
}

// SAFETY: `GpuResource` is owned exclusively by `DirectCompositor` on the shell thread.
unsafe impl Send for GpuResource {}

impl GpuResource {
    fn create_tex2d(
        fd: i32,
        w: u32,
        h: u32,
        bind: u32,
        flags: u32,
        map: bool,
    ) -> std::io::Result<Self> {
        let stride = w * 4;
        let size = stride * h;
        let mut req = VirtgpuResourceCreate {
            target: PIPE_TEXTURE_2D,
            format: VIRGL_FORMAT_B8G8R8A8_UNORM,
            bind,
            width: w,
            height: h,
            depth: 1,
            array_size: 1,
            last_level: 0,
            nr_samples: 0,
            flags,
            bo_handle: 0,
            res_handle: 0,
            size,
            stride,
        };
        ioctl_raw(fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, &mut req)?;
        let (map_ptr, map_len) = if map {
            map_bo(fd, req.bo_handle, size as usize)?
        } else {
            (ptr::null_mut(), 0)
        };
        Ok(Self {
            bo_handle: req.bo_handle,
            res_id: req.res_handle,
            width: w,
            height: h,
            stride,
            map_ptr,
            map_len,
        })
    }

    fn create_vbo(fd: i32, size: u32) -> std::io::Result<Self> {
        let mut req = VirtgpuResourceCreate {
            target: PIPE_BUFFER,
            format: VIRGL_FORMAT_R8_UNORM,
            bind: VIRGL_BIND_VERTEX_BUFFER,
            width: size,
            height: 1,
            depth: 1,
            array_size: 1,
            last_level: 0,
            nr_samples: 0,
            flags: 0,
            bo_handle: 0,
            res_handle: 0,
            size,
            stride: size,
        };
        ioctl_raw(fd, DRM_IOCTL_VIRTGPU_RESOURCE_CREATE, &mut req)?;
        let (map_ptr, map_len) = map_bo(fd, req.bo_handle, size as usize)?;
        Ok(Self {
            bo_handle: req.bo_handle,
            res_id: req.res_handle,
            width: size,
            height: 1,
            stride: size,
            map_ptr,
            map_len,
        })
    }

    fn pixels_u32_mut(&mut self) -> &mut [u32] {
        // SAFETY: `map_ptr` covers `width * height * 4` bytes.
        unsafe {
            std::slice::from_raw_parts_mut(
                self.map_ptr as *mut u32,
                (self.width * self.height) as usize,
            )
        }
    }

    fn f32_mut(&mut self) -> &mut [f32] {
        // SAFETY: `map_ptr` is page-aligned and covers `width` bytes (4-byte aligned).
        unsafe {
            std::slice::from_raw_parts_mut(self.map_ptr as *mut f32, (self.width / 4) as usize)
        }
    }

    fn release(self, fd: i32) {
        if !self.map_ptr.is_null() && self.map_len > 0 {
            // SAFETY: `map_ptr` came from `libc::mmap` with length `map_len`.
            unsafe {
                libc::munmap(self.map_ptr as *mut libc::c_void, self.map_len);
            }
        }
        let mut close = DrmGemClose {
            handle: self.bo_handle,
            pad: 0,
        };
        let _ = ioctl_raw(fd, DRM_IOCTL_GEM_CLOSE, &mut close);
    }
}

fn map_bo(fd: i32, handle: u32, size: usize) -> std::io::Result<(*mut u8, usize)> {
    let mut map = VirtgpuMap {
        offset: 0,
        handle,
        pad: 0,
    };
    ioctl_raw(fd, DRM_IOCTL_VIRTGPU_MAP, &mut map)?;
    let map_len = (size + 4095) & !4095;
    // SAFETY: standard Linux DRM mmap using the fake offset from VIRTGPU_MAP.
    let ptr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            map_len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            map.offset as libc::off_t,
        )
    };
    if ptr == libc::MAP_FAILED {
        let mut close = DrmGemClose { handle, pad: 0 };
        let _ = ioctl_raw(fd, DRM_IOCTL_GEM_CLOSE, &mut close);
        return Err(std::io::Error::last_os_error());
    }
    Ok((ptr as *mut u8, map_len))
}

struct GpuTex {
    res: GpuResource,
    sview: u32,
    surf: Option<u32>,
    w: u32,
    h: u32,
    r#gen: u64,
}

struct ScanoutFb {
    tex: GpuTex,
    fb_id: u32,
}

/// XFixes supplies the sprite. Prefer the KMS cursor plane and retain a
/// textured-quad fallback for displays without a usable cursor queue.
struct GpuCursor {
    plane: Option<GpuResource>,
    tex: GpuTex,
    w: u32,
    h: u32,
    hot_x: i32,
    hot_y: i32,
    x: i32,
    y: i32,
    last_serial: u32,
    synced_xfixes: bool,
}

impl GpuCursor {
    fn create_plane(fd: i32) -> std::io::Result<GpuResource> {
        #[repr(C)]
        #[derive(Default)]
        struct Dumb {
            height: u32,
            width: u32,
            bpp: u32,
            flags: u32,
            handle: u32,
            pitch: u32,
            size: u64,
        }
        let mut dumb = Dumb {
            height: CURSOR_SIZE,
            width: CURSOR_SIZE,
            bpp: 32,
            ..Default::default()
        };
        ioctl_raw(fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut dumb)?;
        let size = (CURSOR_SIZE * CURSOR_SIZE * 4) as usize;
        if dumb.pitch != CURSOR_SIZE * 4 || dumb.size < size as u64 {
            let _ = ioctl_raw(
                fd,
                DRM_IOCTL_GEM_CLOSE,
                &mut DrmGemClose {
                    handle: dumb.handle,
                    pad: 0,
                },
            );
            return Err(std::io::Error::other("unsupported cursor stride"));
        }
        let (map_ptr, map_len) = map_bo(fd, dumb.handle, size)?;
        Ok(GpuResource {
            bo_handle: dumb.handle,
            res_id: 0,
            width: CURSOR_SIZE,
            height: CURSOR_SIZE,
            stride: dumb.pitch,
            map_ptr,
            map_len,
        })
    }

    fn disable_plane(&mut self, fd: i32, crtc: u32) {
        if let Some(bo) = self.plane.take() {
            let _ = ioctl_raw(
                fd,
                DRM_IOCTL_MODE_CURSOR2,
                &mut [1, crtc, 0, 0, 0, 0, 0, 0, 0],
            );
            bo.release(fd);
        }
    }

    /// Returns true only when the primary plane must be redrawn.
    fn present(&mut self, fd: i32, crtc: u32, shape: bool) -> bool {
        let Some(bo) = &mut self.plane else {
            return true;
        };
        if shape {
            bo.pixels_u32_mut()
                .copy_from_slice(self.tex.res.pixels_u32_mut());
        }
        let mut args = [
            if shape { 3 } else { 2 },
            crtc,
            self.x as u32,
            self.y as u32,
            CURSOR_SIZE,
            CURSOR_SIZE,
            bo.bo_handle,
            self.hot_x as u32,
            self.hot_y as u32,
        ];
        if ioctl_raw(fd, DRM_IOCTL_MODE_CURSOR2, &mut args).is_ok() {
            return false;
        }
        self.disable_plane(fd, crtc);
        true
    }

    fn fill_fallback_arrow(buf: &mut [u32], stride: usize) -> (u32, u32, i32, i32) {
        // Crisp 18x22 dark arrow with white border (KDE Breeze aesthetic).
        const ROWS: [&str; 22] = [
            "W.................",
            "WW................",
            "WKW...............",
            "WKKW..............",
            "WKKKW.............",
            "WKKKKW............",
            "WKKKKKW...........",
            "WKKKKKKW..........",
            "WKKKKKKKW.........",
            "WKKKKKKKKW........",
            "WKKKKKKKKKW.......",
            "WKKKKKKKKKKW......",
            "WKKKKKKKKKKKW.....",
            "WKKKKKKWWWWWWW....",
            "WKKKWKKW..........",
            "WKKWWKKW..........",
            "WKW..WKKW.........",
            "WW...WKKW.........",
            "W.....WKKW........",
            "......WKKW........",
            ".......WW.........",
            "..................",
        ];
        buf.fill(0);
        for (y, row) in ROWS.iter().enumerate() {
            for (x, ch) in row.bytes().enumerate() {
                let px = match ch {
                    b'W' => 0xffff_ffffu32,
                    b'K' => 0xff16_1b22u32,
                    _ => 0,
                };
                if px != 0 {
                    buf[y * stride + x] = px;
                }
            }
        }
        (18, 22, 0, 0)
    }

    fn create(
        fd: i32,
        alloc_h: &mut dyn FnMut() -> u32,
        cmd: &mut CmdBuf,
        init_x: i32,
        init_y: i32,
    ) -> std::io::Result<Self> {
        let bind = VIRGL_BIND_SAMPLER_VIEW | VIRGL_BIND_RENDER_TARGET;
        let mut res = GpuResource::create_tex2d(fd, CURSOR_SIZE, CURSOR_SIZE, bind, 0, true)?;
        let (w, h, hot_x, hot_y) =
            Self::fill_fallback_arrow(res.pixels_u32_mut(), CURSOR_SIZE as usize);
        transfer_rect_raw(fd, &res, 0, 0, CURSOR_SIZE, CURSOR_SIZE)?;
        let sview = alloc_h();
        cmd.create_sampler_view(sview, res.res_id, VIRGL_FORMAT_B8G8R8A8_UNORM);
        Ok(Self {
            plane: None,
            tex: GpuTex {
                res,
                sview,
                surf: None,
                w: CURSOR_SIZE,
                h: CURSOR_SIZE,
                r#gen: 1,
            },
            w,
            h,
            hot_x,
            hot_y,
            x: init_x,
            y: init_y,
            last_serial: 0,
            synced_xfixes: false,
        })
    }

    fn update_from_xfixes(
        &mut self,
        fd: i32,
        pixels: &[u32],
        w: u16,
        h: u16,
        hot_x: u16,
        hot_y: u16,
        ptr_x: i16,
        ptr_y: i16,
        serial: u32,
    ) -> bool {
        let mut changed = false;
        let nx = i32::from(ptr_x);
        let ny = i32::from(ptr_y);
        if nx != self.x || ny != self.y {
            self.x = nx;
            self.y = ny;
            changed = true;
        }
        if serial != 0 && serial == self.last_serial && self.synced_xfixes {
            return changed;
        }
        let cw = usize::from(w).min(CURSOR_SIZE as usize);
        let ch = usize::from(h).min(CURSOR_SIZE as usize);
        let sw = usize::from(w);
        let has_visible = sw > 0
            && ch > 0
            && pixels.len() >= sw * ch
            && (0..ch).any(|y| pixels[y * sw..y * sw + cw].iter().any(|&p| (p >> 24) > 8));
        if !has_visible {
            return changed;
        }
        let dst = self.tex.res.pixels_u32_mut();
        dst.fill(0);
        for y in 0..ch {
            let d_off = y * CURSOR_SIZE as usize;
            let s_off = y * sw;
            dst[d_off..d_off + cw].copy_from_slice(&pixels[s_off..s_off + cw]);
        }
        let _ = transfer_rect_raw(fd, &self.tex.res, 0, 0, CURSOR_SIZE, CURSOR_SIZE);
        self.w = cw as u32;
        self.h = ch as u32;
        self.hot_x = i32::from(hot_x).min(self.w as i32);
        self.hot_y = i32::from(hot_y).min(self.h as i32);
        self.last_serial = serial;
        self.synced_xfixes = true;
        true
    }
}

// ---- High-level scene descriptors passed from Shell each frame ----

#[derive(Clone, Copy)]
pub enum ShellLayer {
    Desktop,
    Taskbar,
    Menu,
    Vol,
    Ctx,
    Toast,
    Hud,
}

#[derive(Clone, Copy)]
pub struct GpuWindowItem {
    pub window: u32,
    pub rect: Rect,
    pub is_max: bool,
    pub active: bool,
    pub has_vortex_glass: bool,
    pub glass_top: i32,
    pub depth: u8,
    pub opacity: f32,
    pub peeking_out: bool,
    pub peek_factor: f32,
}

#[derive(Clone, Copy)]
pub struct GpuGhostItem {
    pub window: u32,
    pub rect: Rect,
    pub opacity: f32,
}

#[derive(Clone, Copy)]
pub struct GpuPopupItem {
    pub layer: ShellLayer,
    pub rect: Rect,
    pub opacity: f32,
    pub argb: bool,
    pub glass: bool,
    pub corner_r: f32,
    pub sheen: f32,
    pub shadow_alpha: f32,
}

#[derive(Clone, Copy)]
pub struct GpuOverrideItem {
    pub window: u32,
    pub rect: Rect,
    pub depth: u8,
    pub glass_popup: bool,
    pub corner_r: f32,
}

#[derive(Clone, Copy)]
pub struct GpuFlip3dCard {
    pub window: u32,
    pub x0: i32,
    pub y0_top: i32,
    pub h_left: i32,
    pub card_w: i32,
    pub h_right: i32,
    pub opacity: f32,
    pub highlight_color: Option<u32>,
}

#[derive(Clone, Copy)]
pub struct GpuThumbWindow {
    pub window: u32,
    pub rect: Rect,
    pub opacity: f32,
}

pub struct GpuScene<'a> {
    pub theme: &'a Theme,
    pub is_vortex: bool,
    pub windows: &'a [GpuWindowItem],
    pub ghosts: &'a [GpuGhostItem],
    pub snap_rect: Option<Rect>,
    pub snap_alpha: f32,
    pub taskbar_rect: Rect,
    pub taskbar_argb: bool,
    pub popups: &'a [GpuPopupItem],
    pub overrides: &'a [GpuOverrideItem],
    pub flip3d_open: f32,
    pub flip3d_cards: &'a [GpuFlip3dCard],
    pub live_thumbs: &'a [GpuThumbWindow],
    pub hud_rect: Option<Rect>,
    pub hud_glass: bool,
    pub hud_corner_r: f32,
    pub hud_opacity: f32,
}

// ---- Main Zero-Readback Direct-Scanout VirGL 3D Compositor ----

pub struct DirectCompositor {
    previous_crtc: Option<DrmModeCrtc>,
    drm_fd: OwnedFd,
    lease_id: randr::Lease,
    crtc_id: u32,
    connector_id: u32,
    mode: DrmModeModeInfo,
    width: u32,
    height: u32,
    scanouts: [ScanoutFb; 2],
    back_idx: usize,
    modeset_done: bool,
    vbo: GpuResource,
    half_a: GpuTex,
    half_b: GpuTex,
    qtr_a: GpuTex,
    desktop_blur: GpuTex,
    desktop_blur_valid: bool,
    reflection: GpuTex,
    has_reflection_img: bool,
    layers: [Option<GpuTex>; 7],
    win_textures: HashMap<u32, GpuTex>,
    cursor: GpuCursor,
    next_handle: u32,
    pending_destroys: Vec<(u32, u32)>,
    cmd: CmdBuf,
    vbo_verts: u32,
    has_xinput: bool,
    frame_count: u64,
    frame_ms_ema: f32,
    bench_log: bool,
    last_status_write: Instant,
}

// Xorg's modesetting driver completes RRFreeLease by revoking the DRM
// lease. Closing its last fd first can remove the lessee before that ioctl.
fn terminate_lease(x: &X, id: randr::Lease) {
    let result = x
        .conn
        .randr_free_lease(id, 1)
        .map_err(x11rb::errors::ReplyError::from)
        .and_then(|cookie| cookie.check());
    if let Err(err) = result {
        eprintln!("spui: RandR lease {id} termination failed: {err}");
    }
}

struct PendingLease<'a> {
    x: &'a X,
    id: randr::Lease,
    fd: Option<OwnedFd>,
}

impl Drop for PendingLease<'_> {
    fn drop(&mut self) {
        if self.fd.is_some() {
            terminate_lease(self.x, self.id);
        }
    }
}

impl DirectCompositor {
    /// Attempt to acquire a RandR 1.6 DRM Lease from Xorg and initialize the
    /// zero-readback VirGL 3D Direct-Scanout compositor.
    pub fn acquire(x: &X) -> Option<Self> {
        if !hardware_supports_virgl3d() {
            write_runtime_status(false, None);
            return None;
        }
        let ver = x.conn.randr_query_version(1, 6).ok()?.reply().ok()?;
        if ver.major_version < 1 || (ver.major_version == 1 && ver.minor_version < 6) {
            eprintln!(
                "spui: gpu3d randr {}.{} lacks lease support",
                ver.major_version, ver.minor_version
            );
            return None;
        }
        let res = x
            .conn
            .randr_get_screen_resources_current(x.root)
            .ok()?
            .reply()
            .ok()?;
        let mut target_pair = None;
        for &output in &res.outputs {
            if let Ok(cookie) = x.conn.randr_get_output_info(output, res.config_timestamp) {
                if let Ok(info) = cookie.reply() {
                    if info.connection == randr::Connection::CONNECTED && info.crtc != 0 {
                        target_pair = Some((info.crtc, output));
                        break;
                    }
                }
            }
        }
        let (crtc_xid, output_xid) = target_pair?;
        let lease_id = x.conn.generate_id().ok()?;
        let lease_reply = match x
            .conn
            .randr_create_lease(x.root, lease_id, &[crtc_xid], &[output_xid])
            .ok()
            .and_then(|c| c.reply().ok())
        {
            Some(r) => r,
            None => {
                eprintln!("spui: gpu3d RandR create_lease failed");
                return None;
            }
        };
        if lease_reply.nfd == 0 {
            terminate_lease(x, lease_id);
            return None;
        }
        let lease = PendingLease {
            x,
            id: lease_id,
            fd: Some(lease_reply.master_fd.into()),
        };
        let width = u32::from(x.width.max(1));
        let height = u32::from(x.height.max(1));

        match Self::init_on_leased_fd(lease, width, height) {
            Ok(mut comp) => {
                comp.setup_input_and_cursor(x);
                IS_ACTIVE.store(true, Ordering::Release);
                write_runtime_status(true, None);
                eprintln!(
                    "spui: gpu3d Direct-Scanout VirGL compositor active ({}x{}, zero-readback, Dual-Kawase Aero)",
                    comp.width, comp.height
                );
                Some(comp)
            }
            Err(err) => {
                eprintln!("spui: gpu3d Direct-Scanout init failed: {err}; falling back to CPU");
                IS_ACTIVE.store(false, Ordering::Release);
                write_runtime_status(false, None);
                None
            }
        }
    }

    fn init_on_leased_fd(
        mut lease: PendingLease<'_>,
        width: u32,
        height: u32,
    ) -> std::io::Result<Self> {
        let fd = lease.fd.as_ref().unwrap().as_raw_fd();
        if query_driver_name(fd).as_deref() != Some("virtio_gpu") {
            return Err(std::io::Error::other("leased drm device is not virtio_gpu"));
        }
        let capsets = query_virtgpu_param(fd, VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS).unwrap_or(0);
        let capset_id = if capsets & (1u64 << VIRTGPU_CAPSET_VIRGL2) != 0 {
            VIRTGPU_CAPSET_VIRGL2
        } else if capsets & (1u64 << VIRTGPU_CAPSET_VIRGL) != 0 {
            VIRTGPU_CAPSET_VIRGL
        } else {
            return Err(std::io::Error::other("no virgl capset"));
        };
        if query_virtgpu_param(fd, VIRTGPU_PARAM_CONTEXT_INIT).unwrap_or(0) != 0 {
            let params = [VirtgpuContextSetParam {
                param: 1,
                value: u64::from(capset_id),
            }];
            let mut init = VirtgpuContextInit {
                num_params: 1,
                pad: 0,
                ctx_set_params: params.as_ptr() as u64,
            };
            let _ = ioctl_raw(fd, DRM_IOCTL_VIRTGPU_CONTEXT_INIT, &mut init);
        }

        // Discover KMS CRTC + connector + display mode on the leased DRM master fd.
        let mut res_count = DrmModeCardRes::default();
        ioctl_raw(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res_count)?;
        let mut crtcs = vec![0u32; res_count.count_crtcs.max(1) as usize];
        let mut connectors = vec![0u32; res_count.count_connectors.max(1) as usize];
        let mut fbs_tmp = vec![0u32; res_count.count_fbs.max(1) as usize];
        let mut encs_tmp = vec![0u32; res_count.count_encoders.max(1) as usize];
        let mut res = DrmModeCardRes {
            fb_id_ptr: fbs_tmp.as_mut_ptr() as u64,
            crtc_id_ptr: crtcs.as_mut_ptr() as u64,
            connector_id_ptr: connectors.as_mut_ptr() as u64,
            encoder_id_ptr: encs_tmp.as_mut_ptr() as u64,
            count_fbs: fbs_tmp.len() as u32,
            count_crtcs: crtcs.len() as u32,
            count_connectors: connectors.len() as u32,
            count_encoders: encs_tmp.len() as u32,
            ..Default::default()
        };
        ioctl_raw(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res)?;
        let crtc_id = *crtcs
            .first()
            .filter(|&&id| id != 0)
            .ok_or_else(|| std::io::Error::other("no leased crtc"))?;
        let connector_id = *connectors
            .first()
            .filter(|&&id| id != 0)
            .ok_or_else(|| std::io::Error::other("no leased connector"))?;

        // Choose exact matching mode from CRTC, connector, or synthetic CVT timing.
        let mut mode = None;
        let mut crtc_info = DrmModeCrtc {
            crtc_id,
            ..Default::default()
        };
        if ioctl_raw(fd, DRM_IOCTL_MODE_GETCRTC, &mut crtc_info).is_ok()
            && crtc_info.mode_valid != 0
            && u32::from(crtc_info.mode.hdisplay) == width
            && u32::from(crtc_info.mode.vdisplay) == height
        {
            mode = Some(crtc_info.mode);
        }
        if mode.is_none() {
            let mut conn_cnt = DrmModeGetConnector {
                connector_id,
                ..Default::default()
            };
            if ioctl_raw(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut conn_cnt).is_ok()
                && conn_cnt.count_modes > 0
            {
                let mut modes = vec![DrmModeModeInfo::default(); conn_cnt.count_modes as usize];
                let mut encs = vec![0u32; conn_cnt.count_encoders.max(1) as usize];
                let mut props = vec![0u32; conn_cnt.count_props.max(1) as usize];
                let mut prop_vals = vec![0u64; conn_cnt.count_props.max(1) as usize];
                let mut conn = DrmModeGetConnector {
                    encoders_ptr: encs.as_mut_ptr() as u64,
                    modes_ptr: modes.as_mut_ptr() as u64,
                    props_ptr: props.as_mut_ptr() as u64,
                    prop_values_ptr: prop_vals.as_mut_ptr() as u64,
                    count_modes: modes.len() as u32,
                    count_props: props.len() as u32,
                    count_encoders: encs.len() as u32,
                    connector_id,
                    ..Default::default()
                };
                if ioctl_raw(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut conn).is_ok() {
                    mode = modes.iter().copied().find(|m| {
                        u32::from(m.hdisplay) == width && u32::from(m.vdisplay) == height
                    });
                }
            }
        }
        let mode = mode.unwrap_or_else(|| DrmModeModeInfo::synthetic(width as u16, height as u16));

        // Create dynamic vertex buffer + static pipeline objects + all shaders in one batch.
        let vbo = GpuResource::create_vbo(fd, VBO_BYTES)?;
        let mut cmd = CmdBuf::new();
        cmd.create_blend(H_BLEND_REPLACE, false);
        cmd.create_blend(H_BLEND_PREMUL, true);
        cmd.create_rasterizer(H_RS);
        cmd.create_dsa(H_DSA);
        cmd.create_vertex_elements(H_VE);
        cmd.create_sampler_state(
            H_SAMPLER_CLAMP,
            PIPE_TEX_WRAP_CLAMP_TO_EDGE,
            PIPE_TEX_WRAP_CLAMP_TO_EDGE,
        );
        cmd.create_sampler_state(
            H_SAMPLER_REPEAT_X,
            PIPE_TEX_WRAP_REPEAT,
            PIPE_TEX_WRAP_CLAMP_TO_EDGE,
        );
        cmd.create_shader(H_VS_QUAD, PIPE_SHADER_VERTEX, VS_QUAD_TGSI);
        cmd.create_shader(H_FS_TEXTURE, PIPE_SHADER_FRAGMENT, FS_TEXTURE_TGSI);
        cmd.create_shader(H_FS_KAWASE_DOWN, PIPE_SHADER_FRAGMENT, FS_KAWASE_DOWN_TGSI);
        cmd.create_shader(H_FS_KAWASE_UP, PIPE_SHADER_FRAGMENT, FS_KAWASE_UP_TGSI);
        cmd.create_shader(H_FS_AERO_GLASS, PIPE_SHADER_FRAGMENT, FS_AERO_GLASS_TGSI);
        cmd.create_shader(H_FS_SHADOW, PIPE_SHADER_FRAGMENT, FS_SHADOW_TGSI);
        cmd.create_shader(H_FS_SOLID_ROUND, PIPE_SHADER_FRAGMENT, FS_SOLID_ROUND_TGSI);
        cmd.create_shader(H_FS_FLIP3D, PIPE_SHADER_FRAGMENT, FS_FLIP3D_TGSI);
        cmd.bind_object(VIRGL_OBJECT_RASTERIZER, H_RS);
        cmd.bind_object(VIRGL_OBJECT_DSA, H_DSA);
        cmd.bind_object(VIRGL_OBJECT_VERTEX_ELEMENTS, H_VE);
        cmd.bind_sampler_states(&[H_SAMPLER_CLAMP, H_SAMPLER_REPEAT_X]);
        cmd.bind_shader(H_VS_QUAD, PIPE_SHADER_VERTEX);
        cmd.set_vertex_buffer(vbo.res_id, 32, 0);

        let mut next_handle = 100u32;
        let mut alloc_h = || {
            let h = next_handle;
            next_handle += 1;
            h
        };

        // Create double-buffered 3D scanout textures + KMS framebuffers (flags = 0:
        // standard OpenGL bottom-up scanout matches our positive-Y viewport so QEMU
        // GTK/EGL scanout presents row 0 at the top of the display).
        let scanout_bind = VIRGL_BIND_RENDER_TARGET | VIRGL_BIND_SAMPLER_VIEW | VIRGL_BIND_SCANOUT;
        let make_scanout =
            |alloc_h: &mut dyn FnMut() -> u32, cmd: &mut CmdBuf| -> std::io::Result<ScanoutFb> {
                let res = GpuResource::create_tex2d(fd, width, height, scanout_bind, 0, false)?;
                let mut fb_cmd = DrmModeFbCmd2 {
                    width,
                    height,
                    pixel_format: DRM_FORMAT_XRGB8888,
                    handles: [res.bo_handle, 0, 0, 0],
                    pitches: [res.stride, 0, 0, 0],
                    ..Default::default()
                };
                if let Err(e) = ioctl_raw(fd, DRM_IOCTL_MODE_ADDFB2, &mut fb_cmd) {
                    res.release(fd);
                    return Err(e);
                }
                let sview = alloc_h();
                let surf = alloc_h();
                cmd.create_sampler_view(sview, res.res_id, VIRGL_FORMAT_B8G8R8A8_UNORM);
                cmd.create_surface(surf, res.res_id, VIRGL_FORMAT_B8G8R8A8_UNORM);
                Ok(ScanoutFb {
                    tex: GpuTex {
                        res,
                        sview,
                        surf: Some(surf),
                        w: width,
                        h: height,
                        r#gen: 0,
                    },
                    fb_id: fb_cmd.fb_id,
                })
            };
        let scan0 = make_scanout(&mut alloc_h, &mut cmd)?;
        let scan1 = match make_scanout(&mut alloc_h, &mut cmd) {
            Ok(s) => s,
            Err(e) => {
                let mut id = scan0.fb_id;
                let _ = ioctl_raw(fd, DRM_IOCTL_MODE_RMFB, &mut id);
                scan0.tex.res.release(fd);
                vbo.release(fd);
                return Err(e);
            }
        };

        // Dual-Kawase blur pyramid FBOs (1/2 and 1/4 res) + cached pre-blurred wallpaper FBO.
        let hw = (width / 2).max(32);
        let hh = (height / 2).max(32);
        let qw = (width / 4).max(16);
        let qh = (height / 4).max(16);
        let fbo_bind = VIRGL_BIND_RENDER_TARGET | VIRGL_BIND_SAMPLER_VIEW;
        let make_fbo = |w: u32,
                        h: u32,
                        alloc_h: &mut dyn FnMut() -> u32,
                        cmd: &mut CmdBuf|
         -> std::io::Result<GpuTex> {
            let res = GpuResource::create_tex2d(fd, w, h, fbo_bind, 0, false)?;
            let sview = alloc_h();
            let surf = alloc_h();
            cmd.create_sampler_view(sview, res.res_id, VIRGL_FORMAT_B8G8R8A8_UNORM);
            cmd.create_surface(surf, res.res_id, VIRGL_FORMAT_B8G8R8A8_UNORM);
            Ok(GpuTex {
                res,
                sview,
                surf: Some(surf),
                w,
                h,
                r#gen: 0,
            })
        };
        let half_a = make_fbo(hw, hh, &mut alloc_h, &mut cmd)?;
        let half_b = make_fbo(hw, hh, &mut alloc_h, &mut cmd)?;
        let qtr_a = make_fbo(qw, qh, &mut alloc_h, &mut cmd)?;
        let desktop_blur = make_fbo(hw, hh, &mut alloc_h, &mut cmd)?;

        // Upload VortexGlass diagonal reflection.png once (or 4x4 fallback transparent tex).
        let (reflection, has_reflection_img) = {
            let assets = VortexAssets::global();
            if let Some(ref refl) = assets.reflection {
                let rw = refl.width.max(1) as u32;
                let rh = refl.height.max(1) as u32;
                let mut res = GpuResource::create_tex2d(fd, rw, rh, fbo_bind, 0, true)?;
                let dst = res.pixels_u32_mut();
                let n = dst.len().min(refl.pixels.len());
                dst[..n].copy_from_slice(&refl.pixels[..n]);
                transfer_rect_raw(fd, &res, 0, 0, rw, rh)?;
                let sview = alloc_h();
                cmd.create_sampler_view(sview, res.res_id, VIRGL_FORMAT_B8G8R8A8_UNORM);
                (
                    GpuTex {
                        res,
                        sview,
                        surf: None,
                        w: rw,
                        h: rh,
                        r#gen: 1,
                    },
                    true,
                )
            } else {
                // Procedural diagonal Aero glass reflection strip (256x128) so sheen always shines.
                let (rw, rh) = (256u32, 128u32);
                let mut res = GpuResource::create_tex2d(fd, rw, rh, fbo_bind, 0, true)?;
                let dst = res.pixels_u32_mut();
                for y in 0..rh as usize {
                    for x in 0..rw as usize {
                        let diag = ((x as f32 + y as f32 * 1.15) / rw as f32).fract();
                        let b1 = (1.0 - ((diag - 0.24).abs() * 11.0)).clamp(0.0, 1.0);
                        let b2 = (1.0 - ((diag - 0.56).abs() * 18.0)).clamp(0.0, 1.0) * 0.65;
                        let a = ((b1 + b2).clamp(0.0, 1.0) * 95.0).round() as u32;
                        dst[y * rw as usize + x] = (a << 24) | (a << 16) | (a << 8) | a;
                    }
                }
                transfer_rect_raw(fd, &res, 0, 0, rw, rh)?;
                let sview = alloc_h();
                cmd.create_sampler_view(sview, res.res_id, VIRGL_FORMAT_B8G8R8A8_UNORM);
                (
                    GpuTex {
                        res,
                        sview,
                        surf: None,
                        w: rw,
                        h: rh,
                        r#gen: 1,
                    },
                    true,
                )
            }
        };

        // Persistent 64x64 GPU ARGB cursor texture (synced live from XFixes).
        let cursor = GpuCursor::create(
            fd,
            &mut alloc_h,
            &mut cmd,
            (width / 2) as i32,
            (height / 2) as i32,
        )?;

        // Submit initial pipeline & shader creation and wait to confirm host GPU accepted all shaders.
        let init_handles = [
            vbo.bo_handle,
            scan0.tex.res.bo_handle,
            scan1.tex.res.bo_handle,
            half_a.res.bo_handle,
            half_b.res.bo_handle,
            qtr_a.res.bo_handle,
            desktop_blur.res.bo_handle,
            reflection.res.bo_handle,
            cursor.tex.res.bo_handle,
        ];
        submit_raw(fd, &cmd, &init_handles)?;
        wait_bo_raw(fd, scan1.tex.res.bo_handle)?;

        Ok(Self {
            drm_fd: lease.fd.take().unwrap(),
            previous_crtc: (crtc_info.mode_valid != 0 && crtc_info.fb_id != 0).then_some(crtc_info),
            lease_id: lease.id,
            crtc_id,
            connector_id,
            mode,
            width,
            height,
            scanouts: [scan0, scan1],
            back_idx: 0,
            modeset_done: false,
            vbo,
            half_a,
            half_b,
            qtr_a,
            desktop_blur,
            desktop_blur_valid: false,
            reflection,
            has_reflection_img,
            layers: [None, None, None, None, None, None, None],
            win_textures: HashMap::new(),
            cursor,
            next_handle,
            pending_destroys: Vec::new(),
            cmd,
            vbo_verts: 0,
            has_xinput: false,
            frame_count: 0,
            frame_ms_ema: 0.0,
            bench_log: std::env::var_os("SPUI_GPU3D_BENCH").is_some(),
            last_status_write: Instant::now(),
        })
    }

    fn setup_input_and_cursor(&mut self, x: &X) {
        if x.has_xfixes {
            let _ = x
                .conn
                .xfixes_select_cursor_input(x.root, xfixes::CursorNotifyMask::DISPLAY_CURSOR);
            self.sync_cursor_image(x);
        }
        if std::env::var_os("SPUI_SOFTWARE_CURSOR").is_none() {
            let fd = self.drm_fd.as_raw_fd();
            self.cursor.plane = GpuCursor::create_plane(fd).ok();
            if !self.cursor.present(fd, self.crtc_id, true) {
                eprintln!("spui: KMS cursor plane enabled");
            }
        }
        if x.conn
            .xinput_xi_query_version(2, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some()
        {
            let mask = [xinput::EventMask {
                deviceid: u16::from(xinput::Device::ALL_MASTER),
                mask: vec![xinput::XIEventMask::RAW_MOTION],
            }];
            if x.conn.xinput_xi_select_events(x.root, &mask).is_ok() {
                self.has_xinput = true;
            }
        }
        let _ = x.flush();
    }

    pub fn sync_cursor_image(&mut self, x: &X) -> bool {
        if !x.has_xfixes {
            return false;
        }
        let Ok(cookie) = x.conn.xfixes_get_cursor_image() else {
            return false;
        };
        let Ok(reply) = cookie.reply() else {
            return false;
        };
        let old_serial = self.cursor.last_serial;
        let changed = self.cursor.update_from_xfixes(
            self.drm_fd.as_raw_fd(),
            &reply.cursor_image,
            reply.width,
            reply.height,
            reply.xhot,
            reply.yhot,
            reply.x,
            reply.y,
            reply.cursor_serial,
        );
        changed
            && self.cursor.present(
                self.drm_fd.as_raw_fd(),
                self.crtc_id,
                old_serial != self.cursor.last_serial || old_serial == 0,
            )
    }

    pub fn move_cursor(&mut self, ptr_x: i32, ptr_y: i32) -> bool {
        if ptr_x == self.cursor.x && ptr_y == self.cursor.y {
            return false;
        }
        self.cursor.x = ptr_x;
        self.cursor.y = ptr_y;
        self.cursor
            .present(self.drm_fd.as_raw_fd(), self.crtc_id, false)
    }

    pub fn cursor_synced(&self) -> bool {
        self.cursor.synced_xfixes
    }

    pub fn has_xinput(&self) -> bool {
        self.has_xinput
    }

    /// Release all KMS/VirGL resources and return display ownership cleanly to Xorg.
    pub fn release(mut self, x: &X) {
        self.release_inner();
        terminate_lease(x, self.lease_id);
        IS_ACTIVE.store(false, Ordering::Release);
        write_runtime_status(false, None);
    }

    fn release_inner(&mut self) {
        let fd = self.drm_fd.as_raw_fd();
        self.cursor.disable_plane(fd, self.crtc_id);
        // RMFB on the current primary plane disables the CRTC. Hand it back
        // to the X server before removing either leased framebuffer, even
        // when the next RandR request turns out to be a no-op.
        if let Some(mut previous) = self.previous_crtc.take()
            && self.modeset_done
        {
            let connector = self.connector_id;
            previous.set_connectors_ptr = &connector as *const u32 as u64;
            previous.count_connectors = 1;
            if let Err(err) = ioctl_raw(fd, DRM_IOCTL_MODE_SETCRTC, &mut previous) {
                eprintln!("spui: restoring the Xorg scanout failed: {err}");
            }
        }
        for slot in &mut self.layers {
            if let Some(tex) = slot.take() {
                tex.res.release(fd);
            }
        }
        for (_, tex) in self.win_textures.drain() {
            tex.res.release(fd);
        }
        for sc in &mut self.scanouts {
            if sc.fb_id != 0 {
                let mut id = sc.fb_id;
                let _ = ioctl_raw(fd, DRM_IOCTL_MODE_RMFB, &mut id);
                sc.fb_id = 0;
            }
        }
    }

    fn alloc_handle(&mut self) -> u32 {
        let h = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1).max(100);
        h
    }

    fn release_tex(&mut self, tex: GpuTex) {
        self.pending_destroys
            .push((VIRGL_OBJECT_SAMPLER_VIEW, tex.sview));
        if let Some(surf) = tex.surf {
            self.pending_destroys.push((VIRGL_OBJECT_SURFACE, surf));
        }
        tex.res.release(self.drm_fd.as_raw_fd());
    }

    fn create_upload_tex(&mut self, w: u32, h: u32) -> std::io::Result<GpuTex> {
        let fd = self.drm_fd.as_raw_fd();
        let bind = VIRGL_BIND_SAMPLER_VIEW | VIRGL_BIND_RENDER_TARGET;
        let res = GpuResource::create_tex2d(fd, w, h, bind, 0, true)?;
        let sview = self.alloc_handle();
        let mut init = CmdBuf::new();
        init.create_sampler_view(sview, res.res_id, VIRGL_FORMAT_B8G8R8A8_UNORM);
        if let Err(e) = submit_raw(fd, &init, &[res.bo_handle]) {
            res.release(fd);
            return Err(e);
        }
        Ok(GpuTex {
            res,
            sview,
            surf: None,
            w,
            h,
            r#gen: 0,
        })
    }

    /// Upload a dirty sub-rectangle of an X11 window (managed or override) into its
    /// persistent host GPU VRAM texture. Zero upload happens when nothing changed.
    pub fn upload_window_rect(
        &mut self,
        window: u32,
        pixels: &[u32],
        pw: usize,
        ph: usize,
        dirty: Rect,
    ) {
        if pw == 0 || ph == 0 || pixels.len() < pw * ph {
            return;
        }
        let w = pw as u32;
        let h = ph as u32;
        let need_new = self
            .win_textures
            .get(&window)
            .is_none_or(|t| t.w != w || t.h != h);
        let upload_rect = if need_new {
            if let Some(old) = self.win_textures.remove(&window) {
                self.release_tex(old);
            }
            let Ok(tex) = self.create_upload_tex(w, h) else {
                return;
            };
            self.win_textures.insert(window, tex);
            Rect::new(0, 0, w as i32, h as i32)
        } else {
            dirty.intersect(Rect::new(0, 0, w as i32, h as i32))
        };
        if upload_rect.is_empty() {
            return;
        }
        let fd = self.drm_fd.as_raw_fd();
        if let Some(tex) = self.win_textures.get_mut(&window) {
            copy_subrect_to_bo(&mut tex.res, pixels, pw, upload_rect);
            let _ = transfer_rect_raw(
                fd,
                &tex.res,
                upload_rect.x as u32,
                upload_rect.y as u32,
                upload_rect.w as u32,
                upload_rect.h as u32,
            );
        }
    }

    pub fn has_window_tex(&self, window: u32) -> bool {
        self.win_textures.contains_key(&window)
    }

    /// Evict a closed/unmapped window's persistent GPU texture.
    pub fn evict_window(&mut self, window: u32) {
        if let Some(old) = self.win_textures.remove(&window) {
            self.release_tex(old);
        }
    }

    /// Synchronize a shell canvas (`Desktop`, `Taskbar`, `Menu`, `Vol`, `Ctx`, `Toast`, `Hud`)
    /// into host GPU VRAM ONLY when its generation counter advanced or dimensions changed.
    pub fn sync_layer(
        &mut self,
        layer: ShellLayer,
        pixels: &[u32],
        w: usize,
        h: usize,
        r#gen: u64,
        dirty: Option<Rect>,
    ) {
        if w == 0 || h == 0 || pixels.len() < w * h {
            return;
        }
        let idx = layer as usize;
        let wu = w as u32;
        let hu = h as u32;
        let unchanged = self.layers[idx]
            .as_ref()
            .is_some_and(|t| t.w == wu && t.h == hu && t.r#gen == r#gen);
        if unchanged {
            return;
        }
        let recreated = self.layers[idx]
            .as_ref()
            .is_none_or(|t| t.w != wu || t.h != hu);
        if recreated {
            if let Some(old) = self.layers[idx].take() {
                self.release_tex(old);
            }
            let Ok(tex) = self.create_upload_tex(wu, hu) else {
                return;
            };
            self.layers[idx] = Some(tex);
        }
        let bounds = Rect::new(0, 0, wu as i32, hu as i32);
        let rect = if recreated {
            bounds
        } else {
            dirty
                .map(|r| r.intersect(bounds))
                .filter(|r| !r.is_empty())
                .unwrap_or(bounds)
        };
        let fd = self.drm_fd.as_raw_fd();
        if let Some(ref mut tex) = self.layers[idx] {
            copy_subrect_to_bo(&mut tex.res, pixels, w, rect);
            let _ = transfer_rect_raw(
                fd,
                &tex.res,
                rect.x as u32,
                rect.y as u32,
                rect.w as u32,
                rect.h as u32,
            );
            tex.r#gen = r#gen;
        }
        if matches!(layer, ShellLayer::Desktop) {
            self.desktop_blur_valid = false;
        }
    }

    // ---- Vertex & quad emission helpers (all batched into one per-frame VBO) ----

    #[inline]
    fn push_quad(&mut self, verts: [f32; 32]) -> Option<u32> {
        let start = self.vbo_verts;
        if (start as usize) + 4 > MAX_FRAME_VERTS {
            return None;
        }
        let dst = self.vbo.f32_mut();
        let off = (start as usize) * 8;
        dst[off..off + 32].copy_from_slice(&verts);
        self.vbo_verts = start + 4;
        Some(start)
    }

    #[inline]
    fn rect_verts(fb_w: u32, fb_h: u32, r: Rect, u0: f32, v0: f32, u1: f32, v1: f32) -> [f32; 32] {
        let inv_w = 2.0 / fb_w as f32;
        let inv_h = 2.0 / fb_h as f32;
        let x0 = r.x as f32 * inv_w - 1.0;
        let y0 = r.y as f32 * inv_h - 1.0;
        let x1 = r.right() as f32 * inv_w - 1.0;
        let y1 = r.bottom() as f32 * inv_h - 1.0;
        let hw = r.w as f32 * 0.5;
        let hh = r.h as f32 * 0.5;
        [
            x0, y0, 0.0, 1.0, u0, v0, -hw, -hh, //
            x1, y0, 0.0, 1.0, u1, v0, hw, -hh, //
            x0, y1, 0.0, 1.0, u0, v1, -hw, hh, //
            x1, y1, 0.0, 1.0, u1, v1, hw, hh,
        ]
    }

    /// Run a 3-pass Dual-Kawase blur pyramid (`src_sview -> half_a -> qtr_a -> dst_half_surf`)
    /// over just the padded sub-region `region` of the screen (in screen pixels).
    /// Zero readback, zero full-screen waste when blurring a localized glass panel!
    fn emit_kawase_pyramid(
        &mut self,
        src_sview: u32,
        dst_half_surf: u32,
        region: Rect,
        back_surf: u32,
    ) {
        let sw = self.width;
        let sh = self.height;
        let hw = self.half_a.w;
        let hh = self.half_a.h;
        let qw = self.qtr_a.w;
        let qh = self.qtr_a.h;
        let ha_surf = self.half_a.surf.unwrap();
        let ha_sview = self.half_a.sview;
        let qa_surf = self.qtr_a.surf.unwrap();
        let qa_sview = self.qtr_a.sview;

        let scr = Rect::new(0, 0, sw as i32, sh as i32);
        let pad = region.expand(24).intersect(scr);
        if pad.is_empty() {
            return;
        }
        // Half-res destination sub-rect (inclusive with 2px guard margin)
        let hx0 = ((pad.x / 2) - 2).clamp(0, hw as i32 - 1);
        let hy0 = ((pad.y / 2) - 2).clamp(0, hh as i32 - 1);
        let hx1 = ((pad.right() + 1) / 2 + 2).clamp(hx0 + 1, hw as i32);
        let hy1 = ((pad.bottom() + 1) / 2 + 2).clamp(hy0 + 1, hh as i32);
        let hrect = Rect::new(hx0, hy0, hx1 - hx0, hy1 - hy0);

        // Quarter-res destination sub-rect
        let qx0 = ((hx0 / 2) - 2).clamp(0, qw as i32 - 1);
        let qy0 = ((hy0 / 2) - 2).clamp(0, qh as i32 - 1);
        let qx1 = ((hx1 + 1) / 2 + 2).clamp(qx0 + 1, qw as i32);
        let qy1 = ((hy1 + 1) / 2 + 2).clamp(qy0 + 1, qh as i32);
        let qrect = Rect::new(qx0, qy0, qx1 - qx0, qy1 - qy0);

        let u_min_s = 0.5 / sw as f32;
        let v_min_s = 0.5 / sh as f32;
        let u_max_s = 1.0 - u_min_s;
        let v_max_s = 1.0 - v_min_s;

        // Pass 1: src (full-res) -> half_a (1/2 res) via 5-tap Dual-Kawase down
        let v1 = Self::rect_verts(
            hw,
            hh,
            hrect,
            hrect.x as f32 / hw as f32,
            hrect.y as f32 / hh as f32,
            hrect.right() as f32 / hw as f32,
            hrect.bottom() as f32 / hh as f32,
        );
        let Some(s1) = self.push_quad(v1) else {
            return;
        };
        let dx1 = 1.25 / sw as f32;
        let dy1 = 1.25 / sh as f32;
        self.cmd.bind_object(VIRGL_OBJECT_BLEND, H_BLEND_REPLACE);
        self.cmd.set_framebuffer(ha_surf);
        self.cmd.set_viewport(hw, hh);
        self.cmd.set_sampler_views(&[src_sview]);
        self.cmd.bind_shader(H_FS_KAWASE_DOWN, PIPE_SHADER_FRAGMENT);
        self.cmd
            .set_fragment_constants(&[dx1, dy1, u_min_s, v_min_s, u_max_s, v_max_s, -dx1, -dy1]);
        self.cmd.draw_quad(s1);

        // Pass 2: half_a (1/2 res) -> qtr_a (1/4 res) via 5-tap Dual-Kawase down
        let v2 = Self::rect_verts(
            qw,
            qh,
            qrect,
            qrect.x as f32 / qw as f32,
            qrect.y as f32 / qh as f32,
            qrect.right() as f32 / qw as f32,
            qrect.bottom() as f32 / qh as f32,
        );
        let Some(s2) = self.push_quad(v2) else {
            return;
        };
        let u_min_h = (hrect.x as f32 + 0.5) / hw as f32;
        let v_min_h = (hrect.y as f32 + 0.5) / hh as f32;
        let u_max_h = ((hrect.right() as f32 - 0.5) / hw as f32).max(u_min_h);
        let v_max_h = ((hrect.bottom() as f32 - 0.5) / hh as f32).max(v_min_h);
        let dx2 = 1.5 / hw as f32;
        let dy2 = 1.5 / hh as f32;
        self.cmd.set_framebuffer(qa_surf);
        self.cmd.set_viewport(qw, qh);
        self.cmd.set_sampler_views(&[ha_sview]);
        self.cmd
            .set_fragment_constants(&[dx2, dy2, u_min_h, v_min_h, u_max_h, v_max_h, -dx2, -dy2]);
        self.cmd.draw_quad(s2);

        // Pass 3: qtr_a (1/4 res) -> dst_half_surf (1/2 res) via 8-tap Dual-Kawase diamond up
        let v3 = Self::rect_verts(
            hw,
            hh,
            hrect,
            hrect.x as f32 / hw as f32,
            hrect.y as f32 / hh as f32,
            hrect.right() as f32 / hw as f32,
            hrect.bottom() as f32 / hh as f32,
        );
        let Some(s3) = self.push_quad(v3) else {
            return;
        };
        let u_min_q = (qrect.x as f32 + 0.5) / qw as f32;
        let v_min_q = (qrect.y as f32 + 0.5) / qh as f32;
        let u_max_q = ((qrect.right() as f32 - 0.5) / qw as f32).max(u_min_q);
        let v_max_q = ((qrect.bottom() as f32 - 0.5) / qh as f32).max(v_min_q);
        let dx3 = 1.25 / qw as f32;
        let dy3 = 1.25 / qh as f32;
        self.cmd.set_framebuffer(dst_half_surf);
        self.cmd.set_viewport(hw, hh);
        self.cmd.set_sampler_views(&[qa_sview]);
        self.cmd.bind_shader(H_FS_KAWASE_UP, PIPE_SHADER_FRAGMENT);
        self.cmd.set_fragment_constants(&[
            dx3,
            dy3,
            u_min_q,
            v_min_q,
            u_max_q,
            v_max_q,
            dx3 * 2.0,
            dy3 * 2.0,
        ]);
        self.cmd.draw_quad(s3);

        // Restore main backbuffer target & viewport (avoid feedback loop by keeping qa_sview bound).
        self.cmd.set_framebuffer(back_surf);
        self.cmd.set_viewport(sw, sh);
    }

    fn emit_textured_quad(
        &mut self,
        sview: u32,
        rect: Rect,
        opacity: f32,
        force_opaque: bool,
        blend: bool,
    ) {
        self.emit_textured_quad_uv(sview, rect, 1.0, 1.0, opacity, force_opaque, blend);
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_textured_quad_uv(
        &mut self,
        sview: u32,
        rect: Rect,
        u1: f32,
        v1: f32,
        opacity: f32,
        force_opaque: bool,
        blend: bool,
    ) {
        if rect.is_empty() || opacity <= 0.003 {
            return;
        }
        let verts = Self::rect_verts(self.width, self.height, rect, 0.0, 0.0, u1, v1);
        let Some(start) = self.push_quad(verts) else {
            return;
        };
        self.cmd.bind_object(
            VIRGL_OBJECT_BLEND,
            if blend {
                H_BLEND_PREMUL
            } else {
                H_BLEND_REPLACE
            },
        );
        self.cmd.bind_shader(H_FS_TEXTURE, PIPE_SHADER_FRAGMENT);
        self.cmd.set_sampler_views(&[sview]);
        self.cmd.set_fragment_constants(&[
            opacity.clamp(0.0, 1.0),
            if force_opaque { 1.0 } else { 0.0 },
            0.0,
            0.0,
        ]);
        self.cmd.draw_quad(start);
    }

    fn emit_shadow(&mut self, rect: Rect, radius: f32, blur: f32, dy: i32, alpha: f32) {
        if rect.is_empty() || alpha <= 0.005 || blur <= 0.5 {
            return;
        }
        let pad = blur.ceil() as i32;
        let box_r = Rect::new(
            rect.x - pad,
            rect.y + dy - pad,
            rect.w + pad * 2,
            rect.h + pad * 2,
        );
        let verts = Self::rect_verts(self.width, self.height, box_r, 0.0, 0.0, 1.0, 1.0);
        let Some(start) = self.push_quad(verts) else {
            return;
        };
        let r = radius.clamp(0.0, (rect.w.min(rect.h) as f32) * 0.5);
        let inner_hw = (rect.w as f32 * 0.5 - r).max(0.0);
        let inner_hh = (rect.h as f32 * 0.5 - r).max(0.0);
        self.cmd.bind_object(VIRGL_OBJECT_BLEND, H_BLEND_PREMUL);
        self.cmd.bind_shader(H_FS_SHADOW, PIPE_SHADER_FRAGMENT);
        self.cmd.set_fragment_constants(&[
            inner_hw,
            inner_hh,
            r,
            1.0 / blur.max(1.0),
            0.0,
            0.0,
            0.0,
            alpha.clamp(0.0, 1.0),
        ]);
        self.cmd.draw_quad(start);
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_solid_round(
        &mut self,
        rect: Rect,
        radius: f32,
        border_w: f32,
        fill_rgb: u32,
        fill_a: f32,
        border_rgb: u32,
        border_a: f32,
    ) {
        if rect.is_empty() || (fill_a <= 0.003 && border_a <= 0.003) {
            return;
        }
        let verts = Self::rect_verts(self.width, self.height, rect, 0.0, 0.0, 1.0, 1.0);
        let Some(start) = self.push_quad(verts) else {
            return;
        };
        let r = radius.clamp(0.0, (rect.w.min(rect.h) as f32) * 0.5);
        let inner_hw = (rect.w as f32 * 0.5 - r).max(0.0);
        let inner_hh = (rect.h as f32 * 0.5 - r).max(0.0);
        let (fr, fg, fb) = rgb_f32(fill_rgb);
        let (br, bg, bb) = rgb_f32(border_rgb);
        self.cmd.bind_object(VIRGL_OBJECT_BLEND, H_BLEND_PREMUL);
        self.cmd.bind_shader(H_FS_SOLID_ROUND, PIPE_SHADER_FRAGMENT);
        self.cmd.set_fragment_constants(&[
            inner_hw,
            inner_hh,
            r,
            border_w.max(0.0),
            fr,
            fg,
            fb,
            fill_a.clamp(0.0, 1.0),
            br,
            bg,
            bb,
            border_a.clamp(0.0, 1.0),
        ]);
        self.cmd.draw_quad(start);
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_aero_glass(
        &mut self,
        blur_sview: u32,
        rect: Rect,
        corner_r: f32,
        tint_rgb: u32,
        tint_a: f32,
        sheen_opacity: f32,
        gloss_strength: f32,
        outer_rgb: u32,
        outer_a: f32,
        inner_rgb: u32,
        inner_a: f32,
        opacity: f32,
    ) {
        if rect.is_empty() || opacity <= 0.005 {
            return;
        }
        let sw = self.width as f32;
        let sh = self.height as f32;
        let u0 = (rect.x as f32 / sw).clamp(0.0, 1.0);
        let v0 = (rect.y as f32 / sh).clamp(0.0, 1.0);
        let u1 = (rect.right() as f32 / sw).clamp(0.0, 1.0);
        let v1 = (rect.bottom() as f32 / sh).clamp(0.0, 1.0);
        let verts = Self::rect_verts(self.width, self.height, rect, u0, v0, u1, v1);
        let Some(start) = self.push_quad(verts) else {
            return;
        };
        let r = corner_r.clamp(0.0, (rect.w.min(rect.h) as f32) * 0.5);
        let inner_hw = (rect.w as f32 * 0.5 - r).max(0.0);
        let inner_hh = (rect.h as f32 * 0.5 - r).max(0.0);
        let (tr, tg, tb) = rgb_f32(tint_rgb);
        let (or, og, ob) = rgb_f32(outer_rgb);
        let (ir, ig, ib) = rgb_f32(inner_rgb);
        let rw = self.reflection.w.max(1) as f32;
        let rh = self.reflection.h.max(1) as f32;
        let cx = rect.x as f32 + rect.w as f32 * 0.5;
        let hh = rect.h as f32 * 0.5;
        let refl_u_origin = cx / rw;
        let refl_v_origin = hh / rh;
        let eff_sheen = if self.has_reflection_img {
            sheen_opacity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let refl_sview = self.reflection.sview;

        self.cmd.bind_object(VIRGL_OBJECT_BLEND, H_BLEND_PREMUL);
        self.cmd.bind_shader(H_FS_AERO_GLASS, PIPE_SHADER_FRAGMENT);
        self.cmd.set_sampler_views(&[blur_sview, refl_sview]);
        self.cmd.set_fragment_constants(&[
            inner_hw,
            inner_hh,
            r,
            eff_sheen,
            tr,
            tg,
            tb,
            tint_a.clamp(0.0, 1.0),
            or,
            og,
            ob,
            outer_a.clamp(0.0, 1.0),
            refl_u_origin,
            refl_v_origin,
            1.0 / rw,
            1.0 / rh,
            ir,
            ig,
            ib,
            inner_a.clamp(0.0, 1.0),
            gloss_strength.clamp(0.0, 0.5),
            opacity.clamp(0.0, 1.0),
            1.0 / (rect.h.max(1) as f32),
            hh,
        ]);
        self.cmd.draw_quad(start);
    }

    fn emit_flip3d_card(&mut self, card: &GpuFlip3dCard) {
        if card.card_w <= 2 || card.h_left <= 2 || card.h_right <= 2 || card.opacity <= 0.005 {
            return;
        }
        let sview = self
            .win_textures
            .get(&card.window)
            .map(|t| t.sview)
            .unwrap_or(self.reflection.sview);
        let has_tex = if self.win_textures.contains_key(&card.window) {
            1.0f32
        } else {
            0.0f32
        };
        let sw = self.width as f32;
        let sh = self.height as f32;
        let w_left = 1.0f32;
        let w_right = (card.h_left as f32 / card.h_right.max(1) as f32).clamp(1.0, 2.5);
        let y_shift = (card.h_left - card.h_right) as f32 * 0.5;

        let x0 = card.x0 as f32 / sw * 2.0 - 1.0;
        let x1 = (card.x0 + card.card_w) as f32 / sw * 2.0 - 1.0;
        let y0_l = card.y0_top as f32 / sh * 2.0 - 1.0;
        let y1_l = (card.y0_top + card.h_left) as f32 / sh * 2.0 - 1.0;
        let y0_r = (card.y0_top as f32 + y_shift) / sh * 2.0 - 1.0;
        let y1_r = (card.y0_top as f32 + y_shift + card.h_right as f32) / sh * 2.0 - 1.0;

        let verts: [f32; 32] = [
            x0 * w_left,
            y0_l * w_left,
            0.0,
            w_left,
            0.0,
            0.0,
            0.0,
            0.0,
            x1 * w_right,
            y0_r * w_right,
            0.0,
            w_right,
            1.0,
            0.0,
            1.0,
            0.0,
            x0 * w_left,
            y1_l * w_left,
            0.0,
            w_left,
            0.0,
            1.0,
            0.0,
            1.0,
            x1 * w_right,
            y1_r * w_right,
            0.0,
            w_right,
            1.0,
            1.0,
            1.0,
            1.0,
        ];
        let Some(start) = self.push_quad(verts) else {
            return;
        };
        let border_px = if card.highlight_color.is_some() {
            2.5
        } else {
            1.2
        };
        let bu = (border_px / card.card_w as f32).clamp(0.002, 0.08);
        let bv = (border_px / card.h_left as f32).clamp(0.002, 0.08);
        let (br, bg, bb, ba) = if let Some(col) = card.highlight_color {
            let (r, g, b) = rgb_f32(col);
            (r, g, b, 0.94f32)
        } else {
            (0.86, 0.92, 0.98, 0.42f32)
        };
        self.cmd.bind_object(VIRGL_OBJECT_BLEND, H_BLEND_PREMUL);
        self.cmd.bind_shader(H_FS_FLIP3D, PIPE_SHADER_FRAGMENT);
        self.cmd.set_sampler_views(&[sview]);
        self.cmd.set_fragment_constants(&[
            bu,
            bv,
            card.opacity.clamp(0.0, 1.0),
            -0.28,
            br,
            bg,
            bb,
            ba,
            1.0 - bu,
            1.0 - bv,
            if card.highlight_color.is_some() {
                0.18
            } else {
                0.10
            },
            has_tex,
        ]);
        self.cmd.draw_quad(start);
    }

    /// Render the ENTIRE Full-Blooded Aero desktop scene into `scanout[back]` in ONE
    /// single `EXECBUFFER` and present directly via KMS `MODE_PAGE_FLIP` (zero readback!).
    pub fn render_and_flip(&mut self, scene: &GpuScene<'_>) -> bool {
        let t0 = Instant::now();
        let sw = self.width;
        let sh = self.height;
        let back_idx = self.back_idx;
        let back_surf = self.scanouts[back_idx].tex.surf.unwrap();
        let back_sview = self.scanouts[back_idx].tex.sview;
        let back_bo = self.scanouts[back_idx].tex.res.bo_handle;
        let back_fb = self.scanouts[back_idx].fb_id;
        let desk_blur_surf = self.desktop_blur.surf.unwrap();
        let desk_blur_sview = self.desktop_blur.sview;
        let half_b_surf = self.half_b.surf.unwrap();
        let half_b_sview = self.half_b.sview;

        self.cmd.clear();
        self.vbo_verts = 0;

        // Drain deferred VirGL object destroys for evicted/resized textures.
        for (obj_type, handle) in self.pending_destroys.drain(..) {
            self.cmd.destroy_object(obj_type, handle);
        }

        self.cmd.bind_object(VIRGL_OBJECT_RASTERIZER, H_RS);
        self.cmd.bind_object(VIRGL_OBJECT_DSA, H_DSA);
        self.cmd.bind_object(VIRGL_OBJECT_VERTEX_ELEMENTS, H_VE);
        self.cmd
            .bind_sampler_states(&[H_SAMPLER_CLAMP, H_SAMPLER_REPEAT_X]);
        self.cmd.bind_shader(H_VS_QUAD, PIPE_SHADER_VERTEX);
        self.cmd.set_vertex_buffer(self.vbo.res_id, 32, 0);

        // Pre-compute full-screen Dual-Kawase desktop blur ONCE whenever wallpaper changed.
        let desk_sview = self.layers[ShellLayer::Desktop as usize]
            .as_ref()
            .map(|t| t.sview);
        if let Some(dsv) = desk_sview {
            if !self.desktop_blur_valid {
                self.emit_kawase_pyramid(
                    dsv,
                    desk_blur_surf,
                    Rect::new(0, 0, sw as i32, sh as i32),
                    back_surf,
                );
                self.desktop_blur_valid = true;
            }
        }

        // Bind backbuffer render target for full scene composition.
        self.cmd.set_framebuffer(back_surf);
        self.cmd.set_viewport(sw, sh);

        // 1. Desktop wallpaper (opaque, replace blend).
        let scr = Rect::new(0, 0, sw as i32, sh as i32);
        if let Some(dsv) = desk_sview {
            self.emit_textured_quad(dsv, scr, 1.0, true, false);
        } else {
            self.emit_solid_round(scr, 0.0, 0.0, scene.theme.bg_top, 1.0, 0, 0.0);
        }

        let is_dark = scene.theme.is_dark();

        if scene.flip3d_open > 0.01 {
            // ---- Full-Blooded Hardware Flip 3D Mode ----
            if self.desktop_blur_valid {
                self.emit_textured_quad(desk_blur_sview, scr, 0.88 * scene.flip3d_open, true, true);
            }
            self.emit_solid_round(scr, 0.0, 0.0, 0x06101c, 0.48 * scene.flip3d_open, 0, 0.0);
            for card in scene.flip3d_cards {
                self.emit_flip3d_card(card);
            }
        } else {
            // ---- Normal Desktop + Full-Blooded Multi-Layer Live Aero Glass ----
            for (idx, w) in scene.windows.iter().enumerate() {
                if w.peeking_out {
                    // Enhanced crystal glass Aero Peek sheet!
                    let outer_col = mix_rgb(0xffffff, scene.theme.accent, 0.18);
                    self.emit_solid_round(
                        w.rect,
                        6.0,
                        1.5,
                        outer_col,
                        0.15 * w.peek_factor,
                        0xffffff,
                        0.76 * w.peek_factor,
                    );
                    if w.opacity <= 0.01 {
                        continue;
                    }
                }

                if w.has_vortex_glass {
                    let frame_rect = if w.is_max {
                        Rect::new(0, w.rect.y, sw as i32, w.rect.h)
                    } else {
                        Rect::new(w.rect.x - 4, w.rect.y, w.rect.w + 8, w.rect.h + 4)
                    };
                    let corner_r = if w.is_max { 0.0 } else { 7.0 };

                    // Deep Windows 7 DWM analytical SDF drop shadow.
                    if !w.is_max {
                        self.emit_shadow(
                            frame_rect,
                            corner_r,
                            if w.active { 18.0 } else { 11.0 },
                            if w.active { 5 } else { 3 },
                            if w.active { 0.42 } else { 0.22 },
                        );
                    }

                    // Determine whether any lower window overlaps this window's glass region:
                    // if none, sample cached `desktop_blur` directly (0 extra passes!);
                    // otherwise run localized Dual-Kawase blur directly from `backbuffer` (true live multi-layer blur!).
                    let glass_region = if w.is_max {
                        Rect::new(0, w.rect.y, sw as i32, w.glass_top.max(1))
                    } else {
                        frame_rect
                    };
                    let has_lower = scene.windows[..idx].iter().any(|prev| {
                        !prev.peeking_out
                            && !prev.rect.expand(44).intersect(glass_region).is_empty()
                    });
                    let blur_sv = if has_lower {
                        self.emit_kawase_pyramid(back_sview, half_b_surf, glass_region, back_surf);
                        half_b_sview
                    } else {
                        desk_blur_sview
                    };

                    let (tint_rgb, tint_a_u8) = scene.theme.glass_tint(w.active);
                    let tint_a = (f32::from(tint_a_u8) / 255.0).clamp(0.18, 0.72);
                    let sheen_op = if is_dark {
                        if w.active { 0.50 } else { 0.28 }
                    } else if w.active {
                        0.72
                    } else {
                        0.38
                    };
                    let outer_col = if is_dark { 0x050a12 } else { 0x182a3e };
                    let outer_a = if w.active { 0.78 } else { 0.46 };
                    let inner_col = 0xffffff;
                    let inner_a = if w.active { 0.68 } else { 0.36 };
                    let gloss = if w.active { 0.16 } else { 0.08 };

                    if w.is_max {
                        let top_strip = Rect::new(0, w.rect.y, sw as i32, w.glass_top.max(1));
                        self.emit_aero_glass(
                            blur_sv, top_strip, 0.0, tint_rgb, tint_a, sheen_op, gloss, outer_col,
                            0.45, inner_col, 0.45, 1.0,
                        );
                    } else {
                        self.emit_aero_glass(
                            blur_sv, frame_rect, corner_r, tint_rgb, tint_a, sheen_op, gloss,
                            outer_col, outer_a, inner_col, inner_a, 1.0,
                        );
                        // Crisp 1px inner glass cavity border around the client area.
                        let client_h = (w.rect.h - w.glass_top).max(0);
                        if client_h > 2 {
                            let client_rim = Rect::new(
                                w.rect.x - 1,
                                w.rect.y + w.glass_top - 1,
                                w.rect.w + 2,
                                client_h + 2,
                            );
                            self.emit_solid_round(
                                client_rim,
                                1.0,
                                1.0,
                                0,
                                0.0,
                                outer_col,
                                if w.active { 0.55 } else { 0.32 },
                            );
                        }
                    }
                } else if !w.is_max && w.opacity > 0.15 {
                    self.emit_shadow(
                        w.rect,
                        scene.theme.radius_window() as f32,
                        if w.active { 14.0 } else { 9.0 },
                        3,
                        (if w.active { 0.34 } else { 0.18 }) * w.opacity,
                    );
                }

                // Draw window VRAM texture (hardware bilinear if animated/scaled, premul if depth=32).
                if let Some(sv) = self.win_textures.get(&w.window).map(|t| t.sview) {
                    let force_opaque = w.depth != 32;
                    let needs_blend = w.depth == 32 || w.opacity < 0.995;
                    self.emit_textured_quad(sv, w.rect, w.opacity, force_opaque, needs_blend);
                }
            }

            // 2. Window close / minimize ghosts (with smooth GPU shadows & bilinear scaling).
            for g in scene.ghosts {
                if g.opacity > 0.15 {
                    self.emit_shadow(g.rect, 6.0, 12.0, 3, 0.25 * g.opacity);
                }
                if let Some(sv) = self.win_textures.get(&g.window).map(|t| t.sview) {
                    self.emit_textured_quad(sv, g.rect, g.opacity, false, true);
                }
            }

            // 3. Aero Snap translucent frosted glass preview.
            if let Some(sr) = scene.snap_rect {
                if scene.snap_alpha > 0.01 {
                    if scene.is_vortex && scene.snap_alpha > 0.05 {
                        self.emit_kawase_pyramid(back_sview, half_b_surf, sr, back_surf);
                        let (tint_rgb, _) = scene.theme.glass_tint(true);
                        self.emit_aero_glass(
                            half_b_sview,
                            sr,
                            7.0,
                            mix_rgb(tint_rgb, scene.theme.accent, 0.35),
                            0.26 * scene.snap_alpha,
                            0.45 * scene.snap_alpha,
                            0.14 * scene.snap_alpha,
                            0xffffff,
                            0.92 * scene.snap_alpha,
                            scene.theme.accent,
                            0.65 * scene.snap_alpha,
                            scene.snap_alpha,
                        );
                    } else {
                        self.emit_solid_round(
                            sr,
                            6.0,
                            2.0,
                            scene.theme.accent,
                            0.20 * scene.snap_alpha,
                            0xffffff,
                            0.90 * scene.snap_alpha,
                        );
                    }
                }
            }
        }

        // 4. Taskbar with live multi-layer Dual-Kawase Aero glass + reflection sheen.
        if !scene.taskbar_rect.is_empty() {
            if scene.is_vortex {
                let tb = scene.taskbar_rect;
                let has_overlap = scene.flip3d_open > 0.01
                    || scene.snap_alpha > 0.01
                    || !scene.ghosts.is_empty()
                    || scene
                        .windows
                        .iter()
                        .any(|w| !w.rect.expand(20).intersect(tb).is_empty());
                let blur_sv = if has_overlap {
                    self.emit_kawase_pyramid(back_sview, half_b_surf, tb, back_surf);
                    half_b_sview
                } else {
                    desk_blur_sview
                };
                let (tint_rgb, tint_a_u8) = scene.theme.glass_tint(true);
                self.emit_aero_glass(
                    blur_sv,
                    tb,
                    0.0,
                    tint_rgb,
                    (f32::from(tint_a_u8) / 255.0).clamp(0.24, 0.72),
                    0.54,
                    0.14,
                    0x08101c,
                    0.55,
                    0xffffff,
                    0.35,
                    1.0,
                );
            }
            if let Some(sv) = self.layers[ShellLayer::Taskbar as usize]
                .as_ref()
                .map(|t| t.sview)
            {
                self.emit_textured_quad(
                    sv,
                    scene.taskbar_rect,
                    1.0,
                    !scene.taskbar_argb,
                    scene.taskbar_argb,
                );
            }
        }

        // 5. Shell Popups (Start Menu, Volume, Context Menu, Toast) with live Dual-Kawase glass + SDF shadow.
        for pop in scene.popups {
            if pop.rect.is_empty() || pop.opacity <= 0.01 {
                continue;
            }
            if pop.shadow_alpha > 0.01 {
                self.emit_shadow(
                    pop.rect,
                    pop.corner_r,
                    14.0,
                    4,
                    pop.shadow_alpha * pop.opacity,
                );
            }
            if pop.glass && scene.is_vortex {
                self.emit_kawase_pyramid(back_sview, half_b_surf, pop.rect, back_surf);
                let (tint_rgb, tint_a_u8) = scene.theme.glass_tint(true);
                self.emit_aero_glass(
                    half_b_sview,
                    pop.rect,
                    pop.corner_r,
                    tint_rgb,
                    (f32::from(tint_a_u8) / 255.0).clamp(0.24, 0.72),
                    pop.sheen,
                    0.12,
                    0x0c1624,
                    0.62,
                    0xffffff,
                    0.42,
                    pop.opacity,
                );
            }
            if let Some(sv) = self.layers[pop.layer as usize].as_ref().map(|t| t.sview) {
                self.emit_textured_quad(
                    sv,
                    pop.rect,
                    pop.opacity,
                    !pop.argb,
                    pop.argb || pop.opacity < 0.995,
                );
            }
        }

        // 6. Override-redirect windows (menus, tooltips, glass popups).
        for ov in scene.overrides {
            if ov.rect.is_empty() {
                continue;
            }
            if ov.glass_popup && scene.is_vortex {
                self.emit_shadow(ov.rect, ov.corner_r, 12.0, 3, 0.36);
                self.emit_kawase_pyramid(back_sview, half_b_surf, ov.rect, back_surf);
                self.emit_aero_glass(
                    half_b_sview,
                    ov.rect,
                    ov.corner_r,
                    0x000000,
                    0.0,
                    0.0,
                    0.0,
                    0x000000,
                    0.0,
                    0x000000,
                    0.0,
                    1.0,
                );
            } else if ov.depth != 32 {
                self.emit_shadow(ov.rect, 0.0, 9.0, 2, 0.25);
            }
            if let Some(sv) = self.win_textures.get(&ov.window).map(|t| t.sview) {
                self.emit_textured_quad(sv, ov.rect, 1.0, ov.depth != 32, ov.depth == 32);
            }
        }

        // 7. Transient HUD (Alt+Tab switcher, Taskbar live thumbnail popup, Flip 3D title badge).
        if let Some(hr) = scene.hud_rect {
            if scene.hud_opacity > 0.01 && !hr.is_empty() {
                self.emit_shadow(hr, scene.hud_corner_r, 14.0, 4, 0.38 * scene.hud_opacity);
                if scene.hud_glass && scene.is_vortex {
                    self.emit_kawase_pyramid(back_sview, half_b_surf, hr, back_surf);
                    let (tint_rgb, tint_a_u8) = scene.theme.glass_tint(true);
                    self.emit_aero_glass(
                        half_b_sview,
                        hr,
                        scene.hud_corner_r,
                        tint_rgb,
                        (f32::from(tint_a_u8) / 255.0).clamp(0.24, 0.72),
                        0.45,
                        0.12,
                        0x0c1624,
                        0.64,
                        0xffffff,
                        0.46,
                        scene.hud_opacity,
                    );
                }
                if let Some(sv) = self.layers[ShellLayer::Hud as usize]
                    .as_ref()
                    .map(|t| t.sview)
                {
                    self.emit_textured_quad(sv, hr, scene.hud_opacity, false, true);
                }
                for th in scene.live_thumbs {
                    if let Some(sv) = self.win_textures.get(&th.window).map(|t| t.sview) {
                        self.emit_textured_quad(
                            sv,
                            th.rect,
                            th.opacity * scene.hud_opacity,
                            false,
                            true,
                        );
                    }
                }
            }
        }

        // 8. Top-most GPU-composited ARGB cursor (crisp KDE Breeze / app cursor on every display).
        if self.cursor.plane.is_none() && self.cursor.w > 0 && self.cursor.h > 0 {
            let cw = self.cursor.w;
            let ch = self.cursor.h;
            let cr = Rect::new(
                self.cursor.x - self.cursor.hot_x,
                self.cursor.y - self.cursor.hot_y,
                cw as i32,
                ch as i32,
            );
            self.emit_textured_quad_uv(
                self.cursor.tex.sview,
                cr,
                cw as f32 / CURSOR_SIZE as f32,
                ch as f32 / CURSOR_SIZE as f32,
                1.0,
                false,
                true,
            );
        }

        // ---- Upload VBO once, submit ONE EXECBUFFER, flip directly via KMS! ----
        let fd = self.drm_fd.as_raw_fd();
        let t_vbo = Instant::now();
        let used_bytes = self.vbo_verts * 32;
        if used_bytes > 0 {
            let mut tx = VirtgpuTransfer3d {
                bo_handle: self.vbo.bo_handle,
                x: 0,
                y: 0,
                z: 0,
                w: used_bytes,
                h: 1,
                d: 1,
                level: 0,
                offset: 0,
                stride: used_bytes,
                layer_stride: 0,
            };
            if let Err(err) = ioctl_raw(fd, DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST, &mut tx) {
                eprintln!("spui: gpu3d vbo transfer failed: {err}");
                return false;
            }
        }
        let t_exec = Instant::now();

        // Pass `back_bo` in `bo_handles` so SpaceKernel attaches the GPU fence to `back_bo.last`
        // for implicit sync before `SET_SCANOUT` + `RESOURCE_FLUSH`!
        let handles = [self.vbo.bo_handle, back_bo];
        if let Err(err) = submit_raw(fd, &self.cmd, &handles) {
            eprintln!("spui: gpu3d execbuffer failed: {err}");
            return false;
        }
        let t_flip = Instant::now();

        let was_modeset = self.modeset_done;
        let flipped = if !was_modeset {
            let mut conn_id = self.connector_id;
            let mut set = DrmModeCrtc {
                set_connectors_ptr: &mut conn_id as *mut u32 as u64,
                count_connectors: 1,
                crtc_id: self.crtc_id,
                fb_id: back_fb,
                x: 0,
                y: 0,
                gamma_size: 0,
                mode_valid: 1,
                mode: self.mode,
            };
            match ioctl_raw(fd, DRM_IOCTL_MODE_SETCRTC, &mut set) {
                Ok(()) => {
                    self.modeset_done = true;
                    true
                }
                Err(err) => {
                    eprintln!("spui: gpu3d MODE_SETCRTC failed: {err}");
                    false
                }
            }
        } else {
            let mut flip = DrmModePageFlip {
                crtc_id: self.crtc_id,
                fb_id: back_fb,
                flags: 0,
                reserved: 0,
                user_data: 0,
            };
            match ioctl_raw(fd, DRM_IOCTL_MODE_PAGE_FLIP, &mut flip) {
                Ok(()) => true,
                Err(err) => {
                    eprintln!("spui: gpu3d MODE_PAGE_FLIP failed: {err}");
                    false
                }
            }
        };

        if flipped {
            self.back_idx = 1 - self.back_idx;
            self.frame_count += 1;
            let now_done = Instant::now();
            let elapsed_ms = now_done.duration_since(t0).as_secs_f32() * 1000.0;
            if self.bench_log && (self.frame_count <= 20 || self.frame_count % 10 == 0) {
                let build_us = t_vbo.duration_since(t0).as_micros();
                let vbo_us = t_exec.duration_since(t_vbo).as_micros();
                let exec_us = t_flip.duration_since(t_exec).as_micros();
                let flip_us = now_done.duration_since(t_flip).as_micros();
                eprintln!(
                    "spui: gpu3d frame={} quads={} build={}us vbo={}us exec={}us flip={}us total={:.2}ms",
                    self.frame_count,
                    self.vbo_verts / 4,
                    build_us,
                    vbo_us,
                    exec_us,
                    flip_us,
                    elapsed_ms
                );
            }
            if was_modeset {
                self.frame_ms_ema = if self.frame_ms_ema <= 0.001 {
                    elapsed_ms
                } else {
                    self.frame_ms_ema * 0.85 + elapsed_ms * 0.15
                };
                if self.last_status_write.elapsed().as_secs() >= 1 {
                    self.last_status_write = now_done;
                    write_runtime_status(true, Some(self.frame_ms_ema));
                }
            }
        }
        flipped
    }
}

impl Drop for DirectCompositor {
    fn drop(&mut self) {
        self.release_inner();
        let fd = self.drm_fd.as_raw_fd();
        for sc in &mut self.scanouts {
            let dummy = GpuResource {
                bo_handle: 0,
                res_id: 0,
                width: 0,
                height: 0,
                stride: 0,
                map_ptr: ptr::null_mut(),
                map_len: 0,
            };
            let old = std::mem::replace(&mut sc.tex.res, dummy);
            if old.bo_handle != 0 {
                old.release(fd);
            }
        }
        for res_ref in [
            &mut self.vbo,
            &mut self.half_a.res,
            &mut self.half_b.res,
            &mut self.qtr_a.res,
            &mut self.desktop_blur.res,
            &mut self.reflection.res,
            &mut self.cursor.tex.res,
        ] {
            let dummy = GpuResource {
                bo_handle: 0,
                res_id: 0,
                width: 0,
                height: 0,
                stride: 0,
                map_ptr: ptr::null_mut(),
                map_len: 0,
            };
            let old = std::mem::replace(res_ref, dummy);
            if old.bo_handle != 0 {
                old.release(fd);
            }
        }
        IS_ACTIVE.store(false, Ordering::Release);
    }
}

// ---- Utility helpers ----

#[inline]
fn rgb_f32(rgb: u32) -> (f32, f32, f32) {
    (
        ((rgb >> 16) & 0xff) as f32 / 255.0,
        ((rgb >> 8) & 0xff) as f32 / 255.0,
        (rgb & 0xff) as f32 / 255.0,
    )
}

#[inline]
fn mix_rgb(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let r = (((a >> 16) & 0xff) as f32 * (1.0 - t) + ((b >> 16) & 0xff) as f32 * t).round() as u32;
    let g = (((a >> 8) & 0xff) as f32 * (1.0 - t) + ((b >> 8) & 0xff) as f32 * t).round() as u32;
    let bl = ((a & 0xff) as f32 * (1.0 - t) + (b & 0xff) as f32 * t).round() as u32;
    (r.min(255) << 16) | (g.min(255) << 8) | bl.min(255)
}

fn copy_subrect_to_bo(res: &mut GpuResource, src: &[u32], src_stride: usize, rect: Rect) {
    let dst_stride = res.width as usize;
    let dst = res.pixels_u32_mut();
    let rx = rect.x as usize;
    let ry = rect.y as usize;
    let rw = rect.w as usize;
    let rh = rect.h as usize;
    for row in 0..rh {
        let s_off = (ry + row) * src_stride + rx;
        let d_off = (ry + row) * dst_stride + rx;
        dst[d_off..d_off + rw].copy_from_slice(&src[s_off..s_off + rw]);
    }
}

fn transfer_rect_raw(
    fd: i32,
    res: &GpuResource,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
) -> std::io::Result<()> {
    let mut req = VirtgpuTransfer3d {
        bo_handle: res.bo_handle,
        x,
        y,
        z: 0,
        w,
        h,
        d: 1,
        level: 0,
        offset: y * res.stride + x * 4,
        stride: res.stride,
        layer_stride: 0,
    };
    ioctl_raw(fd, DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST, &mut req)
}

fn submit_raw(fd: i32, cmd: &CmdBuf, bo_handles: &[u32]) -> std::io::Result<()> {
    let bytes = cmd.as_bytes();
    let mut exec = VirtgpuExecbuffer {
        flags: 0,
        size: bytes.len() as u32,
        command: bytes.as_ptr() as u64,
        bo_handles: bo_handles.as_ptr() as u64,
        num_bo_handles: bo_handles.len() as u32,
        ..Default::default()
    };
    ioctl_raw(fd, DRM_IOCTL_VIRTGPU_EXECBUFFER, &mut exec)
}

fn wait_bo_raw(fd: i32, handle: u32) -> std::io::Result<()> {
    let mut req = VirtgpuWait { handle, flags: 0 };
    ioctl_raw(fd, DRM_IOCTL_VIRTGPU_WAIT, &mut req)
}

/// CLI diagnostic entry point (`spui gpu-probe`).
pub fn run_probe_cli() -> Result<(), Box<dyn std::error::Error>> {
    let info = probe_status();
    println!("driver={}", info.driver);
    println!("hw_capable={}", if info.hw_capable { 1 } else { 0 });
    println!("active={}", if info.active { 1 } else { 0 });
    println!("backend={}", info.backend);
    println!("renderer={}", info.renderer);
    println!("gl_version={}", info.gl_version);
    println!("max_tex_size={}", info.max_tex_size);
    println!("aero_mode={}", info.aero_mode);
    println!("features={}", info.features);

    // Quick shader compile & Dual-Kawase smoke check on renderD128 (zero readback needed).
    if info.hw_capable {
        if let Ok(file) = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/dri/renderD128")
        {
            let fd = file.as_raw_fd();
            let capsets = query_virtgpu_param(fd, VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS).unwrap_or(0);
            let capset_id = if capsets & (1u64 << VIRTGPU_CAPSET_VIRGL2) != 0 {
                VIRTGPU_CAPSET_VIRGL2
            } else {
                VIRTGPU_CAPSET_VIRGL
            };
            if query_virtgpu_param(fd, VIRTGPU_PARAM_CONTEXT_INIT).unwrap_or(0) != 0 {
                let params = [VirtgpuContextSetParam {
                    param: 1,
                    value: u64::from(capset_id),
                }];
                let mut init = VirtgpuContextInit {
                    num_params: 1,
                    pad: 0,
                    ctx_set_params: params.as_ptr() as u64,
                };
                let _ = ioctl_raw(fd, DRM_IOCTL_VIRTGPU_CONTEXT_INIT, &mut init);
            }
            let vbo = GpuResource::create_vbo(fd, 1024)?;
            let mut cmd = CmdBuf::new();
            cmd.create_shader(H_VS_QUAD, PIPE_SHADER_VERTEX, VS_QUAD_TGSI);
            cmd.create_shader(H_FS_TEXTURE, PIPE_SHADER_FRAGMENT, FS_TEXTURE_TGSI);
            cmd.create_shader(H_FS_KAWASE_DOWN, PIPE_SHADER_FRAGMENT, FS_KAWASE_DOWN_TGSI);
            cmd.create_shader(H_FS_KAWASE_UP, PIPE_SHADER_FRAGMENT, FS_KAWASE_UP_TGSI);
            cmd.create_shader(H_FS_AERO_GLASS, PIPE_SHADER_FRAGMENT, FS_AERO_GLASS_TGSI);
            cmd.create_shader(H_FS_SHADOW, PIPE_SHADER_FRAGMENT, FS_SHADOW_TGSI);
            cmd.create_shader(H_FS_SOLID_ROUND, PIPE_SHADER_FRAGMENT, FS_SOLID_ROUND_TGSI);
            cmd.create_shader(H_FS_FLIP3D, PIPE_SHADER_FRAGMENT, FS_FLIP3D_TGSI);
            submit_raw(fd, &cmd, &[vbo.bo_handle])?;
            wait_bo_raw(fd, vbo.bo_handle)?;
            vbo.release(fd);
            println!("shaders_ok=1");
        }
    }
    Ok(())
}
