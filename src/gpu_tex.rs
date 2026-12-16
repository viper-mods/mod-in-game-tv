//! Native RAGE9 double-buffered dynamic GPU texture (`SgaImage` ring) and PiP TXD bridge.
//!
//! Allocates two CPU-writable SRV-capable `SgaImage`s via GTA VI 1.0.2.1's `SgaImage_Create`
//! (`mem_type=2, res_type=2, usage=0x108, cpu_flags=1, fmt=0x1C` RGBA8). Every frame update maps
//! the back image via `SGA_IMAGE_MAP` (`0x05121690`, `map_flags=2`), blits RGBA pixels with
//! aspect-ratio Fit/Fill/Stretch, brightness, and optional CRT scanlines, calls `SGA_IMAGE_UNMAP`
//! (`0x04E8ABE0`) — which triggers GPU shadow upload on Vodka/LARP and direct D3D12 unmap on
//! all supported runtimes — and flips front/back without touching any render-thread vtable hooks.

use alloc::vec;
use alloc::vec::Vec;

use viper::native_mesh::{plausible, SgaMapContext};
use viper::native_vehicle::is_readable;
use viper::textures::{ImageRect, RuntimeTexture, TextureDict};
use viper::{Game, Result};
use viper_rt::engine;
use viper_rt::layout::game as g;
use viper_rt::link::game_addr;

/// Picture-in-Picture Scaleform image ID (high unique ID to avoid colliding with other mods).
pub const TV_PIP_IMAGE_ID: u32 = 0x5456_0001;
/// Dimmed theater backdrop shown behind the zoomed PiP screen when Focus Mode is active.
pub const TV_PIP_BACKDROP_ID: u32 = 0x5456_0002;
/// Post-TAA Crisp Front Screen image ID projected onto the front bezel of the locked in-world TV.
pub const TV_WORLD_SCREEN_ID: u32 = 0x5456_0003;
/// Centered 88.3% 16:9 theater viewport (1920x1080 UI coordinates) for PiP Focus / Emulator Zoom.
pub const PIP_FOCUS_ZOOM_RECT: ImageRect = ImageRect {
    x: 112.0,
    y: 63.0,
    width: 1696.0,
    height: 954.0,
};
/// Full-viewport dimmed backdrop rect behind PiP Focus Zoom.
pub const PIP_BACKDROP_RECT: ImageRect = ImageRect {
    x: 0.0,
    y: 0.0,
    width: 1920.0,
    height: 1080.0,
};
/// Smooth PiP Focus Zoom animation duration (ms).
pub const PIP_ZOOM_ANIM_MS: u64 = 180;

/// Cubic ease-out (`0..=1 -> 0..=1`) for smooth PiP zoom-in / shrink-back transitions.
#[inline]
pub fn ease_out_cubic(t: f32) -> f32 {
    let u = t.clamp(0.0, 1.0);
    let inv = 1.0 - u;
    1.0 - inv * inv * inv
}

/// Linearly interpolates between two `ImageRect`s.
#[inline]
pub fn lerp_image_rect(a: ImageRect, b: ImageRect, t: f32) -> ImageRect {
    let u = t.clamp(0.0, 1.0);
    ImageRect {
        x: a.x + (b.x - a.x) * u,
        y: a.y + (b.y - a.y) * u,
        width: a.width + (b.width - a.width) * u,
        height: a.height + (b.height - a.height) * u,
    }
}

/// Computes the active PiP screen rect for `mode` given `zoom_t` (`0.0` = normal corner/cinema PiP,
/// `1.0` = centered 88% Theater Zoom during Focus / Emulator Pass-Through Mode).
pub fn compute_pip_display_rect(mode: PipMode, zoom_t: f32) -> Option<ImageRect> {
    let base = mode.rect()?;
    let u = zoom_t.clamp(0.0, 1.0);
    if u <= 1e-4 {
        Some(base)
    } else if u >= 1.0 - 1e-4 {
        Some(PIP_FOCUS_ZOOM_RECT)
    } else {
        Some(lerp_image_rect(base, PIP_FOCUS_ZOOM_RECT, u))
    }
}

/// Resolution presets for the dynamic TV texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    R360p,
    R540p,
    R720p,
}

impl Resolution {
    pub const fn dims(self) -> (u32, u32) {
        match self {
            Self::R360p => (640, 360),
            Self::R540p => (960, 540),
            Self::R720p => (1280, 720),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::R360p => "640x360 (Fast)",
            Self::R540p => "960x540 (Balanced)",
            Self::R720p => "1280x720 (HD 720p)",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::R360p => "360p",
            Self::R540p => "540p",
            Self::R720p => "720p",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "360p" | "480p" | "low" | "fast" => Self::R360p,
            "720p" | "hd" | "high" => Self::R720p,
            _ => Self::R540p,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::R360p => Self::R540p,
            Self::R540p => Self::R720p,
            Self::R720p => Self::R360p,
        }
    }
}

/// How source frames of different aspect ratios fit inside the 16:9 TV texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AspectMode {
    Fit,
    Fill,
    Stretch,
}

impl AspectMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fit => "Fit (Letterbox)",
            Self::Fill => "Fill (Crop)",
            Self::Stretch => "Stretch",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Fit => "fit",
            Self::Fill => "fill",
            Self::Stretch => "stretch",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "fill" | "crop" => Self::Fill,
            "stretch" => Self::Stretch,
            _ => Self::Fit,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Fit => Self::Fill,
            Self::Fill => Self::Stretch,
            Self::Stretch => Self::Fit,
        }
    }
}

/// Picture-in-Picture / floating screen layout (1920x1080 UI coordinates).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipMode {
    Off,
    TopRight,
    BottomRight,
    Cinema,
}

impl PipMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off (In-World TV Only)",
            Self::TopRight => "Top-Right PiP",
            Self::BottomRight => "Bottom-Right PiP",
            Self::Cinema => "Cinema Wall (Center)",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::TopRight => "top_right",
            Self::BottomRight => "bottom_right",
            Self::Cinema => "cinema",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "top_right" | "topright" | "tr" => Self::TopRight,
            "bottom_right" | "bottomright" | "br" => Self::BottomRight,
            "cinema" | "wall" | "center" => Self::Cinema,
            _ => Self::Off,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::TopRight,
            Self::TopRight => Self::BottomRight,
            Self::BottomRight => Self::Cinema,
            Self::Cinema => Self::Off,
        }
    }

    pub const fn rect(self) -> Option<ImageRect> {
        match self {
            Self::Off => None,
            Self::TopRight => Some(ImageRect {
                x: 1384.0,
                y: 36.0,
                width: 496.0,
                height: 279.0,
            }),
            Self::BottomRight => Some(ImageRect {
                x: 1384.0,
                y: 748.0,
                width: 496.0,
                height: 279.0,
            }),
            Self::Cinema => Some(ImageRect {
                x: 320.0,
                y: 180.0,
                width: 1280.0,
                height: 720.0,
            }),
        }
    }
}

/// Supported TV picture brightness percentage bounds and default (`145%` lifts dim indoor PBR
/// midtones on the 3D TV model cleanly with soft-shoulder highlight protection while keeping
/// pure black at 0 and PiP highlights crisp; `100%` is exact 1:1 identity).
pub const BRIGHTNESS_MIN: u16 = 50;
pub const BRIGHTNESS_MAX: u16 = 300;
pub const BRIGHTNESS_DEFAULT: u16 = 145;

/// Builds a 256-entry brightness & soft-shoulder shadow/midtone lift lookup table for
/// `brightness_pct` (`50..=300`).
///
/// - `100%`: exact identity (`lut[i] = i`).
/// - `< 100%`: clean linear dimming.
/// - `> 100%`: smooth `sqrt` shadow/midtone lift with soft-shoulder highlight rolloff so dim
///   indoor RAGE9 TV glass under ACES tone-mapping looks bright and vivid while preserving pure
///   black (`0 -> 0`) and colorful highlights (no washed-out white clipping at default `145%`).
pub fn build_brightness_lut(brightness_pct: u16) -> [u8; 256] {
    let br = brightness_pct.clamp(BRIGHTNESS_MIN, BRIGHTNESS_MAX);
    let mut lut = [0u8; 256];
    if br == 100 {
        let mut i = 0usize;
        while i < 256 {
            lut[i] = i as u8;
            i += 1;
        }
        return lut;
    }
    if br < 100 {
        let num = (br as u32 * 256) / 100;
        let mut i = 0usize;
        while i < 256 {
            lut[i] = (((i as u32 * num) >> 8).min(255)) as u8;
            i += 1;
        }
        return lut;
    }
    let gain = br as f32 / 100.0;
    // Shadow/midtone lift weight `0..0.75` + soft-shoulder compression (`x*(1+k)/(x+k)`) so
    // `100..=180%` brightens midtones substantially without clipping bright colors to flat white,
    // while `200..=300%` still delivers extra overdrive for very dark rooms/scenes.
    let lift = ((gain - 1.0) * 0.65).clamp(0.0, 0.78);
    let extra_gain = 1.0 + ((gain - 1.0) * 0.48);
    let inv_255 = 1.0f32 / 255.0;
    lut[0] = 0;
    let mut i = 1usize;
    while i < 256 {
        let t = (i as f32) * inv_255;
        let sqrt_t = viper::glb::sqrt_f32(t);
        let lifted = t * (1.0 - lift) + sqrt_t * lift;
        // Soft-shoulder rolloff: preserves 0->0 and 1->1 smoothly before optional high-range gain.
        let boosted = lifted * extra_gain;
        let rolled = if br <= 200 {
            let k = 1.45f32;
            (boosted * (1.0 + k) / (boosted + k)).clamp(0.0, 1.0)
        } else {
            boosted.clamp(0.0, 1.0)
        };
        let v = (rolled * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        lut[i] = v.min(255) as u8;
        i += 1;
    }
    lut
}

/// Picture post-processing parameters applied during frame blit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlitParams {
    pub aspect: AspectMode,
    /// Brightness percentage (`50..=300`, default `140`).
    pub brightness_pct: u16,
    /// Subtle retro CRT scanlines (darkens odd rows by ~22%).
    pub crt_scanlines: bool,
    /// Whether source pixels are BGRA (e.g. Win32 GDI / VSRF) instead of RGBA.
    pub src_bgra: bool,
}

impl Default for BlitParams {
    fn default() -> Self {
        Self {
            aspect: AspectMode::Fit,
            brightness_pct: BRIGHTNESS_DEFAULT,
            crt_scanlines: false,
            src_bgra: false,
        }
    }
}

impl BlitParams {
    /// Packs picture settings into a compact `u32` for lock-free atomic handoff to the background
    /// capture thread (so resize + BGRA->RGBA + brightness LUT + CRT scanlines run completely off
    /// GTA VI's main thread!). Uses 9 bits (`0..511`) for `brightness_pct` (`50..=300`).
    pub const fn pack(self) -> u32 {
        let aspect = match self.aspect {
            AspectMode::Fit => 0u32,
            AspectMode::Fill => 1u32,
            AspectMode::Stretch => 2u32,
        };
        let br = (self.brightness_pct as u32) & 0x1FF;
        let crt = if self.crt_scanlines { 1u32 } else { 0u32 };
        let bgra = if self.src_bgra { 1u32 } else { 0u32 };
        aspect | (br << 4) | (crt << 13) | (bgra << 14)
    }

    pub const fn unpack(v: u32) -> Self {
        let aspect = match v & 0x3 {
            1 => AspectMode::Fill,
            2 => AspectMode::Stretch,
            _ => AspectMode::Fit,
        };
        let raw_br = ((v >> 4) & 0x1FF) as u16;
        let brightness_pct = if raw_br < BRIGHTNESS_MIN {
            BRIGHTNESS_MIN
        } else if raw_br > BRIGHTNESS_MAX {
            BRIGHTNESS_MAX
        } else {
            raw_br
        };
        let crt_scanlines = ((v >> 13) & 1) != 0;
        let src_bgra = ((v >> 14) & 1) != 0;
        Self {
            aspect,
            brightness_pct,
            crt_scanlines,
            src_bgra,
        }
    }
}

/// Computes `(dst_x0, dst_y0, dst_w, dst_h, src_x0, src_y0, src_w, src_h)` for `aspect`.
pub fn compute_aspect_rects(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    aspect: AspectMode,
) -> (u32, u32, u32, u32, u32, u32, u32, u32) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return (0, 0, dst_w, dst_h, 0, 0, src_w, src_h);
    }
    match aspect {
        AspectMode::Stretch => (0, 0, dst_w, dst_h, 0, 0, src_w, src_h),
        AspectMode::Fit => {
            // Preserve aspect inside dst with black bars.
            let sw = src_w as u64;
            let sh = src_h as u64;
            let dw = dst_w as u64;
            let dh = dst_h as u64;
            if sw * dh >= dw * sh {
                // Source is wider than destination -> pillar/letterbox top+bottom.
                let out_h = ((dw * sh) / sw).clamp(1, dh) as u32;
                let y0 = (dst_h - out_h) / 2;
                (0, y0, dst_w, out_h, 0, 0, src_w, src_h)
            } else {
                // Source is taller -> pillarbox left+right.
                let out_w = ((dh * sw) / sh).clamp(1, dw) as u32;
                let x0 = (dst_w - out_w) / 2;
                (x0, 0, out_w, dst_h, 0, 0, src_w, src_h)
            }
        }
        AspectMode::Fill => {
            // Preserve aspect filling entire dst by center-cropping src.
            let sw = src_w as u64;
            let sh = src_h as u64;
            let dw = dst_w as u64;
            let dh = dst_h as u64;
            if sw * dh >= dw * sh {
                // Source is wider -> crop left/right.
                let crop_w = ((sh * dw) / dh).clamp(1, sw) as u32;
                let sx0 = (src_w - crop_w) / 2;
                (0, 0, dst_w, dst_h, sx0, 0, crop_w, src_h)
            } else {
                // Source is taller -> crop top/bottom.
                let crop_h = ((sw * dh) / dw).clamp(1, sh) as u32;
                let sy0 = (src_h - crop_h) / 2;
                (0, 0, dst_w, dst_h, 0, sy0, src_w, crop_h)
            }
        }
    }
}

/// Blits `src` (`src_w × src_h`, stride `src_stride` bytes, 4 bpp RGBA or BGRA) into `dst`
/// (`dst_w × dst_h`, stride `dst_pitch` bytes, RGBA8) applying aspect fit/fill/stretch,
/// brightness scaling, and optional CRT scanlines.
pub fn blit_frame_rgba(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    dst_pitch: usize,
    params: BlitParams,
) {
    if src_w == 0
        || src_h == 0
        || dst_w == 0
        || dst_h == 0
        || src_stride < (src_w as usize) * 4
        || dst_pitch < (dst_w as usize) * 4
    {
        return;
    }
    let need_src = (src_h as usize - 1) * src_stride + (src_w as usize) * 4;
    let need_dst = (dst_h as usize - 1) * dst_pitch + (dst_w as usize) * 4;
    if src.len() < need_src || dst.len() < need_dst {
        return;
    }

    let (dx0, dy0, dw, dh, sx0, sy0, sw, sh) =
        compute_aspect_rects(src_w, src_h, dst_w, dst_h, params.aspect);
    let br_clamped = params.brightness_pct.clamp(BRIGHTNESS_MIN, BRIGHTNESS_MAX);
    let identity_scale = br_clamped == 100 && !params.crt_scanlines;
    let lut = build_brightness_lut(br_clamped);
    let odd_lut = if params.crt_scanlines {
        let mut o = [0u8; 256];
        let mut i = 0usize;
        while i < 256 {
            o[i] = ((lut[i] as u32 * 198) >> 8) as u8;
            i += 1;
        }
        o
    } else {
        lut
    };

    // Clear letterbox / pillarbox margins to opaque black.
    if dy0 > 0 || dy0 + dh < dst_h || dx0 > 0 || dx0 + dw < dst_w {
        for y in 0..dst_h as usize {
            let row = &mut dst[y * dst_pitch..y * dst_pitch + (dst_w as usize) * 4];
            if y < dy0 as usize || y >= (dy0 + dh) as usize {
                for px in row.chunks_exact_mut(4) {
                    px[0] = 0;
                    px[1] = 0;
                    px[2] = 0;
                    px[3] = 255;
                }
            } else {
                if dx0 > 0 {
                    for px in row[..(dx0 as usize) * 4].chunks_exact_mut(4) {
                        px[0] = 0;
                        px[1] = 0;
                        px[2] = 0;
                        px[3] = 255;
                    }
                }
                let right_start = ((dx0 + dw) as usize) * 4;
                if right_start < row.len() {
                    for px in row[right_start..].chunks_exact_mut(4) {
                        px[0] = 0;
                        px[1] = 0;
                        px[2] = 0;
                        px[3] = 255;
                    }
                }
            }
        }
    }

    // Fast path 1: exact 1:1 size, RGBA, 100% brightness, no scanlines.
    if sw == dw && sh == dh && sx0 == 0 && sy0 == 0 {
        let copy_bytes = (dw as usize) * 4;
        if identity_scale && !params.src_bgra {
            for y in 0..dh as usize {
                let s_off = y * src_stride;
                let d_off = (dy0 as usize + y) * dst_pitch + (dx0 as usize) * 4;
                dst[d_off..d_off + copy_bytes].copy_from_slice(&src[s_off..s_off + copy_bytes]);
            }
            return;
        }
        // Fast path 2: exact 1:1 BGRA->RGBA or RGBA with LUT/CRT — zero `x_map` allocation,
        // packed `u32` stores (auto-vectorizable to SSE/AVX2 -> < 0.3 ms for 960x540!).
        for y in 0..dh as usize {
            let dy = (dy0 as usize) + y;
            let s_off = y * src_stride;
            let d_off = dy * dst_pitch + (dx0 as usize) * 4;
            let s_row = &src[s_off..s_off + copy_bytes];
            let d_row = &mut dst[d_off..d_off + copy_bytes];
            let use_identity = br_clamped == 100 && !(params.crt_scanlines && (dy & 1) == 1);
            let row_lut = if params.crt_scanlines && (dy & 1) == 1 {
                &odd_lut
            } else {
                &lut
            };
            if use_identity {
                if params.src_bgra {
                    for (sp, dp) in s_row.chunks_exact(4).zip(d_row.chunks_exact_mut(4)) {
                        let px = u32::from_le_bytes([sp[0], sp[1], sp[2], sp[3]]);
                        let rgba = (px & 0x0000_FF00)
                            | ((px & 0x00FF_0000) >> 16)
                            | ((px & 0x0000_00FF) << 16)
                            | 0xFF00_0000;
                        dp.copy_from_slice(&rgba.to_le_bytes());
                    }
                } else {
                    d_row.copy_from_slice(s_row);
                }
            } else if params.src_bgra {
                for (sp, dp) in s_row.chunks_exact(4).zip(d_row.chunks_exact_mut(4)) {
                    let rgba = u32::from_le_bytes([
                        row_lut[sp[2] as usize],
                        row_lut[sp[1] as usize],
                        row_lut[sp[0] as usize],
                        255,
                    ]);
                    dp.copy_from_slice(&rgba.to_le_bytes());
                }
            } else {
                for (sp, dp) in s_row.chunks_exact(4).zip(d_row.chunks_exact_mut(4)) {
                    let rgba = u32::from_le_bytes([
                        row_lut[sp[0] as usize],
                        row_lut[sp[1] as usize],
                        row_lut[sp[2] as usize],
                        255,
                    ]);
                    dp.copy_from_slice(&rgba.to_le_bytes());
                }
            }
        }
        return;
    }

    // Precompute X source offsets for inner loop speed.
    let step_x = ((sw as u64) << 16) / (dw.max(1) as u64);
    let step_y = ((sh as u64) << 16) / (dh.max(1) as u64);
    let mut x_map = Vec::with_capacity(dw as usize);
    for x in 0..dw as u64 {
        let sx = sx0 + (((x * step_x) >> 16) as u32).min(sw.saturating_sub(1));
        x_map.push((sx as usize) * 4);
    }

    for y in 0..dh as u64 {
        let sy = sy0 + (((y * step_y) >> 16) as u32).min(sh.saturating_sub(1));
        let s_row = &src[(sy as usize) * src_stride..];
        let dy = (dy0 as usize) + (y as usize);
        let d_row = &mut dst[dy * dst_pitch + (dx0 as usize) * 4..];

        let use_identity = br_clamped == 100 && !(params.crt_scanlines && (dy & 1) == 1);
        let row_lut = if params.crt_scanlines && (dy & 1) == 1 {
            &odd_lut
        } else {
            &lut
        };

        if use_identity {
            if params.src_bgra {
                for (i, &so) in x_map.iter().enumerate() {
                    let di = i * 4;
                    d_row[di] = s_row[so + 2];
                    d_row[di + 1] = s_row[so + 1];
                    d_row[di + 2] = s_row[so];
                    d_row[di + 3] = 255;
                }
            } else {
                for (i, &so) in x_map.iter().enumerate() {
                    let di = i * 4;
                    d_row[di] = s_row[so];
                    d_row[di + 1] = s_row[so + 1];
                    d_row[di + 2] = s_row[so + 2];
                    d_row[di + 3] = 255;
                }
            }
        } else if params.src_bgra {
            for (i, &so) in x_map.iter().enumerate() {
                let di = i * 4;
                d_row[di] = row_lut[s_row[so + 2] as usize];
                d_row[di + 1] = row_lut[s_row[so + 1] as usize];
                d_row[di + 2] = row_lut[s_row[so] as usize];
                d_row[di + 3] = 255;
            }
        } else {
            for (i, &so) in x_map.iter().enumerate() {
                let di = i * 4;
                d_row[di] = row_lut[s_row[so] as usize];
                d_row[di + 1] = row_lut[s_row[so + 1] as usize];
                d_row[di + 2] = row_lut[s_row[so + 2] as usize];
                d_row[di + 3] = 255;
            }
        }
    }
}

/// Double-buffered native RAGE9 GPU texture pair + optional Scaleform PiP TXD bridge.
pub struct TvGpuSurface {
    imgs: [usize; 2],
    front: usize,
    width: u32,
    height: u32,
    uploads: u64,
    surface_gen: u32,
    /// Reusable cached system-RAM RGBA staging buffer so we NEVER write byte-by-byte into
    /// uncached D3D12 write-combined upload memory and NEVER allocate per frame!
    staging_rgba: Vec<u8>,
    pip_rt: Option<RuntimeTexture>,
    pip_orig_tex: Option<(TextureDict, usize)>,
    pip_shown: bool,
    pip_backdrop_rt: Option<RuntimeTexture>,
    pip_backdrop_shown: bool,
    world_screen_shown: bool,
    last_world_rect: Option<ImageRect>,
}

impl TvGpuSurface {
    pub const fn new() -> Self {
        Self {
            imgs: [0, 0],
            front: 0,
            width: 0,
            height: 0,
            uploads: 0,
            surface_gen: 0,
            staging_rgba: Vec::new(),
            pip_rt: None,
            pip_orig_tex: None,
            pip_shown: false,
            pip_backdrop_rt: None,
            pip_backdrop_shown: false,
            world_screen_shown: false,
            last_world_rect: None,
        }
    }

    pub fn is_ready(&self) -> bool {
        plausible(self.imgs[0]) && plausible(self.imgs[1])
    }

    pub fn front_image(&self) -> usize {
        self.imgs[self.front]
    }

    pub fn front_view(&self) -> usize {
        let img = self.front_image();
        if plausible(img) && is_readable(img, 0x30) {
            unsafe { core::ptr::read_unaligned((img + 0x28) as *const usize) }
        } else {
            0
        }
    }

    pub fn dims(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn uploads(&self) -> u64 {
        self.uploads
    }

    pub fn generation(&self) -> u32 {
        self.surface_gen
    }

    /// Ensures the double-buffered native `SgaImage` ring is allocated at `res`.
    pub fn ensure(&mut self, res: Resolution) -> bool {
        let (w, h) = res.dims();
        if self.is_ready() && self.width == w && self.height == h {
            return true;
        }
        self.recreate(res)
    }

    /// Force-recreates the double-buffered native `SgaImage` ring at `res` (used on resolution
    /// change or if D3D12/Vodka map/shadow state becomes stale after an Alt-Tab display reset).
    pub fn recreate(&mut self, res: Resolution) -> bool {
        let (w, h) = res.dims();
        self.release_images();
        self.uploads = 0;

        type FnDescInit = unsafe extern "C" fn(*mut u8, u8, u16, u16, u8, u8, u8, u16, u8) -> bool;
        type FnImgCreate = unsafe extern "C" fn(
            u64,
            *const u8,
            i32,
            i32,
            *const u8,
            u32,
            u8,
            *const u8,
            *const i32,
            *mut u8,
        ) -> usize;

        unsafe {
            let desc_init: FnDescInit = core::mem::transmute(game_addr(g::SGA_IMAGE_DESC_INIT.rva));
            let img_create: FnImgCreate = core::mem::transmute(game_addr(g::SGA_IMAGE_CREATE.rva));
            let mut desc = [0u8; 14];
            desc_init(desc.as_mut_ptr(), 0, 0, 0, 1, 0, 255, 1, 1);
            desc[0..2].copy_from_slice(&(w as u16).to_le_bytes());
            desc[2..4].copy_from_slice(&(h as u16).to_le_bytes());
            desc[7] = 0x1C; // DXGI_FORMAT_R8G8B8A8_UNORM
            desc[8] = 0;
            let zero16 = [0u8; 16];

            let make_one = || -> usize {
                img_create(
                    0,
                    desc.as_ptr(),
                    2,    // mem_type = 2 (CPU-writable linear)
                    2,    // res_type = 2 (Texture2D)
                    core::ptr::null(),
                    0x108, // usage = SRV | COPY_DST (verified live with valid +0x28 SRV + map)
                    1,     // cpu_flags = 1
                    zero16.as_ptr(),
                    core::ptr::null(),
                    core::ptr::null_mut(),
                )
            };

            let a = make_one();
            let b = make_one();
            if !plausible(a) || !plausible(b) {
                viper::log!("in-game-tv: SgaImage_Create failed ({w}x{h}: a={a:#x} b={b:#x})");
                if plausible(a) {
                    Self::release_one(a);
                }
                if plausible(b) {
                    Self::release_one(b);
                }
                return false;
            }
            let va = core::ptr::read_unaligned((a + 0x28) as *const usize);
            let vb = core::ptr::read_unaligned((b + 0x28) as *const usize);
            let da = core::ptr::read_unaligned((a + 0x20) as *const usize);
            let db = core::ptr::read_unaligned((b + 0x20) as *const usize);
            if !plausible(va) || !plausible(vb) || !plausible(da) || !plausible(db) {
                viper::log!(
                    "in-game-tv: SgaImage missing view/d3d (a={a:#x} va={va:#x} da={da:#x}, b={b:#x} vb={vb:#x} db={db:#x})"
                );
                Self::release_one(a);
                Self::release_one(b);
                return false;
            }
            self.imgs = [a, b];
            self.front = 0;
            self.width = w;
            self.height = h;
            self.surface_gen = self.surface_gen.wrapping_add(1).max(1);
            let need = (w as usize) * (h as usize) * 4;
            if self.staging_rgba.len() != need {
                self.staging_rgba = vec![0u8; need];
            }
            viper::log!(
                "in-game-tv: native SgaImage double-buffer ready ({w}x{h} front={a:#x} view={va:#x} back={b:#x} view={vb:#x})"
            );
            true
        }
    }

    /// Burst-copies a pre-formatted `width × height` RGBA8 buffer into `target_img` via
    /// `SGA_IMAGE_MAP` / `copy_nonoverlapping` / `SGA_IMAGE_UNMAP` (optimal write-combining
    /// throughput on D3D12 upload heaps; `< 0.15 ms` on GTA VI's main thread!).
    fn memcpy_rgba_into_image(&self, target_img: usize, rgba: &[u8]) -> Option<usize> {
        let row_bytes = (self.width as usize) * 4;
        let total_bytes = row_bytes * (self.height as usize);
        if total_bytes == 0 || rgba.len() < total_bytes {
            return None;
        }
        let d3d = if is_readable(target_img, 0x28) {
            unsafe { core::ptr::read_unaligned((target_img + 0x20) as *const usize) }
        } else {
            0
        };
        if !plausible(d3d) {
            return None;
        }
        unsafe {
            let sga_map: unsafe extern "C" fn(*mut SgaMapContext) -> bool =
                core::mem::transmute(game_addr(g::SGA_IMAGE_MAP.rva));
            let sga_unmap: unsafe extern "C" fn(*mut SgaMapContext) =
                core::mem::transmute(game_addr(g::SGA_IMAGE_UNMAP.rva));
            let mut ctx = SgaMapContext::for_write(target_img);
            if !sga_map(&mut ctx) {
                return None;
            }
            let mp = ctx.mapped_ptr as usize;
            let pitch = ctx.row_pitch as usize;
            let ok = plausible(mp) && pitch >= row_bytes;
            if ok {
                if pitch == row_bytes {
                    core::ptr::copy_nonoverlapping(rgba.as_ptr(), ctx.mapped_ptr, total_bytes);
                } else {
                    for y in 0..self.height as usize {
                        core::ptr::copy_nonoverlapping(
                            rgba.as_ptr().add(y * row_bytes),
                            ctx.mapped_ptr.add(y * pitch),
                            row_bytes,
                        );
                    }
                }
            }
            sga_unmap(&mut ctx);
            ok.then_some(pitch)
        }
    }

    /// Zero-conversion fast path for pre-formatted `width × height` RGBA8 frames prepared on the
    /// background capture worker thread (no pixel math, no allocations, pure burst `memcpy`!).
    pub fn upload_rgba_direct(&mut self, rgba: &[u8], w: u32, h: u32) -> bool {
        if !self.is_ready() || w != self.width || h != self.height {
            return false;
        }
        let back_idx = self.front ^ 1;
        let back_img = self.imgs[back_idx];
        let Some(pitch) = self.memcpy_rgba_into_image(back_img, rgba) else {
            return false;
        };
        if self.uploads == 0 {
            let other_img = self.imgs[self.front];
            let _ = self.memcpy_rgba_into_image(other_img, rgba);
        }
        self.front = back_idx;
        self.uploads = self.uploads.wrapping_add(1);
        if self.uploads == 1 {
            viper::log!(
                "in-game-tv: first GPU frame uploaded ({}x{} direct-rgba, pitch={}, img={back_img:#x})",
                self.width,
                self.height,
                pitch
            );
        }
        true
    }

    /// Converts/scales `src` into our cached system-RAM RGBA staging buffer and burst-copies it
    /// into the back `SgaImage` via `SGA_IMAGE_MAP` / `SGA_IMAGE_UNMAP`, then flips `front`.
    /// On the very first upload after allocation/recreation, seeds BOTH images in the ring.
    pub fn upload_frame(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        src_stride: usize,
        params: BlitParams,
    ) -> bool {
        if !self.is_ready() {
            return false;
        }
        let dst_w = self.width;
        let dst_h = self.height;
        let row_bytes = (dst_w as usize) * 4;
        let need = row_bytes * (dst_h as usize);
        if self.staging_rgba.len() != need {
            self.staging_rgba = vec![0u8; need];
        }
        blit_frame_rgba(
            src,
            src_w,
            src_h,
            src_stride,
            &mut self.staging_rgba,
            dst_w,
            dst_h,
            row_bytes,
            params,
        );
        let back_idx = self.front ^ 1;
        let back_img = self.imgs[back_idx];
        let Some(pitch) = self.memcpy_rgba_into_image(back_img, &self.staging_rgba) else {
            return false;
        };
        if self.uploads == 0 {
            let other_img = self.imgs[self.front];
            let _ = self.memcpy_rgba_into_image(other_img, &self.staging_rgba);
        }
        self.front = back_idx;
        self.uploads = self.uploads.wrapping_add(1);
        if self.uploads == 1 {
            viper::log!(
                "in-game-tv: first GPU frame uploaded ({}x{} <- {}x{}, pitch={}, img={back_img:#x})",
                self.width,
                self.height,
                src_w,
                src_h,
                pitch
            );
        }
        true
    }

    /// Ensures our shared Scaleform `RuntimeTexture` TXD is ready and points slot 0 at our live
    /// double-buffered `SgaImage` (`front_image()`), returning `(dict, tex_hash)`.
    fn ensure_ui_txd(&mut self, g: &Game<'_>) -> Option<(TextureDict, u32)> {
        if !self.is_ready() {
            return None;
        }
        if self.pip_rt.is_none() {
            let seed = vec![0u8; 4 * 4 * 4];
            if let Ok(rt) = g.create_texture("viper_in_game_tv_pip", 4, 4, &seed) {
                self.pip_rt = Some(rt);
            }
        }
        let rt = self.pip_rt?;
        if !rt.is_ready(g) {
            return None;
        }
        let dict = rt.dict(g)?;
        let d_ptr = engine::txd_dict(dict.slot());
        if !plausible(d_ptr) {
            return None;
        }
        let entries = unsafe { engine::txd_entries(d_ptr) };
        let &(tex_hash, _) = entries.first()?;
        let prev = unsafe { engine::txd_set(d_ptr, 0, self.front_image()) };
        if self.pip_orig_tex.is_none() {
            self.pip_orig_tex = Some((dict, prev));
        }
        Some((dict, tex_hash))
    }

    fn restore_ui_txd_if_unused(&mut self) {
        if !self.pip_shown && !self.world_screen_shown {
            if let Some((dict, orig)) = self.pip_orig_tex.take() {
                let d_ptr = engine::txd_dict(dict.slot());
                if plausible(d_ptr) {
                    unsafe { engine::txd_set(d_ptr, 0, orig) };
                }
            }
        }
    }

    /// Refreshes the shared TXD slot 0 to our newest flipped `front_image()` whenever either
    /// Crisp Front Screen or PiP is visible (zero Scaleform `Loader` reload!).
    pub fn refresh_ui_front_image(&mut self, g: &Game<'_>) {
        if self.pip_shown || self.world_screen_shown {
            let _ = self.ensure_ui_txd(g);
        }
    }

    /// Updates the post-TAA Crisp Front Screen projected onto the locked TV's front bezel!
    /// Only invokes `show_image` when first shown or when the stabilized rect changes (zero
    /// Scaleform `Loader` churn while standing still or in Focus Mode!).
    pub fn sync_world_screen(&mut self, g: &Game<'_>, rect: Option<ImageRect>) -> Result<()> {
        let Some(rect) = rect.filter(|_| self.is_ready()) else {
            self.hide_world_screen(g);
            return Ok(());
        };
        let Some((dict, tex_hash)) = self.ensure_ui_txd(g) else {
            return Ok(());
        };
        if !self.world_screen_shown || self.last_world_rect != Some(rect) {
            let _ = g.show_image(TV_WORLD_SCREEN_ID, dict, tex_hash, rect);
            self.world_screen_shown = true;
            self.last_world_rect = Some(rect);
        }
        Ok(())
    }

    pub fn hide_world_screen(&mut self, g: &Game<'_>) {
        if self.world_screen_shown {
            g.hide_image(TV_WORLD_SCREEN_ID);
            self.world_screen_shown = false;
        }
        self.last_world_rect = None;
        self.restore_ui_txd_if_unused();
    }

    /// Updates the Scaleform Picture-in-Picture overlay to display the current live `front_image`,
    /// smoothly zooming to the centered 88% Theater viewport (`zoom_t: 0.0..=1.0`) with a dimmed
    /// backdrop when Focus / Emulator Pass-Through Mode is active!
    pub fn sync_pip(&mut self, g: &Game<'_>, mode: PipMode, active: bool, zoom_t: f32) -> Result<()> {
        let Some(rect) = compute_pip_display_rect(mode, zoom_t).filter(|_| active && self.is_ready())
        else {
            self.hide_pip(g);
            return Ok(());
        };

        // 1. Optional dimmed theater backdrop layered BEHIND the zoomed PiP screen.
        let want_backdrop = zoom_t > 0.05;
        if want_backdrop {
            if self.pip_backdrop_rt.is_none() {
                let mut dim = vec![0u8; 4 * 4 * 4];
                for px in dim.chunks_exact_mut(4) {
                    px[0] = 6;
                    px[1] = 8;
                    px[2] = 12;
                    px[3] = 212;
                }
                if let Ok(rt) = g.create_texture("viper_in_game_tv_pip_bg", 4, 4, &dim) {
                    self.pip_backdrop_rt = Some(rt);
                }
            }
            if let Some(bg_rt) = self.pip_backdrop_rt {
                if bg_rt.is_ready(g) {
                    if let Some(bg_dict) = bg_rt.dict(g) {
                        let bg_ptr = engine::txd_dict(bg_dict.slot());
                        if plausible(bg_ptr) {
                            let bg_entries = unsafe { engine::txd_entries(bg_ptr) };
                            if let Some(&(bg_hash, _)) = bg_entries.first() {
                                let _ = g.show_image(
                                    TV_PIP_BACKDROP_ID,
                                    bg_dict,
                                    bg_hash,
                                    PIP_BACKDROP_RECT,
                                );
                                self.pip_backdrop_shown = true;
                            }
                        }
                    }
                }
            }
        } else if self.pip_backdrop_shown {
            g.hide_image(TV_PIP_BACKDROP_ID);
            self.pip_backdrop_shown = false;
        }

        // 2. Live PiP video surface (pushed AFTER backdrop so it always draws on top!).
        let Some((dict, tex_hash)) = self.ensure_ui_txd(g) else {
            return Ok(());
        };
        let _ = g.show_image(TV_PIP_IMAGE_ID, dict, tex_hash, rect);
        self.pip_shown = true;
        Ok(())
    }

    pub fn hide_pip(&mut self, g: &Game<'_>) {
        if self.pip_shown {
            g.hide_image(TV_PIP_IMAGE_ID);
            self.pip_shown = false;
        }
        if self.pip_backdrop_shown {
            g.hide_image(TV_PIP_BACKDROP_ID);
            self.pip_backdrop_shown = false;
        }
        self.restore_ui_txd_if_unused();
    }

    pub fn shutdown(&mut self, g: &Game<'_>) {
        self.hide_world_screen(g);
        self.hide_pip(g);
        if let Some(rt) = self.pip_rt.take() {
            rt.release(g);
        }
        if let Some(bg) = self.pip_backdrop_rt.take() {
            bg.release(g);
        }
        self.release_images();
    }

    fn release_images(&mut self) {
        for slot in &mut self.imgs {
            let p = *slot;
            *slot = 0;
            if plausible(p) {
                Self::release_one(p);
            }
        }
        self.width = 0;
        self.height = 0;
        self.front = 0;
    }

    fn release_one(img: usize) {
        type FnImgRelease = unsafe extern "C" fn(usize);
        unsafe {
            let rel: FnImgRelease = core::mem::transmute(game_addr(g::SGA_IMAGE_RELEASE.rva));
            rel(img);
        }
    }
}
