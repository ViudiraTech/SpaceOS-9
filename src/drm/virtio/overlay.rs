/*
 *       src/drm/virtio/overlay.rs
 *       Kernel console plane for the primary VirtIO display
 *       2026/12/19 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 */

//! VirtIO has no separate overlay plane. Keep a private scanout while the
//! console panel is visible: a guest shadow for dumb buffers, or a pair of
//! GPU copies in a private VirGL context. Never paint into a client's BO.

use super::{Gpu, Resource, Retirement, VirtState};
use crate::{drm::Rect, tty, vfs::VfsError};
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};

#[derive(Default)]
pub(super) struct Overlay {
    front: Option<(Weak<Resource>, Rect)>,
    target: Option<Arc<Resource>>,
    context: Option<Context>,
    version: Option<u64>,
}

struct Context {
    gpu: Weak<Gpu>,
    state: VirtState,
    panel: Arc<Resource>,
    attached: Vec<Weak<Resource>>,
}

impl Drop for Context {
    fn drop(&mut self) {
        if let Some(gpu) = self.gpu.upgrade() {
            gpu.retired.lock().push(Retirement {
                id: self.state.context,
                pages: Vec::new(),
                host: None,
                context: true,
            });
            crate::drm::syncobj::fence_event();
        }
    }
}

impl Resource {
    /// Copy a row across independently allocated DMA pages. Scanout and
    /// source offsets are identical; both ranges are checked page by page.
    fn copy_row(
        &self,
        source: &Resource,
        mut offset: usize,
        mut bytes: usize,
    ) -> Result<(), VfsError> {
        while bytes != 0 {
            let index = offset / 4096;
            let pos = offset % 4096;
            let count = bytes.min(4096 - pos);
            let from = source.pages.get(index).ok_or(VfsError::InvalidArgument)?;
            let to = self.pages.get(index).ok_or(VfsError::InvalidArgument)?;
            // SAFETY: separate page-sized DMA allocations kept alive by both
            // resources. Only the kernel maps the destination for writing.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    from.pointer().add(pos),
                    to.pointer().add(pos),
                    count,
                );
            }
            offset += count;
            bytes -= count;
        }
        Ok(())
    }

    fn paint(&self, x: u32, y: u32, panel: &tty::PanelImage) -> Result<(), VfsError> {
        for (row, line) in panel.pixels.chunks_exact(panel.width).enumerate() {
            let mut offset = (y as usize + row) * self.stride as usize + x as usize * 4;
            // SAFETY: packed native-endian BGRA words, observed only as bytes.
            let mut bytes = unsafe {
                core::slice::from_raw_parts(
                    line.as_ptr().cast::<u8>(),
                    core::mem::size_of_val(line),
                )
            };
            while !bytes.is_empty() {
                let count = bytes.len().min(4096 - offset % 4096);
                self.pages
                    .get(offset / 4096)
                    .ok_or(VfsError::InvalidArgument)?
                    .write(offset % 4096, &bytes[..count])?;
                offset += count;
                bytes = &bytes[count..];
            }
        }
        Ok(())
    }
}

impl Context {
    fn copy(
        &mut self,
        gpu: &Arc<Gpu>,
        src: &Arc<Resource>,
        dst: &Resource,
        area: Rect,
        rect: Rect,
        upload: Option<&tty::PanelImage>,
    ) -> Result<(), VfsError> {
        let ctx = self.state.context;
        self.attached.retain(|weak| weak.strong_count() != 0);
        if !self.attached.iter().any(|s| s.as_ptr() == Arc::as_ptr(src)) {
            if self.attached.len() == 3
                && let Some(old) = self.attached.remove(0).upgrade()
            {
                gpu.call(0x203, ctx, &[old.id, 0], 24)?;
            }
            gpu.call(0x202, ctx, &[src.id, 0], 24)?;
            self.attached.push(Arc::downgrade(src));
        }
        let (w, h) = (self.panel.width, self.panel.height);
        if let Some(image) = upload {
            self.panel.paint(0, 0, image)?;
            gpu.call(
                0x205,
                ctx,
                &[0, 0, 0, w, h, 1, 0, 0, self.panel.id, 0, w * 4, 0],
                24,
            )?;
        }
        // VIRGL_CCMD_RESOURCE_COPY_REGION: dst level and origin, src level
        // and box. Both copies are ordered by a single submission fence.
        let copy = 17u32 | (13 << 16);
        let (ax, ay) = (area.x1 as u32, area.y1 as u32);
        let commands = [
            copy,
            dst.id,
            0,
            ax,
            ay,
            0,
            src.id,
            0,
            ax,
            ay,
            0,
            (area.x2 - area.x1) as u32,
            (area.y2 - area.y1) as u32,
            1,
            copy,
            dst.id,
            0,
            rect.x1 as u32,
            rect.y1 as u32,
            0,
            self.panel.id,
            0,
            0,
            0,
            0,
            w,
            h,
            1,
        ];
        let bytes = commands.iter().flat_map(|v| v.to_le_bytes()).collect();
        gpu.submit_bytes(&mut self.state, bytes, None, Vec::new())?
            .wait()?;
        Ok(())
    }
}

impl Overlay {
    pub(super) fn update(
        &mut self,
        src: &Arc<Resource>,
        source: Rect,
        damage: &[Rect],
    ) -> Result<bool, VfsError> {
        let mode_changed = self.front.as_ref().is_none_or(|(_, rect)| *rect != source);
        let same = self
            .front
            .as_ref()
            .is_some_and(|(old, rect)| old.as_ptr() == Arc::as_ptr(src) && *rect == source);
        self.front = Some((Arc::downgrade(src), source));
        if src.blob_mem != 0
            || !tty::vt::graphics_active()
            || !tty::log_overlay()
            || (!src.dumb && !matches!(src.format, 1 | 2))
        {
            self.target = None;
            self.context = None;
            self.version = None;
            return Ok(false);
        }
        let (w, h) = (
            (source.x2 - source.x1) as u32,
            (source.y2 - source.y1) as u32,
        );
        let Some(image) = tty::panel_image(w as usize, h as usize) else {
            return Ok(false);
        };
        let (x, y) = (source.x1 + image.x as i32, source.y1 + image.y as i32);
        let (pw, ph) = (image.width as u32, image.height as u32);
        let rect = Rect::new(x, y, pw, ph);
        let gpu = src.gpu.upgrade().ok_or(VfsError::NoDevice)?;
        let rebuild =
            self.target.as_ref().is_none_or(|r| {
                r.dumb != src.dumb || r.width != src.width || r.height != src.height
            }) || self
                .context
                .as_ref()
                .is_some_and(|c| c.panel.width != pw || c.panel.height != ph);
        if rebuild {
            self.version = None;
            self.context = None;
            self.target = None;
            if src.dumb {
                self.target = Some(gpu.create_2d(src.width, src.height)?);
            } else {
                let mut state = VirtState::new();
                gpu.ensure_context(&mut state)?;
                let ctx = state.context;
                let create = |width: u32, height: u32| {
                    gpu.texture(
                        ctx,
                        [2, 1, (1 << 18) | 10, width, height, 1, 1, 0, 0, 0],
                        u64::from(width) * u64::from(height) * 4,
                        width * 4,
                    )
                };
                let panel = match create(pw, ph) {
                    Ok(panel) => panel,
                    Err(e) => {
                        let _ = gpu.call(0x201, ctx, &[], 24);
                        return Err(e);
                    }
                };
                self.context = Some(Context {
                    gpu: Arc::downgrade(&gpu),
                    state,
                    panel,
                    attached: Vec::new(),
                });
                self.target = Some(create(src.width, src.height)?);
            }
        }
        let target = self.target.as_ref().ok_or(VfsError::NoMemory)?;
        let changed = self.version != Some(image.generation);
        let mut area = if same && !rebuild {
            damage
                .iter()
                .filter_map(|d| d.intersect(&source))
                .reduce(|a, b| a.union(&b))
                .unwrap_or(rect)
        } else {
            source
        };
        if changed {
            area = area.union(&rect);
        }
        if let Some(context) = &mut self.context {
            context.copy(&gpu, src, target, area, rect, changed.then_some(&image))?;
        } else {
            let pitch = target.stride as usize;
            let offset = area.y1 as usize * pitch + area.x1 as usize * 4;
            for row in area.y1..area.y2 {
                target.copy_row(
                    src,
                    row as usize * pitch + area.x1 as usize * 4,
                    (area.x2 - area.x1) as usize * 4,
                )?;
            }
            if area.intersect(&rect).is_some() {
                target.paint(x as u32, y as u32, &image)?;
            }
            gpu.call(
                0x105,
                0,
                &[
                    area.x1 as u32,
                    area.y1 as u32,
                    (area.x2 - area.x1) as u32,
                    (area.y2 - area.y1) as u32,
                    offset as u32,
                    0,
                    target.id,
                    0,
                ],
                24,
            )?;
        }
        if rebuild || mode_changed || self.version.is_none() {
            gpu.call(
                0x103,
                0,
                &[source.x1 as u32, source.y1 as u32, w, h, 0, target.id],
                24,
            )?;
        }
        gpu.resource_flush(target.id, area)?;
        self.version = Some(image.generation);
        Ok(true)
    }
}

impl Gpu {
    /// A static desktop may never flip. Refresh the panel independently and
    /// reveal the untouched client scanout immediately on a sysfs toggle.
    pub(super) fn refresh_overlay(&self) {
        if !tty::vt::graphics_active() {
            return;
        }
        let mut overlay = self.overlay.lock();
        let version = tty::panel_version();
        if overlay.version == version {
            return;
        }
        let Some((src, rect)) = overlay
            .front
            .as_ref()
            .and_then(|(s, r)| Some((s.upgrade()?, *r)))
        else {
            return;
        };
        if version.is_none() {
            let w = (rect.x2 - rect.x1) as u32;
            let h = (rect.y2 - rect.y1) as u32;
            if src.dumb
                && self
                    .call(
                        0x105,
                        0,
                        &[0, 0, src.width, src.height, 0, 0, src.id, 0],
                        24,
                    )
                    .is_err()
            {
                return;
            }
            if self
                .call(
                    0x103,
                    0,
                    &[rect.x1 as u32, rect.y1 as u32, w, h, 0, src.id],
                    24,
                )
                .is_ok()
            {
                let _ = self.resource_flush(src.id, rect);
                overlay.target = None;
                overlay.context = None;
                overlay.version = None;
            }
        } else if overlay.update(&src, rect, &[]).unwrap_or(false) {
            self.scanouts.lock()[0] = None;
        }
    }
}
