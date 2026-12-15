//! Local media directory scanner (`<game>/mods/tv_media/`) and `no_std` PNG / JPEG decoder.
//!
//! Decodes `.png` (via `miniz_oxide`) and `.jpg`/`.jpeg` (via `zune-jpeg`) directly into RGBA8
//! frames for zero-dependency local slideshows, and also discovers local video files (`.mp4`,
//! `.webm`, `.mkv`, `.gif`, `.avi`, `.mov`) so players can see them in the menu and stream them
//! through Window Capture (VLC/mpv/browser) or VSRF (`tv_surface.shm`).

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use viper_rt::sys::{self, WidePath};

/// Maximum decoded image dimensions kept in memory (larger images are downsampled cleanly).
pub const MAX_IMAGE_W: u32 = 1280;
pub const MAX_IMAGE_H: u32 = 720;
/// Maximum file size read from disk (24 MiB).
const MAX_MEDIA_BYTES: usize = 24 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaEntry {
    pub name: String,
    pub kind: MediaKind,
    pub size: u64,
}

/// Decoded RGBA8 image ready to blit onto the TV texture.
#[derive(Clone, Debug)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Manages local files in `<game>/mods/tv_media/` and slideshow advancement.
pub struct MediaLibrary {
    pub entries: Vec<MediaEntry>,
    pub current_idx: usize,
    pub current_frame: Option<DecodedImage>,
    pub current_name: String,
    pub last_switch_ms: u64,
    pub dirty: bool,
}

impl MediaLibrary {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            current_idx: 0,
            current_frame: None,
            current_name: String::new(),
            last_switch_ms: 0,
            dirty: false,
        }
    }

    pub fn image_count(&self) -> usize {
        self.entries.iter().filter(|e| e.kind == MediaKind::Image).count()
    }

    pub fn video_count(&self) -> usize {
        self.entries.iter().filter(|e| e.kind == MediaKind::Video).count()
    }

    /// Ensures `<game>/mods/tv_media/` exists and refreshes the file list.
    pub fn scan(&mut self) -> usize {
        let Some(dir) = media_dir_path() else {
            return 0;
        };
        if !sys::is_dir(&dir) {
            let _ = sys::create_dir(&dir);
        }
        let Some(list) = sys::list_dir(&dir) else {
            self.entries.clear();
            return 0;
        };
        let mut found = Vec::new();
        for item in list {
            if item.is_dir {
                continue;
            }
            if let Some(kind) = classify_media_filename(&item.name) {
                found.push(MediaEntry {
                    name: item.name,
                    kind,
                    size: item.size,
                });
            }
        }
        // Images first, then videos, sorted alphabetically.
        found.sort_by(|a, b| {
            let ka = if a.kind == MediaKind::Image { 0 } else { 1 };
            let kb = if b.kind == MediaKind::Image { 0 } else { 1 };
            ka.cmp(&kb).then_with(|| a.name.cmp(&b.name))
        });
        self.entries = found;
        if self.current_idx >= self.entries.len() {
            self.current_idx = 0;
        }
        self.entries.len()
    }

    /// Loads the image at `index` (if it is an image file) and marks the frame dirty for upload.
    pub fn load_index(&mut self, index: usize, now_ms: u64) -> Result<(), &'static str> {
        let entry = self.entries.get(index).ok_or("Media index out of range")?;
        if entry.kind != MediaKind::Image {
            return Err("Video file — open in VLC/mpv/browser and pick it in Window Capture, or stream via tv_surface.shm");
        }
        let name = entry.name.clone();
        let path = media_file_path(&name).ok_or("Cannot resolve mods/tv_media path")?;
        let bytes = sys::read_file(&path, MAX_MEDIA_BYTES).ok_or("Failed to read media file")?;
        let img = decode_image_rgba8(&bytes)?;
        let img = downsample_if_needed(img, MAX_IMAGE_W, MAX_IMAGE_H);
        self.current_idx = index;
        self.current_name = name;
        self.current_frame = Some(img);
        self.last_switch_ms = now_ms;
        self.dirty = true;
        Ok(())
    }

    /// Loads the first decodable image if nothing is loaded yet.
    pub fn ensure_loaded(&mut self, now_ms: u64) -> bool {
        if self.current_frame.is_some() {
            return true;
        }
        if self.entries.is_empty() {
            self.scan();
        }
        for i in 0..self.entries.len() {
            if self.entries[i].kind == MediaKind::Image && self.load_index(i, now_ms).is_ok() {
                return true;
            }
        }
        false
    }

    /// Steps to the next or previous image in the library.
    pub fn step(&mut self, forward: bool, now_ms: u64) -> bool {
        let images: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| (e.kind == MediaKind::Image).then_some(i))
            .collect();
        if images.is_empty() {
            return false;
        }
        let pos = images.iter().position(|&i| i == self.current_idx).unwrap_or(0);
        let next_pos = if forward {
            (pos + 1) % images.len()
        } else {
            (pos + images.len() - 1) % images.len()
        };
        self.load_index(images[next_pos], now_ms).is_ok()
    }

    /// Advances the slideshow if `interval_secs > 0` and enough time has elapsed.
    pub fn tick_slideshow(&mut self, interval_secs: u32, now_ms: u64) {
        if interval_secs == 0 || self.image_count() <= 1 {
            return;
        }
        if now_ms.saturating_sub(self.last_switch_ms) >= (interval_secs as u64) * 1000 {
            let _ = self.step(true, now_ms);
        }
    }
}

/// Classifies a filename by extension.
pub fn classify_media_filename(name: &str) -> Option<MediaKind> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") || lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        Some(MediaKind::Image)
    } else if lower.ends_with(".mp4")
        || lower.ends_with(".webm")
        || lower.ends_with(".mkv")
        || lower.ends_with(".gif")
        || lower.ends_with(".avi")
        || lower.ends_with(".mov")
    {
        Some(MediaKind::Video)
    } else {
        None
    }
}

fn media_dir_path() -> Option<WidePath> {
    let dir = sys::exe_dir();
    if dir.is_empty() {
        return None;
    }
    let base = String::from_utf16_lossy(&dir);
    let trimmed = base.trim_end_matches(|c| c == '\\' || c == '/' || c == '\0');
    let mods_dir = WidePath::join(&[], &format!("{trimmed}\\mods"));
    if !sys::is_dir(&mods_dir) {
        let _ = sys::create_dir(&mods_dir);
    }
    Some(WidePath::join(&[], &format!("{trimmed}\\mods\\tv_media")))
}

fn media_file_path(filename: &str) -> Option<WidePath> {
    let dir = sys::exe_dir();
    if dir.is_empty() {
        return None;
    }
    let base = String::from_utf16_lossy(&dir);
    let trimmed = base.trim_end_matches(|c| c == '\\' || c == '/' || c == '\0');
    Some(WidePath::join(&[], &format!("{trimmed}\\mods\\tv_media\\{filename}")))
}

/// Decodes a PNG or JPEG byte buffer into RGBA8.
pub fn decode_image_rgba8(bytes: &[u8]) -> Result<DecodedImage, &'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        decode_png_rgba8(bytes)
    } else if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        decode_jpeg_rgba8(bytes)
    } else {
        Err("Unsupported image format (expected PNG or JPEG)")
    }
}

fn decode_jpeg_rgba8(bytes: &[u8]) -> Result<DecodedImage, &'static str> {
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    use zune_jpeg::JpegDecoder;

    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut dec = JpegDecoder::new_with_options(ZCursor::new(bytes), opts);
    dec.decode_headers().map_err(|_| "Invalid JPEG headers")?;
    let info = dec.info().ok_or("Missing JPEG dimensions")?;
    let w = info.width as u32;
    let h = info.height as u32;
    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return Err("JPEG dimensions out of bounds");
    }
    let rgba = dec.decode().map_err(|_| "JPEG decode failed")?;
    if rgba.len() != (w as usize) * (h as usize) * 4 {
        return Err("JPEG output size mismatch");
    }
    Ok(DecodedImage { width: w, height: h, rgba })
}

fn decode_png_rgba8(bytes: &[u8]) -> Result<DecodedImage, &'static str> {
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut interlace = 0u8;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    let mut idat: Vec<u8> = Vec::new();

    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]) as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start.checked_add(len).ok_or("PNG chunk overflow")?;
        if data_end + 4 > bytes.len() {
            return Err("Truncated PNG chunk");
        }
        let data = &bytes[data_start..data_end];
        match kind {
            b"IHDR" => {
                if data.len() < 13 {
                    return Err("Invalid PNG IHDR");
                }
                width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                bit_depth = data[8];
                color_type = data[9];
                interlace = data[12];
            }
            b"PLTE" => {
                for chunk in data.chunks_exact(3) {
                    palette.push([chunk[0], chunk[1], chunk[2]]);
                }
            }
            b"tRNS" => trns.extend_from_slice(data),
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        pos = data_end + 4;
    }

    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return Err("PNG dimensions out of bounds");
    }
    if bit_depth != 8 || interlace != 0 {
        return Err("Only non-interlaced 8-bit PNGs are supported");
    }
    let bpp: usize = match color_type {
        0 => 1, // Grayscale
        2 => 3, // RGB
        3 => 1, // Indexed
        4 => 2, // Grayscale + Alpha
        6 => 4, // RGBA
        _ => return Err("Unsupported PNG color type"),
    };

    let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&idat).map_err(|_| "PNG zlib inflate failed")?;
    let row_bytes = (width as usize) * bpp;
    let stride = row_bytes + 1;
    if raw.len() < stride * (height as usize) {
        return Err("Decompressed PNG data too short");
    }

    let mut prev = vec![0u8; row_bytes];
    let mut curr = vec![0u8; row_bytes];
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];

    for y in 0..height as usize {
        let src = &raw[y * stride..(y + 1) * stride];
        let filter = src[0];
        let scan = &src[1..];
        for i in 0..row_bytes {
            let x = scan[i];
            let a = if i >= bpp { curr[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            curr[i] = match filter {
                0 => x,
                1 => x.wrapping_add(a),
                2 => x.wrapping_add(b),
                3 => x.wrapping_add(((a as u16 + b as u16) >> 1) as u8),
                4 => x.wrapping_add(paeth(a, b, c)),
                _ => return Err("Unknown PNG scanline filter"),
            };
        }

        let dst_row = &mut rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
        match color_type {
            0 => {
                for x in 0..width as usize {
                    let v = curr[x];
                    let o = x * 4;
                    dst_row[o] = v;
                    dst_row[o + 1] = v;
                    dst_row[o + 2] = v;
                    dst_row[o + 3] = 255;
                }
            }
            2 => {
                for x in 0..width as usize {
                    let s = x * 3;
                    let o = x * 4;
                    dst_row[o] = curr[s];
                    dst_row[o + 1] = curr[s + 1];
                    dst_row[o + 2] = curr[s + 2];
                    dst_row[o + 3] = 255;
                }
            }
            3 => {
                for x in 0..width as usize {
                    let idx = curr[x] as usize;
                    let rgb = palette.get(idx).copied().unwrap_or([0, 0, 0]);
                    let alpha = trns.get(idx).copied().unwrap_or(255);
                    let o = x * 4;
                    dst_row[o] = rgb[0];
                    dst_row[o + 1] = rgb[1];
                    dst_row[o + 2] = rgb[2];
                    dst_row[o + 3] = alpha;
                }
            }
            4 => {
                for x in 0..width as usize {
                    let s = x * 2;
                    let o = x * 4;
                    let v = curr[s];
                    dst_row[o] = v;
                    dst_row[o + 1] = v;
                    dst_row[o + 2] = v;
                    dst_row[o + 3] = curr[s + 1];
                }
            }
            6 => dst_row.copy_from_slice(&curr),
            _ => unreachable!(),
        }
        core::mem::swap(&mut prev, &mut curr);
    }

    Ok(DecodedImage { width, height, rgba })
}

#[inline]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i32 + b as i32 - c as i32;
    let pa = (p - a as i32).abs();
    let pb = (p - b as i32).abs();
    let pc = (p - c as i32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Downsamples an oversized RGBA8 image to fit within `(max_w, max_h)` preserving aspect ratio.
pub fn downsample_if_needed(img: DecodedImage, max_w: u32, max_h: u32) -> DecodedImage {
    if img.width <= max_w && img.height <= max_h {
        return img;
    }
    let scale_w = max_w as f32 / img.width as f32;
    let scale_h = max_h as f32 / img.height as f32;
    let scale = if scale_w < scale_h { scale_w } else { scale_h };
    let nw = ((img.width as f32 * scale) as u32).clamp(1, max_w);
    let nh = ((img.height as f32 * scale) as u32).clamp(1, max_h);
    let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
    for y in 0..nh as usize {
        let sy = (y * img.height as usize) / nh as usize;
        for x in 0..nw as usize {
            let sx = (x * img.width as usize) / nw as usize;
            let si = (sy * img.width as usize + sx) * 4;
            let di = (y * nw as usize + x) * 4;
            out[di..di + 4].copy_from_slice(&img.rgba[si..si + 4]);
        }
    }
    DecodedImage {
        width: nw,
        height: nh,
        rgba: out,
    }
}
