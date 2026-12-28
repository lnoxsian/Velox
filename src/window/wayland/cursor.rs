use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use wayland_client::protocol::{wl_compositor, wl_pointer, wl_shm, wl_surface};
use wayland_client::{Proxy, QueueHandle};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;

use super::WaylandState;
use super::shm::WaylandShmBuffer;
use crate::window::event::CursorIcon;

/// Maps Velox's `CursorIcon` to the native Wayland `wp_cursor_shape_device_v1::Shape`.
#[inline]
pub fn cursor_icon_to_shape(icon: CursorIcon) -> Shape {
    match icon {
        CursorIcon::Default => Shape::Default,
        CursorIcon::Text => Shape::Text,
        CursorIcon::Pointer => Shape::Pointer,
        CursorIcon::ColResize => Shape::ColResize,
        CursorIcon::RowResize => Shape::RowResize,
        CursorIcon::NwResize => Shape::NwResize,
        CursorIcon::NeResize => Shape::NeResize,
        CursorIcon::SwResize => Shape::SwResize,
        CursorIcon::SeResize => Shape::SeResize,
    }
}

pub struct LoadedCursor {
    pub buffer: WaylandShmBuffer,
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
}

pub struct WaylandCursorManager {
    pub cursor_surface: wl_surface::WlSurface,
    pub shm: wl_shm::WlShm,
    pub qh: QueueHandle<WaylandState>,
    pub theme_and_size: Option<(String, u32)>,
    pub cursors: HashMap<CursorIcon, LoadedCursor>,
    pub active_icon: CursorIcon,
}

impl WaylandCursorManager {
    pub fn new(
        compositor: &wl_compositor::WlCompositor,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<WaylandState>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let cursor_surface = compositor.create_surface(qh, ());
        Ok(Self {
            cursor_surface,
            shm: shm.clone(),
            qh: qh.clone(),
            theme_and_size: None,
            cursors: HashMap::new(),
            active_icon: CursorIcon::Default,
        })
    }

    fn ensure_cursor(&mut self, icon: CursorIcon) {
        if self.cursors.contains_key(&icon) {
            return;
        }
        let (theme_name, target_size) = self
            .theme_and_size
            .get_or_insert_with(detect_cursor_theme_and_size)
            .clone();

        let aliases: &[&str] = match icon {
            CursorIcon::Default => &["left_ptr", "default", "arrow", "top_left_arrow"],
            CursorIcon::Text => &["xterm", "text", "ibeam"],
            CursorIcon::Pointer => &["pointer", "pointing_hand", "hand2", "hand1"],
            CursorIcon::ColResize => &[
                "col-resize",
                "sb_h_double_arrow",
                "ew-resize",
                "h_double_arrow",
                "split_h",
            ],
            CursorIcon::RowResize => &[
                "row-resize",
                "sb_v_double_arrow",
                "ns-resize",
                "v_double_arrow",
                "split_v",
            ],
            CursorIcon::NwResize => &["nw-resize", "top_left_corner", "nwse-resize"],
            CursorIcon::NeResize => &["ne-resize", "top_right_corner", "nesw-resize"],
            CursorIcon::SwResize => &["sw-resize", "bottom_left_corner", "nesw-resize"],
            CursorIcon::SeResize => &["se-resize", "bottom_right_corner", "nwse-resize"],
        };

        let loaded = load_cursor_image(&theme_name, aliases, target_size)
            .unwrap_or_else(|| create_fallback_cursor(icon));

        if let Ok(mut shm_buf) =
            WaylandShmBuffer::new(&self.shm, &self.qh, loaded.width, loaded.height)
        {
            let dest = shm_buf.pixels_mut();
            let copy_len = dest.len().min(loaded.pixels.len());
            dest[..copy_len].copy_from_slice(&loaded.pixels[..copy_len]);

            self.cursors.insert(
                icon,
                LoadedCursor {
                    buffer: shm_buf,
                    width: loaded.width,
                    height: loaded.height,
                    hotspot_x: loaded.hotspot_x,
                    hotspot_y: loaded.hotspot_y,
                },
            );
        }
    }

    pub fn apply_cursor(&mut self, serial: u32, icon: CursorIcon, pointer: &wl_pointer::WlPointer) {
        self.active_icon = icon;
        self.ensure_cursor(icon);
        if let Some(cursor) = self.cursors.get(&icon) {
            self.cursor_surface
                .attach(Some(&cursor.buffer.buffer), 0, 0);
            if self.cursor_surface.version() >= 4 {
                self.cursor_surface
                    .damage_buffer(0, 0, cursor.width as i32, cursor.height as i32);
            } else {
                self.cursor_surface
                    .damage(0, 0, cursor.width as i32, cursor.height as i32);
            }
            self.cursor_surface.commit();
            pointer.set_cursor(
                serial,
                Some(&self.cursor_surface),
                cursor.hotspot_x as i32,
                cursor.hotspot_y as i32,
            );
        }
    }

    pub fn hide_cursor(&mut self, serial: u32, pointer: &wl_pointer::WlPointer) {
        self.cursor_surface.attach(None, 0, 0);
        self.cursor_surface.commit();
        pointer.set_cursor(serial, None, 0, 0);
    }
}

impl Drop for WaylandCursorManager {
    fn drop(&mut self) {
        self.cursors.clear();
        self.cursor_surface.destroy();
    }
}

pub struct CursorImageData {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub pixels: Vec<u32>,
}

#[inline]
fn detect_cursor_theme_and_size() -> (String, u32) {
    crate::window::desktop::detect_cursor_theme_and_size_cached()
}

fn find_cursor_file(theme: &str, aliases: &[&str]) -> Option<PathBuf> {
    let mut search_dirs = Vec::new();

    if let Ok(home) = std::env::var("HOME") {
        let p = Path::new(&home);
        search_dirs.push(p.join(".icons"));
        search_dirs.push(p.join(".local/share/icons"));
    }
    search_dirs.push(PathBuf::from("/usr/share/icons"));
    search_dirs.push(PathBuf::from("/usr/local/share/icons"));

    let themes = [theme, "default", "Adwaita", "DMZ-White"];

    for t in themes {
        for base in &search_dirs {
            let cursor_dir = base.join(t).join("cursors");
            for &alias in aliases {
                let candidate = cursor_dir.join(alias);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

fn load_cursor_image(theme: &str, aliases: &[&str], target_size: u32) -> Option<CursorImageData> {
    let path = find_cursor_file(theme, aliases)?;
    let data = fs::read(path).ok()?;
    parse_xcursor(&data, target_size)
}

/// Parse Xcursor format binary data and extract the image closest to target_size.
pub fn parse_xcursor(data: &[u8], target_size: u32) -> Option<CursorImageData> {
    if data.len() < 16 || &data[0..4] != b"Xcur" {
        return None;
    }

    let header_bytes = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
    let _version = u32::from_le_bytes(data[8..12].try_into().ok()?);
    let ntoc = u32::from_le_bytes(data[12..16].try_into().ok()?) as usize;

    let toc_bytes = ntoc.checked_mul(12)?;
    let toc_end = header_bytes.checked_add(toc_bytes)?;
    if header_bytes < 16 || data.len() < toc_end {
        return None;
    }

    const XCUR_IMAGE_TYPE: u32 = 0xfffd0002;
    let mut best_candidate: Option<(u32, usize)> = None; // (diff, position)

    for i in 0..ntoc {
        let toc_offset = header_bytes + i * 12;
        let entry_type = u32::from_le_bytes(data[toc_offset..toc_offset + 4].try_into().ok()?);
        let subtype = u32::from_le_bytes(data[toc_offset + 4..toc_offset + 8].try_into().ok()?);
        let position =
            u32::from_le_bytes(data[toc_offset + 8..toc_offset + 12].try_into().ok()?) as usize;

        if entry_type == XCUR_IMAGE_TYPE {
            let diff = subtype.abs_diff(target_size);
            match best_candidate {
                None => best_candidate = Some((diff, position)),
                Some((best_diff, _)) if diff < best_diff => {
                    best_candidate = Some((diff, position));
                }
                _ => {}
            }
        }
    }

    let (_, pos) = best_candidate?;
    let chunk_min_end = pos.checked_add(36)?;
    if data.len() < chunk_min_end {
        return None;
    }

    let chunk_header = u32::from_le_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
    let chunk_type = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().ok()?);
    if chunk_type != XCUR_IMAGE_TYPE || chunk_header < 36 {
        return None;
    }

    let width = u32::from_le_bytes(data[pos + 16..pos + 20].try_into().ok()?);
    let height = u32::from_le_bytes(data[pos + 20..pos + 24].try_into().ok()?);
    let hotspot_x = u32::from_le_bytes(data[pos + 24..pos + 28].try_into().ok()?);
    let hotspot_y = u32::from_le_bytes(data[pos + 28..pos + 32].try_into().ok()?);

    const MAX_CURSOR_DIMENSION: u32 = 4096;
    const MAX_CURSOR_PIXELS: usize = 4096 * 4096;

    if width == 0 || height == 0 || width > MAX_CURSOR_DIMENSION || height > MAX_CURSOR_DIMENSION {
        return None;
    }

    let pixel_count = (width as usize).checked_mul(height as usize)?;
    if pixel_count == 0 || pixel_count > MAX_CURSOR_PIXELS {
        return None;
    }

    let pixel_bytes_offset = pos.checked_add(chunk_header)?;
    let total_pixel_bytes = pixel_count.checked_mul(4)?;
    let pixel_bytes_end = pixel_bytes_offset.checked_add(total_pixel_bytes)?;

    if data.len() < pixel_bytes_end {
        return None;
    }

    let mut pixels = Vec::with_capacity(pixel_count);
    for chunk in data[pixel_bytes_offset..pixel_bytes_end].chunks_exact(4) {
        pixels.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }

    Some(CursorImageData {
        width,
        height,
        hotspot_x,
        hotspot_y,
        pixels,
    })
}

/// Generates built-in crisp, anti-aliased bitmap cursors with black-and-white contrast borders
/// ensuring visibility against any light or dark background.
fn create_fallback_cursor(icon: CursorIcon) -> CursorImageData {
    let size = 24u32;
    let mut pixels = vec![0u32; (size * size) as usize];

    let mut put = |x: i32, y: i32, color: u32| {
        if x >= 0 && x < size as i32 && y >= 0 && y < size as i32 {
            pixels[(y as usize) * (size as usize) + (x as usize)] = color;
        }
    };

    let black = 0xFF000000;
    let white = 0xFFFFFFFF;

    match icon {
        CursorIcon::Default => {
            // Classic arrow cursor pointing to (1, 1)
            let shape = [
                "X                       ",
                "XX                      ",
                "X.X                     ",
                "X..X                    ",
                "X...X                   ",
                "X....X                  ",
                "X.....X                 ",
                "X......X                ",
                "X.......X               ",
                "X........X              ",
                "X.....XXXX              ",
                "X..X..X                 ",
                "X.X X..X                ",
                "XX   X..X               ",
                "X     X..X              ",
                "       X..X             ",
                "        XX              ",
            ];
            for (y, row) in shape.iter().enumerate() {
                for (x, ch) in row.chars().enumerate() {
                    match ch {
                        'X' => put(x as i32 + 1, y as i32 + 1, black),
                        '.' => put(x as i32 + 1, y as i32 + 1, white),
                        _ => {}
                    }
                }
            }
            CursorImageData {
                width: size,
                height: size,
                hotspot_x: 1,
                hotspot_y: 1,
                pixels,
            }
        }
        CursorIcon::Text => {
            // I-beam cursor centered at (12, 12)
            // Top and bottom horizontal serifs, vertical stem
            for x in 8..=16 {
                put(x, 4, black);
                put(x, 5, white);
                put(x, 6, black);

                put(x, 18, black);
                put(x, 19, white);
                put(x, 20, black);
            }
            for y in 6..18 {
                put(11, y, black);
                put(12, y, white);
                put(13, y, black);
            }
            CursorImageData {
                width: size,
                height: size,
                hotspot_x: 12,
                hotspot_y: 12,
                pixels,
            }
        }
        CursorIcon::Pointer => {
            // Pointing hand cursor
            let shape = [
                "   XX                   ",
                "  X..X                  ",
                "  X..X                  ",
                "  X..X                  ",
                "  X..X   XX   XX        ",
                "  X..X  X..X X..X   XX  ",
                "  X..X  X..X X..X  X..X ",
                "  X..X  X..X X..X  X..X ",
                " XX..X  X..X X..X  X..X ",
                "X..X.X  X..X X..X  X..X ",
                "X....XXXX..XXX..XXXX..X ",
                "X.....................X ",
                " X....................X ",
                "  X...................X ",
                "  X..................X  ",
                "   X................X   ",
                "   X................X   ",
                "    XXXXXXXXXXXXXXXX    ",
            ];
            for (y, row) in shape.iter().enumerate() {
                for (x, ch) in row.chars().enumerate() {
                    match ch {
                        'X' => put(x as i32 + 3, y as i32 + 2, black),
                        '.' => put(x as i32 + 3, y as i32 + 2, white),
                        _ => {}
                    }
                }
            }
            CursorImageData {
                width: size,
                height: size,
                hotspot_x: 5,
                hotspot_y: 2,
                pixels,
            }
        }
        CursorIcon::ColResize => {
            // Horizontal split / resize double arrow <-|->
            for y in 7..=17 {
                put(12, y, black);
            }
            for dx in 0..6 {
                let left_x = 10 - dx;
                let right_x = 14 + dx;
                let half_h = dx / 2;
                for dy in -half_h..=half_h {
                    put(left_x, 12 + dy, white);
                    put(right_x, 12 + dy, white);
                }
                put(left_x, 12 - half_h - 1, black);
                put(left_x, 12 + half_h + 1, black);
                put(right_x, 12 - half_h - 1, black);
                put(right_x, 12 + half_h + 1, black);
            }
            for x in 5..=19 {
                put(x, 11, black);
                put(x, 12, white);
                put(x, 13, black);
            }
            CursorImageData {
                width: size,
                height: size,
                hotspot_x: 12,
                hotspot_y: 12,
                pixels,
            }
        }
        CursorIcon::RowResize => {
            // Vertical split / resize double arrow
            for x in 7..=17 {
                put(x, 12, black);
            }
            for dy in 0..6 {
                let top_y = 10 - dy;
                let bottom_y = 14 + dy;
                let half_w = dy / 2;
                for dx in -half_w..=half_w {
                    put(12 + dx, top_y, white);
                    put(12 + dx, bottom_y, white);
                }
                put(12 - half_w - 1, top_y, black);
                put(12 + half_w + 1, top_y, black);
                put(12 - half_w - 1, bottom_y, black);
                put(12 + half_w + 1, bottom_y, black);
            }
            for y in 5..=19 {
                put(11, y, black);
                put(12, y, white);
                put(13, y, black);
            }
            CursorImageData {
                width: size,
                height: size,
                hotspot_x: 12,
                hotspot_y: 12,
                pixels,
            }
        }
        CursorIcon::NwResize
        | CursorIcon::NeResize
        | CursorIcon::SwResize
        | CursorIcon::SeResize => {
            let main_diag = matches!(icon, CursorIcon::NwResize | CursorIcon::SeResize);
            for i in -6..=6 {
                let x = 12 + i;
                let y = if main_diag { 12 + i } else { 12 - i };
                put(x - 1, y, black);
                put(x + 1, y, black);
                put(x, y - 1, black);
                put(x, y + 1, black);
                put(x, y, white);
            }
            let (ax, ay) = if main_diag { (6, 6) } else { (18, 6) };
            let (bx, by) = if main_diag { (18, 18) } else { (6, 18) };
            let dx_sign = if main_diag { 1 } else { -1 };
            // Black outline first, then crisp white arrowhead core (matching ColResize/RowResize).
            for step in 0..=4 {
                for (ox, oy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                    put(ax + dx_sign * step + ox, ay + oy, black);
                    put(ax + ox, ay + step + oy, black);
                    put(bx - dx_sign * step + ox, by + oy, black);
                    put(bx + ox, by - step + oy, black);
                }
            }
            for step in 0..=4 {
                put(ax + dx_sign * step, ay, white);
                put(ax, ay + step, white);
                put(bx - dx_sign * step, by, white);
                put(bx, by - step, white);
            }
            CursorImageData {
                width: size,
                height: size,
                hotspot_x: 12,
                hotspot_y: 12,
                pixels,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fallback_cursors_generation() {
        for icon in [
            CursorIcon::Default,
            CursorIcon::Text,
            CursorIcon::Pointer,
            CursorIcon::ColResize,
            CursorIcon::RowResize,
            CursorIcon::NwResize,
            CursorIcon::NeResize,
            CursorIcon::SwResize,
            CursorIcon::SeResize,
        ] {
            let cursor = create_fallback_cursor(icon);
            assert_eq!(cursor.width, 24);
            assert_eq!(cursor.height, 24);
            assert!(cursor.hotspot_x < 24);
            assert!(cursor.hotspot_y < 24);
            assert!(cursor.pixels.iter().any(|&p| p != 0));
        }
    }

    #[test]
    fn test_parse_invalid_xcursor() {
        assert!(parse_xcursor(b"invalid data", 24).is_none());
        assert!(parse_xcursor(b"Xcur\0\0\0\0", 24).is_none());
    }

    fn build_xcursor(
        subtype: u32,
        width: u32,
        height: u32,
        hotspot_x: u32,
        hotspot_y: u32,
        pixels: &[u32],
    ) -> Vec<u8> {
        let mut data = Vec::new();
        // Header (16 bytes): magic, header_bytes=16, version=1, ntoc=1
        data.extend_from_slice(b"Xcur");
        data.extend_from_slice(&16u32.to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes());
        // TOC entry (12 bytes): type=0xfffd0002, subtype, position=28
        data.extend_from_slice(&0xfffd0002u32.to_le_bytes());
        data.extend_from_slice(&subtype.to_le_bytes());
        data.extend_from_slice(&28u32.to_le_bytes());
        // Image chunk header (36 bytes)
        data.extend_from_slice(&36u32.to_le_bytes());
        data.extend_from_slice(&0xfffd0002u32.to_le_bytes());
        data.extend_from_slice(&subtype.to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes()); // chunk version
        data.extend_from_slice(&width.to_le_bytes());
        data.extend_from_slice(&height.to_le_bytes());
        data.extend_from_slice(&hotspot_x.to_le_bytes());
        data.extend_from_slice(&hotspot_y.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes()); // delay
        for &px in pixels {
            data.extend_from_slice(&px.to_le_bytes());
        }
        data
    }

    #[test]
    fn test_parse_valid_xcursor() {
        let data = build_xcursor(
            24,
            2,
            2,
            1,
            1,
            &[0xFF000001, 0xFF000002, 0xFF000003, 0xFF000004],
        );
        let parsed = parse_xcursor(&data, 24).expect("valid 2x2 xcursor should parse");
        assert_eq!(parsed.width, 2);
        assert_eq!(parsed.height, 2);
        assert_eq!(parsed.hotspot_x, 1);
        assert_eq!(parsed.hotspot_y, 1);
        assert_eq!(
            parsed.pixels,
            vec![0xFF000001, 0xFF000002, 0xFF000003, 0xFF000004]
        );
    }

    #[test]
    fn test_parse_xcursor_rejects_overflow_zero_and_oversized_dimensions() {
        // Crafted 0x80000000 x 0x80000000 dimensions wrap unchecked pixel_count * 4 to 0
        let crafted_overflow = build_xcursor(0x80000000, 0x80000000, 0x80000000, 0, 0, &[]);
        assert!(parse_xcursor(&crafted_overflow, 24).is_none());

        // Zero dimensions must be rejected
        assert!(parse_xcursor(&build_xcursor(24, 0, 16, 0, 0, &[]), 24).is_none());
        assert!(parse_xcursor(&build_xcursor(24, 16, 0, 0, 0, &[]), 24).is_none());
        assert!(parse_xcursor(&build_xcursor(24, 0, 0, 0, 0, &[]), 24).is_none());

        // Dimensions exceeding limit must be rejected
        assert!(parse_xcursor(&build_xcursor(24, 4097, 1, 0, 0, &[0; 4097]), 24).is_none());
        assert!(parse_xcursor(&build_xcursor(24, u32::MAX, 1, 0, 0, &[]), 24).is_none());

        // Truncated pixel buffer must be rejected
        assert!(parse_xcursor(&build_xcursor(24, 2, 2, 0, 0, &[0xFF000001]), 24).is_none());
    }

    #[test]
    fn test_cursor_theme_loading_with_detected_theme() {
        let (theme, size) = detect_cursor_theme_and_size();
        assert!(!theme.is_empty());
        assert!(size > 0);
        // Ensure at least fallback cursor works even if host theme is missing
        let fallback = create_fallback_cursor(CursorIcon::Default);
        assert_eq!(fallback.width, 24);
    }

    #[test]
    fn test_cursor_icon_to_shape_mapping() {
        assert_eq!(cursor_icon_to_shape(CursorIcon::Default), Shape::Default);
        assert_eq!(cursor_icon_to_shape(CursorIcon::Text), Shape::Text);
        assert_eq!(cursor_icon_to_shape(CursorIcon::Pointer), Shape::Pointer);
        assert_eq!(
            cursor_icon_to_shape(CursorIcon::ColResize),
            Shape::ColResize
        );
        assert_eq!(
            cursor_icon_to_shape(CursorIcon::RowResize),
            Shape::RowResize
        );
        assert_eq!(
            cursor_icon_to_shape(CursorIcon::NwResize),
            Shape::NwResize
        );
        assert_eq!(
            cursor_icon_to_shape(CursorIcon::NeResize),
            Shape::NeResize
        );
        assert_eq!(
            cursor_icon_to_shape(CursorIcon::SwResize),
            Shape::SwResize
        );
        assert_eq!(
            cursor_icon_to_shape(CursorIcon::SeResize),
            Shape::SeResize
        );
    }
}
