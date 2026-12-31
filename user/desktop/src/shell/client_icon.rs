//! Resolve a managed client's icon at map/property-change time, not during paint.

use crate::desktop_entries::{self, SYSTEM_APPLICATIONS_DIR};
use crate::draw::{Canvas, Sprite};
use crate::icons::{self, Icon};
use crate::x11::X;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use x11rb::connection::Connection;
use x11rb::properties::{WmClass, WmHints};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, ImageFormat, ImageOrder};

const SIZE: u32 = 48;
const MAX_SIDE: u32 = 1024;
const MAX_WORDS: u32 = 1024 * 1024 + 2;

pub(super) fn load(x: &X, window: u32) -> Option<Sprite> {
    let sprite = net_icon(x, window)
        .or_else(|| hints_icon(x, window))
        .or_else(|| class_icon(x, window))?;
    // Don't retain a megapixel image per window in the shell.
    Some(fit_icon(sprite))
}

fn fit_icon(sprite: Sprite) -> Sprite {
    if sprite.width.max(sprite.height) > SIZE {
        let side = sprite.width.max(sprite.height);
        sprite.scale_bilinear(
            (sprite.width * SIZE / side).max(1),
            (sprite.height * SIZE / side).max(1),
        )
    } else {
        sprite
    }
}

fn net_icon(x: &X, window: u32) -> Option<Sprite> {
    let atom = x
        .conn
        .intern_atom(true, b"_NET_WM_ICON")
        .ok()?
        .reply()
        .ok()?
        .atom;
    if atom == 0 {
        return None;
    }
    let reply = x
        .conn
        .get_property(false, window, atom, AtomEnum::CARDINAL, 0, MAX_WORDS)
        .ok()?
        .reply()
        .ok()?;
    if reply.type_ != u32::from(AtomEnum::CARDINAL) {
        return None;
    }
    parse_icon(&reply.value32()?.collect::<Vec<_>>())
}

fn parse_icon(mut words: &[u32]) -> Option<Sprite> {
    let mut best: Option<((bool, u32), u32, u32, &[u32])> = None;
    // The property may end partway through a record at the GetProperty limit.
    while let [w, h, rest @ ..] = words {
        let (w, h) = (*w, *h);
        let Some(count) = w.checked_mul(h) else { break };
        let Some(pixels) = rest.get(..count as usize) else {
            break;
        };
        words = &rest[pixels.len()..];
        if count == 0 || w.max(h) > MAX_SIDE {
            continue;
        }
        let rank = (w.min(h) < SIZE, w.abs_diff(SIZE) + h.abs_diff(SIZE));
        if best.as_ref().is_none_or(|&(prev, ..)| rank < prev)
            && pixels.iter().any(|p| p >> 24 != 0)
        {
            best = Some((rank, w, h, pixels));
        }
    }
    let (_, width, height, pixels) = best?;
    // EWMH is straight ARGB; Canvas composites premultiplied ARGB.
    let pixels = pixels
        .iter()
        .map(|&p| {
            let a = p >> 24;
            let channel = |shift: u32| (((p >> shift) & 255) * a + 127) / 255;
            (a << 24) | (channel(16) << 16) | (channel(8) << 8) | channel(0)
        })
        .collect();
    Some(Sprite {
        width,
        height,
        pixels,
    })
}

fn hints_icon(x: &X, window: u32) -> Option<Sprite> {
    let hints = WmHints::get(&x.conn, window).ok()?.reply().ok()??;
    let id = hints.icon_pixmap?;
    let geom = x.conn.get_geometry(id).ok()?.reply().ok()?;
    let (w, h) = (geom.width, geom.height);
    if w == 0 || h == 0 || u32::from(w.max(h)) > MAX_SIDE {
        return None;
    }
    let mut pixels = pixmap(x, id, w, h, geom.depth)?;
    if geom.depth == 1 {
        for p in &mut pixels {
            *p = if *p == 0 { 0xffffffff } else { 0xff000000 };
        }
    }
    if let Some(mask) = hints.icon_mask.and_then(|id| pixmap(x, id, w, h, 1)) {
        for (p, bit) in pixels.iter_mut().zip(mask) {
            if bit == 0 {
                *p = 0;
            }
        }
    }
    pixels.iter().any(|&p| p != 0).then_some(Sprite {
        width: w.into(),
        height: h.into(),
        pixels,
    })
}

fn pixmap(x: &X, id: u32, w: u16, h: u16, depth: u8) -> Option<Vec<u32>> {
    let setup = x.conn.setup();
    let fmt = setup.pixmap_formats.iter().find(|fmt| fmt.depth == depth)?;
    let bpp = usize::from(fmt.bits_per_pixel);
    if !matches!((depth, bpp), (1, 1) | (24, 24 | 32) | (32, 32)) {
        return None;
    }
    let image = x
        .conn
        .get_image(ImageFormat::Z_PIXMAP, id, 0, 0, w, h, u32::MAX)
        .ok()?
        .reply()
        .ok()?;
    // A window is also a drawable but isn't a valid icon pixmap.
    if image.visual != 0 || image.depth != depth {
        return None;
    }
    let pad = usize::from(fmt.scanline_pad);
    if !matches!(pad, 8 | 16 | 32) {
        return None;
    }
    let width = usize::from(w);
    let stride = (width * bpp).div_ceil(pad) * (pad / 8);
    let rows = image
        .data
        .get(..stride * usize::from(h))?
        .chunks_exact(stride);
    let mut pixels = Vec::with_capacity(width * usize::from(h));
    for row in rows {
        if depth == 1 {
            let lsb = setup.bitmap_format_bit_order == ImageOrder::LSB_FIRST;
            pixels.extend((0..width).map(|i| bitmap_bit(row, i, lsb)));
        } else {
            for bytes in row.chunks_exact(bpp / 8).take(width) {
                let rgb = if setup.image_byte_order == ImageOrder::LSB_FIRST {
                    [bytes[2], bytes[1], bytes[0]]
                } else {
                    let i = bytes.len() - 3;
                    [bytes[i], bytes[i + 1], bytes[i + 2]]
                };
                // ICCCM transparency is supplied by the separate bitmap mask.
                pixels.push(u32::from_be_bytes([255, rgb[0], rgb[1], rgb[2]]));
            }
        }
    }
    Some(pixels)
}

fn bitmap_bit(row: &[u8], i: usize, lsb: bool) -> u32 {
    let shift = if lsb { i % 8 } else { 7 - i % 8 };
    u32::from((row[i / 8] >> shift) & 1)
}

fn class_icon(x: &X, window: u32) -> Option<Sprite> {
    let reply = x
        .conn
        .get_property(false, window, x.atoms.wm_class, AtomEnum::STRING, 0, 256)
        .ok()?
        .reply()
        .ok()?;
    if reply.bytes_after != 0 {
        return None;
    }
    let class = WmClass::from_reply(reply).ok()??;
    let names: Vec<_> = [class.class(), class.instance()]
        .into_iter()
        .filter_map(|s| std::str::from_utf8(s).ok())
        .filter(|s| !s.is_empty() && s.len() <= 255 && !s.contains('\0'))
        .collect();
    if names.is_empty() {
        return None;
    }
    let root = std::env::var("SPUI_SYSROOT").unwrap_or_default();
    let system = |path: &str| PathBuf::from(format!("{}{path}", root.trim().trim_end_matches('/')));
    let home = std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let dirs = [
        home.as_ref().map(|h| h.join(".local/share")),
        Some(system("/usr/share")),
    ];
    let lookup = |name: &str| dirs.iter().flatten().find_map(|dir| named_icon(dir, name));
    let applications = [
        home.as_ref().map(|h| h.join(".local/share/applications")),
        Some(system(SYSTEM_APPLICATIONS_DIR)),
    ];
    // Keep only one candidate per match kind, with user entries first.
    let mut candidates = std::collections::BTreeMap::new();
    for dir in applications.into_iter().flatten() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten().take(4096) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(bytes) = read_file(&path, 128 * 1024) else {
                continue;
            };
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            if let Some((rank, key)) = desktop_icon(stem, text, &names) {
                let builtin = desktop_entries::parse_desktop_entry(stem, text, false)
                    .map(|app| app.icon)
                    .filter(|icon| *icon != Icon::Applications);
                candidates
                    .entry(rank)
                    .or_insert_with(|| (key.to_owned(), builtin));
            }
        }
    }
    for (key, builtin) in candidates.into_values() {
        if let Some(sprite) = desktop_asset(&key) {
            return Some(sprite);
        }
        if let Some(icon) = builtin.or_else(|| Icon::from_prop_name(&key)) {
            let mut canvas = Canvas::new(SIZE as usize, SIZE as usize, 0);
            canvas.set_argb(true);
            icons::draw(&mut canvas, icon, 0, 0, SIZE, None);
            return Some(canvas.into_sprite());
        }
    }
    names
        .into_iter()
        .find_map(|name| lookup(name).or_else(|| lookup(&name.to_ascii_lowercase())))
}

// ResolvedApp intentionally loses StartupWMClass and non-SPUI Icon names.
fn desktop_icon<'a>(stem: &str, text: &'a str, names: &[&str]) -> Option<(usize, &'a str)> {
    let mut main = false;
    let (mut startup, mut id, mut icon, mut kind) = ("", "", "", "");
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            main = line == "[Desktop Entry]";
        } else if main && let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            match k.trim() {
                "Type" => kind = v,
                "Hidden" if v.eq_ignore_ascii_case("true") || v == "1" => return None,
                "StartupWMClass" => startup = v,
                "X-SpaceOS-AppId" => id = v,
                "Icon" => icon = v,
                _ => {}
            }
        }
    }
    if kind != "Application" || icon.is_empty() || icon.len() > 4096 {
        return None;
    }
    let rank = [startup, stem, id, stem.rsplit('.').next()?]
        .into_iter()
        .enumerate()
        .find_map(|(i, value)| {
            names
                .iter()
                .position(|name| value.eq_ignore_ascii_case(name))
                .map(|j| 2 * i + j)
        })?;
    Some((rank, icon))
}

pub(crate) fn desktop_asset(key: &str) -> Option<Sprite> {
    let root = std::env::var("SPUI_SYSROOT").unwrap_or_default();
    let root = root.trim().trim_end_matches('/');
    if key.starts_with('/') {
        return asset(&PathBuf::from(format!("{root}{key}"))).map(fit_icon);
    }
    if key.is_empty() {
        return None;
    }
    let home = std::env::var_os("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    home.and_then(|dir| named_icon(&dir, key))
        .or_else(|| named_icon(&PathBuf::from(format!("{root}/usr/share")), key))
        .map(fit_icon)
}

fn named_icon(dir: &Path, name: &str) -> Option<Sprite> {
    // WM_CLASS is client-controlled, never interpret it as a path.
    if name.contains('/') || name.starts_with('.') {
        return None;
    }
    let name = name
        .strip_suffix(".svg")
        .or_else(|| name.strip_suffix(".png"))
        .unwrap_or(name);
    for sub in [
        "48x48", "scalable", "64x64", "32x32", "128x128", "256x256", "24x24", "16x16", "512x512",
    ] {
        let base = dir.join("icons/hicolor").join(sub).join("apps");
        for ext in ["png", "svg"] {
            if let Some(sprite) = asset(&base.join(format!("{name}.{ext}"))) {
                return Some(sprite);
            }
        }
    }
    ["pixmaps", "spui/icons/breeze"]
        .into_iter()
        .find_map(|sub| {
            ["svg", "png"]
                .into_iter()
                .find_map(|ext| asset(&dir.join(sub).join(format!("{name}.{ext}"))))
        })
}

fn read_file(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

fn asset(path: &Path) -> Option<Sprite> {
    let bytes = read_file(path, 4 * 1024 * 1024)?;
    match path.extension()?.to_str()? {
        "svg" => icons::decode_svg_str(std::str::from_utf8(&bytes).ok()?, Some((SIZE, SIZE))),
        "png" => {
            // Check IHDR before the decoder allocates its output buffer.
            for dim in bytes.get(16..24)?.chunks_exact(4) {
                if !(1..=MAX_SIDE).contains(&u32::from_be_bytes(dim.try_into().ok()?)) {
                    return None;
                }
            }
            icons::decode_png_bytes(&bytes)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_installed_hicolor_application_icon() {
        let root = std::env::temp_dir().join(format!("spui-icon-assets-{}", std::process::id()));
        let dir = root.join("icons/hicolor/scalable/apps");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("example-app.svg"), r#"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="48"><rect width="48" height="48" fill="red"/></svg>"#).unwrap();
        let icon = named_icon(&root, "example-app").unwrap();
        assert_eq!(icon.pixels[24 * icon.width as usize + 24], 0xffff0000);
        assert!(named_icon(&root, "../example-app").is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn selects_complete_visible_icon_and_premultiplies() {
        let icon = parse_icon(&[
            1, 1, 0xff000000, 2, 1, 0x80ff8001, 0x00ffffff, 2, 2, 0, 0, 0, 0, 48, 48, 1,
        ])
        .unwrap();
        assert_eq!((icon.width, icon.height), (2, 1));
        assert_eq!(icon.pixels, [0x80804001, 0]);
    }

    #[test]
    fn rejects_invalid_dimensions_and_short_records() {
        for invalid in [
            &[][..],
            &[1],
            &[0, 1],
            &[1, 0],
            &[u32::MAX, 2],
            &[100, 100, 0xffffffff],
        ] {
            assert!(parse_icon(invalid).is_none());
        }
        let mut large = vec![MAX_SIDE + 1, 1];
        large.resize(MAX_SIDE as usize + 3, u32::MAX);
        assert!(parse_icon(&large).is_none());
    }

    #[test]
    fn reads_bitmap_in_server_bit_order() {
        let row = [1, 128, 0, 0];
        assert_eq!(bitmap_bit(&row, 0, true), 1);
        assert_eq!(bitmap_bit(&row, 0, false), 0);
        assert_eq!(bitmap_bit(&row, 8, false), 1);
    }

    #[test]
    fn startup_class_beats_filename_and_ignores_action_icons() {
        let entry = "[Desktop Entry]\nType=Application\nStartupWMClass=Test\nIcon=main\n[Desktop Action Open]\nIcon=action";
        assert_eq!(
            desktop_icon("org.example.Other", entry, &["test"]),
            Some((0, "main"))
        );
        assert_eq!(desktop_icon("Other", entry, &["other"]), Some((2, "main")));
        assert_eq!(desktop_icon("Other", entry, &["missing"]), None);
    }
}
