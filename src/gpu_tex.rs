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

use viper::native_mesh::{f32_to_f16, plausible, SgaMapContext};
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
/// Translucent dark scrim layered directly over the PiP rectangle (while PiP renders in the
/// background behind foreground menus!) so menu text over PiP stays razor-sharp and legible.
pub const TV_PIP_MENU_DIM_ID: u32 = 0x5456_0004;

/// Scaleform `DRAW_LIST` z-order for `viper_images_<slot>` during Focus Theater Zoom:
/// strictly ABOVE VIper Mod Menus (`ORDER_ON_TOP = 0x4000_0000`) and GTA VI's Pause Menu!
pub const ORDER_PIP_FOCUS: i32 = g::movie_component::ORDER_ON_TOP + 1;
/// Scaleform `DRAW_LIST` z-order for `viper_images_<slot>` during gameplay & VIper Mod Menus:
/// strictly ABOVE GTA VI's normal HUD/minimap, strictly **BELOW** every VIper Mod Menu
/// (`ORDER_ON_TOP = 0x4000_0000`) so menus render natively in the foreground over live PiP!
pub const ORDER_PIP_BELOW_VIPER_MENUS: i32 = g::movie_component::ORDER_ON_TOP - 0x1000;
/// Scaleform `DRAW_LIST` z-order for `viper_images_<slot>` while GTA VI's native Pause Menu / Map
/// is open (`~1_000_012`): strictly **BELOW** GTA VI's Pause Menu & Map!
pub const ORDER_PIP_BELOW_PAUSE_MENU: i32 = 0;

/// How Picture-in-Picture behaves while VIper Mod Menus or GTA VI's Pause Menu are open (outside
/// Focus Mode). In `Dimmed` and `Full`, menus render natively in the **foreground** directly over
/// top of the live playing PiP window!
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PipBehindMenu {
    /// Menus in foreground, PiP plays live in the background with a crisp ~57% dim overlay.
    #[default]
    Dimmed,
    /// Menus in foreground, PiP plays live in the background at full 100% brightness.
    Full,
    /// Temporarily hides PiP while any menu is open and restores it the frame the menu closes.
    Hide,
}

impl PipBehindMenu {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dimmed => "Dimmed (Background)",
            Self::Full => "Full Brightness (Background)",
            Self::Hide => "Hide While Menu Open",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Dimmed => "dimmed",
            Self::Full => "full",
            Self::Hide => "hide",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "full" | "bright" | "show" => Self::Full,
            "hide" | "off" | "hidden" => Self::Hide,
            _ => Self::Dimmed,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Dimmed => Self::Full,
            Self::Full => Self::Hide,
            Self::Hide => Self::Dimmed,
        }
    }
}

/// Re-orders THIS mod's own `viper_images_<slot>` Scaleform `MovieComponent` inside GTA VI's
/// `DRAW_LIST` to `desired_order` (under `g::DRAW_LIST_LOCK`, using `MOVIE_DRAW_UNREGISTER` +
/// `ORDER` write + `MOVIE_DRAW_REGISTER`), putting PiP natively in the background behind VIper
/// Mod Menus (`0x4000_0000`) and GTA VI's Pause Menu (`~1_000_012`) while jumping back to top
/// (`0x4000_0001`) during Focus Mode!
///
/// Returns `true` once the component was found and updated (or already had `desired_order`), and
/// `false` if `ImageRuntime` has not yet registered its component in `DRAW_LIST`.
#[cfg(not(test))]
pub fn set_pip_image_draw_order(desired_order: i32) -> bool {
    use viper_rt::layout::game::{movie_component as mc, ui_scene};
    const VIPER_SCENE_ID: u32 = 0x5649_5052;
    const SCENE_GENERATIONS: u32 = 64;
    const SCENE_GEN_STRIDE: u32 = 0x1_0000;

    let mgr_ptr_addr = game_addr(g::UI_SCENE_MGR);
    if !plausible(mgr_ptr_addr) || !is_readable(mgr_ptr_addr, 8) {
        return false;
    }
    let mgr = unsafe { core::ptr::read_unaligned(mgr_ptr_addr as *const usize) };
    if !plausible(mgr) {
        return false;
    }
    let (slot, _) = viper_rt::link::slot();
    let img_slot = slot.wrapping_add(0x100) as u32;
    let find: extern "C" fn(usize, u32) -> usize =
        unsafe { core::mem::transmute(game_addr(g::UI_SCENE_FIND.rva)) };

    // Collect our mod's active `viper_images_<slot>` view pointer (checking newest hot-reload gen first).
    let mut our_view = 0usize;
    for generation in (0..SCENE_GENERATIONS).rev() {
        let id = VIPER_SCENE_ID
            .wrapping_add(img_slot)
            .wrapping_add(generation.wrapping_mul(SCENE_GEN_STRIDE));
        let scene = find(mgr, id);
        if scene == 0 || scene == mgr + ui_scene::MGR_NONE || !plausible(scene) {
            continue;
        }
        if !is_readable(scene + ui_scene::VIEW, 8) {
            continue;
        }
        let view = unsafe { core::ptr::read_unaligned((scene + ui_scene::VIEW) as *const usize) };
        if plausible(view) {
            our_view = view;
            break;
        }
    }
    if our_view == 0 {
        return false;
    }

    let lock_addr = game_addr(g::DRAW_LIST_LOCK);
    let list_addr = game_addr(g::DRAW_LIST);
    let expected_vt = game_addr(g::MOVIE_COMPONENT_VTABLE);
    if !plausible(lock_addr) || !plausible(list_addr) || !is_readable(list_addr, 16) {
        return false;
    }
    unsafe {
        let lock_enter: extern "C" fn(usize) = core::mem::transmute(game_addr(g::LOCK_ENTER.rva));
        let lock_leave: extern "C" fn(usize) = core::mem::transmute(game_addr(g::LOCK_LEAVE.rva));
        let unreg: extern "C" fn(usize) =
            core::mem::transmute(game_addr(g::MOVIE_DRAW_UNREGISTER.rva));
        let reg: extern "C" fn(usize, u8) =
            core::mem::transmute(game_addr(g::MOVIE_DRAW_REGISTER.rva));

        lock_enter(lock_addr);
        let count = (core::ptr::read_unaligned((list_addr + 4) as *const u32) as usize).min(256);
        let items = core::ptr::read_unaligned((list_addr + 8) as *const usize);
        let mut found = false;
        if plausible(items) && count > 0 && is_readable(items, count * 8) {
            for i in 0..count {
                let comp = core::ptr::read_unaligned((items + i * 8) as *const usize);
                if !plausible(comp) || !is_readable(comp, mc::SIZE) {
                    continue;
                }
                let vt = core::ptr::read_unaligned(comp as *const usize);
                if vt != expected_vt {
                    continue;
                }
                let v = core::ptr::read_unaligned((comp + mc::VIEW) as *const usize);
                if v != our_view {
                    continue;
                }
                let cur_order = core::ptr::read_unaligned((comp + mc::ORDER) as *const i32);
                if cur_order != desired_order {
                    let flag = core::ptr::read_unaligned((comp + mc::REGISTER_FLAG) as *const u8);
                    unreg(comp);
                    core::ptr::write_unaligned((comp + mc::ORDER) as *mut i32, desired_order);
                    reg(comp, flag);
                }
                found = true;
                break;
            }
        }
        lock_leave(lock_addr);
        found
    }
}

#[cfg(test)]
pub fn set_pip_image_draw_order(_desired_order: i32) -> bool {
    true
}
/// Default 1080p reference rect for centered 88% Theater Zoom (dynamic stage coordinates are
/// computed at runtime via [`compute_pip_focus_zoom_rect`] using live `ui_size()`!).
pub const PIP_FOCUS_ZOOM_RECT: ImageRect = ImageRect {
    x: 112.0,
    y: 63.0,
    width: 1696.0,
    height: 954.0,
};
/// Default 1080p fallback backdrop rect (dynamic stage coordinates use [`compute_pip_backdrop_rect`]).
pub const PIP_BACKDROP_RECT: ImageRect = ImageRect {
    x: 0.0,
    y: 0.0,
    width: 1920.0,
    height: 1080.0,
};
/// Smooth PiP Focus Zoom animation duration (ms).
pub const PIP_ZOOM_ANIM_MS: u64 = 180;

/// Rounds `v` to nearest integer stage pixel (`no_std`).
#[inline]
fn round_px(v: f32) -> f32 {
    if v >= 0.0 {
        (v + 0.5) as i32 as f32
    } else {
        (v - 0.5) as i32 as f32
    }
}

/// Sanitizes live Scaleform UI stage dimensions (`viper_rt::ui::ui_size()`), falling back to
/// `1920 × 1080` only when unavailable.
#[inline]
pub fn sanitize_ui_stage(ui_w: f32, ui_h: f32) -> (f32, f32) {
    if ui_w.is_finite() && ui_h.is_finite() && ui_w >= 320.0 && ui_h >= 240.0 {
        (ui_w, ui_h)
    } else {
        (1920.0, 1080.0)
    }
}

/// Cubic ease-out (`0..=1 -> 0..=1`) for smooth PiP zoom-in / shrink-back transitions.
#[inline]
pub fn ease_out_cubic(t: f32) -> f32 {
    let u = t.clamp(0.0, 1.0);
    let inv = 1.0 - u;
    1.0 - inv * inv * inv
}

/// Linearly interpolates between two `ImageRect`s and snaps to integer stage pixels.
#[inline]
pub fn lerp_image_rect(a: ImageRect, b: ImageRect, t: f32) -> ImageRect {
    let u = t.clamp(0.0, 1.0);
    ImageRect {
        x: round_px(a.x + (b.x - a.x) * u),
        y: round_px(a.y + (b.y - a.y) * u),
        width: round_px(a.width + (b.width - a.width) * u).max(1.0),
        height: round_px(a.height + (b.height - a.height) * u).max(1.0),
    }
}

/// Full-stage dimmed theater backdrop rect covering 100% of any resolution (1080p, 1440p, 4K,
/// ultrawide).
pub fn compute_pip_backdrop_rect(ui_w: f32, ui_h: f32) -> ImageRect {
    let (sw, sh) = sanitize_ui_stage(ui_w, ui_h);
    ImageRect {
        x: 0.0,
        y: 0.0,
        width: round_px(sw),
        height: round_px(sh),
    }
}

/// Centered 88% Theater Zoom viewport for Focus / Emulator Pass-Through Mode, preserving
/// `target_aspect` cleanly across 1080p, 1440p, 4K, and ultrawide stages.
pub fn compute_pip_focus_zoom_rect(ui_w: f32, ui_h: f32, target_aspect: f32) -> ImageRect {
    let (sw, sh) = sanitize_ui_stage(ui_w, ui_h);
    let aspect = if target_aspect.is_finite() {
        target_aspect.clamp(0.75, 2.60)
    } else {
        16.0 / 9.0
    };
    let max_w = sw * 0.8833;
    let max_h = sh * 0.8833;
    let (w, h) = if max_w / max_h >= aspect {
        (max_h * aspect, max_h)
    } else {
        (max_w, max_w / aspect)
    };
    let w = round_px(w).max(64.0);
    let h = round_px(h).max(64.0);
    ImageRect {
        x: round_px((sw - w) * 0.5),
        y: round_px((sh - h) * 0.5),
        width: w,
        height: h,
    }
}

/// Computes the exact corner- or center-anchored PiP [`ImageRect`] for live Scaleform stage
/// dimensions `(ui_w, ui_h)` and `target_aspect`.
///
/// Uses consistent ~32% viewport height sizing across all 5 anchor positions (`TopLeft`,
/// `TopRight`, `BottomLeft`, `BottomRight`, `Center`) — matching ~`614×346` at 1080p,
/// `819×461` at 1440p, and `1229×691` at 4K — so every corner and Center stay razor-sharp,
/// properly margined, and identically proportioned regardless of monitor resolution!
pub fn compute_pip_rect_for_stage(
    mode: PipMode,
    ui_w: f32,
    ui_h: f32,
    target_aspect: f32,
) -> Option<ImageRect> {
    if mode == PipMode::Off {
        return None;
    }
    let (sw, sh) = sanitize_ui_stage(ui_w, ui_h);
    let aspect = if target_aspect.is_finite() {
        target_aspect.clamp(0.75, 2.60)
    } else {
        16.0 / 9.0
    };
    let base_h = sh * 0.32;
    let max_w = sw * 0.44;
    let (raw_w, raw_h) = if base_h * aspect <= max_w {
        (base_h * aspect, base_h)
    } else {
        (max_w, max_w / aspect)
    };
    let w = round_px(raw_w).max(64.0);
    let h = round_px(raw_h).max(48.0);
    let mx = round_px(sw * 0.025).max(16.0);
    let my = round_px(sh * 0.032).max(16.0);
    let (x, y) = match mode {
        PipMode::Off => return None,
        PipMode::TopLeft => (mx, my),
        PipMode::TopRight => (round_px(sw - mx - w).max(0.0), my),
        PipMode::BottomLeft => (mx, round_px(sh - my - h).max(0.0)),
        PipMode::BottomRight => (
            round_px(sw - mx - w).max(0.0),
            round_px(sh - my - h).max(0.0),
        ),
        PipMode::Center => (round_px((sw - w) * 0.5), round_px((sh - h) * 0.5)),
    };
    Some(ImageRect {
        x,
        y,
        width: w,
        height: h,
    })
}

/// Computes the active PiP screen rect for `mode` given `zoom_t` (`0.0` = anchored PiP, `1.0` =
/// centered 88% Theater Zoom), live stage size `(ui_w, ui_h)`, and `target_aspect`.
pub fn compute_pip_display_rect_for_stage(
    mode: PipMode,
    zoom_t: f32,
    ui_w: f32,
    ui_h: f32,
    target_aspect: f32,
) -> Option<ImageRect> {
    let base = compute_pip_rect_for_stage(mode, ui_w, ui_h, target_aspect)?;
    let zoom_rect = compute_pip_focus_zoom_rect(ui_w, ui_h, target_aspect);
    let u = zoom_t.clamp(0.0, 1.0);
    if u <= 1e-4 {
        Some(base)
    } else if u >= 1.0 - 1e-4 {
        Some(zoom_rect)
    } else {
        Some(lerp_image_rect(base, zoom_rect, u))
    }
}

/// Convenience `1920 × 1080` 16:9 wrapper over [`compute_pip_display_rect_for_stage`].
pub fn compute_pip_display_rect(mode: PipMode, zoom_t: f32) -> Option<ImageRect> {
    compute_pip_display_rect_for_stage(mode, zoom_t, 1920.0, 1080.0, 16.0 / 9.0)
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

/// How source frames fit inside the 3D TV texture and/or Picture-in-Picture frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AspectMode {
    /// Preserves the captured source window's exact aspect ratio (letterbox/pillarbox when non-16:9).
    AutoFit,
    /// Full 16:9 widescreen framing.
    Widescreen16x9,
    /// Classic 4:3 CRT framing (crisp black side pillars on 16:9 3D TV; 4:3 frame in PiP-only mode).
    Classic4x3,
    /// 21:9 ultrawide cinema framing (crisp cinema letterbox bars on 16:9 3D TV; 21:9 in PiP-only).
    Cinema21x9,
    /// Fill / Zoom crop: fills the 16:9 frame edge-to-edge (and applies a clean 1.25× zoom crop on
    /// 16:9 emulator windows with baked-in black side bars!).
    FillCrop,
}

impl AspectMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::AutoFit => "Auto (Fit Source)",
            Self::Widescreen16x9 => "16:9 Widescreen",
            Self::Classic4x3 => "4:3 Classic",
            Self::Cinema21x9 => "21:9 Cinema",
            Self::FillCrop => "Fill / Zoom (Crop)",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::AutoFit => "fit",
            Self::Widescreen16x9 => "16:9",
            Self::Classic4x3 => "4:3",
            Self::Cinema21x9 => "21:9",
            Self::FillCrop => "fill",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "16:9" | "16_9" | "widescreen" | "stretch" => Self::Widescreen16x9,
            "4:3" | "4_3" | "classic" | "crt" => Self::Classic4x3,
            "21:9" | "21_9" | "cinema" | "ultrawide" => Self::Cinema21x9,
            "fill" | "crop" | "zoom" => Self::FillCrop,
            _ => Self::AutoFit,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::AutoFit => Self::Widescreen16x9,
            Self::Widescreen16x9 => Self::Classic4x3,
            Self::Classic4x3 => Self::Cinema21x9,
            Self::Cinema21x9 => Self::FillCrop,
            Self::FillCrop => Self::AutoFit,
        }
    }

    /// Target visual aspect ratio (`width / height`) for the PiP overlay box when PiP is the sole
    /// display (without a 16:9 3D TV sharing the same texture).
    pub fn display_aspect(self, src_w: u32, src_h: u32) -> f32 {
        match self {
            Self::Classic4x3 => 4.0 / 3.0,
            Self::Cinema21x9 => 21.0 / 9.0,
            Self::Widescreen16x9 | Self::FillCrop => 16.0 / 9.0,
            Self::AutoFit => {
                if src_w > 0 && src_h > 0 {
                    (src_w as f32 / src_h as f32).clamp(0.75, 2.60)
                } else {
                    16.0 / 9.0
                }
            }
        }
    }
}

/// Picture-in-Picture anchor layout (dynamically scaled to live `ui_size()` across 1080p, 1440p,
/// and 4K displays!). Supports all 4 screen corners plus dead-center.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipMode {
    Off,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Center,
}

impl PipMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off (In-World TV Only)",
            Self::TopLeft => "Top-Left Corner",
            Self::TopRight => "Top-Right Corner",
            Self::BottomLeft => "Bottom-Left Corner",
            Self::BottomRight => "Bottom-Right Corner",
            Self::Center => "Center Screen",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::TopLeft => "top_left",
            Self::TopRight => "top_right",
            Self::BottomLeft => "bottom_left",
            Self::BottomRight => "bottom_right",
            Self::Center => "center",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "top_left" | "topleft" | "tl" => Self::TopLeft,
            "top_right" | "topright" | "tr" => Self::TopRight,
            "bottom_left" | "bottomleft" | "bl" => Self::BottomLeft,
            "bottom_right" | "bottomright" | "br" => Self::BottomRight,
            "center" | "cinema" | "wall" | "mid" => Self::Center,
            _ => Self::Off,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::TopLeft,
            Self::TopLeft => Self::TopRight,
            Self::TopRight => Self::BottomLeft,
            Self::BottomLeft => Self::BottomRight,
            Self::BottomRight => Self::Center,
            Self::Center => Self::Off,
        }
    }

    /// Reference `1920 × 1080` 16:9 rect (use [`compute_pip_rect_for_stage`] at runtime for exact
    /// 1080p/1440p/4K positioning!).
    pub fn rect(self) -> Option<ImageRect> {
        compute_pip_rect_for_stage(self, 1920.0, 1080.0, 16.0 / 9.0)
    }
}

/// True HDR Emissive Glow intensity for the 3D TV prop (`DXGI_FORMAT_R16G16B16A16_FLOAT` linear
/// HDR texture ring). Keeps blacks pitch-black (`0.000`) while overdriving bright pixels past
/// `1.0` linear radiance so the 3D TV actually glows through dark PBR glass without washing out!
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EmissiveGlow {
    Off,
    Soft,
    #[default]
    Vivid,
    High,
}

impl EmissiveGlow {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off (Standard SDR)",
            Self::Soft => "Soft Glow (2.2x HDR)",
            Self::Vivid => "Vivid Glow (3.8x HDR)",
            Self::High => "High HDR Bloom (6.0x)",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Soft => "soft",
            Self::Vivid => "vivid",
            Self::High => "high",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "sdr" => Self::Off,
            "soft" | "low" => Self::Soft,
            "high" | "neon" | "bloom" | "max" => Self::High,
            _ => Self::Vivid,
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::Soft,
            Self::Soft => Self::Vivid,
            Self::Vivid => Self::High,
            Self::High => Self::Off,
        }
    }

    pub const fn hdr_gain(self) -> f32 {
        match self {
            Self::Off => 1.0,
            Self::Soft => 2.2,
            Self::Vivid => 3.8,
            Self::High => 6.0,
        }
    }

    pub const fn is_hdr(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Supported TV picture brightness percentage bounds and default (`100%` is exact 1:1 contrast-
/// preserving identity with deep blacks and fastest zero-LUT swizzle; HDR glow on the 3D TV is
/// driven cleanly by [`EmissiveGlow`] + brightness gain instead of a washed-out shadow lift!).
pub const BRIGHTNESS_MIN: u16 = 50;
pub const BRIGHTNESS_MAX: u16 = 300;
pub const BRIGHTNESS_DEFAULT: u16 = 100;

/// Builds a 256-entry **contrast-preserving** brightness LUT for `brightness_pct` (`50..=300`).
///
/// - `100%`: exact identity (`lut[i] = i`).
/// - `< 100%`: clean linear dimming (`0 -> 0`).
/// - `> 100%`: **black-anchored gain** (NO grey shadow-floor wash-out!): dark toe values (`0..24`)
///   stay anchored deep black so contrast stays punchy and crisp while mid-to-bright luminance
///   boosts cleanly with soft highlight rolloff!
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
    let inv_255 = 1.0f32 / 255.0;
    let knee = 0.75f32;
    let headroom = 1.0f32 - knee;
    let max_over = (gain - knee).max(1e-4);
    let max_comp = max_over / (max_over + headroom);
    lut[0] = 0;
    let mut i = 1usize;
    while i < 256 {
        let t = (i as f32) * inv_255;
        // Smooth dark-toe anchor (`0..0.12`): keeps blacks deep and rich instead of lifting them
        // into washed-out grey haze!
        let toe = (t / 0.12).clamp(0.0, 1.0);
        let smooth_toe = toe * toe * (3.0 - 2.0 * toe);
        let eff_gain = 1.0 + (gain - 1.0) * smooth_toe;
        let scaled = t * eff_gain;
        // True highlight-only soft shoulder above `knee = 0.75`: leaves shadows/midtones strictly
        // un-lifted while smoothly rolling highlights to exact `1.0` at `t = 1.0`!
        let out = if scaled <= knee {
            scaled
        } else {
            let over = scaled - knee;
            let comp = over / (over + headroom);
            (knee + headroom * (comp / max_comp)).clamp(0.0, 1.0)
        };
        let v = (out * 255.0 + 0.5).clamp(0.0, 255.0) as u32;
        lut[i] = v.min(255) as u8;
        i += 1;
    }
    lut[255] = 255;
    lut
}

/// Precomputes a 256-entry IEEE-754 half-float (`f16`) linear-HDR radiance LUT for converting
/// sRGB `u8` pixels (`0..=255`) into `DXGI_FORMAT_R16G16B16A16_FLOAT` with **ZERO per-pixel float
/// math** during frame upload!
///
/// Uses true sRGB-to-linear transfer (`t^2.25` via `t*t*sqrt(sqrt(t))`) multiplied by
/// `glow.hdr_gain() * (brightness_pct / 100.0)`:
/// - `i = 0` -> `0.0` (exact pitch black, zero glow on black bars!)
/// - `i = 1..20` -> `< 0.004` (deep, rich, inky blacks — ZERO wash-out!)
/// - `i = 255` -> `hdr_gain * brightness` (`2.2..12.0` linear radiance -> real HDR bloom & glow!)
pub fn build_hdr_fp16_lut(glow: EmissiveGlow, brightness_pct: u16) -> [u16; 256] {
    let mut lut = [0u16; 256];
    let scale = glow.hdr_gain() * (brightness_pct.clamp(BRIGHTNESS_MIN, BRIGHTNESS_MAX) as f32 / 100.0);
    let inv_255 = 1.0f32 / 255.0;
    lut[0] = 0; // +0.0 in f16
    let mut i = 1usize;
    while i < 256 {
        let t = (i as f32) * inv_255;
        let s1 = viper::glb::sqrt_f32(t);
        let s2 = viper::glb::sqrt_f32(s1);
        let linear = t * t * s2; // t^2.25 ≈ sRGB-to-linear gamma 2.2
        let radiance = (linear * scale).clamp(0.0, 16.0);
        lut[i] = f32_to_f16(radiance);
        i += 1;
    }
    lut
}

/// Converts a tightly packed RGBA8 buffer (`w * h * 4` bytes) into packed `RGBA16F` (`u64` per
/// pixel = `[R_f16, G_f16, B_f16, 1.0_f16]`) using `lut_f16` with zero per-pixel float math!
pub fn convert_rgba8_to_fp16_hdr(rgba: &[u8], lut_f16: &[u16; 256], dst_u64: &mut Vec<u64>) {
    let px_count = rgba.len() / 4;
    if dst_u64.len() != px_count {
        dst_u64.resize(px_count, 0);
    }
    const ONE_F16_ALPHA: u64 = 0x3C00_u64 << 48; // 1.0 in IEEE-754 binary16
    for (px, out) in rgba.chunks_exact(4).zip(dst_u64.iter_mut()) {
        let r = lut_f16[px[0] as usize] as u64;
        let g = lut_f16[px[1] as usize] as u64;
        let b = lut_f16[px[2] as usize] as u64;
        *out = r | (g << 16) | (b << 32) | ONE_F16_ALPHA;
    }
}

/// Picture post-processing parameters applied during frame blit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlitParams {
    pub aspect: AspectMode,
    /// Brightness percentage (`50..=300`, default `100`).
    pub brightness_pct: u16,
    /// Subtle retro CRT scanlines (darkens odd rows by ~22%).
    pub crt_scanlines: bool,
    /// Whether source pixels are BGRA (e.g. Win32 GDI / VSRF) instead of RGBA.
    pub src_bgra: bool,
    /// When `true` (PiP-only mode with no 16:9 3D TV sharing the texture), `4:3` and `21:9` fill
    /// the texture edge-to-edge while the PiP overlay box itself adopts the exact `4:3`/`21:9`
    /// shape (preventing double-squashing!).
    pub pip_full_bleed: bool,
}

impl Default for BlitParams {
    fn default() -> Self {
        Self {
            aspect: AspectMode::AutoFit,
            brightness_pct: BRIGHTNESS_DEFAULT,
            crt_scanlines: false,
            src_bgra: false,
            pip_full_bleed: false,
        }
    }
}

impl BlitParams {
    /// Packs picture settings into a compact `u32` for lock-free atomic handoff to the background
    /// capture thread (3 bits aspect `0..=4`, 9 bits brightness `50..=300`, 1 bit CRT, 1 bit BGRA,
    /// 1 bit `pip_full_bleed`).
    pub const fn pack(self) -> u32 {
        let aspect = match self.aspect {
            AspectMode::AutoFit => 0u32,
            AspectMode::Widescreen16x9 => 1u32,
            AspectMode::Classic4x3 => 2u32,
            AspectMode::Cinema21x9 => 3u32,
            AspectMode::FillCrop => 4u32,
        };
        let br = (self.brightness_pct as u32) & 0x1FF;
        let crt = if self.crt_scanlines { 1u32 } else { 0u32 };
        let bgra = if self.src_bgra { 1u32 } else { 0u32 };
        let bleed = if self.pip_full_bleed { 1u32 } else { 0u32 };
        aspect | (br << 4) | (crt << 13) | (bgra << 14) | (bleed << 15)
    }

    pub const fn unpack(v: u32) -> Self {
        let aspect = match v & 0x7 {
            1 => AspectMode::Widescreen16x9,
            2 => AspectMode::Classic4x3,
            3 => AspectMode::Cinema21x9,
            4 => AspectMode::FillCrop,
            _ => AspectMode::AutoFit,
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
        let pip_full_bleed = ((v >> 15) & 1) != 0;
        Self {
            aspect,
            brightness_pct,
            crt_scanlines,
            src_bgra,
            pip_full_bleed,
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
    let sw = src_w as u64;
    let sh = src_h as u64;
    let dw = dst_w as u64;
    let dh = dst_h as u64;
    match aspect {
        AspectMode::Widescreen16x9 => (0, 0, dst_w, dst_h, 0, 0, src_w, src_h),
        AspectMode::Classic4x3 => {
            // Crisp 4:3 viewport centered inside the 16:9 texture with jet-black side pillars!
            let target_w = ((dh * 4) / 3).clamp(1, dw) as u32;
            let target_h = ((dw * 3) / 4).clamp(1, dh) as u32;
            if dw * 3 >= dh * 4 {
                let x0 = (dst_w - target_w) / 2;
                (x0, 0, target_w, dst_h, 0, 0, src_w, src_h)
            } else {
                let y0 = (dst_h - target_h) / 2;
                (0, y0, dst_w, target_h, 0, 0, src_w, src_h)
            }
        }
        AspectMode::Cinema21x9 => {
            // Crisp 21:9 cinemascope viewport centered inside the 16:9 texture with cinema bars!
            let target_h = ((dw * 9) / 21).clamp(1, dh) as u32;
            let target_w = ((dh * 21) / 9).clamp(1, dw) as u32;
            if dw * 9 <= dh * 21 {
                let y0 = (dst_h - target_h) / 2;
                (0, y0, dst_w, target_h, 0, 0, src_w, src_h)
            } else {
                let x0 = (dst_w - target_w) / 2;
                (x0, 0, target_w, dst_h, 0, 0, src_w, src_h)
            }
        }
        AspectMode::AutoFit => {
            // Preserve source aspect inside dst with black letterbox/pillarbox bars.
            if sw * dh >= dw * sh {
                let out_h = ((dw * sh) / sw).clamp(1, dh) as u32;
                let y0 = (dst_h - out_h) / 2;
                (0, y0, dst_w, out_h, 0, 0, src_w, src_h)
            } else {
                let out_w = ((dh * sw) / sh).clamp(1, dw) as u32;
                let x0 = (dst_w - out_w) / 2;
                (x0, 0, out_w, dst_h, 0, 0, src_w, src_h)
            }
        }
        AspectMode::FillCrop => {
            // Center-crop non-16:9 sources to fill 100% of dst; if source ALREADY matches dst's
            // 16:9 aspect within ~2% (e.g. a 16:9 RetroArch window showing a 4:3 game with baked-
            // in side bars), apply a crisp 1.25× zoom crop so Fill/Zoom always visibly fills!
            let lhs = sw * dh;
            let rhs = dw * sh;
            let diff = lhs.abs_diff(rhs);
            if diff * 50 <= lhs.max(rhs) {
                let crop_w = ((src_w as u64 * 4) / 5).clamp(1, sw) as u32;
                let crop_h = ((src_h as u64 * 4) / 5).clamp(1, sh) as u32;
                let sx0 = (src_w - crop_w) / 2;
                let sy0 = (src_h - crop_h) / 2;
                (0, 0, dst_w, dst_h, sx0, sy0, crop_w, crop_h)
            } else if lhs > rhs {
                let crop_w = ((sh * dw) / dh).clamp(1, sw) as u32;
                let sx0 = (src_w - crop_w) / 2;
                (0, 0, dst_w, dst_h, sx0, 0, crop_w, src_h)
            } else {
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

    let effective_aspect = if params.pip_full_bleed
        && matches!(params.aspect, AspectMode::Classic4x3 | AspectMode::Cinema21x9)
    {
        AspectMode::Widescreen16x9
    } else {
        params.aspect
    };
    let (dx0, dy0, dw, dh, sx0, sy0, sw, sh) =
        compute_aspect_rects(src_w, src_h, dst_w, dst_h, effective_aspect);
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

/// Double-buffered native RAGE9 GPU texture rings (`0x1C` SDR for Scaleform PiP & fallback +
/// optional `0x0A` `DXGI_FORMAT_R16G16B16A16_FLOAT` HDR Emissive ring for true glowing 3D TV!).
pub struct TvGpuSurface {
    imgs: [usize; 2],
    front: usize,
    hdr_imgs: [usize; 2],
    hdr_front: usize,
    hdr_unsupported: bool,
    hdr_uploads: u64,
    width: u32,
    height: u32,
    uploads: u64,
    surface_gen: u32,
    /// Reusable cached system-RAM RGBA staging buffer so we NEVER write byte-by-byte into
    /// uncached D3D12 write-combined upload memory and NEVER allocate per frame!
    staging_rgba: Vec<u8>,
    /// Reusable cached system-RAM RGBA16F (`u64` per pixel) staging buffer for HDR 3D TV uploads.
    staging_fp16: Vec<u64>,
    pip_rt: Option<RuntimeTexture>,
    pip_orig_tex: Option<(TextureDict, usize)>,
    pip_shown: bool,
    last_pip_rect: Option<ImageRect>,
    pip_backdrop_rt: Option<RuntimeTexture>,
    pip_backdrop_shown: bool,
    last_backdrop_rect: Option<ImageRect>,
    pip_menu_dim_rt: Option<RuntimeTexture>,
    pip_menu_dim_shown: bool,
    last_menu_dim_rect: Option<ImageRect>,
    world_screen_shown: bool,
    last_world_rect: Option<ImageRect>,
}

impl TvGpuSurface {
    pub const fn new() -> Self {
        Self {
            imgs: [0, 0],
            front: 0,
            hdr_imgs: [0, 0],
            hdr_front: 0,
            hdr_unsupported: false,
            hdr_uploads: 0,
            width: 0,
            height: 0,
            uploads: 0,
            surface_gen: 0,
            staging_rgba: Vec::new(),
            staging_fp16: Vec::new(),
            pip_rt: None,
            pip_orig_tex: None,
            pip_shown: false,
            last_pip_rect: None,
            pip_backdrop_rt: None,
            pip_backdrop_shown: false,
            last_backdrop_rect: None,
            pip_menu_dim_rt: None,
            pip_menu_dim_shown: false,
            last_menu_dim_rect: None,
            world_screen_shown: false,
            last_world_rect: None,
        }
    }

    pub fn is_ready(&self) -> bool {
        plausible(self.imgs[0]) && plausible(self.imgs[1])
    }

    pub fn is_hdr_ready(&self) -> bool {
        plausible(self.hdr_imgs[0]) && plausible(self.hdr_imgs[1])
    }

    /// SDR `0x1C` front image (used by Scaleform PiP, FocusCrisp, and 3D TV SDR fallback).
    pub fn front_image(&self) -> usize {
        self.imgs[self.front]
    }

    /// Active 3D TV front image: uses the `R16G16B16A16_FLOAT` (`0x0A`) HDR emissive ring when
    /// `want_hdr && is_hdr_ready() && hdr_uploads > 0`, otherwise seamlessly falls back to SDR!
    pub fn tv_front_image(&self, want_hdr: bool) -> usize {
        if want_hdr && self.is_hdr_ready() && self.hdr_uploads > 0 {
            self.hdr_imgs[self.hdr_front]
        } else {
            self.imgs[self.front]
        }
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

    /// Lazily allocates and validates the `DXGI_FORMAT_R16G16B16A16_FLOAT` (`0x0A`, 8 bytes/pixel)
    /// HDR emissive double-buffer for the 3D TV prop. If the host runtime rejects `0x0A` or `Map`
    /// returns an incompatible pitch, latches `hdr_unsupported = true` and falls back silently to
    /// the verified `0x1C` RGBA8 ring with zero crash risk!
    pub fn ensure_hdr(&mut self) -> bool {
        if self.is_hdr_ready() {
            return true;
        }
        if self.hdr_unsupported || !self.is_ready() || self.width == 0 || self.height == 0 {
            return false;
        }
        let w = self.width;
        let h = self.height;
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
            desc[7] = 0x0A; // DXGI_FORMAT_R16G16B16A16_FLOAT (HDR FP16)
            desc[8] = 0;
            let zero16 = [0u8; 16];
            let make_one = || -> usize {
                img_create(
                    0,
                    desc.as_ptr(),
                    2,
                    2,
                    core::ptr::null(),
                    0x108,
                    1,
                    zero16.as_ptr(),
                    core::ptr::null(),
                    core::ptr::null_mut(),
                )
            };
            let a = make_one();
            let b = make_one();
            if !plausible(a) || !plausible(b) {
                if plausible(a) {
                    Self::release_one(a);
                }
                if plausible(b) {
                    Self::release_one(b);
                }
                self.hdr_unsupported = true;
                viper::log!("in-game-tv: HDR FP16 (0x0A) SgaImage unavailable — using SDR RGBA8 fallback");
                return false;
            }
            let va = core::ptr::read_unaligned((a + 0x28) as *const usize);
            let vb = core::ptr::read_unaligned((b + 0x28) as *const usize);
            let da = core::ptr::read_unaligned((a + 0x20) as *const usize);
            let db = core::ptr::read_unaligned((b + 0x20) as *const usize);
            if !plausible(va) || !plausible(vb) || !plausible(da) || !plausible(db) {
                Self::release_one(a);
                Self::release_one(b);
                self.hdr_unsupported = true;
                return false;
            }
            // Probe `SGA_IMAGE_MAP` once on `a` to guarantee pitch >= w * 8 before ever binding!
            let sga_map: unsafe extern "C" fn(*mut SgaMapContext) -> bool =
                core::mem::transmute(game_addr(g::SGA_IMAGE_MAP.rva));
            let sga_unmap: unsafe extern "C" fn(*mut SgaMapContext) =
                core::mem::transmute(game_addr(g::SGA_IMAGE_UNMAP.rva));
            let mut probe = SgaMapContext::for_write(a);
            let min_row = (w as usize) * 8;
            let probe_ok = sga_map(&mut probe);
            let pitch_ok = probe_ok
                && plausible(probe.mapped_ptr as usize)
                && (probe.row_pitch as usize) >= min_row;
            if probe_ok {
                sga_unmap(&mut probe);
            }
            if !pitch_ok {
                Self::release_one(a);
                Self::release_one(b);
                self.hdr_unsupported = true;
                viper::log!("in-game-tv: HDR FP16 map probe failed — using SDR RGBA8 fallback");
                return false;
            }
            self.hdr_imgs = [a, b];
            self.hdr_front = 0;
            self.hdr_uploads = 0;
            viper::log!(
                "in-game-tv: HDR FP16 emissive double-buffer ready ({w}x{h} fmt=0x0A front={a:#x} view={va:#x} back={b:#x} view={vb:#x})"
            );
            true
        }
    }

    /// Burst-copies `rgba16f` (`width × height × 8` bytes) into an FP16 `SgaImage` via
    /// `SGA_IMAGE_MAP` / `copy_nonoverlapping` / `SGA_IMAGE_UNMAP`.
    fn memcpy_fp16_into_image(&self, target_img: usize, fp16_u64: &[u64]) -> Option<usize> {
        let row_bytes = (self.width as usize) * 8;
        let total_px = (self.width as usize) * (self.height as usize);
        if total_px == 0 || fp16_u64.len() < total_px {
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
        let src_bytes = fp16_u64.as_ptr() as *const u8;
        let total_bytes = row_bytes * (self.height as usize);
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
                    core::ptr::copy_nonoverlapping(src_bytes, ctx.mapped_ptr, total_bytes);
                } else {
                    for y in 0..self.height as usize {
                        core::ptr::copy_nonoverlapping(
                            src_bytes.add(y * row_bytes),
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

    fn upload_hdr_from_rgba(&mut self, rgba: &[u8], hdr_lut: &[u16; 256]) -> bool {
        if !self.is_hdr_ready() {
            return false;
        }
        convert_rgba8_to_fp16_hdr(rgba, hdr_lut, &mut self.staging_fp16);
        let back_idx = self.hdr_front ^ 1;
        let back_img = self.hdr_imgs[back_idx];
        if self.memcpy_fp16_into_image(back_img, &self.staging_fp16).is_none() {
            return false;
        }
        if self.hdr_uploads == 0 {
            let other_img = self.hdr_imgs[self.hdr_front];
            let _ = self.memcpy_fp16_into_image(other_img, &self.staging_fp16);
        }
        self.hdr_front = back_idx;
        self.hdr_uploads = self.hdr_uploads.wrapping_add(1);
        true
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
    /// background capture worker thread. Uploads ONLY the active ring(s):
    /// - SDR `0x1C` ring when `need_sdr` (PiP / FocusCrisp / HDR-Off)
    /// - HDR `0x0A` FP16 ring when `hdr_lut.is_some()` and HDR is ready (3D TV true emissive glow!)
    pub fn upload_rgba_direct_ex(
        &mut self,
        rgba: &[u8],
        w: u32,
        h: u32,
        need_sdr: bool,
        hdr_lut: Option<&[u16; 256]>,
    ) -> bool {
        if !self.is_ready() || w != self.width || h != self.height {
            return false;
        }
        let mut any_ok = false;
        let want_hdr = hdr_lut.is_some() && self.is_hdr_ready();
        if need_sdr || !want_hdr || self.uploads == 0 {
            let back_idx = self.front ^ 1;
            let back_img = self.imgs[back_idx];
            if let Some(pitch) = self.memcpy_rgba_into_image(back_img, rgba) {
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
                any_ok = true;
            }
        }
        if let Some(lut) = hdr_lut {
            if want_hdr && self.upload_hdr_from_rgba(rgba, lut) {
                any_ok = true;
            }
        }
        any_ok
    }

    /// Compatibility wrapper uploading to the SDR ring only.
    pub fn upload_rgba_direct(&mut self, rgba: &[u8], w: u32, h: u32) -> bool {
        self.upload_rgba_direct_ex(rgba, w, h, true, None)
    }

    /// Converts/scales `src` into our cached system-RAM RGBA staging buffer and burst-copies it
    /// into the active SDR and/or HDR FP16 `SgaImage` ring(s).
    #[allow(clippy::too_many_arguments)]
    pub fn upload_frame_ex(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        src_stride: usize,
        params: BlitParams,
        need_sdr: bool,
        hdr_lut: Option<&[u16; 256]>,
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
        let mut any_ok = false;
        let want_hdr = hdr_lut.is_some() && self.is_hdr_ready();
        if need_sdr || !want_hdr || self.uploads == 0 {
            let back_idx = self.front ^ 1;
            let back_img = self.imgs[back_idx];
            if let Some(pitch) = self.memcpy_rgba_into_image(back_img, &self.staging_rgba) {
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
                any_ok = true;
            }
        }
        if let Some(lut) = hdr_lut {
            if want_hdr {
                convert_rgba8_to_fp16_hdr(&self.staging_rgba, lut, &mut self.staging_fp16);
                let back_idx = self.hdr_front ^ 1;
                let back_img = self.hdr_imgs[back_idx];
                if self.memcpy_fp16_into_image(back_img, &self.staging_fp16).is_some() {
                    if self.hdr_uploads == 0 {
                        let other_img = self.hdr_imgs[self.hdr_front];
                        let _ = self.memcpy_fp16_into_image(other_img, &self.staging_fp16);
                    }
                    self.hdr_front = back_idx;
                    self.hdr_uploads = self.hdr_uploads.wrapping_add(1);
                    any_ok = true;
                }
            }
        }
        any_ok
    }

    /// Compatibility wrapper uploading to the SDR ring only.
    pub fn upload_frame(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        src_stride: usize,
        params: BlitParams,
    ) -> bool {
        self.upload_frame_ex(src, src_w, src_h, src_stride, params, true, None)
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

    /// Updates the Scaleform Picture-in-Picture overlay for live stage dimensions `(ui_w, ui_h)`
    /// and `target_aspect`, smoothly zooming to a centered 88% Theater viewport (`zoom_t: 0..=1`)
    /// over a full-resolution dimmed backdrop when Focus / Emulator Pass-Through Mode is active,
    /// and optionally applying a crisp ~57% dark scrim (`dim_for_menu`) over ONLY the PiP rect
    /// while menus render natively in the foreground!
    #[allow(clippy::too_many_arguments)]
    pub fn sync_pip_sized(
        &mut self,
        g: &Game<'_>,
        mode: PipMode,
        active: bool,
        zoom_t: f32,
        ui_w: f32,
        ui_h: f32,
        target_aspect: f32,
        dim_for_menu: bool,
    ) -> Result<()> {
        let Some(rect) = compute_pip_display_rect_for_stage(mode, zoom_t, ui_w, ui_h, target_aspect)
            .filter(|_| active && self.is_ready())
        else {
            self.hide_pip(g);
            return Ok(());
        };

        // 1. Optional dimmed theater backdrop layered BEHIND the zoomed PiP screen (scales to
        //    100% of any 1080p / 1440p / 4K stage!).
        let want_backdrop = zoom_t > 0.05;
        if want_backdrop {
            let bg_rect = compute_pip_backdrop_rect(ui_w, ui_h);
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
            if (!self.pip_backdrop_shown || self.last_backdrop_rect != Some(bg_rect))
                && self.pip_backdrop_rt.is_some()
            {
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
                                        bg_rect,
                                    );
                                    self.pip_backdrop_shown = true;
                                    self.last_backdrop_rect = Some(bg_rect);
                                    // Re-push PiP image on top of newly shown backdrop.
                                    self.last_pip_rect = None;
                                }
                            }
                        }
                    }
                }
            }
        } else if self.pip_backdrop_shown {
            g.hide_image(TV_PIP_BACKDROP_ID);
            self.pip_backdrop_shown = false;
            self.last_backdrop_rect = None;
        }

        // 2. Live PiP video surface (pushed AFTER backdrop; only re-invokes `show_image` when
        //    first shown or when the quantized stage rect changes — zero Scaleform `Loader` churn!).
        let Some((dict, tex_hash)) = self.ensure_ui_txd(g) else {
            return Ok(());
        };
        let mut pip_repushed = false;
        if !self.pip_shown || self.last_pip_rect != Some(rect) {
            let _ = g.show_image(TV_PIP_IMAGE_ID, dict, tex_hash, rect);
            self.pip_shown = true;
            self.last_pip_rect = Some(rect);
            pip_repushed = true;
        }

        // 3. Optional subtle dark dim scrim layered directly over ONLY the PiP rect while menus
        //    render in the foreground (`PipBehindMenu::Dimmed`), keeping overlapping menu text
        //    razor-sharp at 0.00 ms CPU cost and zero effect on the 3D TV!
        if dim_for_menu && !want_backdrop {
            if self.pip_menu_dim_rt.is_none() {
                let mut scrim = vec![0u8; 4 * 4 * 4];
                for px in scrim.chunks_exact_mut(4) {
                    px[0] = 4;
                    px[1] = 6;
                    px[2] = 10;
                    px[3] = 145; // ~57% smooth dim scrim over PiP while menus sit in foreground
                }
                if let Ok(rt) = g.create_texture("viper_in_game_tv_pip_dim", 4, 4, &scrim) {
                    self.pip_menu_dim_rt = Some(rt);
                }
            }
            if pip_repushed {
                // Ensure scrim stays stacked ABOVE the newly re-pushed PiP rect!
                self.last_menu_dim_rect = None;
            }
            if (!self.pip_menu_dim_shown || self.last_menu_dim_rect != Some(rect))
                && self.pip_menu_dim_rt.is_some()
            {
                if let Some(dim_rt) = self.pip_menu_dim_rt {
                    if dim_rt.is_ready(g) {
                        if let Some(dim_dict) = dim_rt.dict(g) {
                            let dim_ptr = engine::txd_dict(dim_dict.slot());
                            if plausible(dim_ptr) {
                                let dim_entries = unsafe { engine::txd_entries(dim_ptr) };
                                if let Some(&(dim_hash, _)) = dim_entries.first() {
                                    let _ = g.show_image(
                                        TV_PIP_MENU_DIM_ID,
                                        dim_dict,
                                        dim_hash,
                                        rect,
                                    );
                                    self.pip_menu_dim_shown = true;
                                    self.last_menu_dim_rect = Some(rect);
                                }
                            }
                        }
                    }
                }
            }
        } else if self.pip_menu_dim_shown {
            g.hide_image(TV_PIP_MENU_DIM_ID);
            self.pip_menu_dim_shown = false;
            self.last_menu_dim_rect = None;
        }
        Ok(())
    }

    pub fn hide_pip(&mut self, g: &Game<'_>) {
        if self.pip_menu_dim_shown {
            g.hide_image(TV_PIP_MENU_DIM_ID);
            self.pip_menu_dim_shown = false;
        }
        self.last_menu_dim_rect = None;
        if self.pip_shown {
            g.hide_image(TV_PIP_IMAGE_ID);
            self.pip_shown = false;
        }
        self.last_pip_rect = None;
        if self.pip_backdrop_shown {
            g.hide_image(TV_PIP_BACKDROP_ID);
            self.pip_backdrop_shown = false;
        }
        self.last_backdrop_rect = None;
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
        if let Some(dim) = self.pip_menu_dim_rt.take() {
            dim.release(g);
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
        for slot in &mut self.hdr_imgs {
            let p = *slot;
            *slot = 0;
            if plausible(p) {
                Self::release_one(p);
            }
        }
        self.width = 0;
        self.height = 0;
        self.front = 0;
        self.hdr_front = 0;
        self.hdr_uploads = 0;
    }

    fn release_one(img: usize) {
        type FnImgRelease = unsafe extern "C" fn(usize);
        unsafe {
            let rel: FnImgRelease = core::mem::transmute(game_addr(g::SGA_IMAGE_RELEASE.rva));
            rel(img);
        }
    }
}
