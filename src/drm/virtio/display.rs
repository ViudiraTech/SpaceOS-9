/*
 *
 *       src/drm/virtio/display.rs
 *       virtio-gpu scanouts, damage transfer and the hardware cursor
 *
 *       2026/10/24 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! The DRM core hands this driver validated plane states; programming one
//! is (Linux `virtio_gpu_primary_plane_update`):
//!
//! 1. wait for the GPU work that last wrote the framebuffer (implicit sync);
//! 2. TRANSFER_TO_HOST_2D the damaged rectangles of guest-backed resources;
//! 3. SET_SCANOUT (or SET_SCANOUT_BLOB) when the scanout changed;
//! 4. RESOURCE_FLUSH the damage so the host presents it.
//!
//! The cursor plane uses the cursor queue (UPDATE_CURSOR / MOVE_CURSOR).

use super::{Gpu, ResourceObject, VirtFile, command, u32_at};
use crate::{
    drm::{
        self, ConnectorType, CursorUpdate, DriverFile, File, Framebuffer, GemBacking, Mode,
        PipeConfig, PlaneUpdate, Rect, fourcc,
    },
    vfs::VfsError,
};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::Ordering;

/// Formats the primary plane scans out (VIRTIO_GPU_FORMAT_B8G8R8X8 / A8).
const FORMATS: [u32; 2] = [fourcc::XRGB8888, fourcc::ARGB8888];
const CURSOR_SIZE: u32 = 64;

/// What the host last saw on a pipe's cursor queue.
#[derive(Clone, Copy, Default)]
pub struct Cursor {
    /// DRM framebuffer id of the image, so a move skips the upload.
    pub image: u32,
    pub resource: u32,
    pub hot_x: u32,
    pub hot_y: u32,
}

#[derive(Clone)]
pub struct Output {
    pub width: u32,
    pub height: u32,
    pub connected: bool,
    pub edid: Vec<u8>,
}

/// What a scanout currently shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Scanout {
    resource: u32,
    source: Rect,
    pitch: u32,
    offset: u32,
    format: u32,
}

pub(super) const FEATURE_EDID: u64 = 1 << 1;

/// GET_EDID's response carries at most eight blocks. Malformed/empty EDID
/// affects only the corresponding connector, not the scanout topology.
fn read_edid(gpu: &Gpu, index: usize) -> Result<Vec<u8>, VfsError> {
    let reply = gpu.call(0x10a, 0, &[index as u32, 0], 32 + 1024)?;
    if u32_at(&reply, 0)? != 0x1104 {
        return Err(VfsError::IoError);
    }
    let size = u32_at(&reply, 24)? as usize;
    let edid = if size <= 1024 {
        reply.get(32..32 + size).and_then(drm::edid::Edid::new)
    } else {
        None
    };
    Ok(edid.map_or_else(Vec::new, |data| data.bytes().to_vec()))
}

/// GET_DISPLAY_INFO and, with VIRTIO_GPU_F_EDID, each attached sink's EDID.
pub(super) fn discover(gpu: &Gpu, count: usize) -> Result<(Vec<Output>, bool), VfsError> {
    let reply = gpu.call(0x100, 0, &[], 24 + 16 * 24)?;
    if count == 0 || count > 16 || reply.len() < 24 + 16 * 24 || u32_at(&reply, 0)? != 0x1101 {
        return Err(VfsError::IoError);
    }
    let mut outputs = Vec::with_capacity(count);
    let mut retry = false;
    for index in 0..count {
        let o = 24 + index * 24;
        let width = u32_at(&reply, o + 8)?;
        let height = u32_at(&reply, o + 12)?;
        let connected = u32_at(&reply, o + 16)? != 0;
        let edid = if connected && gpu.transport.features & FEATURE_EDID != 0 {
            match read_edid(gpu, index) {
                Ok(data) => data,
                Err(VfsError::InvalidArgument) => Vec::new(),
                Err(_) => {
                    retry = true;
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        outputs.push(Output {
            width,
            height,
            connected,
            edid,
        });
    }
    Ok((outputs, retry))
}

impl Output {
    pub(super) fn connector(&self) -> drm::ConnectorInfo {
        if !self.connected {
            return drm::ConnectorInfo::default();
        }
        let edid = drm::edid::Edid::new(&self.edid);
        let (width_mm, height_mm) = edid.as_ref().map_or((0, 0), drm::edid::Edid::size_mm);
        let mut modes = edid.as_ref().map_or_else(Vec::new, drm::edid::Edid::modes);
        modes.retain(mode_supported);
        if modes.is_empty() {
            modes = drm::edid::virtual_fallback(self.width, self.height);
        }
        drm::ConnectorInfo {
            connected: true,
            modes,
            width_mm,
            height_mm,
            edid: self.edid.clone(),
        }
    }
}

fn mode_supported(mode: &Mode) -> bool {
    // The host presents a progressive RGB rectangle, without interlace,
    // doublescan, pixel repetition or stereoscopic scanout.
    const UNSUPPORTED: u32 = (1 << 4) | (1 << 5) | (3 << 12) | (0x1f << 14);
    mode.hdisplay <= 8192 && mode.vdisplay <= 8192 && mode.flags & UNSUPPORTED == 0
}

pub(super) fn pipes(outputs: &[Output], has_edid: bool) -> Vec<PipeConfig> {
    outputs
        .iter()
        .map(|output| PipeConfig {
            connector_type: ConnectorType::Virtual,
            has_edid,
            display: output.connector(),
            formats: FORMATS.to_vec(),
            cursor: Some((CURSOR_SIZE, CURSOR_SIZE)),
        })
        .collect()
}

fn resource_of(fb: &Framebuffer) -> Result<Arc<super::Resource>, VfsError> {
    fb.object
        .backing::<ResourceObject>()
        .map(|r| r.0.clone())
        .ok_or(VfsError::InvalidArgument)
}

impl Gpu {
    /// Transfer `clips` (framebuffer pixels) of a guest-backed resource to
    /// the host and flush their union (Linux `virtio_gpu_primary_plane_update`).
    /// Host-only blobs (`VIRTGPU_BLOB_MEM_HOST3D = 2`) have no guest pages to
    /// transfer via `TRANSFER_TO_HOST_2D`, but still need `RESOURCE_FLUSH` so
    /// the host presents updated scanout damage.
    fn transfer_clips(
        &self,
        fb: &Framebuffer,
        resource: &super::Resource,
        clips: &[Rect],
    ) -> Result<Option<Rect>, VfsError> {
        let bounds = Rect::new(0, 0, fb.width, fb.height);
        let clips: Vec<Rect> = clips.iter().filter_map(|c| c.intersect(&bounds)).collect();
        let Some(union) = clips.iter().copied().reduce(|a, b| a.union(&b)) else {
            return Ok(None);
        };
        // Only dumb/2D guest-memory buffers need TRANSFER_TO_HOST_2D on scanout
        // (Linux virtio_gpu_primary_plane_update checks `if (bo->dumb)`).
        // 3D VirGL and host3d blob resources already hold rendered pixels on
        // the host GPU and only need SET_SCANOUT + RESOURCE_FLUSH.
        if !resource.dumb || resource.pages.is_empty() {
            return Ok(Some(union));
        }
        let transfers: &[Rect] = if clips.len() > 32 {
            core::slice::from_ref(&union)
        } else {
            &clips
        };
        let mut pending = Vec::with_capacity(transfers.len());
        for clip in transfers {
            let offset = (fb.offset as u64)
                .checked_add(
                    (clip.y1 as u64)
                        .checked_mul(fb.pitch as u64)
                        .ok_or(VfsError::InvalidArgument)?,
                )
                .and_then(|value| value.checked_add(clip.x1 as u64 * 4))
                .ok_or(VfsError::InvalidArgument)?;
            let words = [
                clip.x1 as u32,
                clip.y1 as u32,
                (clip.x2 - clip.x1) as u32,
                (clip.y2 - clip.y1) as u32,
                offset as u32,
                (offset >> 32) as u32,
                resource.id,
                0,
            ];
            match self.submit_call(0x105, 0, &words, 24) {
                Ok(request) => pending.push(request),
                Err(VfsError::WouldBlock) if !pending.is_empty() => {
                    for request in pending.drain(..) {
                        self.transport.wait(&request)?;
                    }
                    pending.push(self.submit_call(0x105, 0, &words, 24)?);
                }
                Err(error) => {
                    for request in pending {
                        let _ = self.transport.wait(&request);
                    }
                    return Err(error);
                }
            }
        }
        for request in pending {
            self.transport.wait(&request)?;
        }
        Ok(Some(union))
    }

    pub(super) fn resource_flush(&self, resource_id: u32, rect: Rect) -> Result<(), VfsError> {
        self.call(
            0x104,
            0,
            &[
                rect.x1 as u32,
                rect.y1 as u32,
                (rect.x2 - rect.x1) as u32,
                (rect.y2 - rect.y1) as u32,
                resource_id,
                0,
            ],
            24,
        )?;
        Ok(())
    }

    fn flush(
        &self,
        fb: &Framebuffer,
        resource: &super::Resource,
        clips: &[Rect],
    ) -> Result<(), VfsError> {
        if let Some(union) = self.transfer_clips(fb, resource, clips)? {
            self.resource_flush(resource.id, union)?;
        }
        Ok(())
    }

    fn disable_scanout(&self, pipe: usize) -> Result<(), VfsError> {
        if pipe == 0 {
            *self.overlay.lock() = Default::default();
        }
        self.scanouts.lock()[pipe] = None;
        self.call(0x103, 0, &[0, 0, 0, 0, pipe as u32, 0], 24)
            .map(|_| ())
    }

    fn take_display(&self) {
        self.display_owned.store(true, Ordering::Release);
        self.console_visible.store(false, Ordering::Release);
    }
}

impl drm::Driver for Gpu {
    fn check(
        &self,
        _pipe: usize,
        mode: Option<&Mode>,
        _update: &PlaneUpdate,
    ) -> Result<(), VfsError> {
        if mode.is_some_and(|m| !mode_supported(m)) {
            return Err(VfsError::InvalidArgument);
        }
        Ok(())
    }

    fn set_mode(&self, pipe: usize, mode: Option<&Mode>) -> Result<(), VfsError> {
        match mode {
            // The scanout is programmed with its framebuffer in update_plane.
            Some(_) => {
                self.take_display();
                Ok(())
            }
            None => self.disable_scanout(pipe),
        }
    }

    fn update_plane(&self, pipe: usize, update: &PlaneUpdate) -> Result<(), VfsError> {
        let Some(fb) = update.framebuffer else {
            return self.disable_scanout(pipe);
        };
        let resource = resource_of(fb)?;
        // Implicit sync: present only what the GPU finished rendering.
        let pending = resource.pending.lock().clone();
        for fence in pending {
            fence.wait()?;
        }
        self.take_display();
        let source = update.source;
        if pipe == 0 {
            let mut overlay = self.overlay.lock();
            if overlay.update(&resource, source, update.damage)? {
                // Active scanout is the private composite, not this client BO.
                self.scanouts.lock()[0] = None;
                return Ok(());
            }
        }
        let scanout = Scanout {
            resource: resource.id,
            source,
            pitch: fb.pitch,
            offset: fb.offset,
            format: fb.format,
        };
        if self.scanouts.lock()[pipe] == Some(scanout) {
            return self.flush(fb, &resource, update.damage);
        }
        // New image or position: upload guest backing if any, bind scanout
        // (SET_SCANOUT or SET_SCANOUT_BLOB), then flush once to present.
        let _ = self.transfer_clips(fb, &resource, &[Rect::new(0, 0, fb.width, fb.height)])?;
        let (x, y) = (source.x1 as u32, source.y1 as u32);
        let (w, h) = (
            (source.x2 - source.x1) as u32,
            (source.y2 - source.y1) as u32,
        );
        if resource.blob_mem != 0 {
            let format = if fb.format == fourcc::XRGB8888 { 2 } else { 1 };
            let words = [
                x,
                y,
                w,
                h,
                pipe as u32,
                resource.id,
                fb.width,
                fb.height,
                format,
                0,
                fb.pitch,
                0,
                0,
                0,
                fb.offset,
                0,
                0,
                0,
            ];
            self.call(0x10d, 0, &words, 24)?;
        } else {
            self.call(0x103, 0, &[x, y, w, h, pipe as u32, resource.id], 24)?;
        }
        self.resource_flush(resource.id, source)?;
        self.scanouts.lock()[pipe] = Some(scanout);
        Ok(())
    }

    fn update_cursor(&self, pipe: usize, update: &CursorUpdate) -> Result<(), VfsError> {
        let (x, y) = (update.x as u32, update.y as u32);
        let image = update.framebuffer.map_or(0, |fb| fb.id);
        let current = self.cursors.lock()[pipe];
        if image != 0 && current.image == image {
            // Same image: MOVE_CURSOR only. Like Linux, resend the resource
            // and hotspot: QEMU's dpy_mouse_set() takes visibility from
            // resource_id, so a zero here hides the pointer on every move.
            let cmd = command(
                0x0301,
                0,
                &[
                    pipe as u32,
                    x,
                    y,
                    0,
                    current.resource,
                    current.hot_x,
                    current.hot_y,
                    0,
                ],
            );
            let request = self.transport.submit(true, &cmd, 24, Vec::new())?;
            self.transport.wait(&request)?;
            return Ok(());
        }
        let resource_id = match update.framebuffer {
            Some(fb) => {
                let resource = resource_of(fb)?;
                if resource.width != CURSOR_SIZE || resource.height != CURSOR_SIZE {
                    return Err(VfsError::InvalidArgument);
                }
                self.call(
                    0x105,
                    0,
                    &[0, 0, CURSOR_SIZE, CURSOR_SIZE, 0, 0, resource.id, 0],
                    24,
                )?;
                resource.id
            }
            None => 0,
        };
        let cmd = command(
            0x0300,
            0,
            &[
                pipe as u32,
                x,
                y,
                0,
                resource_id,
                update.hot_x as u32,
                update.hot_y as u32,
                0,
            ],
        );
        let request = self.transport.submit(true, &cmd, 24, Vec::new())?;
        self.transport.wait(&request)?;
        self.cursors.lock()[pipe] = Cursor {
            image,
            resource: resource_id,
            hot_x: update.hot_x as u32,
            hot_y: update.hot_y as u32,
        };
        Ok(())
    }

    fn lastclose(&self) {
        *self.overlay.lock() = Default::default();
        // Give the scanout back to the text console: the service thread
        // re-points it on its next tick.
        for scanout in self.scanouts.lock().iter_mut() {
            *scanout = None;
        }
        for cursor in self.cursors.lock().iter_mut() {
            *cursor = Cursor::default();
        }
        self.display_owned.store(false, Ordering::Release);
        self.console_visible.store(false, Ordering::Release);
        drm::syncobj::fence_event();
    }

    fn create_dumb(
        &self,
        width: u32,
        height: u32,
        bpp: u32,
    ) -> Result<(Arc<dyn GemBacking>, u32), VfsError> {
        if bpp != 32 {
            return Err(VfsError::InvalidArgument);
        }
        let gpu = super::device().ok_or(VfsError::NoDevice)?;
        let resource = gpu.create_2d(width, height)?;
        let pitch = resource.stride;
        Ok((Arc::new(ResourceObject(resource)), pitch))
    }

    fn check_framebuffer(&self, fb: &Framebuffer) -> Result<(), VfsError> {
        let resource = resource_of(fb)?;
        if fb.format == fourcc::ARGB8888 && fb.width <= CURSOR_SIZE && fb.height <= CURSOR_SIZE {
            return Ok(()); // possible cursor image
        }
        if !FORMATS.contains(&fb.format) {
            return Err(VfsError::InvalidArgument);
        }
        // A guest-backed 2D resource is transferred as a whole: the
        // framebuffer must describe exactly its layout.
        if resource.blob_mem == 0
            && (resource.width != fb.width || fb.pitch != resource.stride || fb.offset != 0)
        {
            return Err(VfsError::InvalidArgument);
        }
        Ok(())
    }

    fn ioctl_descriptor(&self, nr: u8) -> Option<(usize, u32)> {
        super::ioctl_descriptor(nr)
    }

    fn open(&self, file: &Arc<File>) -> Result<Option<Arc<dyn DriverFile>>, VfsError> {
        let gpu = super::device().ok_or(VfsError::NoDevice)?;
        let private: Arc<VirtFile> = gpu.open_file(file);
        Ok(Some(private))
    }

    fn kick(&self) {
        self.transport.poll();
    }
}
