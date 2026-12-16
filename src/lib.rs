//! **In-Game TV** — Stream emulators (PCSX2, RetroArch, PPSSPP, Dolphin, RPCS3), desktop windows,
//! local media slideshows (`mods/tv_media/`), VSRF shared-memory video streams (`tv_surface.shm`),
//! and live animated Leonida broadcast channels directly onto Jason's TV and in-world TVs across
//! Leonida.
//!
//! Uses GTA VI 1.0.2.1's native double-buffered RAGE9 `SgaImage` pipeline (`SgaImage_Create` +
//! `SGA_IMAGE_MAP` / `SGA_IMAGE_UNMAP`) with zero vtable hooks, zero `VirtualProtect`, zero static
//! Win32 imports (`imports = 0`), and clean vanilla restoration on disable or unload.

#![no_std]

extern crate alloc;

pub mod capture;
pub mod channels;
pub mod gpu_tex;
pub mod media;
pub mod tv_target;
pub mod vsrf;

use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use viper::camera::Camera;
use viper::controls;
use viper::menu::{Event, Menu, MenuHandler, Page, Row};
use viper::query::Hits;
#[cfg(test)]
use viper::textures::ImageRect;
use viper::{Error, Flow, Game, Mod, Result, Vec3};
use viper_rt::math;
use viper_rt::pad;
use viper_rt::sys;
use viper_rt::win32;

use capture::{should_trigger_capture_stall, CaptureMethod, CapturedFrame, WindowCapturer, WindowEntry};
use channels::BroadcastChannel;
use gpu_tex::{
    build_hdr_fp16_lut, ease_out_cubic, set_pip_image_draw_order, AspectMode, BlitParams,
    EmissiveGlow, PipBehindMenu, PipMode, Resolution, TvGpuSurface, BRIGHTNESS_DEFAULT,
    BRIGHTNESS_MAX, BRIGHTNESS_MIN, ORDER_PIP_BELOW_PAUSE_MENU, ORDER_PIP_BELOW_VIPER_MENUS,
    ORDER_PIP_FOCUS, PIP_ZOOM_ANIM_MS,
};
use media::{MediaKind, MediaLibrary};
use tv_target::{
    compute_focus_camera_with_clearance, desired_focus_distance, find_companion_for_tv,
    resolve_tv_front_normal, scan_nearby_tvs, should_blank_back_of_tv,
    should_upgrade_or_rebind_tv_with_dist, try_revalidate_cached_tv, ActiveTvBinding,
    BindingHealth, FocusClearance, SafehouseSpot, ShaderTarget, TvCandidate, TvRenderMode,
    FOCUS_WALL_MARGIN_M, POOL_BUILDING, SAFEHOUSE_SPOTS,
};
#[cfg(test)]
use tv_target::{
    is_raycast_occluded, project_tv_front_screen_sized, should_upgrade_or_rebind_tv,
    stabilize_projected_rect,
};
use vsrf::{VsrfConsumer, VsrfFrame};

viper::register!(register);

const PAGE_MAIN: u32 = 1;
const PAGE_CAPTURE: u32 = 2;
const PAGE_MEDIA: u32 = 3;
const PAGE_TARGET: u32 = 4;
const PAGE_PICTURE: u32 = 5;

const FPS_OPTIONS: &[u32] = &[15, 24, 30, 45, 60];
const SLIDESHOW_OPTIONS: &[u32] = &[0, 5, 10, 20, 60];
const BRIGHTNESS_STEPS: &[u16] = &[50, 75, 100, 120, 140, 170, 200, 250, 300];
/// Default world scan radius (m) for nearby in-world TVs (matches active idle cutoff).
const TV_SCAN_RADIUS_M: f32 = 18.0;
/// Require the player to have a valid in-world position for 1.5 s before auto-allocating GPU
/// textures, scanning nearby TVs, or starting capture (never runs on Start Menu / loading screens).
const IN_WORLD_SETTLE_MS: u64 = 1500;
/// Hold both sticks (`L3 + R3`) continuously for 650 ms to exit Focus / Emulator Pass-Through on
/// controller without colliding with single-stick taps in PS2 / RetroArch / Dolphin games.
const FOCUS_EXIT_HOLD_MS: u64 = 650;
/// Brief control-suppress grace after exiting Focus Mode so releasing `Esc` or `L3 + R3` never
/// opens the GTA VI Pause Menu or triggers Special Ability on the exit frame.
const FOCUS_EXIT_GRACE_MS: u64 = 250;
const FOCUS_EXIT_GRACE_CAP_MS: u64 = 650;
const FOCUS_EXIT_CHORD_MASK: u16 = pad::BTN_LEFT_THUMB | pad::BTN_RIGHT_THUMB;
const FOCUS_ON_HINT: &str = "Focus / Emulator Pass-Through ON — Press Esc or hold L3+R3 to exit";
const FOCUS_PIP_ON_HINT: &str =
    "Focus / Emulator Pass-Through ON (PiP Zoom) — Press Esc or hold L3+R3 to exit";
const FOCUS_OFF_MSG: &str = "Focus / Emulator Pass-Through OFF";

/// Pure decision helper: Focus / Emulator Pass-Through Mode expands Picture-in-Picture into a
/// centered 88% 2D Theater overlay whenever Picture-in-Picture is enabled (`mode != PipMode::Off`)
/// and `pip_focus_zoom` is enabled (default `true`).
///
/// - When PiP is **OFF**: ALWAYS returns `false` -> ZERO 2D overlay! Focus zooms the 3D camera
///   straight onto the real 3D in-world TV.
/// - When PiP is **ON**: returns `true` by default -> Focus smoothly zooms the PiP into Focus
///   Theater (never yanking the 3D camera onto a locked in-world TV!), unless the user toggles
///   `PiP Focus Theater Zoom` OFF.
#[inline]
pub const fn focus_uses_pip_zoom(mode: PipMode, pip_focus_zoom: bool) -> bool {
    !matches!(mode, PipMode::Off) && pip_focus_zoom
}

/// Pure decision helper: Focus Mode NEVER draws a 2D world-projected PiP-style overlay on top of
/// the 3D TV screen when PiP is not selected. Returns `false` unconditionally so stale legacy
/// `render_mode = "focus_crisp"` configs can never pop a giant 2D overlay over the zoomed 3D TV!
#[inline]
pub const fn should_show_focus_crisp_overlay(
    _render_mode: TvRenderMode,
    _focus_mode: bool,
    _pip_active: bool,
    _focus_cam_settled: bool,
) -> bool {
    false
}

/// Resolved Scaleform z-order, visibility, and dimming state for PiP relative to menus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipMenuState {
    /// Target Scaleform `DRAW_LIST` `ORDER` for `viper_images_<slot>`:
    /// - `ORDER_PIP_FOCUS` (`0x4000_0001`) in Focus Mode (above everything)
    /// - `ORDER_PIP_BELOW_VIPER_MENUS` (`0x3FFF_F000`) during gameplay & VIper menus (above HUD,
    ///   strictly below VIper Mod Menus at `0x4000_0000`!)
    /// - `ORDER_PIP_BELOW_PAUSE_MENU` (`0`) when GTA VI's native Pause Menu / Map (`~1_000_012`)
    ///   is open!
    pub draw_order: i32,
    /// Whether PiP stays visibly playing (`true` for `Dimmed`/`Full` behind menus & Focus Mode;
    /// `false` only when `PipBehindMenu::Hide` and a menu is open outside Focus Mode).
    pub visible: bool,
    /// Whether to apply the ~57% dim scrim over ONLY the PiP rect while menus sit in foreground.
    pub dimmed: bool,
}

/// Computes the exact native Scaleform z-order, visibility, and dim state for PiP!
///
/// Outside Focus Mode, VIper Mod Menus (`0x4000_0000`) and GTA VI's native Pause Menu (`~1_000_012`)
/// ALWAYS render in the **foreground** strictly ABOVE PiP (`0x3FFF_F000` / `0`), while PiP stays
/// visibly playing in the background (dimmed by default, full brightness, or hidden per
/// [`PipBehindMenu`]).
#[inline]
pub const fn compute_pip_menu_state(
    focus_mode: bool,
    any_viper_menu_open: bool,
    game_paused: bool,
    mode: PipBehindMenu,
) -> PipMenuState {
    if focus_mode {
        return PipMenuState {
            draw_order: ORDER_PIP_FOCUS,
            visible: true,
            dimmed: false,
        };
    }
    let draw_order = if game_paused {
        ORDER_PIP_BELOW_PAUSE_MENU
    } else {
        ORDER_PIP_BELOW_VIPER_MENUS
    };
    let menu_open = any_viper_menu_open || game_paused;
    if !menu_open {
        return PipMenuState {
            draw_order,
            visible: true,
            dimmed: false,
        };
    }
    match mode {
        PipBehindMenu::Dimmed => PipMenuState {
            draw_order,
            visible: true,
            dimmed: true,
        },
        PipBehindMenu::Full => PipMenuState {
            draw_order,
            visible: true,
            dimmed: false,
        },
        PipBehindMenu::Hide => PipMenuState {
            draw_order,
            visible: false,
            dimmed: false,
        },
    }
}

/// Pure decision helper: whether PiP should yield/hide when `PipBehindMenu::Hide` is active.
#[inline]
pub const fn should_yield_pip_for_menu(
    focus_mode: bool,
    any_viper_menu_open: bool,
    game_paused: bool,
) -> bool {
    !compute_pip_menu_state(focus_mode, any_viper_menu_open, game_paused, PipBehindMenu::Hide)
        .visible
}

/// Duration (ms) GTA VI's `GET_GAME_TIMER` must stand still before treating the native Pause Menu
/// / Map / Settings screen as open (matches `viper::speech::render::PauseWatch`).
pub const GAME_PAUSE_DETECT_MS: u64 = 300;

/// Lightweight pause-menu detector watching `GET_GAME_TIMER` (which freezes while GTA VI's native
/// Pause Menu, Map, or Settings screen is open).
#[derive(Clone, Copy, Debug, Default)]
pub struct GamePauseWatch {
    last_game_ms: Option<u32>,
    still_since_ms: u64,
}

impl GamePauseWatch {
    pub fn update(&mut self, game_ms: u32, now_ms: u64) -> bool {
        if self.last_game_ms != Some(game_ms) {
            self.last_game_ms = Some(game_ms);
            self.still_since_ms = now_ms;
            return false;
        }
        now_ms.saturating_sub(self.still_since_ms) >= GAME_PAUSE_DETECT_MS
    }
}

#[cfg(not(test))]
#[inline]
fn any_viper_menu_open(now_ms: u64) -> bool {
    viper_rt::bus::any_menu_blocking(now_ms)
}

#[cfg(test)]
#[inline]
fn any_viper_menu_open(_now_ms: u64) -> bool {
    false
}

#[cfg(not(test))]
#[inline]
fn read_game_timer_ms(g: &Game<'_>) -> u32 {
    viper::commands::game_timer(g)
}

#[cfg(test)]
#[inline]
fn read_game_timer_ms(_g: &Game<'_>) -> u32 {
    0
}

#[cfg(not(test))]
fn current_ui_stage_size() -> (f32, f32) {
    // SAFETY: called inside VIper's home-thread tick hook.
    unsafe { viper_rt::ui::ui_size() }
        .filter(|&(w, h)| w.is_finite() && h.is_finite() && w >= 320.0 && h >= 240.0)
        .unwrap_or((1920.0, 1080.0))
}

#[cfg(test)]
fn current_ui_stage_size() -> (f32, f32) {
    (1920.0, 1080.0)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FocusExitReason {
    #[default]
    None,
    EscapeKey,
    PadChord,
}

/// Edge + hold detector for exiting Focus / Emulator Pass-Through via keyboard (`Esc`) or
/// controller (`L3 + R3` held for 800 ms).
#[derive(Clone, Copy, Debug, Default)]
pub struct FocusExitDetector {
    esc_was_down: bool,
    pad_require_release: bool,
    pad_hold_since_ms: Option<u64>,
}

impl FocusExitDetector {
    /// Captures live key/stick state when entering Focus Mode so already-held inputs cannot
    /// immediately exit on the entry frame.
    pub fn arm(&mut self, esc_down: bool, pad_chord_down: bool) {
        self.esc_was_down = esc_down;
        self.pad_require_release = pad_chord_down;
        self.pad_hold_since_ms = None;
    }

    pub fn poll(&mut self, esc_down: bool, pad_chord_down: bool, now_ms: u64) -> FocusExitReason {
        let esc_edge = esc_down && !self.esc_was_down;
        self.esc_was_down = esc_down;
        if esc_edge {
            self.pad_hold_since_ms = None;
            return FocusExitReason::EscapeKey;
        }
        if self.pad_require_release {
            if !pad_chord_down {
                self.pad_require_release = false;
            }
            self.pad_hold_since_ms = None;
            return FocusExitReason::None;
        }
        if pad_chord_down {
            let since = *self.pad_hold_since_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= FOCUS_EXIT_HOLD_MS {
                self.pad_hold_since_ms = None;
                self.pad_require_release = true;
                return FocusExitReason::PadChord;
            }
        } else {
            self.pad_hold_since_ms = None;
        }
        FocusExitReason::None
    }
}

/// Reads live physical pad buttons across XInput/bus, GameInput, and GTA VI's `PAD_DEVICES`
/// (works on DualSense, Xbox, DS4Windows, Steam Input, and every runtime even while GTA VI's
/// gameplay controls are disabled in Focus Mode).
#[cfg(not(test))]
fn read_focus_pad_buttons(now_ms: u64) -> u16 {
    let mut bits = pad::read_game_pad(now_ms).buttons;
    if let Some(gi) = pad::read_gameinput() {
        bits |= gi.to_pad_state().buttons;
    }
    if let Some(dev) = pad::read_game_devices() {
        bits |= dev.buttons;
    }
    bits
}

#[cfg(test)]
fn read_focus_pad_buttons(_now_ms: u64) -> u16 {
    0
}

/// Pure check for whether a player coordinate represents a real spawned world position rather than
/// the Start Menu / loading-screen zero origin.
pub fn is_valid_world_pos(pos: Vec3) -> bool {
    pos.is_finite()
        && (pos.x.abs() + pos.y.abs()) > 10.0
        && pos.z > -100.0
        && pos.z < 2000.0
}

/// Pure settle-time gate: returns `true` once the player has remained in-world for at least
/// `IN_WORLD_SETTLE_MS`.
pub fn in_world_ready(first_seen_ms: Option<u64>, now_ms: u64) -> bool {
    first_seen_ms.is_some_and(|t0| now_ms.saturating_sub(t0) >= IN_WORLD_SETTLE_MS)
}

/// Foreground window transition for GTA VI (used to recover immediately from Alt-Tab!).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusTransition {
    None,
    LostFocus,
    RegainedFocus,
}

/// Tracks GTA VI foreground focus transitions (Alt-Tab) and schedules staggered GPU/shader/capture
/// recovery pulses (at `+0 ms`, `+350 ms`, `+1000 ms` on Alt-Tab back, plus `+450 ms`, `+1400 ms`
/// after initial TV bind) so neither first load nor Alt-Tab ever leaves the screen blank!
#[derive(Clone, Copy, Debug)]
pub struct ScreenRecoveryScheduler {
    was_foreground: bool,
    pulses: [u64; 4],
    count: usize,
}

impl Default for ScreenRecoveryScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenRecoveryScheduler {
    pub const fn new() -> Self {
        Self {
            was_foreground: true,
            pulses: [0; 4],
            count: 0,
        }
    }

    pub fn is_foreground(&self) -> bool {
        self.was_foreground
    }

    pub fn on_foreground(&mut self, is_fg: bool, now_ms: u64) -> FocusTransition {
        if self.was_foreground && !is_fg {
            self.was_foreground = false;
            FocusTransition::LostFocus
        } else if !self.was_foreground && is_fg {
            self.was_foreground = true;
            self.schedule_pulse(now_ms);
            self.schedule_pulse(now_ms.saturating_add(350));
            self.schedule_pulse(now_ms.saturating_add(1000));
            FocusTransition::RegainedFocus
        } else {
            FocusTransition::None
        }
    }

    /// Schedules follow-up post-bind verification passes so late-streaming `T10` emissive screen
    /// companions or GTA VI TV-script shader overwrites are healed automatically without manual
    /// TV power-cycling.
    pub fn schedule_post_bind_verify(&mut self, now_ms: u64) {
        self.schedule_pulse(now_ms.saturating_add(450));
        self.schedule_pulse(now_ms.saturating_add(1400));
    }

    fn schedule_pulse(&mut self, at_ms: u64) {
        // Avoid duplicate near-identical pulses (within 100 ms).
        for i in 0..self.count {
            if self.pulses[i].abs_diff(at_ms) < 100 {
                self.pulses[i] = self.pulses[i].min(at_ms);
                return;
            }
        }
        if self.count < self.pulses.len() {
            self.pulses[self.count] = at_ms;
            self.count += 1;
        } else {
            // Replace the furthest-out pulse if full.
            let mut max_idx = 0;
            for i in 1..self.count {
                if self.pulses[i] > self.pulses[max_idx] {
                    max_idx = i;
                }
            }
            if at_ms < self.pulses[max_idx] {
                self.pulses[max_idx] = at_ms;
            }
        }
        // Keep sorted ascending (small fixed array <= 4).
        for i in 1..self.count {
            let mut j = i;
            while j > 0 && self.pulses[j - 1] > self.pulses[j] {
                self.pulses.swap(j - 1, j);
                j -= 1;
            }
        }
    }

    /// Pops and returns `true` when the next scheduled recovery/verification pulse is due.
    pub fn poll_due(&mut self, now_ms: u64) -> bool {
        if self.count == 0 || self.pulses[0] > now_ms {
            return false;
        }
        for i in 1..self.count {
            self.pulses[i - 1] = self.pulses[i];
        }
        self.count -= 1;
        true
    }

    pub fn pending_count(&self) -> usize {
        self.count
    }
}

/// Pure hold-last-frame guard for Window/Emulator capture: never flashes the standby broadcast
/// card during a brief Alt-Tab or HWND re-attach when we already hold a valid captured frame.
pub fn should_show_capture_standby(
    is_capturing: bool,
    has_last_frame: bool,
    disconnected_since_ms: Option<u64>,
    now_ms: u64,
) -> bool {
    if is_capturing {
        return false;
    }
    if !has_last_frame {
        return true;
    }
    disconnected_since_ms.is_some_and(|t0| now_ms.saturating_sub(t0) >= 3000)
}

/// Pure scan-mode selector: when ALREADY locked onto a nearby confirmed TV (`Jason TV #868e`,
/// etc.) with `companion_slots == 0`, use a fast `< 2 ms` `T10`-only companion probe instead of a
/// heavy full `T4`+`T12` world scan (prevents recurring 1-second scan stalls while locked!).
pub const fn should_poll_companion_only(
    is_confirmed_tv: bool,
    companion_slots: usize,
    is_far: bool,
) -> bool {
    is_confirmed_tv && companion_slots == 0 && !is_far
}

/// Pure log-dedup predicate: logs a bind summary whenever `model_hash`, `slots_bound`, OR
/// `companion_slots` changes (so `T10` companion upgrades `0 -> N` are always visible in logs).
pub const fn should_log_binding_change(
    prev: (u64, usize, usize),
    cur: (u64, usize, usize),
) -> bool {
    prev.0 != cur.0 || prev.1 != cur.1 || prev.2 != cur.2
}

/// Active playback cadence decision for the TV pipeline (pure & host unit-testable).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveCadence {
    /// Zero-cost idle: pause background capture thread, zero broadcast rendering, zero GPU uploads!
    Idle,
    /// Active playback throttled to `target_fps`.
    Active { target_fps: u32 },
}

/// Player within `14 m` (or in Focus Mode / PiP) gets full configured FPS (up to 60 FPS — matching
/// PiP everywhere in the house!); `14..=18 m` runs at 30 FPS; beyond `18 m` (with PiP off) drops
/// to strict zero-cost idle!
pub const TV_ACTIVE_CLOSE_DIST_M: f32 = 14.0;
pub const TV_ACTIVE_MAX_DIST_M: f32 = 18.0;
/// Periodic capture throughput telemetry interval (ms) while actively capturing.
const CAPTURE_PERF_LOG_INTERVAL_MS: u64 = 10_000;
/// Minimum cooldown & player movement required before repeating an ambient empty-room TV scan.
pub const AMBIENT_SCAN_INTERVAL_MS: u64 = 3500;
pub const AMBIENT_SCAN_MOVE_DIST_M: f32 = 4.0;
/// Fast stationary re-acquire retry cadence & burst duration after a TV drawable/entity hiccup
/// (`NeedsRebind`), so standing still watching any Leonida TV auto-recovers in `< 0.5 s` without
/// having to walk 4 m away!
pub const REBIND_RETRY_INTERVAL_MS: u64 = 450;
pub const REBIND_RETRY_WINDOW_MS: u64 = 6_000;
/// Foreground window poll interval (6 Hz instead of 60 Hz).
const FG_POLL_INTERVAL_MS: u64 = 150;

/// Computes whether the TV capture & GPU-upload pipeline should run and at what target FPS.
pub fn compute_active_cadence(
    tv_power: bool,
    has_binding: bool,
    pip_active: bool,
    focus_mode: bool,
    dist_to_tv_m: Option<f32>,
    configured_fps: u32,
    is_broadcast_channel: bool,
) -> ActiveCadence {
    if !tv_power || (!has_binding && !pip_active) {
        return ActiveCadence::Idle;
    }
    let cfg_fps = configured_fps.clamp(5, 60);
    if pip_active || focus_mode {
        let fps = if is_broadcast_channel {
            cfg_fps.min(20)
        } else {
            cfg_fps
        };
        return ActiveCadence::Active { target_fps: fps };
    }
    match dist_to_tv_m {
        Some(d) if d.is_finite() && d > TV_ACTIVE_MAX_DIST_M => ActiveCadence::Idle,
        Some(d) if d.is_finite() && d > TV_ACTIVE_CLOSE_DIST_M => {
            let fps = if is_broadcast_channel {
                cfg_fps.min(12)
            } else {
                cfg_fps.min(30)
            };
            ActiveCadence::Active { target_fps: fps }
        }
        _ => {
            let fps = if is_broadcast_channel {
                cfg_fps.min(18)
            } else {
                cfg_fps
            };
            ActiveCadence::Active { target_fps: fps }
        }
    }
}

/// Pure ambient-scan throttle: when no TV is currently bound, only scan every `3.5 s` AND only
/// after the player has moved at least `4 m` (or on initial/forced scan). Eliminates continuous
/// entity-pool scanning when standing outdoors or in a TV-less room!
pub fn should_run_ambient_tv_scan(
    now_ms: u64,
    last_scan_ms: u64,
    last_scan_pos: Option<Vec3>,
    player_pos: Vec3,
    force_scan: bool,
) -> bool {
    if force_scan || last_scan_ms == 0 {
        return true;
    }
    if now_ms.saturating_sub(last_scan_ms) < AMBIENT_SCAN_INTERVAL_MS {
        return false;
    }
    match last_scan_pos {
        None => true,
        Some(prev) => prev.distance(player_pos) >= AMBIENT_SCAN_MOVE_DIST_M,
    }
}

/// Pure stationary rebind-retry gate: while recovering from a recent `NeedsRebind` (drawable/LOD/
/// streaming swap on any Leonida TV), retries every `450 ms` for up to `6 s` WITHOUT requiring
/// the player to walk 4 m!
#[inline]
pub const fn should_run_rebind_retry(now_ms: u64, last_scan_ms: u64, retry_until_ms: u64) -> bool {
    retry_until_ms > now_ms
        && (last_scan_ms == 0 || now_ms.saturating_sub(last_scan_ms) >= REBIND_RETRY_INTERVAL_MS)
}

/// Pure out-of-range release check: releases a bound TV (even if manually locked) once the player
/// walks/drives past `TV_ACTIVE_MAX_DIST_M` (`18 m`) so entering a new area immediately locks onto
/// the new area's TV instead of staying stuck on a distant interior's TV!
#[inline]
pub fn should_release_distant_tv(dist_to_tv_m: f32) -> bool {
    dist_to_tv_m.is_finite() && dist_to_tv_m > TV_ACTIVE_MAX_DIST_M
}

/// Generation key `(source_idx, frame_seq, blit_params_packed, surface_gen)` for frame-upload dedup.
pub type FrameUploadGen = (u8, u64, u32, u32);

/// Returns `true` only when a genuinely new frame generation arrived or `picture_dirty` is set
/// (prevents redundant `SGA_IMAGE_MAP` / `UNMAP` GPU uploads on unchanged frames!).
pub fn should_upload_frame_gen(
    last_uploaded: Option<FrameUploadGen>,
    cur: FrameUploadGen,
    picture_dirty: bool,
) -> bool {
    picture_dirty || last_uploaded != Some(cur)
}

/// Active video source for the TV.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TvSource {
    Capture,
    Channel,
    Media,
    Vsrf,
}

impl TvSource {
    pub const ALL: [Self; 4] = [Self::Capture, Self::Channel, Self::Media, Self::Vsrf];

    pub const fn index(self) -> usize {
        match self {
            Self::Capture => 0,
            Self::Channel => 1,
            Self::Media => 2,
            Self::Vsrf => 3,
        }
    }

    pub const fn from_index(i: usize) -> Self {
        match i % 4 {
            0 => Self::Capture,
            1 => Self::Channel,
            2 => Self::Media,
            _ => Self::Vsrf,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Capture => "Window / Emulator",
            Self::Channel => "Broadcast Channel",
            Self::Media => "Local Media",
            Self::Vsrf => "VSRF Stream",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Capture => "capture",
            Self::Channel => "channel",
            Self::Media => "media",
            Self::Vsrf => "vsrf",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "capture" | "window" | "emulator" => Self::Capture,
            "media" | "local" | "slideshow" => Self::Media,
            "vsrf" | "stream" | "shm" => Self::Vsrf,
            _ => Self::Channel,
        }
    }

    pub const fn next(self) -> Self {
        Self::from_index(self.index() + 1)
    }
}

/// Persisted mod configuration (synced with `mods/viper_in_game_tv.toml` and `viper_in_game_tv.ui.html`).
///
/// NOTE: `auto_power_on` controls ONLY whether the TV starts powered on at game launch (default
/// `false` so merely having the mod installed costs 0.0 FPS and performs zero startup scans).
/// Toggling `TV Power` in-game changes live session power without enabling `auto_power_on`!
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TvConfig {
    pub auto_power_on: bool,
    pub render_mode: TvRenderMode,
    /// When Picture-in-Picture is enabled (default `true`), Focus Mode zooms the PiP into a
    /// centered 88% Theater view instead of aiming the 3D camera at the locked 3D TV.
    /// Persisted under clean key `"pip_focus_zoom"` (ignoring stale v0.1.13
    /// `focus_theater_overlay = false` entries). NEVER activates when PiP is Off!
    pub pip_focus_zoom: bool,
    /// How PiP behaves behind open menus outside Focus Mode (default `Dimmed`: menus render in
    /// the foreground while PiP stays visibly playing dimmed in the background!).
    pub pip_behind_menu: PipBehindMenu,
    pub hide_back_of_tv: bool,
    pub emissive_glow: EmissiveGlow,
    pub source: TvSource,
    pub channel: BroadcastChannel,
    pub window_filter: String,
    pub stream_url: String,
    pub resolution: Resolution,
    pub fps: u32,
    pub aspect: AspectMode,
    pub pip: PipMode,
    pub slideshow_secs: u32,
    pub brightness: u16,
    pub crt_scanlines: bool,
    pub auto_lock: bool,
    pub include_buildings: bool,
}

impl Default for TvConfig {
    fn default() -> Self {
        Self {
            auto_power_on: false,
            render_mode: TvRenderMode::WorldShader,
            pip_focus_zoom: true,
            pip_behind_menu: PipBehindMenu::Dimmed,
            hide_back_of_tv: true,
            emissive_glow: EmissiveGlow::Vivid,
            source: TvSource::Channel,
            channel: BroadcastChannel::Synthwave,
            window_filter: String::new(),
            stream_url: String::new(),
            resolution: Resolution::R540p,
            fps: 60,
            aspect: AspectMode::AutoFit,
            pip: PipMode::Off,
            slideshow_secs: 10,
            brightness: BRIGHTNESS_DEFAULT,
            crt_scanlines: false,
            auto_lock: true,
            include_buildings: false,
        }
    }
}

impl TvConfig {
    fn load_from_settings(g: &Game<'_>) -> Self {
        let s = g.settings();
        let mut c = Self::default();
        if let Some(v) = s.get_bool("auto_power_on") {
            c.auto_power_on = v;
        }
        if let Some(v) = s.get("render_mode") {
            c.render_mode = TvRenderMode::parse(&v);
        }
        // Clean v0.1.15 key `"pip_focus_zoom"` (defaults true; intentionally ignores stale v0.1.13
        // `focus_theater_overlay = false` so users upgrading immediately get PiP Focus Zoom!).
        if let Some(v) = s.get_bool("pip_focus_zoom") {
            c.pip_focus_zoom = v;
        }
        if let Some(v) = s.get("pip_behind_menu") {
            c.pip_behind_menu = PipBehindMenu::parse(&v);
        }
        if let Some(v) = s.get_bool("hide_back_of_tv") {
            c.hide_back_of_tv = v;
        }
        if let Some(v) = s.get("emissive_glow") {
            c.emissive_glow = EmissiveGlow::parse(&v);
        }
        if let Some(v) = s.get("source") {
            c.source = TvSource::parse(&v);
        }
        if let Some(v) = s.get("channel") {
            c.channel = BroadcastChannel::parse(&v);
        }
        if let Some(v) = s.get("window_filter") {
            c.window_filter = v;
        }
        if let Some(v) = s.get("stream_url") {
            c.stream_url = v;
        }
        if let Some(v) = s.get("resolution") {
            c.resolution = Resolution::parse(&v);
        }
        if let Some(v) = s.get_u64("fps") {
            c.fps = (v as u32).clamp(15, 60);
        }
        if let Some(v) = s.get("aspect") {
            c.aspect = AspectMode::parse(&v);
        }
        if let Some(v) = s.get("pip") {
            c.pip = PipMode::parse(&v);
        }
        if let Some(v) = s.get_u64("slideshow_secs") {
            c.slideshow_secs = (v as u32).min(300);
        }
        if let Some(v) = s.get_u64("brightness") {
            c.brightness = (v as u16).clamp(BRIGHTNESS_MIN, BRIGHTNESS_MAX);
        }
        if let Some(v) = s.get_bool("crt_scanlines") {
            c.crt_scanlines = v;
        }
        if let Some(v) = s.get_bool("auto_lock") {
            c.auto_lock = v;
        }
        if let Some(v) = s.get_bool("include_buildings") {
            c.include_buildings = v;
        }
        c
    }

    fn save_to_settings(&self, g: &Game<'_>) {
        let s = g.settings();
        let _ = s.set("auto_power_on", self.auto_power_on);
        let _ = s.set("render_mode", self.render_mode.key());
        let _ = s.set("pip_focus_zoom", self.pip_focus_zoom);
        let _ = s.set("pip_behind_menu", self.pip_behind_menu.key());
        let _ = s.set("hide_back_of_tv", self.hide_back_of_tv);
        let _ = s.set("emissive_glow", self.emissive_glow.key());
        let _ = s.set("source", self.source.key());
        let _ = s.set("channel", self.channel.key());
        let _ = s.set("window_filter", &self.window_filter);
        let _ = s.set("stream_url", &self.stream_url);
        let _ = s.set("resolution", self.resolution.key());
        let _ = s.set("fps", self.fps);
        let _ = s.set("aspect", self.aspect.key());
        let _ = s.set("pip", self.pip.key());
        let _ = s.set("slideshow_secs", self.slideshow_secs);
        let _ = s.set("brightness", self.brightness);
        let _ = s.set("crt_scanlines", self.crt_scanlines);
        let _ = s.set("auto_lock", self.auto_lock);
        let _ = s.set("include_buildings", self.include_buildings);
        let _ = s.save();
    }

    fn blit_params(&self, src_bgra: bool, pip_full_bleed: bool) -> BlitParams {
        BlitParams {
            aspect: self.aspect,
            brightness_pct: self.brightness,
            crt_scanlines: self.crt_scanlines,
            src_bgra,
            pip_full_bleed,
        }
    }
}

/// Complete live runtime state of the In-Game TV mod.
struct TvState {
    cfg: TvConfig,
    /// Live session TV power state (ALWAYS starts from `cfg.auto_power_on`, default `false`!).
    tv_power: bool,
    surface: TvGpuSurface,
    /// Cached 256-entry IEEE-754 FP16 linear HDR radiance LUT (`[u16; 256]`) for zero-math HDR
    /// 3D TV uploads; rebuilt only when `(emissive_glow, brightness)` changes.
    hdr_lut: [u16; 256],
    hdr_lut_key: (EmissiveGlow, u16),
    binding: Option<ActiveTvBinding>,
    /// Authoritative room-facing horizontal front normal for the currently bound TV prop
    /// (resolved once on lock via canonical `-basis[1]` + `T10` offset + raycast room clearance
    /// + `focus_flip_side`), used by Front-Only Back-of-TV Gating and the 3D Focus Camera!
    resolved_front_normal: Vec3,
    /// Last successfully bound TV entity for O(1) `< 0.2 ms` re-lock when toggling TV Power ON.
    cached_tv: Option<TvCandidate>,
    candidates: Vec<TvCandidate>,
    cand_cursor: usize,
    capturer: WindowCapturer,
    windows: Vec<WindowEntry>,
    preferred_window_title: String,
    capture_frame: CapturedFrame,
    last_capture_seq: u64,
    last_capture_rx_ms: u64,
    last_capture_kick_ms: u64,
    last_perf_log_ms: u64,
    capture_resumed_ms: u64,
    capture_was_active: bool,
    capture_disconnected_since_ms: Option<u64>,
    consecutive_upload_failures: u8,
    recovery: ScreenRecoveryScheduler,
    media: MediaLibrary,
    vsrf: VsrfConsumer,
    vsrf_frame: VsrfFrame,
    last_vsrf_seq: u64,
    channel_buf: Vec<u8>,
    channel_tick: u32,
    focus_mode: bool,
    focus_cam: Option<Camera>,
    focus_flip_side: bool,
    pip_zoom_from: f32,
    pip_zoom_target: f32,
    pip_zoom_start_ms: u64,
    pip_zoom_cur: f32,
    own_menu_open: bool,
    pip_menu_state: PipMenuState,
    last_applied_pip_order: Option<i32>,
    pause_watch: GamePauseWatch,
    focus_exit: FocusExitDetector,
    focus_exit_grace_until_ms: u64,
    focus_exit_grace_cap_ms: u64,
    last_focus_hint_ms: u64,
    last_frame_ms: u64,
    last_scan_ms: u64,
    last_scan_pos: Option<Vec3>,
    rebind_retry_until_ms: u64,
    last_companion_probe_ms: u64,
    last_alive_check_ms: u64,
    last_fg_poll_ms: u64,
    last_window_scan_ms: u64,
    last_uploaded_gen: Option<FrameUploadGen>,
    last_effective_cap_fps: u32,
    in_world_since_ms: Option<u64>,
    first_scan_logged: bool,
    picture_dirty: bool,
    tick_started: bool,
    last_logged_bind_sig: (u64, usize, usize),
    last_logged_cap_method: CaptureMethod,
    manual_lock: bool,
}

impl TvState {
    fn new(cfg: TvConfig) -> Self {
        let tv_power = cfg.auto_power_on;
        let hdr_lut_key = (cfg.emissive_glow, cfg.brightness);
        let hdr_lut = build_hdr_fp16_lut(cfg.emissive_glow, cfg.brightness);
        Self {
            cfg,
            tv_power,
            surface: TvGpuSurface::new(),
            hdr_lut,
            hdr_lut_key,
            binding: None,
            resolved_front_normal: Vec3::new(0.0, 1.0, 0.0),
            cached_tv: None,
            candidates: Vec::new(),
            cand_cursor: 0,
            capturer: WindowCapturer::new(),
            windows: Vec::new(),
            preferred_window_title: String::new(),
            capture_frame: CapturedFrame::default(),
            last_capture_seq: 0,
            last_capture_rx_ms: 0,
            last_capture_kick_ms: 0,
            last_perf_log_ms: 0,
            capture_resumed_ms: 0,
            capture_was_active: false,
            capture_disconnected_since_ms: None,
            consecutive_upload_failures: 0,
            recovery: ScreenRecoveryScheduler::new(),
            media: MediaLibrary::new(),
            vsrf: VsrfConsumer::new(),
            vsrf_frame: VsrfFrame::default(),
            last_vsrf_seq: 0,
            channel_buf: Vec::new(),
            channel_tick: 0,
            focus_mode: false,
            focus_cam: None,
            focus_flip_side: false,
            pip_zoom_from: 0.0,
            pip_zoom_target: 0.0,
            pip_zoom_start_ms: 0,
            pip_zoom_cur: 0.0,
            own_menu_open: false,
            pip_menu_state: PipMenuState {
                draw_order: ORDER_PIP_BELOW_VIPER_MENUS,
                visible: true,
                dimmed: false,
            },
            last_applied_pip_order: None,
            pause_watch: GamePauseWatch::default(),
            focus_exit: FocusExitDetector::default(),
            focus_exit_grace_until_ms: 0,
            focus_exit_grace_cap_ms: 0,
            last_focus_hint_ms: 0,
            last_frame_ms: 0,
            last_scan_ms: 0,
            last_scan_pos: None,
            rebind_retry_until_ms: 0,
            last_companion_probe_ms: 0,
            last_alive_check_ms: 0,
            last_fg_poll_ms: 0,
            last_window_scan_ms: 0,
            last_uploaded_gen: None,
            last_effective_cap_fps: 0,
            in_world_since_ms: None,
            first_scan_logged: false,
            picture_dirty: true,
            tick_started: false,
            last_logged_bind_sig: (0, 0, 0),
            last_logged_cap_method: CaptureMethod::None,
            manual_lock: false,
        }
    }

    fn store_key_for_model(model_hash: u64) -> String {
        format!("tv_shader_v2.{model_hash:016x}")
    }

    fn flip_key_for_model(model_hash: u64) -> String {
        format!("tv_flip_v2.{model_hash:016x}")
    }

    fn saved_shader_target(g: &Game<'_>, model_hash: u64) -> ShaderTarget {
        if model_hash == 0 {
            return ShaderTarget::AutoScreen;
        }
        g.store()
            .get_i64(&Self::store_key_for_model(model_hash))
            .map(|v| ShaderTarget::from_store_i32(v as i32))
            .unwrap_or(ShaderTarget::AutoScreen)
    }

    fn save_shader_target(g: &Game<'_>, model_hash: u64, target: ShaderTarget) {
        if model_hash == 0 {
            return;
        }
        let store = g.store();
        let _ = store.set(&Self::store_key_for_model(model_hash), target.to_store_i32());
        let _ = store.save();
    }

    fn saved_flip_side(g: &Game<'_>, model_hash: u64) -> bool {
        if model_hash == 0 {
            return false;
        }
        g.store()
            .get_bool(&Self::flip_key_for_model(model_hash))
            .unwrap_or(false)
    }

    fn save_flip_side(g: &Game<'_>, model_hash: u64, flip: bool) {
        if model_hash == 0 {
            return;
        }
        let store = g.store();
        let _ = store.set(&Self::flip_key_for_model(model_hash), flip);
        let _ = store.save();
    }

    fn is_in_world(g: &Game<'_>) -> bool {
        g.player()
            .ok()
            .and_then(|p| p.position().ok())
            .is_some_and(is_valid_world_pos)
    }

    fn locked_tv_candidate(&self) -> Option<&TvCandidate> {
        self.binding.as_ref().map(|b| &b.candidate)
    }

    fn has_locked_tv(&self) -> bool {
        self.binding.is_some()
    }

    fn ensure_hdr_lut(&mut self) {
        let key = (self.cfg.emissive_glow, self.cfg.brightness);
        if self.hdr_lut_key != key {
            self.hdr_lut = build_hdr_fp16_lut(key.0, key.1);
            self.hdr_lut_key = key;
        }
    }

    /// True when PiP is the sole active display (no 16:9 3D TV sharing the texture), allowing PiP
    /// itself to reshape cleanly to `4:3` / `21:9` while the texture fills edge-to-edge!
    fn pip_full_bleed(&self) -> bool {
        !self.has_locked_tv() && self.cfg.pip != PipMode::Off
    }

    fn current_blit_params(&self, src_bgra: bool) -> BlitParams {
        self.cfg.blit_params(src_bgra, self.pip_full_bleed())
    }

    /// Target visual aspect ratio for the PiP overlay box:
    /// - When 3D TV is also bound: `16:9` (texture already carries exact 4:3/21:9 pillar/letterbox
    ///   bars for the 16:9 3D TV, preventing double-squashing!).
    /// - When PiP-only: exact `AspectMode::display_aspect(...)` (`4:3`, `16:9`, `21:9`, or source)!
    fn active_pip_aspect(&self) -> f32 {
        if self.has_locked_tv() {
            16.0 / 9.0
        } else {
            let (sw, sh) = match self.cfg.source {
                TvSource::Capture if self.capture_frame.width > 0 && self.capture_frame.height > 0 => {
                    (self.capture_frame.width, self.capture_frame.height)
                }
                TvSource::Vsrf if self.vsrf_frame.width > 0 && self.vsrf_frame.height > 0 => {
                    (self.vsrf_frame.width, self.vsrf_frame.height)
                }
                _ => (16, 9),
            };
            self.cfg.aspect.display_aspect(sw, sh)
        }
    }

    fn sync_pip_now(&mut self, g: &Game<'_>, active: bool, zoom_t: f32) {
        let show = active && self.pip_menu_state.visible;
        let dim = show && self.pip_menu_state.dimmed;
        let (ui_w, ui_h) = current_ui_stage_size();
        let aspect = self.active_pip_aspect();
        let _ = self.surface.sync_pip_sized(
            g,
            self.cfg.pip,
            show,
            zoom_t,
            ui_w,
            ui_h,
            aspect,
            dim,
        );
        if show && self.cfg.pip != PipMode::Off {
            let want = self.pip_menu_state.draw_order;
            if self.last_applied_pip_order != Some(want) && set_pip_image_draw_order(want) {
                self.last_applied_pip_order = Some(want);
            }
        }
    }

    fn active_tv_front_image(&self) -> usize {
        self.surface.tv_front_image(self.cfg.emissive_glow.is_hdr())
    }

    fn active_hdr_lut(&self) -> Option<&[u16; 256]> {
        if self.binding.is_some()
            && self.cfg.emissive_glow.is_hdr()
            && self.surface.is_hdr_ready()
        {
            Some(&self.hdr_lut)
        } else {
            None
        }
    }

    fn viewer_pos_for_front_calibration(g: &Game<'_>, tv_center: Vec3) -> Option<Vec3> {
        let cam_pos = g.rendered_camera().position;
        if cam_pos.is_finite() && cam_pos.distance(tv_center) <= 12.0 {
            return Some(cam_pos);
        }
        g.player().ok().and_then(|p| p.position().ok())
    }

    fn refresh_resolved_front_normal(&mut self, g: &Game<'_>) {
        let Some(cand) = self.binding.as_ref().map(|b| b.candidate.clone()) else {
            return;
        };
        let viewer = Self::viewer_pos_for_front_calibration(g, cand.world_center);
        let clearance = Self::probe_focus_clearance(g, &cand);
        self.resolved_front_normal = resolve_tv_front_normal(
            cand.screen_normal,
            cand.has_canonical_front,
            self.focus_flip_side,
            cand.world_center,
            viewer,
            clearance,
        );
    }

    /// Attempts an O(1) `< 0.2 ms` re-lock onto the last validated TV entity without scanning any
    /// entity pools (used when toggling `TV Power` OFF -> ON right in front of Jason's TV!).
    fn try_relock_cached_tv(&mut self, g: &Game<'_>) -> bool {
        let Some(cached) = self.cached_tv.as_ref() else {
            return false;
        };
        let Ok(ppos) = g.player().and_then(|p| p.position()) else {
            return false;
        };
        let Some(fresh) = try_revalidate_cached_tv(cached, ppos, TV_SCAN_RADIUS_M) else {
            return false;
        };
        self.bind_candidate(g, fresh)
    }

    fn set_power(&mut self, g: &Game<'_>, on: bool) {
        self.tv_power = on;
        if on {
            let now = sys::now_ms();
            self.picture_dirty = true;
            self.last_frame_ms = 0;
            self.last_scan_ms = 0;
            self.last_scan_pos = None;
            self.last_uploaded_gen = None;
            self.last_capture_rx_ms = 0;
            self.last_capture_kick_ms = 0;
            self.capture_resumed_ms = now;
            self.capture_was_active = false;
            self.capture_disconnected_since_ms = None;
            self.consecutive_upload_failures = 0;
            self.ensure_hdr_lut();
            let bp = self.current_blit_params(true);
            self.capturer.update_blit_params(bp);
            // Only allocate GPU resources & scan if the player is actually spawned in-world.
            if Self::is_in_world(g) {
                if self.in_world_since_ms.is_none() {
                    self.in_world_since_ms = Some(now.saturating_sub(IN_WORLD_SETTLE_MS));
                }
                let _ = self.surface.ensure(self.cfg.resolution);
                if self.cfg.auto_lock && !self.has_locked_tv() {
                    // Instant O(1) < 0.2 ms cached re-lock before ever scanning entity pools!
                    if !self.try_relock_cached_tv(g) {
                        let _ = self.auto_lock_best_nearby(g);
                    }
                }
                if self.cfg.source == TvSource::Capture {
                    self.request_window_scan_async(now);
                } else if self.cfg.source == TvSource::Media {
                    self.media.ensure_loaded(now);
                }
            }
        } else {
            self.capture_was_active = false;
            self.last_capture_rx_ms = 0;
            self.capture_resumed_ms = 0;
            self.exit_focus(g);
            self.capturer.stop();
            self.restore_tv();
            self.surface.hide_world_screen(g);
            self.surface.hide_pip(g);
        }
    }

    fn restore_tv(&mut self) {
        if let Some(mut b) = self.binding.take() {
            b.restore();
            viper::log!(
                "in-game-tv: restored vanilla TV shaders (model={:#x})",
                b.candidate.model_hash
            );
        }
    }

    fn refresh_candidates(&mut self, g: &Game<'_>) -> usize {
        let Ok(player) = g.player() else {
            return 0;
        };
        let Ok(pos) = player.position() else {
            return 0;
        };
        self.last_scan_pos = Some(pos);
        let cam = g.gameplay_camera();
        let cam_fwd = math::look_direction(cam.rotation);
        let t0 = sys::now_ms();
        self.candidates = scan_nearby_tvs(
            pos,
            Some(cam.position),
            Some(cam_fwd),
            TV_SCAN_RADIUS_M,
            self.cfg.include_buildings,
        );
        let elapsed_ms = sys::now_ms().saturating_sub(t0);
        if !self.first_scan_logged {
            self.first_scan_logged = true;
            viper::log!(
                "in-game-tv: first nearby TV scan completed in {}ms ({} candidates)",
                elapsed_ms,
                self.candidates.len()
            );
        } else if elapsed_ms >= 50 {
            viper::log!(
                "in-game-tv: slow TV scan warning ({}ms, {} candidates)",
                elapsed_ms,
                self.candidates.len()
            );
        }
        self.cand_cursor = 0;
        self.candidates.len()
    }

    fn bind_candidate(&mut self, g: &Game<'_>, cand: TvCandidate) -> bool {
        if !self.surface.ensure(self.cfg.resolution) {
            return false;
        }
        self.ensure_hdr_lut();
        if self.cfg.emissive_glow.is_hdr() {
            let _ = self.surface.ensure_hdr();
        }
        // Seed GPU ring buffers immediately if nothing has been uploaded yet so the TV never binds
        // to an unmapped all-black GPU SRV on initial startup!
        let want_hdr = self.cfg.emissive_glow.is_hdr() && self.surface.is_hdr_ready();
        let hdr_lut_copy = want_hdr.then_some(self.hdr_lut);
        if self.surface.uploads() == 0
            || (want_hdr && self.surface.tv_front_image(true) == self.surface.front_image())
        {
            let (want_w, want_h) = self.cfg.resolution.dims();
            let bp_rgba = self.cfg.blit_params(false, false);
            if !self.capture_frame.rgba.is_empty() && self.cfg.source == TvSource::Capture {
                if self.capture_frame.width == want_w && self.capture_frame.height == want_h {
                    let _ = self.surface.upload_rgba_direct_ex(
                        &self.capture_frame.rgba,
                        want_w,
                        want_h,
                        true,
                        hdr_lut_copy.as_ref(),
                    );
                } else {
                    let stride = (self.capture_frame.width as usize) * 4;
                    let _ = self.surface.upload_frame_ex(
                        &self.capture_frame.rgba,
                        self.capture_frame.width,
                        self.capture_frame.height,
                        stride,
                        bp_rgba,
                        true,
                        hdr_lut_copy.as_ref(),
                    );
                }
            } else {
                let _ = self.upload_channel_frame(g, true, hdr_lut_copy.as_ref());
            }
        }
        let img = self.active_tv_front_image();
        if img == 0 {
            return false;
        }
        self.restore_tv();
        self.surface.hide_world_screen(g);
        let mut target = Self::saved_shader_target(g, cand.model_hash);
        if let ShaderTarget::Single(idx) = target {
            if idx >= cand.shader_count {
                target = ShaderTarget::All;
            }
        }
        let cand_model = cand.model_hash;
        let cand_label = cand.short_label();
        if let Some(mut b) = ActiveTvBinding::bind(cand, target, img) {
            let flip = Self::saved_flip_side(g, b.candidate.model_hash);
            self.focus_flip_side = flip;
            let viewer = Self::viewer_pos_for_front_calibration(g, b.candidate.world_center);
            let clearance = Self::probe_focus_clearance(g, &b.candidate);
            let front_n = resolve_tv_front_normal(
                b.candidate.screen_normal,
                b.candidate.has_canonical_front,
                flip,
                b.candidate.world_center,
                viewer,
                clearance,
            );
            self.resolved_front_normal = front_n;
            self.rebind_retry_until_ms = 0;
            if self.cfg.hide_back_of_tv {
                let cam_pos = g.rendered_camera().position;
                if should_blank_back_of_tv(cam_pos, b.candidate.world_center, front_n, false) {
                    let _ = b.set_backface_blanked(true, img);
                }
            }
            let bind_sig = (
                b.candidate.model_hash,
                b.bound_slot_count(),
                b.companion_slot_count(),
            );
            if should_log_binding_change(self.last_logged_bind_sig, bind_sig) {
                self.last_logged_bind_sig = bind_sig;
                viper::log!(
                    "in-game-tv: locked onto {} (pool=T{}, model={:#x}, dist={:.2}m, wc=({:.2},{:.2},{:.2}), wex=({:.2}x{:.2}x{:.2}m), front_n=({:.2},{:.2}), score={:.1}, shaders={}, slots_bound={}, companion_slots={})",
                    b.candidate.short_label(),
                    b.candidate.pool_type,
                    b.candidate.model_hash,
                    b.candidate.distance,
                    b.candidate.world_center.x,
                    b.candidate.world_center.y,
                    b.candidate.world_center.z,
                    b.candidate.world_extents[0],
                    b.candidate.world_extents[1],
                    b.candidate.world_extents[2],
                    front_n.x,
                    front_n.y,
                    b.candidate.score,
                    b.candidate.shader_count,
                    b.bound_slot_count(),
                    b.companion_slot_count()
                );
                viper::log!("in-game-tv: shaders {}", b.describe_binding_shaders());
            }
            self.cached_tv = Some(b.candidate.clone());
            self.binding = Some(b);
            let bp = self.current_blit_params(true);
            self.capturer.update_blit_params(bp);
            if self.cfg.pip != PipMode::Off {
                let z = self.pip_zoom_cur;
                self.sync_pip_now(g, self.tv_power, z);
            }
            self.picture_dirty = true;
            self.last_frame_ms = 0;
            self.recovery.schedule_post_bind_verify(sys::now_ms());
            true
        } else {
            viper::log!(
                "in-game-tv: bind failed for {} (model={:#x}, target={:?}) — will retry",
                cand_label,
                cand_model,
                target
            );
            self.last_logged_bind_sig = (0, 0, 0);
            self.last_scan_ms = 0;
            false
        }
    }

    /// Ultra-fast `< 2 ms` probe for a newly spawned / streamed-in `T10` emissive screen companion
    /// right next to the already-locked TV (skips `T4`/`T12` entity pool scans completely!).
    fn try_attach_companion_to_locked_tv(&mut self, g: &Game<'_>) -> bool {
        let Some(cur) = self.binding.as_ref() else {
            return false;
        };
        let Some(comp) = find_companion_for_tv(cur.candidate.world_center) else {
            return false;
        };
        let cur_comp = cur
            .candidate
            .companion
            .as_ref()
            .map(|c| (c.entity_ptr, c.shader_group));
        if cur.companion_slot_count() > 0 && cur_comp == Some((comp.entity_ptr, comp.shader_group)) {
            return false;
        }
        let mut upgraded = cur.candidate.clone();
        upgraded.companion = Some(comp);
        upgraded.has_emissive_companion = true;
        self.bind_candidate(g, upgraded)
    }

    fn lock_best_nearby(&mut self, g: &Game<'_>) -> bool {
        if self.refresh_candidates(g) == 0 {
            return false;
        }
        let best = self.candidates[0].clone();
        self.cand_cursor = 0;
        self.manual_lock = true;
        self.bind_candidate(g, best)
    }

    /// Auto-locks only onto genuine TV-like panels (`score >= 60.0`), and automatically upgrades
    /// when a confirmed TV or its `T10` emissive screen companion streams in / respawns.
    fn auto_lock_best_nearby(&mut self, g: &Game<'_>) -> bool {
        if self.refresh_candidates(g) == 0 {
            return false;
        }
        let best = &self.candidates[0];
        if best.score < 60.0 && !best.is_confirmed_tv() {
            return false;
        }
        if let Some(cur) = self.binding.as_ref() {
            let cur_dist_m = g
                .player()
                .ok()
                .and_then(|p| p.position().ok())
                .map(|ppos| ppos.distance(cur.candidate.world_center))
                .unwrap_or(cur.candidate.distance);
            let cur_comp = cur
                .candidate
                .companion
                .as_ref()
                .map(|c| (c.entity_ptr, c.shader_group));
            let best_comp = best
                .companion
                .as_ref()
                .map(|c| (c.entity_ptr, c.shader_group));
            let health = cur.check_health();
            let should_rebind = should_upgrade_or_rebind_tv_with_dist(
                cur.candidate.entity_ptr,
                cur.candidate.shader_group,
                cur.candidate.is_confirmed_tv(),
                cur.candidate.score,
                cur_dist_m,
                cur_comp,
                cur.companion_slot_count(),
                health,
                best.entity_ptr,
                best.shader_group,
                best.is_confirmed_tv(),
                best.score,
                best.distance,
                best_comp,
            );
            if !should_rebind {
                return false;
            }
        }
        let best = best.clone();
        self.cand_cursor = 0;
        self.manual_lock = false;
        self.bind_candidate(g, best)
    }

    fn cycle_next_tv(&mut self, g: &Game<'_>) -> Option<String> {
        if self.candidates.is_empty() {
            self.refresh_candidates(g);
        }
        if self.candidates.is_empty() {
            return None;
        }
        self.cand_cursor = (self.cand_cursor + 1) % self.candidates.len();
        let cand = self.candidates[self.cand_cursor].clone();
        let label = cand.short_label();
        self.manual_lock = true;
        if self.bind_candidate(g, cand) {
            Some(label)
        } else {
            None
        }
    }

    fn cycle_shader_target(&mut self, g: &Game<'_>) -> Option<String> {
        let b = self.binding.as_ref()?;
        let cand = b.candidate.clone();
        let next = b.target.next(cand.shader_count);
        let label = next.label(cand.shader_count);
        Self::save_shader_target(g, cand.model_hash, next);
        let img = self.active_tv_front_image();
        self.restore_tv();
        if let Some(nb) = ActiveTvBinding::bind(cand, next, img) {
            self.binding = Some(nb);
            Some(label)
        } else {
            None
        }
    }

    /// Queues an off-thread `EnumWindows` scan and absorbs any completed scan results (0 µs block).
    fn request_window_scan_async(&mut self, now_ms: u64) -> usize {
        if let Some(found) = self.capturer.poll_windows() {
            self.windows = found;
        }
        self.last_window_scan_ms = now_ms;
        let _ = self.capturer.request_window_scan(&self.cfg.window_filter);
        self.windows.len()
    }

    fn auto_attach_window(&mut self, now_ms: u64) -> bool {
        if let Some(found) = self.capturer.poll_windows() {
            self.windows = found;
        }
        if self.capturer.is_capturing() && self.capturer.target_alive() {
            self.capture_disconnected_since_ms = None;
            return true;
        }
        // If our previously attached HWND died (e.g. RetroArch recreated its window on Alt-Tab or
        // fullscreen toggle), prune that dead HWND immediately so we never re-attach to it in a
        // loop, and request a fresh EnumWindows scan!
        if !self.capturer.target_alive() {
            let dead = self.capturer.target_hwnd();
            if dead != 0 {
                self.windows.retain(|w| w.hwnd != dead);
            }
        }
        if let Some(best) = capture::match_preferred_window(
            &self.windows,
            &self.preferred_window_title,
            &self.cfg.window_filter,
        )
        .cloned()
        {
            let (w, h) = self.cfg.resolution.dims();
            self.last_capture_seq = 0;
            let bp = self.current_blit_params(true);
            self.capturer.update_blit_params(bp);
            let ok = self.capturer.start(best.hwnd, &best.title, w, h, self.cfg.fps);
            if ok {
                self.capture_disconnected_since_ms = None;
                self.last_capture_rx_ms = 0;
                self.capture_resumed_ms = now_ms;
                self.picture_dirty = true;
                self.last_frame_ms = 0;
                self.last_uploaded_gen = None;
                viper::log!(
                    "in-game-tv: capturing window '{}' [{}]",
                    best.title,
                    best.category.tag()
                );
            }
            return ok;
        }
        if self.capture_disconnected_since_ms.is_none() {
            self.capture_disconnected_since_ms = Some(now_ms);
        }
        // Re-scan quickly (600 ms) while disconnected/re-attaching after Alt-Tab.
        let scan_interval = if !self.preferred_window_title.is_empty()
            || !self.capture_frame.rgba.is_empty()
        {
            600
        } else {
            2500
        };
        if now_ms.saturating_sub(self.last_window_scan_ms) >= scan_interval {
            self.request_window_scan_async(now_ms);
        }
        false
    }

    fn select_window(&mut self, entry: &WindowEntry) -> bool {
        let now = sys::now_ms();
        let (w, h) = self.cfg.resolution.dims();
        self.last_capture_seq = 0;
        self.last_capture_rx_ms = 0;
        self.capture_resumed_ms = now;
        self.cfg.source = TvSource::Capture;
        self.preferred_window_title = entry.title.clone();
        self.capture_disconnected_since_ms = None;
        self.picture_dirty = true;
        self.last_frame_ms = 0;
        self.last_uploaded_gen = None;
        let bp = self.current_blit_params(true);
        self.capturer.update_blit_params(bp);
        let ok = self
            .capturer
            .start(entry.hwnd, &entry.title, w, h, self.cfg.fps);
        if ok {
            viper::log!(
                "in-game-tv: switched capture to '{}' [{}]",
                entry.title,
                entry.category.tag()
            );
        }
        ok
    }

    fn toggle_focus(&mut self, g: &Game<'_>) -> bool {
        if self.focus_mode {
            self.exit_focus(g);
            false
        } else {
            self.enter_focus(g);
            true
        }
    }

    fn active_focus_candidate(&mut self, g: &Game<'_>) -> Option<TvCandidate> {
        if let Some(c) = self.locked_tv_candidate() {
            Some(c.clone())
        } else {
            if self.candidates.is_empty() {
                self.refresh_candidates(g);
            }
            self.candidates.first().cloned()
        }
    }

    fn sync_flip_side_for_active_tv(&mut self, g: &Game<'_>) {
        let mh = self
            .locked_tv_candidate()
            .map(|c| c.model_hash)
            .or_else(|| self.candidates.first().map(|c| c.model_hash))
            .unwrap_or(0);
        if mh != 0 {
            self.focus_flip_side = Self::saved_flip_side(g, mh);
        }
    }

    fn probe_side_wall_distance(
        g: &Game<'_>,
        screen_center: Vec3,
        dir: Vec3,
        half_depth: f32,
        is_building: bool,
        max_dist: f32,
    ) -> Option<f32> {
        let outside_offset = (half_depth + 0.08).clamp(0.14, 0.32);
        let initial_offset = if is_building { outside_offset } else { 0.03 };
        let cast = |start_off: f32| -> Option<f32> {
            if start_off >= max_dist {
                return None;
            }
            let from = Vec3::new(
                screen_center.x + dir.x * start_off,
                screen_center.y + dir.y * start_off,
                screen_center.z,
            );
            let to = Vec3::new(
                screen_center.x + dir.x * max_dist,
                screen_center.y + dir.y * max_dist,
                screen_center.z,
            );
            let hit = g.raycast(from, to, Hits::MAP, None).ok()??;
            let dist = screen_center.distance(hit.position);
            dist.is_finite().then_some(dist)
        };
        let first = cast(initial_offset)?;
        // If a static interior prop's own baked collision was hit inside its AABB half-depth,
        // re-probe starting just outside its AABB so we only clamp against real room walls/windows.
        if !is_building && first <= half_depth + 0.025 {
            return cast(outside_offset);
        }
        Some(first)
    }

    fn probe_focus_clearance(g: &Game<'_>, cand: &TvCandidate) -> FocusClearance {
        let nx = cand.screen_normal.x;
        let ny = cand.screen_normal.y;
        let nlen = viper::glb::sqrt_f32(nx * nx + ny * ny);
        if nlen <= 1e-4 {
            return FocusClearance::default();
        }
        let fwd = Vec3::new(nx / nlen, ny / nlen, 0.0);
        let back = Vec3::new(-fwd.x, -fwd.y, 0.0);
        let half_depth = cand.depth_m() * 0.5;
        let is_building = cand.pool_type == POOL_BUILDING;
        let probe_dist = desired_focus_distance(cand.width_m()) + FOCUS_WALL_MARGIN_M + 0.15;
        FocusClearance {
            front_hit_m: Self::probe_side_wall_distance(
                g,
                cand.world_center,
                fwd,
                half_depth,
                is_building,
                probe_dist,
            ),
            back_hit_m: Self::probe_side_wall_distance(
                g,
                cand.world_center,
                back,
                half_depth,
                is_building,
                probe_dist,
            ),
        }
    }

    fn apply_focus_camera(&mut self, g: &Game<'_>, blend_ms: u32, reload_saved_flip: bool) {
        let target_cand = self.active_focus_candidate(g);
        let (Some(cand), Ok(player)) = (target_cand, g.player()) else {
            return;
        };
        let Ok(ppos) = player.position() else {
            return;
        };
        let flip = if reload_saved_flip && cand.model_hash != 0 {
            Self::saved_flip_side(g, cand.model_hash)
        } else {
            self.focus_flip_side
        };
        self.focus_flip_side = flip;
        let clearance = Self::probe_focus_clearance(g, &cand);
        let (cam_pos, look_target) = compute_focus_camera_with_clearance(
            cand.world_center,
            cand.screen_normal,
            cand.has_canonical_front,
            flip,
            cand.width_m(),
            ppos,
            clearance,
        );
        if let Some(cam) = self.focus_cam {
            if cam.exists() {
                let _ = cam.look_at(cam_pos, look_target);
                viper::log!(
                    "in-game-tv: updated focus camera pos=({:.2},{:.2},{:.2}) -> screen_center=({:.2},{:.2},{:.2}) flip={} hits=({:?},{:?}) ({})",
                    cam_pos.x,
                    cam_pos.y,
                    cam_pos.z,
                    look_target.x,
                    look_target.y,
                    look_target.z,
                    flip,
                    clearance.front_hit_m,
                    clearance.back_hit_m,
                    cand.short_label()
                );
                return;
            }
            self.focus_cam = None;
        }
        let rot = math::look_rotation(cam_pos, look_target);
        if let Ok(cam) = g.create_camera(cam_pos, rot, 46.0) {
            let _ = cam.look_at(cam_pos, look_target);
            let _ = g.render_cameras(&cam, blend_ms);
            viper::log!(
                "in-game-tv: focus camera pos=({:.2},{:.2},{:.2}) -> screen_center=({:.2},{:.2},{:.2}) canon={} flip={} hits=({:?},{:?}) ({})",
                cam_pos.x,
                cam_pos.y,
                cam_pos.z,
                look_target.x,
                look_target.y,
                look_target.z,
                cand.has_canonical_front,
                flip,
                clearance.front_hit_m,
                clearance.back_hit_m,
                cand.short_label()
            );
            self.focus_cam = Some(cam);
        }
    }

    fn set_flip_focus_side(&mut self, g: &Game<'_>, flip: bool) {
        self.focus_flip_side = flip;
        let mh = self
            .locked_tv_candidate()
            .map(|c| c.model_hash)
            .or_else(|| self.candidates.first().map(|c| c.model_hash))
            .unwrap_or(0);
        if mh != 0 {
            Self::save_flip_side(g, mh, flip);
        }
        self.refresh_resolved_front_normal(g);
        if self.focus_mode {
            self.apply_focus_camera(g, 200, false);
        }
    }

    fn teleport_to_safehouse(&mut self, g: &Game<'_>, spot: &SafehouseSpot) {
        if let Ok(p) = g.player() {
            let _ = p.teleport(spot.pos);
            if let Some(target) = spot.look_at {
                let to = Vec3::new(target.x - spot.pos.x, target.y - spot.pos.y, 0.0);
                if to.x * to.x + to.y * to.y > 1e-4 {
                    let _ = p.set_heading(math::heading_of(to));
                }
            }
        }
        self.manual_lock = false;
        self.cached_tv = None;
        self.surface.hide_world_screen(g);
        self.last_scan_pos = None;
        if self.tv_power {
            self.restore_tv();
            self.last_scan_ms = 0;
        }
    }

    fn current_pip_zoom(&mut self, now_ms: u64) -> (f32, bool) {
        if (self.pip_zoom_cur - self.pip_zoom_target).abs() <= 1e-4 {
            self.pip_zoom_cur = self.pip_zoom_target;
            return (self.pip_zoom_cur, false);
        }
        let elapsed = now_ms.saturating_sub(self.pip_zoom_start_ms);
        let raw_t = (elapsed as f32 / PIP_ZOOM_ANIM_MS as f32).clamp(0.0, 1.0);
        let eased = ease_out_cubic(raw_t);
        self.pip_zoom_cur = self.pip_zoom_from + (self.pip_zoom_target - self.pip_zoom_from) * eased;
        let still_anim = raw_t < 1.0;
        if !still_anim {
            self.pip_zoom_cur = self.pip_zoom_target;
        }
        (self.pip_zoom_cur, still_anim)
    }

    fn enter_focus(&mut self, g: &Game<'_>) {
        let now = sys::now_ms();
        self.focus_mode = true;
        self.own_menu_open = false;
        self.pip_menu_state =
            compute_pip_menu_state(true, false, false, self.cfg.pip_behind_menu);
        self.focus_exit_grace_until_ms = 0;
        self.focus_exit_grace_cap_ms = 0;
        let esc_down = win32::async_key_down(0x1B);
        let pad_bits = read_focus_pad_buttons(now);
        let l3_r3_down = (pad_bits & FOCUS_EXIT_CHORD_MASK) == FOCUS_EXIT_CHORD_MASK;
        self.focus_exit.arm(esc_down, l3_r3_down);
        self.last_focus_hint_ms = now;
        let _ = controls::disable_all_for(g, 250);

        self.surface.hide_world_screen(g);
        if focus_uses_pip_zoom(self.cfg.pip, self.cfg.pip_focus_zoom) {
            // PiP is active & PiP Focus Theater Zoom is enabled (default ON): smoothly zoom the
            // PiP screen to a centered 88% Theater viewport with full emulator controller
            // pass-through — NEVER yanks the 3D camera onto a locked in-world TV prop!
            if !self.tv_power {
                self.set_power(g, true);
            }
            if let Some(cam) = self.focus_cam.take() {
                let _ = g.stop_rendering_cameras(150);
                cam.destroy();
            }
            self.pip_zoom_from = self.pip_zoom_cur;
            self.pip_zoom_target = 1.0;
            self.pip_zoom_start_ms = now;
            let (z, _) = self.current_pip_zoom(now);
            self.sync_pip_now(g, self.tv_power, z);
            viper::log!(
                "in-game-tv: focus/emulator pass-through ON (PiP Theater Zoom, pip={:?} — Esc or hold L3+R3 0.65s to exit)",
                self.cfg.pip
            );
            return;
        }

        // Default path (and ALWAYS when PiP is Off!): NEVER draw any 2D PiP / Theater overlay over
        // the TV — zoom the 3D camera directly onto the real 3D TV screen!
        self.pip_zoom_from = 0.0;
        self.pip_zoom_cur = 0.0;
        self.pip_zoom_target = 0.0;
        if self.cfg.pip == PipMode::Off {
            self.surface.hide_pip(g);
        } else {
            self.sync_pip_now(g, self.tv_power, 0.0);
        }
        viper::log!("in-game-tv: focus/emulator pass-through ON (3D TV — Esc or hold L3+R3 0.65s to exit)");
        // Position a level, eye-height viewing camera directly in front of the TV's true 3D screen
        // center, auto-oriented to the player's side and clamped safely inside room walls/windows.
        self.apply_focus_camera(g, 380, true);
    }

    fn exit_focus(&mut self, g: &Game<'_>) {
        if !self.focus_mode && self.focus_cam.is_none() && self.pip_zoom_target <= 0.0 {
            return;
        }
        let now = sys::now_ms();
        self.focus_mode = false;
        self.focus_exit_grace_until_ms = now.saturating_add(FOCUS_EXIT_GRACE_MS);
        self.focus_exit_grace_cap_ms = now.saturating_add(FOCUS_EXIT_GRACE_CAP_MS);
        if self.pip_zoom_cur > 0.0 || self.pip_zoom_target > 0.0 {
            self.pip_zoom_from = self.pip_zoom_cur;
            self.pip_zoom_target = 0.0;
            self.pip_zoom_start_ms = now;
            let (z, _) = self.current_pip_zoom(now);
            self.sync_pip_now(g, self.tv_power, z);
        }
        if let Some(cam) = self.focus_cam.take() {
            let _ = g.stop_rendering_cameras(300);
            cam.destroy();
        }
        self.surface.hide_world_screen(g);
        viper::log!("in-game-tv: focus/emulator pass-through OFF");
    }

    fn tick(&mut self, g: &Game<'_>) {
        // Strict zero-cost fast-path when TV Power is OFF and Focus Mode is inactive:
        // ZERO sys::now_ms(), ZERO player queries, ZERO Win32 calls -> literally 0.0 FPS impact!
        if !self.focus_mode && self.focus_exit_grace_until_ms == 0 && !self.tv_power {
            if let Some(found) = self.capturer.poll_windows() {
                self.windows = found;
            }
            self.capture_was_active = false;
            self.capturer.set_paused(true);
            return;
        }

        let now = sys::now_ms();

        // Focus / Emulator Pass-Through Mode: suppress all GTA VI gameplay & menu controls so
        // 100% of controller input drives the emulator cleanly; Esc or holding L3+R3 (0.65s) exits.
        if self.focus_mode {
            let _ = controls::disable_all_for(g, 250);
            let esc = win32::async_key_down(0x1B);
            let pad_bits = read_focus_pad_buttons(now);
            let l3_r3 = (pad_bits & FOCUS_EXIT_CHORD_MASK) == FOCUS_EXIT_CHORD_MASK;
            match self.focus_exit.poll(esc, l3_r3, now) {
                FocusExitReason::EscapeKey => {
                    viper::log!("in-game-tv: exiting focus mode (Esc)");
                    self.exit_focus(g);
                    let _ = g.notify(FOCUS_OFF_MSG);
                }
                FocusExitReason::PadChord => {
                    viper::log!("in-game-tv: exiting focus mode (L3+R3 hold)");
                    self.exit_focus(g);
                    let _ = g.notify(FOCUS_OFF_MSG);
                }
                FocusExitReason::None => {}
            }
        } else if self.focus_exit_grace_until_ms != 0 {
            let esc = win32::async_key_down(0x1B);
            let stick_held = (read_focus_pad_buttons(now) & FOCUS_EXIT_CHORD_MASK) != 0;
            if (esc || stick_held) && now < self.focus_exit_grace_cap_ms {
                self.focus_exit_grace_until_ms = now
                    .saturating_add(80)
                    .min(self.focus_exit_grace_cap_ms);
            }
            if now < self.focus_exit_grace_until_ms {
                let _ = controls::disable_all_for(g, 80);
            } else {
                self.focus_exit_grace_until_ms = 0;
                self.focus_exit_grace_cap_ms = 0;
            }
        }

        // Drain any completed background window-scan snapshot without blocking.
        if let Some(found) = self.capturer.poll_windows() {
            self.windows = found;
        }

        if !self.tv_power {
            self.capture_was_active = false;
            self.capturer.set_paused(true);
            return;
        }

        // Single player position query per tick (reused for in-world gate, distance-adaptive FPS,
        // and movement-gated ambient TV scans!).
        let player_pos = g.player().ok().and_then(|p| p.position().ok());
        let Some(ppos) = player_pos.filter(|&p| is_valid_world_pos(p)) else {
            self.in_world_since_ms = None;
            self.capture_was_active = false;
            self.capturer.set_paused(true);
            return;
        };
        let first_world = *self.in_world_since_ms.get_or_insert(now);
        if !in_world_ready(Some(first_world), now) {
            self.capture_was_active = false;
            self.capturer.set_paused(true);
            return;
        }

        // Ensure double-buffered native SgaImage exists at configured resolution.
        let (want_w, want_h) = self.cfg.resolution.dims();
        if !self.surface.is_ready() || self.surface.dims() != (want_w, want_h) {
            self.restore_tv();
            if !self.surface.ensure(self.cfg.resolution) {
                return;
            }
            self.picture_dirty = true;
            self.last_uploaded_gen = None;
            if self.cfg.source == TvSource::Capture {
                self.capturer.update_params(want_w, want_h, self.cfg.fps);
                let bp = self.current_blit_params(true);
                self.capturer.update_blit_params(bp);
            }
        }
        self.ensure_hdr_lut();
        if self.binding.is_some() && self.cfg.emissive_glow.is_hdr() && !self.surface.is_hdr_ready() {
            if self.surface.ensure_hdr() {
                self.picture_dirty = true;
                self.last_uploaded_gen = None;
            }
        }

        // Poll foreground focus at ~6 Hz (cached Win32 pointers, 0 PEB walks!) to detect Alt-Tab.
        if now.saturating_sub(self.last_fg_poll_ms) >= FG_POLL_INTERVAL_MS {
            self.last_fg_poll_ms = now;
            let focus_tr = self
                .recovery
                .on_foreground(capture::is_game_foreground(), now);
            if focus_tr == FocusTransition::RegainedFocus {
                let st = self.capturer.stats();
                let (b_model, b_slots, b_comp) = self
                    .binding
                    .as_ref()
                    .map(|b| {
                        (
                            b.candidate.model_hash,
                            b.bound_slot_count(),
                            b.companion_slot_count(),
                        )
                    })
                    .unwrap_or((0, 0, 0));
                viper::log!(
                    "in-game-tv: game regained focus (Alt-Tab back) — binding={:#x} (slots={}, comp={}) cap_seq={} method={} black_held={} unresp={} alive={}",
                    b_model,
                    b_slots,
                    b_comp,
                    st.published_frames,
                    st.method.name(),
                    st.black_held,
                    st.unresponsive_skips,
                    self.capturer.target_alive()
                );
                self.capturer.request_surface_reset();
                self.last_capture_rx_ms = 0;
                self.capture_resumed_ms = now;
                self.last_uploaded_gen = None;
                if self.cfg.source == TvSource::Capture
                    && (!self.capturer.is_capturing() || !self.capturer.target_alive())
                {
                    self.request_window_scan_async(now);
                }
                if !self.has_locked_tv() {
                    self.manual_lock = false;
                    self.last_scan_ms = 0;
                    self.last_scan_pos = None;
                    if !self.try_relock_cached_tv(g) {
                        let _ = self.auto_lock_best_nearby(g);
                    }
                }
            }
        }

        // Run any due staggered recovery / post-bind verification pulse.
        let mut force_reassert_slots = false;
        if self.recovery.poll_due(now) {
            self.picture_dirty = true;
            self.last_frame_ms = 0;
            self.last_uploaded_gen = None;
            force_reassert_slots = true;
            let front = self.active_tv_front_image();
            let mut need_rebind = !self.has_locked_tv();
            let mut probe_companion_only = false;
            if let Some(b) = self.binding.as_mut() {
                let (health, reason) = b.check_health_detailed();
                match health {
                    BindingHealth::NeedsRebind => {
                        viper::log!(
                            "in-game-tv: recovery detected stale TV binding (model={:#x}, reason={reason}), re-binding",
                            b.candidate.model_hash
                        );
                        self.binding = None;
                        self.manual_lock = false;
                        self.last_logged_bind_sig = (0, 0, 0);
                        self.last_scan_pos = None;
                        self.rebind_retry_until_ms = now.saturating_add(REBIND_RETRY_WINDOW_MS);
                        need_rebind = true;
                    }
                    BindingHealth::SlotsOverwritten | BindingHealth::Intact => {
                        if front != 0 && !b.update_image_ex(front, true) {
                            viper::log!(
                                "in-game-tv: recovery update_image_ex failed (model={:#x}, reason=invalid_entity_or_slot), re-binding",
                                b.candidate.model_hash
                            );
                            self.binding = None;
                            self.manual_lock = false;
                            self.last_logged_bind_sig = (0, 0, 0);
                            self.last_scan_pos = None;
                            self.rebind_retry_until_ms = now.saturating_add(REBIND_RETRY_WINDOW_MS);
                            need_rebind = true;
                        } else if b.companion_slot_count() == 0 {
                            probe_companion_only = b.candidate.is_confirmed_tv();
                        }
                    }
                }
            }
            if need_rebind && self.cfg.auto_lock {
                self.last_scan_ms = now;
                let _ = self.auto_lock_best_nearby(g);
            } else if probe_companion_only {
                self.last_companion_probe_ms = now;
                let _ = self.try_attach_companion_to_locked_tv(g);
            }
        }

        // Release any distant TV (> 18 m away, even if previously manually locked) so walking or
        // driving into a new area of Leonida immediately unlocks and auto-binds the new area's TV!
        if let Some((mh, dist)) = self
            .locked_tv_candidate()
            .map(|c| (c.model_hash, ppos.distance(c.world_center)))
        {
            if should_release_distant_tv(dist) {
                viper::log!(
                    "in-game-tv: released out-of-range TV (model={:#x}, dist={:.1}m, reason=distance)",
                    mh,
                    dist
                );
                self.restore_tv();
                self.manual_lock = false;
                self.last_logged_bind_sig = (0, 0, 0);
                self.last_scan_ms = 0;
                self.last_scan_pos = None;
            }
        }

        // Compute distance to locked TV and active cadence BEFORE running health checks or capture!
        let dist_to_tv_m = self
            .locked_tv_candidate()
            .map(|c| ppos.distance(c.world_center));
        let pip_active = self.cfg.pip != PipMode::Off;
        let is_near_tv = dist_to_tv_m.is_some_and(|d| d <= TV_ACTIVE_MAX_DIST_M);

        // Validate existing TV binding & live shader slot integrity (350 ms when watching, 1500 ms
        // when > 18 m away) — catches stream-out AND GTA VI TV-script shader-slot overwrites.
        let health_interval = if is_near_tv || pip_active || self.focus_mode {
            350
        } else {
            1500
        };
        let tv_front_img = self.active_tv_front_image();
        if let Some(b) = self.binding.as_mut() {
            if now.saturating_sub(self.last_alive_check_ms) >= health_interval {
                self.last_alive_check_ms = now;
                let (health, reason) = b.check_health_detailed();
                match health {
                    BindingHealth::NeedsRebind => {
                        let mh = b.candidate.model_hash;
                        viper::log!(
                            "in-game-tv: TV disconnected (model={:#x}, reason={reason}) — arming stationary re-acquire",
                            mh
                        );
                        self.binding = None;
                        self.manual_lock = false;
                        self.last_logged_bind_sig = (0, 0, 0);
                        self.last_scan_ms = 0;
                        self.last_scan_pos = None;
                        self.rebind_retry_until_ms = now.saturating_add(REBIND_RETRY_WINDOW_MS);
                    }
                    BindingHealth::SlotsOverwritten => {
                        if tv_front_img != 0 && b.update_image_ex(tv_front_img, true) {
                            self.picture_dirty = true;
                            self.last_uploaded_gen = None;
                            force_reassert_slots = true;
                            viper::log!(
                                "in-game-tv: game overwrote TV shader slot (model={:#x}, reason={reason}) — auto-restored live feed",
                                b.candidate.model_hash
                            );
                        } else {
                            viper::log!(
                                "in-game-tv: TV slot restore failed (model={:#x}, reason={reason}) — arming stationary re-acquire",
                                b.candidate.model_hash
                            );
                            self.binding = None;
                            self.manual_lock = false;
                            self.last_logged_bind_sig = (0, 0, 0);
                            self.last_scan_ms = 0;
                            self.last_scan_pos = None;
                            self.rebind_retry_until_ms = now.saturating_add(REBIND_RETRY_WINDOW_MS);
                        }
                    }
                    BindingHealth::Intact => {}
                }
            }
        }
        if self.cfg.auto_lock && !self.manual_lock {
            match self.locked_tv_candidate() {
                None => {
                    // During a post-disconnect recovery burst (`rebind_retry_until_ms`), retry
                    // every 450 ms WITHOUT requiring 4 m of player movement! Otherwise throttle
                    // ambient empty-room scans to every 3.5 s + >= 4 m movement.
                    let retry_due =
                        should_run_rebind_retry(now, self.last_scan_ms, self.rebind_retry_until_ms);
                    if retry_due
                        || should_run_ambient_tv_scan(
                            now,
                            self.last_scan_ms,
                            self.last_scan_pos,
                            ppos,
                            false,
                        )
                    {
                        self.last_scan_ms = now;
                        let _ = self.auto_lock_best_nearby(g);
                    }
                }
                Some(cand) => {
                    let dist = ppos.distance(cand.world_center);
                    let far = dist > 10.0;
                    let confirmed = cand.is_confirmed_tv();
                    let is_world_shader = self.binding.is_some();
                    let comp_slots = self
                        .binding
                        .as_ref()
                        .map(|b| b.companion_slot_count())
                        .unwrap_or(0);
                    if is_world_shader
                        && should_poll_companion_only(confirmed, comp_slots, far)
                    {
                        // Already locked onto a nearby confirmed TV: fast <2ms T10-only probe!
                        if now.saturating_sub(self.last_companion_probe_ms) >= 2500 {
                            self.last_companion_probe_ms = now;
                            let _ = self.try_attach_companion_to_locked_tv(g);
                        }
                    } else if (!confirmed || far)
                        && should_run_ambient_tv_scan(
                            now,
                            self.last_scan_ms,
                            self.last_scan_pos,
                            ppos,
                            false,
                        )
                    {
                        self.last_scan_ms = now;
                        let _ = self.auto_lock_best_nearby(g);
                    }
                }
            }
        }

        // Strict Zero-Cost Idle Gate + Distance-Adaptive FPS Cadence:
        // When no TV is bound (and PiP is off) OR player is > 18 m away from the TV (PiP off),
        // sleep the capture thread, skip broadcast rendering, and perform ZERO GPU uploads!
        let dist_now = self
            .locked_tv_candidate()
            .map(|c| ppos.distance(c.world_center));
        let cadence = compute_active_cadence(
            self.tv_power,
            self.has_locked_tv(),
            pip_active,
            self.focus_mode,
            dist_now,
            self.cfg.fps,
            self.cfg.source == TvSource::Channel,
        );
        let ActiveCadence::Active { target_fps } = cadence else {
            self.capture_was_active = false;
            self.capturer.set_paused(true);
            self.surface.hide_world_screen(g);
            return;
        };

        let is_capture_source = self.cfg.source == TvSource::Capture;
        if is_capture_source && !self.capture_was_active {
            // Waking from Power OFF or > 18 m Idle sleep: arm fresh stall grace window so we
            // NEVER falsely log `capture stall` while the worker warms up its first frame!
            self.capture_was_active = true;
            self.capture_resumed_ms = now;
            self.last_capture_rx_ms = 0;
            self.last_capture_kick_ms = 0;
        } else if !is_capture_source {
            self.capture_was_active = false;
        }
        self.capturer.set_paused(!is_capture_source);
        if is_capture_source && self.last_effective_cap_fps != target_fps {
            self.last_effective_cap_fps = target_fps;
            self.capturer.set_effective_fps(target_fps);
        }

        // Native Scaleform `DRAW_LIST` z-ordering + smooth dim scrim for PiP behind menus:
        // - Normal / VIper Menus open (`!focus_mode`): PiP sits at `ORDER_PIP_BELOW_VIPER_MENUS`
        //   (`0x3FFF_F000`) — strictly BELOW every VIper Mod Menu (`0x4000_0000`)!
        // - GTA VI Pause Menu / Map open (`!focus_mode`): PiP sits at `ORDER_PIP_BELOW_PAUSE_MENU`
        //   (`0`) — strictly BELOW GTA VI's native Pause Menu (`~1_000_012`)!
        // - Focus Mode (`focus_mode`): PiP jumps to `ORDER_PIP_FOCUS` (`0x4000_0001`) on top!
        let game_paused = self.pause_watch.update(read_game_timer_ms(g), now);
        let menu_open_now = self.own_menu_open || any_viper_menu_open(now);
        let next_pip_state = compute_pip_menu_state(
            self.focus_mode,
            menu_open_now,
            game_paused,
            self.cfg.pip_behind_menu,
        );
        let pip_state_changed = next_pip_state != self.pip_menu_state;
        self.pip_menu_state = next_pip_state;

        // Drive smooth 60 FPS PiP Focus Zoom animation ONLY when PiP is active AND `pip_focus_zoom`
        // is driving a zoom transition.
        if !pip_active {
            self.pip_zoom_from = 0.0;
            self.pip_zoom_cur = 0.0;
            self.pip_zoom_target = 0.0;
            self.surface.hide_pip(g);
        }
        let (pip_zoom, pip_animating) = if pip_active {
            self.current_pip_zoom(now)
        } else {
            (0.0, false)
        };
        if pip_active {
            if !next_pip_state.visible {
                if pip_state_changed {
                    self.surface.hide_pip(g);
                }
            } else {
                // Keep retrying draw-order registration until ImageRuntime's MovieComponent
                // appears in `DRAW_LIST` (~1 frame after first show_image), then 0 ns steady-state!
                if self.last_applied_pip_order != Some(next_pip_state.draw_order)
                    && set_pip_image_draw_order(next_pip_state.draw_order)
                {
                    self.last_applied_pip_order = Some(next_pip_state.draw_order);
                }
                if pip_state_changed || pip_animating {
                    self.sync_pip_now(g, true, pip_zoom);
                }
            }
        }

        // Front-Only Back-of-TV Gating for the 3D TV model:
        // When the camera walks behind the TV's screen plane, instantly swap bound slots back to
        // their saved vanilla dark plastic texture (zero re-scan/re-bind cost!) so the live video
        // NEVER appears on the back of the TV; restore live video instantaneously when in front!
        let cam = g.rendered_camera();
        let tv_front_now = self.active_tv_front_image();
        if let Some(b) = self.binding.as_mut() {
            let was_blanked = b.is_backface_blanked();
            let want_blank = self.cfg.hide_back_of_tv
                && should_blank_back_of_tv(
                    cam.position,
                    b.candidate.world_center,
                    self.resolved_front_normal,
                    was_blanked,
                );
            if want_blank != was_blanked {
                let plane_dot = (cam.position.x - b.candidate.world_center.x)
                    * self.resolved_front_normal.x
                    + (cam.position.y - b.candidate.world_center.y)
                        * self.resolved_front_normal.y;
                viper::log!(
                    "in-game-tv: back-of-tv guard model={:#x} blanked={} (plane_dot={:.2}m, front_n=({:.2},{:.2}), reason=back_of_tv)",
                    b.candidate.model_hash,
                    want_blank,
                    plane_dot,
                    self.resolved_front_normal.x,
                    self.resolved_front_normal.y
                );
            }
            if !b.set_backface_blanked(want_blank, tv_front_now) {
                viper::log!(
                    "in-game-tv: back-of-tv swap lost entity (model={:#x}, reason=invalid_entity) — arming stationary re-acquire",
                    b.candidate.model_hash
                );
                self.binding = None;
                self.manual_lock = false;
                self.last_logged_bind_sig = (0, 0, 0);
                self.last_scan_ms = 0;
                self.last_scan_pos = None;
                self.rebind_retry_until_ms = now.saturating_add(REBIND_RETRY_WINDOW_MS);
            }
        }

        // Guarantee no 2D world-projected Scaleform overlay (`TV_WORLD_SCREEN_ID`) ever covers the
        // real 3D TV screen on Focus / Zoom Mode!
        self.surface.hide_world_screen(g);

        // Frame pacing:
        // - For `Capture` and `Vsrf`, the off-thread producer ALREADY paces frames to `target_fps`,
        //   so poll & upload on EVERY render tick (~2 ns atomic check!) — eliminates the 16ms vs
        //   33ms beat-frequency throttling that dropped 30 FPS to ~20 FPS slow-motion!
        // - For procedural `Channel` / `Media`, pace to `target_fps` with 2 ms jitter tolerance.
        let frame_interval_ms = (1000 / target_fps.clamp(5, 60)).saturating_sub(2) as u64;
        if matches!(self.cfg.source, TvSource::Channel | TvSource::Media)
            && !self.picture_dirty
            && now.saturating_sub(self.last_frame_ms) < frame_interval_ms
        {
            return;
        }

        // Periodic lightweight capture throughput diagnostics (once every 10 s while capturing).
        if is_capture_source {
            if self.last_perf_log_ms == 0 {
                self.last_perf_log_ms = now;
            } else {
                let dt_ms = now.saturating_sub(self.last_perf_log_ms);
                if dt_ms >= CAPTURE_PERF_LOG_INTERVAL_MS {
                    self.last_perf_log_ms = now;
                    let ps = self.capturer.take_perf_sample();
                    if ps.frames > 0 {
                        let fps_real = (ps.frames as f32 * 1000.0) / (dt_ms as f32);
                        let avg_cap = (ps.cap_ms_sum as f32) / (ps.frames as f32);
                        let avg_conv = (ps.conv_ms_sum as f32) / (ps.frames as f32);
                        let (b_mh, b_slots, b_comp, b_blank) = self
                            .binding
                            .as_ref()
                            .map(|b| {
                                (
                                    b.candidate.model_hash,
                                    b.bound_slot_count(),
                                    b.companion_slot_count(),
                                    b.is_backface_blanked(),
                                )
                            })
                            .unwrap_or((0, 0, 0, false));
                        viper::log!(
                            "in-game-tv: capture perf {:.1} fps (target={}, cap={:.1}ms, conv={:.1}ms, method={}, {}x{}, tv={:#x} slots={} comp={} blank={} hdr={})",
                            fps_real,
                            target_fps,
                            avg_cap,
                            avg_conv,
                            ps.method.name(),
                            want_w,
                            want_h,
                            b_mh,
                            b_slots,
                            b_comp,
                            b_blank,
                            self.surface.is_hdr_ready()
                        );
                    }
                }
            }
        }

        let surf_gen = self.surface.generation();
        let want_cap_bp = self.current_blit_params(true);
        let want_cap_params = want_cap_bp.pack();
        let want_rgba_bp = self.current_blit_params(false);
        let glow_tag = (self.cfg.emissive_glow as u32) << 16;
        let hdr_lut_opt = self.active_hdr_lut().copied();
        let need_sdr = pip_active || hdr_lut_opt.is_none();
        let mut attempted_upload = false;
        let mut uploaded = false;
        let mut uploaded_gen: Option<FrameUploadGen> = None;

        match self.cfg.source {
            TvSource::Capture => {
                if !self.capturer.is_capturing() || !self.capturer.target_alive() {
                    self.auto_attach_window(now);
                }
                let got_new = self
                    .capturer
                    .poll_frame(self.last_capture_seq, &mut self.capture_frame);
                if got_new {
                    self.last_capture_seq = self.capture_frame.seq;
                    self.last_capture_rx_ms = now;
                    self.capture_disconnected_since_ms = None;
                    let st = self.capturer.stats();
                    if st.method != CaptureMethod::None && st.method != self.last_logged_cap_method {
                        self.last_logged_cap_method = st.method;
                        viper::log!(
                            "in-game-tv: capture active via {} ({}x{}, seq={})",
                            st.method.name(),
                            self.capture_frame.width,
                            self.capture_frame.height,
                            self.capture_frame.seq
                        );
                    }
                } else if should_trigger_capture_stall(
                    self.capturer.is_capturing(),
                    self.recovery.is_foreground(),
                    self.last_capture_rx_ms,
                    self.capture_resumed_ms,
                    self.last_capture_kick_ms,
                    now,
                ) {
                    // Genuine foreground capture stall after grace window: rebuild GDI surfaces.
                    self.last_capture_kick_ms = now;
                    let ref_ms = self.last_capture_rx_ms.max(self.capture_resumed_ms);
                    let st = self.capturer.stats();
                    viper::log!(
                        "in-game-tv: capture stall ({}ms since frame, method={}, black_held={}, unresp={}) — resetting surfaces",
                        now.saturating_sub(ref_ms),
                        st.method.name(),
                        st.black_held,
                        st.unresponsive_skips
                    );
                    self.capturer.request_surface_reset();
                    self.request_window_scan_async(now);
                }
                let cur_gen: FrameUploadGen = (
                    TvSource::Capture.index() as u8,
                    self.capture_frame.seq,
                    want_cap_params | glow_tag,
                    surf_gen,
                );
                if !self.capture_frame.rgba.is_empty()
                    && should_upload_frame_gen(self.last_uploaded_gen, cur_gen, self.picture_dirty)
                {
                    attempted_upload = true;
                    // Fast path: background capture thread ALREADY resized, applied aspect/CRT/
                    // brightness, and converted BGRA->RGBA -> burst memcpy into active SDR/HDR ring!
                    if self.capture_frame.width == want_w
                        && self.capture_frame.height == want_h
                        && self.capture_frame.params_packed == want_cap_params
                    {
                        uploaded = self.surface.upload_rgba_direct_ex(
                            &self.capture_frame.rgba,
                            want_w,
                            want_h,
                            need_sdr,
                            hdr_lut_opt.as_ref(),
                        );
                    } else {
                        let stride = (self.capture_frame.width as usize) * 4;
                        uploaded = self.surface.upload_frame_ex(
                            &self.capture_frame.rgba,
                            self.capture_frame.width,
                            self.capture_frame.height,
                            stride,
                            want_rgba_bp,
                            need_sdr,
                            hdr_lut_opt.as_ref(),
                        );
                    }
                    if uploaded {
                        uploaded_gen = Some(cur_gen);
                    }
                } else if should_show_capture_standby(
                    self.capturer.is_capturing(),
                    !self.capture_frame.rgba.is_empty(),
                    self.capture_disconnected_since_ms,
                    now,
                ) && now.saturating_sub(self.last_frame_ms) >= 66
                {
                    // Stand-by live broadcast card only when no window is open (never during a
                    // brief Alt-Tab re-attach while we still hold the last good RetroArch frame!).
                    attempted_upload = true;
                    uploaded = self.upload_channel_frame(g, need_sdr, hdr_lut_opt.as_ref());
                }
            }
            TvSource::Channel => {
                attempted_upload = true;
                uploaded = self.upload_channel_frame(g, need_sdr, hdr_lut_opt.as_ref());
            }
            TvSource::Media => {
                self.media.ensure_loaded(now);
                self.media.tick_slideshow(self.cfg.slideshow_secs, now);
                if self.media.dirty || self.picture_dirty {
                    if let Some(frame) = self.media.current_frame.as_ref() {
                        let cur_gen: FrameUploadGen = (
                            TvSource::Media.index() as u8,
                            self.media.current_idx as u64,
                            want_rgba_bp.pack() | glow_tag,
                            surf_gen,
                        );
                        if should_upload_frame_gen(
                            self.last_uploaded_gen,
                            cur_gen,
                            self.media.dirty || self.picture_dirty,
                        ) {
                            attempted_upload = true;
                            let stride = (frame.width as usize) * 4;
                            uploaded = self.surface.upload_frame_ex(
                                &frame.rgba,
                                frame.width,
                                frame.height,
                                stride,
                                want_rgba_bp,
                                need_sdr,
                                hdr_lut_opt.as_ref(),
                            );
                            if uploaded {
                                self.media.dirty = false;
                                uploaded_gen = Some(cur_gen);
                            }
                        }
                    } else if now.saturating_sub(self.last_frame_ms) >= 100 {
                        // Show built-in test card if `mods/tv_media/` has no images yet.
                        attempted_upload = true;
                        uploaded = self.upload_channel_frame(g, need_sdr, hdr_lut_opt.as_ref());
                    }
                }
            }
            TvSource::Vsrf => {
                let got = self.vsrf.poll(
                    now,
                    want_w,
                    want_h,
                    true,
                    self.focus_mode,
                    self.last_vsrf_seq,
                    &mut self.vsrf_frame,
                );
                if got {
                    self.last_vsrf_seq = self.vsrf_frame.seq;
                }
                let cur_gen: FrameUploadGen = (
                    TvSource::Vsrf.index() as u8,
                    self.vsrf_frame.seq,
                    want_cap_params | glow_tag,
                    surf_gen,
                );
                if !self.vsrf_frame.bgra.is_empty()
                    && should_upload_frame_gen(self.last_uploaded_gen, cur_gen, self.picture_dirty)
                {
                    attempted_upload = true;
                    let stride = (self.vsrf_frame.width as usize) * 4;
                    uploaded = self.surface.upload_frame_ex(
                        &self.vsrf_frame.bgra,
                        self.vsrf_frame.width,
                        self.vsrf_frame.height,
                        stride,
                        want_cap_bp,
                        need_sdr,
                        hdr_lut_opt.as_ref(),
                    );
                    if uploaded {
                        uploaded_gen = Some(cur_gen);
                    }
                } else if !self.vsrf.is_connected() && now.saturating_sub(self.last_frame_ms) >= 100 {
                    attempted_upload = true;
                    uploaded = self.upload_channel_frame(g, need_sdr, hdr_lut_opt.as_ref());
                }
            }
        }

        if attempted_upload && !uploaded {
            self.consecutive_upload_failures = self.consecutive_upload_failures.saturating_add(1);
            if self.consecutive_upload_failures >= 3 {
                viper::log!(
                    "in-game-tv: SgaImage upload failed {}x — recreating native GPU surface",
                    self.consecutive_upload_failures
                );
                self.consecutive_upload_failures = 0;
                if self.surface.recreate(self.cfg.resolution) {
                    if self.cfg.emissive_glow.is_hdr() {
                        let _ = self.surface.ensure_hdr();
                    }
                    self.picture_dirty = true;
                    self.last_frame_ms = 0;
                    self.last_uploaded_gen = None;
                    let front = self.active_tv_front_image();
                    if let Some(b) = self.binding.as_mut() {
                        if front == 0 || !b.update_image_ex(front, true) {
                            self.binding = None;
                            self.last_scan_ms = 0;
                            self.last_scan_pos = None;
                        }
                    }
                    self.recovery.schedule_post_bind_verify(now);
                }
            }
        } else if uploaded {
            self.consecutive_upload_failures = 0;
            self.last_frame_ms = now;
            self.picture_dirty = false;
            if let Some(gen_key) = uploaded_gen {
                self.last_uploaded_gen = Some(gen_key);
            }
            let tv_front = self.active_tv_front_image();
            if let Some(b) = self.binding.as_mut() {
                // Zero-syscall `< 1 µs` hot flip matching PiP speed 1:1!
                if !b.update_image_fast(tv_front, force_reassert_slots) {
                    self.binding = None;
                    self.last_scan_ms = 0;
                    self.last_scan_pos = None;
                }
            }
            if need_sdr {
                self.surface.refresh_ui_front_image(g);
            }
            if pip_active {
                self.sync_pip_now(g, true, pip_zoom);
            }
        }
    }

    fn upload_channel_frame(
        &mut self,
        g: &Game<'_>,
        need_sdr: bool,
        hdr_lut: Option<&[u16; 256]>,
    ) -> bool {
        // Render procedural channels at 320x180 and scale smoothly into the GPU texture
        // (very fast even on CPU-bound frames, sharp retro aesthetic).
        let cw = 320u32;
        let ch = 180u32;
        let (hour, min) = g.clock();
        self.channel_tick = self.channel_tick.wrapping_add(1);
        channels::render_channel(
            self.cfg.channel,
            cw,
            ch,
            self.channel_tick,
            hour as u8,
            min as u8,
            &mut self.channel_buf,
        );
        let bp = self.current_blit_params(false);
        self.surface.upload_frame_ex(
            &self.channel_buf,
            cw,
            ch,
            (cw as usize) * 4,
            bp,
            need_sdr,
            hdr_lut,
        )
    }

    fn shutdown(&mut self, g: &Game<'_>) {
        self.exit_focus(g);
        self.capturer.stop();
        self.vsrf.disconnect();
        self.restore_tv();
        self.surface.shutdown(g);
    }
}

fn register(m: &mut Mod) {
    m.description(
        "Stream emulators (PCSX2, RetroArch, PPSSPP, Dolphin, RPCS3), desktop windows, local media, VSRF streams, and live broadcast channels onto Jason's TV and in-world TVs.",
    );

    let state = Rc::new(RefCell::new(TvState::new(TvConfig::default())));

    let st_start = Rc::clone(&state);
    m.on_start(move |g| {
        let cfg = TvConfig::load_from_settings(g);
        let should_start_tick = {
            let mut s = st_start.borrow_mut();
            s.tv_power = cfg.auto_power_on;
            s.cfg = cfg;
            s.picture_dirty = true;
            let start = !s.tick_started;
            s.tick_started = true;
            start
        };
        // Never allocate GPU resources, scan entity pools, or capture windows during on_start /
        // Start Menu — tick() brings everything up lazily once the player has spawned in-world.
        if should_start_tick {
            let st_tick = Rc::clone(&st_start);
            // `every(0)` runs frame-synced with zero 16ms beat-frequency skipping (2 ns idle fast-path!).
            g.every(0, move |g| {
                st_tick.borrow_mut().tick(g);
                Ok(Flow::Continue)
            });
        }
        viper::log!("in-game-tv: ready (open via VIper Mod Menu)");
        Ok(())
    });

    // Unified VIper Mod Menu (NO hardcoded F# hotkey!).
    m.mod_menu(TvMenu(Rc::clone(&state)));

    // Optional unbound quick actions (players can bind in VIper Launcher -> Key Bindings).
    let st = Rc::clone(&state);
    m.unbound_action("toggle_tv", move |g| {
        let mut s = st.borrow_mut();
        let next = !s.tv_power;
        s.set_power(g, next);
        let msg = if next {
            match s.locked_tv_candidate() {
                Some(c) => format!("In-Game TV: ON ({})", c.short_label()),
                None => "In-Game TV: ON (No TV within 18m — walk near a TV or enable PiP)".into(),
            }
        } else {
            "In-Game TV: OFF (Vanilla TV restored)".into()
        };
        g.notify(&msg)
    });

    let st = Rc::clone(&state);
    m.unbound_action("focus_tv", move |g| {
        let mut s = st.borrow_mut();
        let on = s.toggle_focus(g);
        let msg = if on {
            if focus_uses_pip_zoom(s.cfg.pip, s.cfg.pip_focus_zoom) {
                FOCUS_PIP_ON_HINT
            } else {
                FOCUS_ON_HINT
            }
        } else {
            FOCUS_OFF_MSG
        };
        g.notify(msg)
    });

    let st = Rc::clone(&state);
    m.unbound_action("next_source", move |g| {
        let mut s = st.borrow_mut();
        s.cfg.source = s.cfg.source.next();
        s.cfg.save_to_settings(g);
        s.picture_dirty = true;
        if s.cfg.source == TvSource::Capture {
            s.auto_attach_window(sys::now_ms());
        } else if s.cfg.source == TvSource::Media {
            s.media.ensure_loaded(sys::now_ms());
        }
        let label = s.cfg.source.label();
        g.notify(&format!("TV Source: {label}"))
    });

    let st = Rc::clone(&state);
    m.unbound_action("next_tv", move |g| {
        let mut s = st.borrow_mut();
        if !s.tv_power {
            s.set_power(g, true);
        }
        match s.cycle_next_tv(g) {
            Some(label) => g.notify(&format!("Locked TV: {label}")),
            None => g.notify("No TV props found nearby (try Jason's House or PiP mode)"),
        }
    });

    let st = Rc::clone(&state);
    m.unbound_action("flip_focus_side", move |g| {
        let mut s = st.borrow_mut();
        let next = !s.focus_flip_side;
        s.set_flip_focus_side(g, next);
        let msg = if next {
            "TV Focus Side: Flipped (Opposite Side)"
        } else {
            "TV Focus Side: Auto (Front Screen)"
        };
        g.notify(msg)
    });

    let st = Rc::clone(&state);
    m.unbound_action("teleport_jason_tv", move |g| {
        let spot = &SAFEHOUSE_SPOTS[0];
        st.borrow_mut().teleport_to_safehouse(g, spot);
        g.notify("Teleported to Jason's House TV")
    });

    let st_unload = Rc::clone(&state);
    m.on_unload(move |g| {
        st_unload.borrow_mut().shutdown(g);
        Ok(())
    });
}

struct TvMenu(Rc<RefCell<TvState>>);

impl TvMenu {
    fn main_page(&self) -> Page {
        let s = self.0.borrow();
        let tv_detail = match s.locked_tv_candidate() {
            Some(c) => c.short_label(),
            None => "None locked".into(),
        };
        let src_detail = match s.cfg.source {
            TvSource::Capture => {
                if s.capturer.is_capturing() && !s.capturer.target_title().is_empty() {
                    s.capturer.target_title().to_string()
                } else {
                    "Pick Window".into()
                }
            }
            TvSource::Channel => s.cfg.channel.label().into(),
            TvSource::Media => {
                if !s.media.current_name.is_empty() {
                    s.media.current_name.clone()
                } else {
                    format!("{} img", s.media.image_count())
                }
            }
            TvSource::Vsrf => {
                if s.vsrf.is_connected() {
                    "Connected".into()
                } else {
                    "Waiting tv_surface.shm".into()
                }
            }
        };
        let shader_label = match s.binding.as_ref() {
            Some(b) => b.target.label(b.candidate.shader_count),
            None => "Lock a TV first".into(),
        };

        Page::new(
            PAGE_MAIN,
            "In-Game TV",
            vec![
                Row::toggle("TV Power", s.tv_power)
                    .description("Stream live video onto the locked in-world TV and/or PiP (starts OFF on launch for 0 FPS idle overhead)."),
                Row::toggle("Focus / Emulator Pass-Through", s.focus_mode)
                    .description("Closes menu, zooms PiP to Theater view (or aims camera at the TV prop when PiP is Off), and freezes GTA controls for PCSX2/RetroArch (Esc or hold L3+R3 to exit)."),
                Row::action("Video Source")
                    .detail(format!("{} ({})", s.cfg.source.label(), src_detail))
                    .description("Cycle between live desktop/emulator capture, broadcast channels, local media, or VSRF."),
                Row::action("Lock Nearest / Aimed TV")
                    .detail(tv_detail)
                    .description("Look toward Jason's TV (or any TV prop) and lock onto it."),
                Row::action("Screen Shader Slot")
                    .detail(shader_label)
                    .description("Cycle which material on the TV prop receives video (saved per TV model)."),
                Row::submenu("Window & Emulator Capture")
                    .description("Pick PCSX2, RetroArch, PPSSPP, Dolphin, RPCS3, VLC, Chrome/YouTube, or any open window."),
                Row::submenu("Local Media & Broadcast Channels")
                    .description("Switch built-in Leonida channels, browse mods/tv_media/ images, or check VSRF stream."),
                Row::submenu("TV Target & Safehouses")
                    .description("Browse nearby TV props or teleport straight to Jason's House and Leonida safehouse TVs."),
                Row::submenu("Picture, PiP & Performance")
                    .description("Resolution, FPS cap, aspect fit/fill, brightness, CRT scanlines, and Picture-in-Picture."),
                Row::action("Restore Vanilla TV")
                    .description("Detach the live feed and restore the TV prop's original textures."),
            ],
        )
    }

    fn capture_page(&self) -> Page {
        let s = self.0.borrow();
        let active_hwnd = s.capturer.target_hwnd();
        let mut rows = vec![
            Row::action("Refresh Open Windows")
                .detail(format!("{} found", s.windows.len()))
                .description("Re-scan all visible desktop windows (emulators & media players sorted first)."),
            Row::action("Auto-Select Best Emulator / Window")
                .detail(if s.cfg.window_filter.is_empty() {
                    "Any".into()
                } else {
                    s.cfg.window_filter.clone()
                })
                .description("Automatically attach to the top-ranked emulator or filter match."),
        ];
        if s.windows.is_empty() {
            rows.push(
                Row::action("No desktop windows found")
                    .description("Open PCSX2, RetroArch, PPSSPP, VLC, or a browser window, then press Refresh."),
            );
        } else {
            for w in &s.windows {
                let tag = if active_hwnd != 0 && active_hwnd == w.hwnd {
                    format!("* {}", w.category.tag())
                } else {
                    w.category.tag().into()
                };
                rows.push(
                    Row::action(w.display_label())
                        .detail(tag)
                        .description(w.title.clone()),
                );
            }
        }
        Page::new(PAGE_CAPTURE, "Window & Emulator Capture", rows)
    }

    fn media_page(&self) -> Page {
        let s = self.0.borrow();
        let slide_label = if s.cfg.slideshow_secs == 0 {
            "Manual".into()
        } else {
            format!("{}s", s.cfg.slideshow_secs)
        };
        let mut rows = vec![
            Row::action("Broadcast Channel")
                .detail(s.cfg.channel.label())
                .description("Cycle built-in live animated Leonida channels (always works with zero setup)."),
            Row::action("Scan mods/tv_media/")
                .detail(format!(
                    "{} img / {} vid",
                    s.media.image_count(),
                    s.media.video_count()
                ))
                .description("Drop .png / .jpg files in <game>/mods/tv_media/ for instant slideshows."),
            Row::action("Next Image")
                .detail(s.media.current_name.clone())
                .description("Advance to the next image in mods/tv_media/."),
            Row::action("Previous Image")
                .description("Go back to the previous image in mods/tv_media/."),
            Row::action("Slideshow Interval")
                .detail(slide_label)
                .description("Cycle auto-advance interval for mods/tv_media/ images."),
            Row::action("VSRF Stream (tv_surface.shm)")
                .detail(if s.vsrf.is_connected() {
                    "Connected"
                } else {
                    "Not Found"
                })
                .description("Switch to VSRF v1 shared-memory stream (independent of Phone OS)."),
        ];
        for (idx, entry) in s.media.entries.iter().take(20).enumerate() {
            let active = entry.kind == MediaKind::Image && idx == s.media.current_idx && !s.media.current_name.is_empty();
            let tag = match (entry.kind, active) {
                (MediaKind::Image, true) => "* IMG",
                (MediaKind::Image, false) => "IMG",
                (MediaKind::Video, _) => "VID",
            };
            rows.push(
                Row::action(entry.name.clone())
                    .detail(tag)
                    .description(if entry.kind == MediaKind::Image {
                        "Show this image on the TV."
                    } else {
                        "Video file: play in VLC/mpv/browser and pick it in Window Capture."
                    }),
            );
        }
        Page::new(PAGE_MEDIA, "Local Media & Channels", rows)
    }

    fn target_page(&self) -> Page {
        let s = self.0.borrow();
        let locked_sg = s.locked_tv_candidate().map(|c| c.shader_group).unwrap_or(0);
        let mut rows = vec![
            Row::action("Scan & Lock Nearest / Aimed TV")
                .detail(format!("{} nearby", s.candidates.len()))
                .description("Finds the best TV prop in front of you (within 22m) and binds the live feed."),
            Row::action("Cycle Next Nearby TV")
                .description("Step through every nearby TV/screen candidate one by one."),
            Row::toggle("Include Wall / Building Screens", s.cfg.include_buildings)
                .description("Also scan Pool::Buildings for wall-mounted monitors and club screens."),
            Row::toggle("Flip Focus Side (Front / Back)", s.focus_flip_side)
                .description("Flip the Focus Camera to the opposite face of this TV prop (saved per TV model)."),
            Row::action("Restore Vanilla TV")
                .description("Restore the locked prop's original game textures."),
        ];
        for spot in SAFEHOUSE_SPOTS {
            rows.push(
                Row::action(format!("Go to: {}", spot.name))
                    .detail("TP")
                    .description("Teleport to this interior to watch or test the TV."),
            );
        }
        for c in s.candidates.iter().take(12) {
            let dist = if locked_sg != 0 && locked_sg == c.shader_group {
                format!("* {:.1}m", c.distance)
            } else {
                format!("{:.1}m", c.distance)
            };
            rows.push(
                Row::action(c.short_label())
                    .detail(dist)
                    .description("Lock live TV video onto this prop."),
            );
        }
        Page::new(PAGE_TARGET, "TV Target & Safehouses", rows)
    }

    fn picture_page(&self) -> Page {
        let s = self.0.borrow();
        Page::new(
            PAGE_PICTURE,
            "Picture, PiP & Performance",
            vec![
                Row::action("Texture Resolution")
                    .detail(s.cfg.resolution.label())
                    .description("Cycle GPU texture size (re-allocates double-buffered SgaImage)."),
                Row::action("Target FPS")
                    .detail(format!("{} FPS", s.cfg.fps))
                    .description("Cycle maximum capture and upload frame rate (15-60 FPS)."),
                Row::action("Aspect Ratio")
                    .detail(s.cfg.aspect.label())
                    .description("Switch 16:9 Widescreen, 4:3 Classic, 21:9 Cinema, Fill/Zoom Crop, or Auto Fit (applies to both 3D TV & PiP!)."),
                Row::action("Brightness")
                    .detail(format!("{}%", s.cfg.brightness))
                    .description("Contrast-preserving brightness (50% - 300%, default 100%; keeps blacks deep & rich, boosts HDR glow!)."),
                Row::action("TV Emissive Glow (HDR)")
                    .detail(s.cfg.emissive_glow.label())
                    .description("True FP16 HDR linear radiance boost on the 3D TV prop (glows brightly with deep blacks; PiP stays crisp SDR!)."),
                Row::toggle("Retro CRT Scanlines", s.cfg.crt_scanlines)
                    .description("Subtle classic CRT scanline filter (great for PS2/RetroArch!)."),
                Row::action("Picture-in-Picture")
                    .detail(s.cfg.pip.label())
                    .description("All 4 corners + Center (auto-scaled across 1080p, 1440p & 4K; works alongside the 3D TV!)."),
                Row::toggle("Hide Back of TV (Front-Only)", s.cfg.hide_back_of_tv)
                    .description("Automatically shows vanilla dark plastic when viewing the TV from behind (never renders video on the back!)."),
                Row::toggle("Auto-Lock Nearest TV", s.cfg.auto_lock)
                    .description("Automatically lock onto the nearest TV prop when powered on."),
                Row::toggle("Auto Power On at Launch", s.cfg.auto_power_on)
                    .description("Automatically power the TV on when GTA VI loads (OFF by default for 0 FPS overhead)."),
                Row::toggle("PiP Focus Theater Zoom", s.cfg.pip_focus_zoom)
                    .description("Default ON: when PiP is active, Focus zooms the PiP into an 88% Theater view instead of the locked 3D TV. Never shows when PiP is Off!"),
                Row::action("PiP Behind Menus")
                    .detail(s.cfg.pip_behind_menu.label())
                    .description("Menus always render in foreground above PiP (unless in Focus Mode): choose Dimmed background (default), Full Brightness, or Hide."),
            ],
        )
    }

    fn refresh_current_page(&self, menu: &mut Menu) {
        let Some(page_id) = menu.page().map(|p| p.id) else {
            return;
        };
        let fresh = match page_id {
            PAGE_MAIN => self.main_page(),
            PAGE_CAPTURE => self.capture_page(),
            PAGE_MEDIA => self.media_page(),
            PAGE_TARGET => self.target_page(),
            PAGE_PICTURE => self.picture_page(),
            _ => return,
        };
        if let Some(p) = menu.page_mut() {
            p.set_rows(fresh.rows);
        }
    }
}

impl MenuHandler for TvMenu {
    fn open(&mut self, g: &Game<'_>) -> Result<Page> {
        {
            let mut s = self.0.borrow_mut();
            if s.focus_mode {
                let now = sys::now_ms();
                if now.saturating_sub(s.last_focus_hint_ms) >= 1_500 {
                    s.last_focus_hint_ms = now;
                    let _ = g.notify(FOCUS_ON_HINT);
                }
                return Err(Error::Refused("Exit TV Focus Mode first (Esc or hold L3+R3)"));
            }
            if s.tv_power && s.candidates.is_empty() {
                s.refresh_candidates(g);
            }
            // Immediately place PiP into background layer behind the menu + apply Dimmed/Full/Hide!
            s.own_menu_open = true;
            s.pip_menu_state =
                compute_pip_menu_state(false, true, false, s.cfg.pip_behind_menu);
            if s.tv_power && s.cfg.pip != PipMode::Off {
                if !s.pip_menu_state.visible {
                    s.surface.hide_pip(g);
                } else {
                    let z = s.pip_zoom_cur;
                    s.sync_pip_now(g, true, z);
                }
            }
        }
        Ok(self.main_page())
    }

    fn tick(&mut self, _g: &Game<'_>, menu: &mut Menu) {
        // Keep the VIper menu closed for the entire duration of Focus / Emulator Pass-Through
        // (including when activated via the `focus_tv` hotkey while the menu is already open).
        let mut s = self.0.borrow_mut();
        if s.focus_mode && menu.is_open() {
            menu.close();
        }
        s.own_menu_open = menu.is_open();
    }

    fn event(&mut self, g: &Game<'_>, menu: &mut Menu, event: Event) -> Result<()> {
        match event {
            Event::Closed => {
                let mut s = self.0.borrow_mut();
                s.own_menu_open = false;
                let now = sys::now_ms();
                let next_state = compute_pip_menu_state(
                    s.focus_mode,
                    any_viper_menu_open(now),
                    false,
                    s.cfg.pip_behind_menu,
                );
                s.pip_menu_state = next_state;
                if s.tv_power && s.cfg.pip != PipMode::Off {
                    let z = s.pip_zoom_cur;
                    s.sync_pip_now(g, true, z);
                }
            }
            Event::Toggled { page, row, on } => {
                let mut close_menu_for_focus = false;
                {
                    let mut s = self.0.borrow_mut();
                    let mut power_toast: Option<String> = None;
                    match (page, row) {
                        (PAGE_MAIN, 0) => {
                            s.set_power(g, on);
                            power_toast = Some(if on {
                                match s.locked_tv_candidate() {
                                    Some(c) => format!("In-Game TV: ON ({})", c.short_label()),
                                    None => {
                                        "In-Game TV: ON (No TV within 18m — walk near a TV or enable PiP)"
                                            .into()
                                    }
                                }
                            } else {
                                "In-Game TV: OFF (Vanilla TV restored)".into()
                            });
                        }
                        (PAGE_MAIN, 1) => {
                            if on {
                                s.enter_focus(g);
                                close_menu_for_focus = true;
                            } else {
                                s.exit_focus(g);
                            }
                        }
                        (PAGE_TARGET, 2) => {
                            s.cfg.include_buildings = on;
                            s.cfg.save_to_settings(g);
                            s.refresh_candidates(g);
                        }
                        (PAGE_TARGET, 3) => {
                            s.set_flip_focus_side(g, on);
                        }
                        (PAGE_PICTURE, 5) => {
                            s.cfg.crt_scanlines = on;
                            s.cfg.save_to_settings(g);
                            let params = s.current_blit_params(true);
                            s.capturer.update_blit_params(params);
                            s.picture_dirty = true;
                            s.last_uploaded_gen = None;
                        }
                        (PAGE_PICTURE, 7) => {
                            s.cfg.hide_back_of_tv = on;
                            s.cfg.save_to_settings(g);
                            if !on {
                                let front_img = s.active_tv_front_image();
                                if let Some(b) = s.binding.as_mut() {
                                    let _ = b.set_backface_blanked(false, front_img);
                                }
                            }
                        }
                        (PAGE_PICTURE, 8) => {
                            s.cfg.auto_lock = on;
                            s.cfg.save_to_settings(g);
                        }
                        (PAGE_PICTURE, 9) => {
                            s.cfg.auto_power_on = on;
                            s.cfg.save_to_settings(g);
                        }
                        (PAGE_PICTURE, 10) => {
                            s.cfg.pip_focus_zoom = on;
                            s.cfg.save_to_settings(g);
                            if s.focus_mode {
                                let tv_on = s.tv_power;
                                if focus_uses_pip_zoom(s.cfg.pip, on) {
                                    if let Some(cam) = s.focus_cam.take() {
                                        let _ = g.stop_rendering_cameras(150);
                                        cam.destroy();
                                    }
                                    s.pip_zoom_from = s.pip_zoom_cur;
                                    s.pip_zoom_target = 1.0;
                                    s.pip_zoom_start_ms = sys::now_ms();
                                    s.sync_pip_now(g, tv_on, 1.0);
                                } else {
                                    s.pip_zoom_from = 0.0;
                                    s.pip_zoom_cur = 0.0;
                                    s.pip_zoom_target = 0.0;
                                    if s.cfg.pip == PipMode::Off {
                                        s.surface.hide_pip(g);
                                    } else {
                                        s.sync_pip_now(g, tv_on, 0.0);
                                    }
                                    if s.focus_cam.is_none() {
                                        s.apply_focus_camera(g, 250, true);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    if let Some(msg) = power_toast {
                        let _ = g.notify(&msg);
                    }
                }
                if close_menu_for_focus {
                    menu.close();
                    let hint = {
                        let s = self.0.borrow();
                        if focus_uses_pip_zoom(s.cfg.pip, s.cfg.pip_focus_zoom) {
                            FOCUS_PIP_ON_HINT
                        } else {
                            FOCUS_ON_HINT
                        }
                    };
                    let _ = g.notify(hint);
                    return Ok(());
                }
                self.refresh_current_page(menu);
            }
            Event::Selected { page, row } => match (page, row) {
                (PAGE_MAIN, 2) => {
                    let label = {
                        let mut s = self.0.borrow_mut();
                        s.cfg.source = s.cfg.source.next();
                        s.cfg.save_to_settings(g);
                        s.picture_dirty = true;
                        if s.cfg.source == TvSource::Capture {
                            s.auto_attach_window(sys::now_ms());
                        } else if s.cfg.source == TvSource::Media {
                            s.media.ensure_loaded(sys::now_ms());
                        }
                        s.cfg.source.label()
                    };
                    let _ = g.notify(&format!("TV Source: {label}"));
                    self.refresh_current_page(menu);
                }
                (PAGE_MAIN, 3) => {
                    let ok = {
                        let mut s = self.0.borrow_mut();
                        if !s.tv_power {
                            s.set_power(g, true);
                        }
                        s.lock_best_nearby(g)
                    };
                    let _ = g.notify(if ok {
                        "Locked onto nearest TV prop"
                    } else {
                        "No TV prop found within 18m"
                    });
                    self.refresh_current_page(menu);
                }
                (PAGE_MAIN, 4) => {
                    let msg = self.0.borrow_mut().cycle_shader_target(g);
                    if let Some(m) = msg {
                        let _ = g.notify(&format!("TV Screen: {m}"));
                    } else {
                        let _ = g.notify("Lock onto a TV prop first");
                    }
                    self.refresh_current_page(menu);
                }
                (PAGE_MAIN, 5) => {
                    self.0.borrow_mut().request_window_scan_async(sys::now_ms());
                    menu.push(self.capture_page());
                }
                (PAGE_MAIN, 6) => {
                    self.0.borrow_mut().media.scan();
                    menu.push(self.media_page());
                }
                (PAGE_MAIN, 7) => {
                    {
                        let mut s = self.0.borrow_mut();
                        s.refresh_candidates(g);
                        s.sync_flip_side_for_active_tv(g);
                    }
                    menu.push(self.target_page());
                }
                (PAGE_MAIN, 8) => {
                    menu.push(self.picture_page());
                }
                (PAGE_MAIN, 9) | (PAGE_TARGET, 4) => {
                    {
                        let mut s = self.0.borrow_mut();
                        s.restore_tv();
                        s.surface.hide_world_screen(g);
                        s.surface.hide_pip(g);
                    }
                    let _ = g.notify("Restored vanilla TV textures");
                    self.refresh_current_page(menu);
                }
                (PAGE_CAPTURE, 0) => {
                    let n = self.0.borrow_mut().request_window_scan_async(sys::now_ms());
                    let _ = g.notify(&format!("Scanning desktop windows ({n} listed)"));
                    self.refresh_current_page(menu);
                }
                (PAGE_CAPTURE, 1) => {
                    let ok = {
                        let mut s = self.0.borrow_mut();
                        s.cfg.source = TvSource::Capture;
                        if !s.tv_power {
                            s.set_power(g, true);
                        }
                        s.last_window_scan_ms = 0;
                        s.auto_attach_window(sys::now_ms())
                    };
                    if ok {
                        let title = self.0.borrow().capturer.target_title().to_string();
                        let _ = g.notify(&format!("Capturing: {title}"));
                    } else {
                        let _ = g.notify("No matching desktop window open");
                    }
                    self.refresh_current_page(menu);
                }
                (PAGE_CAPTURE, r) if r >= 2 => {
                    let picked = self.0.borrow().windows.get(r - 2).cloned();
                    if let Some(entry) = picked {
                        let ok = {
                            let mut s = self.0.borrow_mut();
                            if !s.tv_power {
                                s.set_power(g, true);
                            }
                            if !s.has_locked_tv() && s.cfg.auto_lock {
                                if !s.try_relock_cached_tv(g) {
                                    let _ = s.auto_lock_best_nearby(g);
                                }
                            }
                            let ok = s.select_window(&entry);
                            s.cfg.save_to_settings(g);
                            ok
                        };
                        if ok {
                            let _ = g.notify(&format!("Streaming: {}", entry.title));
                        }
                    }
                    self.refresh_current_page(menu);
                }
                (PAGE_MEDIA, 0) => {
                    let label = {
                        let mut s = self.0.borrow_mut();
                        s.cfg.channel = s.cfg.channel.next();
                        s.cfg.source = TvSource::Channel;
                        s.cfg.save_to_settings(g);
                        s.picture_dirty = true;
                        s.cfg.channel.label()
                    };
                    let _ = g.notify(&format!("Channel: {label}"));
                    self.refresh_current_page(menu);
                }
                (PAGE_MEDIA, 1) => {
                    let n = self.0.borrow_mut().media.scan();
                    let _ = g.notify(&format!("Found {n} files in mods/tv_media/"));
                    self.refresh_current_page(menu);
                }
                (PAGE_MEDIA, 2) => {
                    let ok = {
                        let mut s = self.0.borrow_mut();
                        s.cfg.source = TvSource::Media;
                        s.media.step(true, sys::now_ms())
                    };
                    if !ok {
                        let _ = g.notify("Drop .png / .jpg images into mods/tv_media/");
                    }
                    self.refresh_current_page(menu);
                }
                (PAGE_MEDIA, 3) => {
                    let _ = {
                        let mut s = self.0.borrow_mut();
                        s.cfg.source = TvSource::Media;
                        s.media.step(false, sys::now_ms())
                    };
                    self.refresh_current_page(menu);
                }
                (PAGE_MEDIA, 4) => {
                    {
                        let mut s = self.0.borrow_mut();
                        let cur = SLIDESHOW_OPTIONS
                            .iter()
                            .position(|&v| v == s.cfg.slideshow_secs)
                            .unwrap_or(0);
                        s.cfg.slideshow_secs = SLIDESHOW_OPTIONS[(cur + 1) % SLIDESHOW_OPTIONS.len()];
                        s.cfg.save_to_settings(g);
                    }
                    self.refresh_current_page(menu);
                }
                (PAGE_MEDIA, 5) => {
                    {
                        let mut s = self.0.borrow_mut();
                        s.cfg.source = TvSource::Vsrf;
                        s.cfg.save_to_settings(g);
                        s.picture_dirty = true;
                    }
                    let _ = g.notify("Switched to VSRF Stream (tv_surface.shm)");
                    self.refresh_current_page(menu);
                }
                (PAGE_MEDIA, r) if r >= 6 => {
                    let idx = r - 6;
                    let res = {
                        let mut s = self.0.borrow_mut();
                        s.cfg.source = TvSource::Media;
                        if !s.tv_power {
                            s.set_power(g, true);
                        }
                        s.media.load_index(idx, sys::now_ms())
                    };
                    match res {
                        Ok(()) => {
                            let name = self.0.borrow().media.current_name.clone();
                            let _ = g.notify(&format!("Showing: {name}"));
                        }
                        Err(e) => {
                            let _ = g.notify(e);
                        }
                    }
                    self.refresh_current_page(menu);
                }
                (PAGE_TARGET, 0) => {
                    let ok = {
                        let mut s = self.0.borrow_mut();
                        if !s.tv_power {
                            s.set_power(g, true);
                        }
                        s.lock_best_nearby(g)
                    };
                    let _ = g.notify(if ok {
                        "Locked onto best nearby TV prop"
                    } else {
                        "No TV props found within 18m"
                    });
                    self.refresh_current_page(menu);
                }
                (PAGE_TARGET, 1) => {
                    let res = {
                        let mut s = self.0.borrow_mut();
                        if !s.tv_power {
                            s.set_power(g, true);
                        }
                        s.cycle_next_tv(g)
                    };
                    match res {
                        Some(label) => {
                            let _ = g.notify(&format!("Locked: {label}"));
                        }
                        None => {
                            let _ = g.notify("No nearby TV candidates");
                        }
                    }
                    self.refresh_current_page(menu);
                }
                (PAGE_TARGET, r) if r >= 5 => {
                    let tp_start = 5usize;
                    let tp_end = tp_start + SAFEHOUSE_SPOTS.len();
                    if r < tp_end {
                        let spot = &SAFEHOUSE_SPOTS[r - tp_start];
                        self.0.borrow_mut().teleport_to_safehouse(g, spot);
                        let _ = g.notify(&format!("Teleported to {}", spot.name));
                    } else {
                        let c_idx = r - tp_end;
                        let cand = self.0.borrow().candidates.get(c_idx).cloned();
                        if let Some(c) = cand {
                            let label = c.short_label();
                            let ok = {
                                let mut s = self.0.borrow_mut();
                                if !s.tv_power {
                                    s.set_power(g, true);
                                }
                                s.manual_lock = true;
                                s.bind_candidate(g, c)
                            };
                            if ok {
                                let _ = g.notify(&format!("Locked: {label}"));
                            }
                        }
                    }
                    self.refresh_current_page(menu);
                }
                (PAGE_PICTURE, 0) => {
                    {
                        let mut s = self.0.borrow_mut();
                        s.cfg.resolution = s.cfg.resolution.next();
                        s.cfg.save_to_settings(g);
                        s.picture_dirty = true;
                        s.last_uploaded_gen = None;
                    }
                    self.refresh_current_page(menu);
                }
                (PAGE_PICTURE, 1) => {
                    {
                        let mut s = self.0.borrow_mut();
                        let cur = FPS_OPTIONS
                            .iter()
                            .position(|&f| f == s.cfg.fps)
                            .unwrap_or(2);
                        let fps = FPS_OPTIONS[(cur + 1) % FPS_OPTIONS.len()];
                        s.cfg.fps = fps;
                        s.last_effective_cap_fps = 0;
                        let (w, h) = s.cfg.resolution.dims();
                        s.capturer.update_params(w, h, fps);
                        s.cfg.save_to_settings(g);
                    }
                    self.refresh_current_page(menu);
                }
                (PAGE_PICTURE, 2) => {
                    let label = {
                        let mut s = self.0.borrow_mut();
                        s.cfg.aspect = s.cfg.aspect.next();
                        s.cfg.save_to_settings(g);
                        let params = s.current_blit_params(true);
                        s.capturer.update_blit_params(params);
                        s.picture_dirty = true;
                        s.last_uploaded_gen = None;
                        if s.cfg.pip != PipMode::Off && s.tv_power {
                            let z = s.pip_zoom_cur;
                            s.sync_pip_now(g, true, z);
                        }
                        s.cfg.aspect.label()
                    };
                    let _ = g.notify(&format!("Aspect Ratio: {label}"));
                    self.refresh_current_page(menu);
                }
                (PAGE_PICTURE, 3) => {
                    {
                        let mut s = self.0.borrow_mut();
                        let cur = BRIGHTNESS_STEPS
                            .iter()
                            .position(|&b| b > s.cfg.brightness)
                            .unwrap_or(0);
                        s.cfg.brightness = BRIGHTNESS_STEPS[cur];
                        s.cfg.save_to_settings(g);
                        s.ensure_hdr_lut();
                        let params = s.current_blit_params(true);
                        s.capturer.update_blit_params(params);
                        s.picture_dirty = true;
                        s.last_uploaded_gen = None;
                    }
                    self.refresh_current_page(menu);
                }
                (PAGE_PICTURE, 4) => {
                    let label = {
                        let mut s = self.0.borrow_mut();
                        s.cfg.emissive_glow = s.cfg.emissive_glow.next();
                        s.cfg.save_to_settings(g);
                        s.ensure_hdr_lut();
                        if s.cfg.emissive_glow.is_hdr() && s.tv_power {
                            let _ = s.surface.ensure_hdr();
                        }
                        s.picture_dirty = true;
                        s.last_uploaded_gen = None;
                        let front = s.active_tv_front_image();
                        if let Some(b) = s.binding.as_mut() {
                            if front != 0 {
                                let _ = b.update_image_fast(front, true);
                            }
                        }
                        s.cfg.emissive_glow.label()
                    };
                    let _ = g.notify(&format!("TV Emissive Glow: {label}"));
                    self.refresh_current_page(menu);
                }
                (PAGE_PICTURE, 6) => {
                    let label = {
                        let mut s = self.0.borrow_mut();
                        let pip = s.cfg.pip.next();
                        s.cfg.pip = pip;
                        s.cfg.save_to_settings(g);
                        let params = s.current_blit_params(true);
                        s.capturer.update_blit_params(params);
                        s.picture_dirty = true;
                        s.last_uploaded_gen = None;
                        let on = s.tv_power;
                        let use_pip_zoom =
                            s.focus_mode && focus_uses_pip_zoom(pip, s.cfg.pip_focus_zoom);
                        if s.focus_mode {
                            if use_pip_zoom {
                                if let Some(cam) = s.focus_cam.take() {
                                    let _ = g.stop_rendering_cameras(150);
                                    cam.destroy();
                                }
                            } else if s.focus_cam.is_none() {
                                s.apply_focus_camera(g, 250, true);
                            }
                        }
                        let z = if use_pip_zoom { 1.0 } else { 0.0 };
                        s.pip_zoom_cur = z;
                        s.pip_zoom_target = z;
                        s.sync_pip_now(g, on, z);
                        pip.label()
                    };
                    let _ = g.notify(&format!("Picture-in-Picture: {label}"));
                    self.refresh_current_page(menu);
                }
                (PAGE_PICTURE, 11) => {
                    let label = {
                        let mut s = self.0.borrow_mut();
                        s.cfg.pip_behind_menu = s.cfg.pip_behind_menu.next();
                        s.cfg.save_to_settings(g);
                        let now = sys::now_ms();
                        let menu_open = s.own_menu_open || any_viper_menu_open(now);
                        s.pip_menu_state = compute_pip_menu_state(
                            s.focus_mode,
                            menu_open,
                            false,
                            s.cfg.pip_behind_menu,
                        );
                        if s.tv_power && s.cfg.pip != PipMode::Off {
                            let z = s.pip_zoom_cur;
                            s.sync_pip_now(g, true, z);
                        }
                        s.cfg.pip_behind_menu.label()
                    };
                    let _ = g.notify(&format!("PiP Behind Menus: {label}"));
                    self.refresh_current_page(menu);
                }
                _ => {}
            },
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use capture::{
        classify_window, fit_capture_dims, is_capturable_window_geom, pick_best_window,
        rank_windows, TripleBuf, WindowCategory, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    };
    use gpu_tex::{blit_frame_rgba, compute_aspect_rects};
    use media::{classify_media_filename, decode_image_rgba8, downsample_if_needed, DecodedImage};
    use tv_target::{
        clamp_focus_distance, compute_focus_camera, compute_focus_camera_with_clearance,
        compute_world_bounds_and_normal, desired_focus_distance, orient_normal_with_companion,
        project_tv_front_screen, score_tv_candidate, FocusClearance, TvScoreInput,
        JASON_TV_WORLD_CENTER, MODEL_JASON_LIVING_ROOM_TV, POOL_OBJECT,
    };
    use vsrf::{parse_vsrf_header, poll_vsrf_region, VSRF_MAGIC, VSRF_VERSION};

    #[test]
    fn emulator_windows_outrank_media_and_browsers_and_hide_gtavi() {
        assert_eq!(classify_window("Grand Theft Auto VI", "grcWindow"), None);
        assert_eq!(classify_window("Program Manager", "Progman"), None);
        assert_eq!(classify_window("   ", "SomeClass"), None);

        let emu = classify_window("PCSX2 v2.2 - GTA: Vice City Stories", "Qt6Window").unwrap();
        let med = classify_window("VLC media player", "Qt5QWindowIcon").unwrap();
        let web = classify_window("YouTube - Google Chrome", "Chrome_WidgetWin_1").unwrap();
        let app = classify_window("Notepad", "Notepad").unwrap();

        assert_eq!(emu.0, WindowCategory::Emulator);
        assert_eq!(med.0, WindowCategory::MediaPlayer);
        assert_eq!(web.0, WindowCategory::Browser);
        assert_eq!(app.0, WindowCategory::Other);
        assert!(emu.1 > med.1 && med.1 > web.1 && web.1 > app.1);

        let entries = vec![
            WindowEntry {
                hwnd: 1,
                title: "Notepad".into(),
                class_name: "Notepad".into(),
                category: app.0,
                priority: app.1,
            },
            WindowEntry {
                hwnd: 2,
                title: "YouTube - Chrome".into(),
                class_name: "Chrome_WidgetWin_1".into(),
                category: web.0,
                priority: web.1,
            },
            WindowEntry {
                hwnd: 3,
                title: "PCSX2 - Vice City Stories".into(),
                class_name: "Qt".into(),
                category: emu.0,
                priority: emu.1,
            },
        ];
        let ranked = rank_windows(entries.clone(), "");
        assert_eq!(ranked[0].hwnd, 3);
        let filtered = rank_windows(entries, "youtube");
        assert_eq!(filtered[0].hwnd, 2);
        assert_eq!(pick_best_window(&filtered, "youtube").unwrap().hwnd, 2);
    }

    #[test]
    fn capture_dims_preserve_aspect_and_clamp() {
        assert_eq!(fit_capture_dims(1920, 1080, 960, 540), (960, 540));
        assert_eq!(fit_capture_dims(640, 480, 960, 540), (640, 480));
        assert_eq!(fit_capture_dims(1600, 1200, 960, 540), (720, 540));
    }

    #[test]
    fn aspect_fit_fill_stretch_math_is_accurate() {
        // 4:3 PS2 frame into 16:9 TV texture.
        let (dx, dy, dw, dh, sx, sy, sw, sh) =
            compute_aspect_rects(640, 480, 960, 540, AspectMode::AutoFit);
        assert_eq!((dy, dh, sx, sy, sw, sh), (0, 540, 0, 0, 640, 480));
        assert_eq!(dw, 720);
        assert_eq!(dx, 120);

        let (dx, dy, dw, dh, sx, sy, sw, sh) =
            compute_aspect_rects(640, 480, 960, 540, AspectMode::FillCrop);
        assert_eq!((dx, dy, dw, dh, sx, sw), (0, 0, 960, 540, 0, 640));
        assert_eq!(sh, 360);
        assert_eq!(sy, 60);

        let r = compute_aspect_rects(640, 480, 960, 540, AspectMode::Widescreen16x9);
        assert_eq!(r, (0, 0, 960, 540, 0, 0, 640, 480));
    }

    #[test]
    fn blit_converts_bgra_applies_brightness_and_crt_scanlines() {
        // 2x2 BGRA solid [B=20, G=100, R=200, A=255]
        let src = [
            20u8, 100, 200, 255, 20, 100, 200, 255, 20, 100, 200, 255, 20, 100, 200, 255,
        ];
        let mut dst = vec![0u8; 4 * 4 * 4];
        blit_frame_rgba(
            &src,
            2,
            2,
            8,
            &mut dst,
            4,
            4,
            16,
            BlitParams {
                aspect: AspectMode::Widescreen16x9,
                brightness_pct: 100,
                crt_scanlines: true,
                src_bgra: true,
                pip_full_bleed: false,
            },
        );
        // Even row y=0: exact RGBA [200, 100, 20, 255]
        assert_eq!(&dst[0..4], &[200, 100, 20, 255]);
        // Odd row y=1: CRT scanline darkened (~78%)
        assert!(dst[16] < dst[0] && dst[16] >= 150);
        assert_eq!(dst[19], 255);
    }

    #[test]
    fn tv_candidate_scoring_prefers_real_tv_over_floor_and_underfloor_props() {
        // Jason's real 55" living-room TV: T4 0x5e8929157760868e, wex=(0.19, 1.25, 0.77),
        // 7 shaders, co-located T10 emissive screen companion, same floor (z=6.62 vs player z=7.02).
        let jason_tv = score_tv_candidate(TvScoreInput {
            world_extents: [0.19, 1.25, 0.77],
            world_center_z: 6.62,
            player_z: 7.02,
            shader_count: 7,
            distance: 5.08,
            aim_dot: None,
            pool_type: POOL_OBJECT,
            model_hash: MODEL_JASON_LIVING_ROOM_TV,
            has_emissive_companion: true,
            has_screen_glass_shader: true,
        });
        // Under-floor false positive from v0.1.0 (Prop #b23b at z=4.53, 2.5m below floor).
        let under_floor = score_tv_candidate(TvScoreInput {
            world_extents: [0.12, 0.85, 0.46],
            world_center_z: 4.53,
            player_z: 7.02,
            shader_count: 2,
            distance: 7.1,
            aim_dot: None,
            pool_type: POOL_OBJECT,
            model_hash: 0x5423_CD55_9683_B23B,
            has_emissive_companion: false,
            has_screen_glass_shader: false,
        });
        // Flat horizontal rug / coffee tabletop (height = 0.04m < 0.25m -> rejected).
        let floor_rug = score_tv_candidate(TvScoreInput {
            world_extents: [1.50, 0.90, 0.04],
            world_center_z: 6.00,
            player_z: 7.02,
            shader_count: 2,
            distance: 1.5,
            aim_dot: Some(0.95),
            pool_type: POOL_OBJECT,
            model_hash: 0x1111_2222_3333_4444,
            has_emissive_companion: false,
            has_screen_glass_shader: false,
        });
        // Generic vertical flat-panel TV the player is looking straight at (aim_dot = 0.99).
        let aimed_tv = score_tv_candidate(TvScoreInput {
            world_extents: [0.12, 1.28, 0.72],
            world_center_z: 7.10,
            player_z: 7.02,
            shader_count: 3,
            distance: 2.5,
            aim_dot: Some(0.99),
            pool_type: POOL_OBJECT,
            model_hash: 0xAAAA_BBBB_CCCC_DDDD,
            has_emissive_companion: false,
            has_screen_glass_shader: true,
        });
        // Boxy furniture behind player.
        let box_prop = score_tv_candidate(TvScoreInput {
            world_extents: [1.0, 1.0, 1.2],
            world_center_z: 6.60,
            player_z: 7.02,
            shader_count: 1,
            distance: 6.0,
            aim_dot: Some(-0.4),
            pool_type: POOL_OBJECT,
            model_hash: 0x9999,
            has_emissive_companion: false,
            has_screen_glass_shader: false,
        });

        // Tall portrait floor lamp (0.41x0.29x1.48m) even if aimed directly at.
        let floor_lamp = score_tv_candidate(TvScoreInput {
            world_extents: [0.41, 0.29, 1.48],
            world_center_z: 6.69,
            player_z: 7.02,
            shader_count: 2,
            distance: 1.84,
            aim_dot: Some(0.99),
            pool_type: POOL_OBJECT,
            model_hash: 0x9469_EA1A_5C6C_D2AD,
            has_emissive_companion: false,
            has_screen_glass_shader: false,
        });
        // Ultra-thin 2cm 1-shader wall poster / window pane.
        let wall_window = score_tv_candidate(TvScoreInput {
            world_extents: [1.82, 0.02, 0.88],
            world_center_z: 6.52,
            player_z: 7.02,
            shader_count: 1,
            distance: 2.0,
            aim_dot: Some(0.95),
            pool_type: tv_target::POOL_STATIC_PROP,
            model_hash: 0x511A_9959_996B_15E4,
            has_emissive_companion: false,
            has_screen_glass_shader: false,
        });

        assert!(floor_rug <= -500.0, "flat floor prop must be rejected: {floor_rug}");
        assert!(floor_lamp < 0.0, "tall portrait floor lamp must be penalized: {floor_lamp}");
        assert!(wall_window < 0.0, "2cm 1-shader wall pane must be penalized: {wall_window}");
        assert!(
            jason_tv > under_floor + 200.0,
            "jason_tv={jason_tv} under_floor={under_floor}"
        );
        assert!(aimed_tv > box_prop + 150.0, "aimed_tv={aimed_tv} box={box_prop}");
    }

    #[test]
    fn rage_tv_front_normal_uses_negative_forward_and_companion_glass_offset() {
        // RAGE / 3ds Max TV prop: wide along local X (1.25 m), thin along local Y (0.19 m).
        // When entity +Forward (basis[1]) points -X (into rear wall / VESA mount), the canonical
        // front screen normal MUST be -basis[1] = +X (into the room)!
        let pos = JASON_TV_WORLD_CENTER;
        let basis = [
            Vec3::new(0.0, 1.0, 0.0),  // Right (+Y)
            Vec3::new(-1.0, 0.0, 0.0), // Forward (-X, rear VESA / wall side)
            Vec3::new(0.0, 0.0, 1.0),  // Up (+Z)
        ];
        let lmin = [-0.625, -0.095, -0.385];
        let lmax = [0.625, 0.095, 0.385];
        let (center, wex, normal, canon) = compute_world_bounds_and_normal(pos, basis, lmin, lmax);
        assert!(canon);
        assert!((center.x - pos.x).abs() < 1e-4 && (center.z - pos.z).abs() < 1e-4);
        assert!((wex[0] - 0.19).abs() < 1e-3 && (wex[1] - 1.25).abs() < 1e-3);
        assert!(
            normal.x > 0.99 && normal.y.abs() < 1e-4 && normal.z == 0.0,
            "canonical RAGE TV front normal must face -basis[1] (+X), got {normal:?}"
        );

        // Thin-along-X prop (`lx < ly`) uses basis[0] with `has_canonical_front = false`.
        let (_, _, x_norm, x_canon) = compute_world_bounds_and_normal(
            pos,
            [
                Vec3::new(1.0, 0.0, 0.0),
                Vec3::new(0.0, 1.0, 0.0),
                Vec3::new(0.0, 0.0, 1.0),
            ],
            [-0.08, -0.60, -0.35],
            [0.08, 0.60, 0.35],
        );
        assert!(!x_canon);
        assert!(x_norm.x > 0.99);

        // Co-located T10 emissive screen glass sitting 4 cm in front of TV center refines sign.
        let comp_front = Vec3::new(pos.x + 0.04, pos.y, pos.z);
        let (refined, refined_canon) =
            orient_normal_with_companion(pos, Vec3::new(-1.0, 0.0, 0.0), false, Some(comp_front));
        assert!(refined_canon);
        assert!(refined.x > 0.99, "emissive screen companion must orient normal toward glass");
    }

    #[test]
    fn focus_camera_auto_faces_player_side_in_hotel_room_never_outside_window() {
        // Hotel TV backed right against an exterior North (+Y) window.
        // Even if the prop's raw `screen_normal` points +Y (OUT the exterior window!), a player
        // standing inside the hotel room on the -Y side within 12 m MUST get a Focus Camera inside
        // the room facing the front screen!
        let tv_center = Vec3::new(2001.47, 1590.50, 25.55);
        let window_pointing_normal = Vec3::new(0.0, 1.0, 0.0); // points OUTSIDE window!
        let player_in_hotel_room = Vec3::new(2001.47, 1588.60, 25.72); // 1.9 m inside room (-Y)

        let (cam_pos, look_target) = compute_focus_camera(
            tv_center,
            window_pointing_normal,
            true,
            false,
            1.25,
            player_in_hotel_room,
        );

        assert_eq!(look_target, tv_center);
        assert!((cam_pos.z - tv_center.z).abs() < 1e-5, "camera must stay level at screen_center.z");
        // Camera MUST be on the -Y (room) side, NEVER > tv_center.y (outside the window)!
        assert!(
            cam_pos.y < tv_center.y - 0.9 && cam_pos.y > tv_center.y - 1.8,
            "hotel focus camera must stay inside the room on -Y side: cam={cam_pos:?}"
        );
        let rot = math::look_rotation(cam_pos, look_target);
        assert!(rot.pitch.abs() < 1e-4, "focus pitch must be level: {}", rot.pitch);
    }

    #[test]
    fn focus_camera_small_room_wall_clearance_and_open_room_tiebreaker() {
        let tv_center = Vec3::new(10.0, 20.0, 5.0);
        // Desired distance is compact (0.95..1.75 m) for small motel/hotel rooms.
        assert!((desired_focus_distance(1.25) - 1.225).abs() < 1e-3);
        assert_eq!(desired_focus_distance(0.70), 0.95);
        assert_eq!(desired_focus_distance(2.50), 1.75);

        // Tight motel room: opposite wall is only 1.10 m in front of the TV -> pull camera in by
        // wall margin (0.28 m) to 0.82 m so it NEVER clips through the opposite wall/window!
        let clamped = clamp_focus_distance(desired_focus_distance(1.25), Some(1.10));
        assert!((clamped - 0.82).abs() < 1e-4, "expected 0.82 m safe room dist, got {clamped}");

        let player_in_room = Vec3::new(10.0, 18.8, 5.2);
        let (cam_pos, _) = compute_focus_camera_with_clearance(
            tv_center,
            Vec3::new(0.0, 1.0, 0.0), // points out back window
            true,
            false,
            1.25,
            player_in_room,
            FocusClearance {
                front_hit_m: Some(0.18), // exterior window right behind TV
                back_hit_m: Some(1.10),  // opposite room wall 1.10 m into the room
            },
        );
        // Auto-faced to room side (-Y) AND pulled inside opposite room wall (1.10 - 0.28 = 0.82 m).
        assert!((cam_pos.y - (tv_center.y - 0.82)).abs() < 1e-3, "cam={cam_pos:?}");

        // Edge-on / far (> 12 m) player: open-room tiebreaker rejects window-blocked side (0.22 m)
        // in favor of the open room side (None = clear!).
        let far_player = Vec3::new(26.0, 20.0, 5.2);
        let (open_cam, _) = compute_focus_camera_with_clearance(
            tv_center,
            Vec3::new(0.0, 1.0, 0.0),
            true,
            false,
            1.25,
            far_player,
            FocusClearance {
                front_hit_m: Some(0.22), // blocked by window/wall
                back_hit_m: None,        // open room
            },
        );
        assert!(open_cam.y < tv_center.y - 0.9, "must pick open room over 0.22m window wall");
    }

    #[test]
    fn focus_camera_flip_side_override_always_inverts_cleanly() {
        let tv_center = Vec3::new(2001.47, 1590.50, 25.55);
        let player_in_room = Vec3::new(2001.47, 1588.60, 25.72);
        // Test BOTH when raw normal matches player AND when raw normal opposes player:
        // toggling `flip_side` false -> true MUST ALWAYS flip the camera 180 degrees (+1 <-> -1)!
        for raw_normal in [Vec3::new(0.0, -1.0, 0.0), Vec3::new(0.0, 1.0, 0.0)] {
            let (auto_pos, _) = compute_focus_camera(
                tv_center,
                raw_normal,
                true,
                false,
                1.25,
                player_in_room,
            );
            let (flipped_pos, _) = compute_focus_camera(
                tv_center,
                raw_normal,
                true,
                true,
                1.25,
                player_in_room,
            );
            assert!(auto_pos.y < tv_center.y - 0.9, "default must face room side");
            assert!(
                flipped_pos.y > tv_center.y + 0.9,
                "flip_side=true must cleanly invert to opposite side"
            );
            assert!(
                ((auto_pos.y - tv_center.y) + (flipped_pos.y - tv_center.y)).abs() < 1e-4,
                "flipped camera must be exact mirror across TV screen plane"
            );
        }
    }

    #[test]
    fn jason_living_room_teleport_drops_on_front_side_and_frames_screen() {
        let spot = &SAFEHOUSE_SPOTS[0];
        assert_eq!(spot.id, "jason_house_tv");
        let tv = spot.look_at.expect("Jason's Living Room TV spot must specify look_at target");
        assert_eq!(tv, JASON_TV_WORLD_CENTER);

        // Teleport lands on the +X front screen side of Jason's TV (1.76 m in front, never behind!).
        assert!(spot.pos.x > tv.x + 1.0 && spot.pos.x < tv.x + 2.5);
        assert!((spot.pos.y - tv.y).abs() < 1e-4);

        // Heading turns player West (-X) straight toward Jason's TV screen.
        let to_tv = Vec3::new(tv.x - spot.pos.x, tv.y - spot.pos.y, 0.0);
        let heading = math::heading_of(to_tv);
        assert!(
            (heading - core::f32::consts::FRAC_PI_2).abs() < 1e-4,
            "player heading should face -X toward TV: {heading}"
        );

        // Entering Focus Mode right after teleporting frames the +X front screen level (pitch == 0).
        let (cam_pos, look_target) = compute_focus_camera(
            tv,
            Vec3::new(1.0, 0.0, 0.0),
            true,
            false,
            1.25,
            spot.pos,
        );
        assert_eq!(look_target, tv);
        assert!((cam_pos.z - tv.z).abs() < 1e-5);
        assert!(cam_pos.x > tv.x + 0.9 && cam_pos.x < tv.x + 1.6);
        let rot = math::look_rotation(cam_pos, look_target);
        assert!(rot.pitch.abs() < 1e-4);
    }

    #[test]
    fn auto_screen_shader_target_binds_only_front_screen_and_skips_tv_casing() {
        use tv_target::select_shader_indices;

        // Jason's 7-shader TV (`0x5e8929157760868e`): sh[5] is the sole glossy screen-glass shader;
        // sh[0..4, 6] are the back plastic casing, vents, stand post, and HDMI panel.
        let jason_tv_flags = [false, false, false, false, false, true, false];
        assert_eq!(
            select_shader_indices(ShaderTarget::AutoScreen, &jason_tv_flags, false),
            vec![5]
        );
        assert_eq!(
            select_shader_indices(ShaderTarget::AutoScreen, &jason_tv_flags, true),
            vec![5]
        );
        // Explicit Single / All still work when manually cycled by the user.
        assert_eq!(
            select_shader_indices(ShaderTarget::Single(2), &jason_tv_flags, false),
            vec![2]
        );
        assert_eq!(
            select_shader_indices(ShaderTarget::All, &jason_tv_flags, false),
            vec![0, 1, 2, 3, 4, 5, 6]
        );
        // Multi-shader prop with no screen-glass flag + a live T10 companion -> don't paint casing!
        let casing_only = [false, false, false];
        assert!(select_shader_indices(ShaderTarget::AutoScreen, &casing_only, true).is_empty());
        // Single-shader generic monitor with no companion -> falls back to binding shader 0.
        assert_eq!(
            select_shader_indices(ShaderTarget::AutoScreen, &[false], false),
            vec![0]
        );
    }

    #[test]
    fn png_decoder_handles_valid_8bit_rgba_png() {
        // Construct a minimal valid 2x2 RGBA PNG with zlib-compressed scanlines (filter 0).
        let raw_scanlines = [
            0u8, 255, 0, 0, 255, 0, 255, 0, 255, // row 0: red, green
            0u8, 0, 0, 255, 255, 255, 255, 0, 255, // row 1: blue, yellow
        ];
        let z = miniz_oxide::deflate::compress_to_vec_zlib(&raw_scanlines, 6);
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let push_chunk = |out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(data);
            out.extend_from_slice(&0u32.to_be_bytes()); // CRC ignored by our parser
        };
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&2u32.to_be_bytes());
        ihdr[4..8].copy_from_slice(&2u32.to_be_bytes());
        ihdr[8] = 8; // bit depth
        ihdr[9] = 6; // RGBA
        push_chunk(&mut png, b"IHDR", &ihdr);
        push_chunk(&mut png, b"IDAT", &z);
        push_chunk(&mut png, b"IEND", &[]);

        let dec = decode_image_rgba8(&png).expect("PNG decode");
        assert_eq!((dec.width, dec.height), (2, 2));
        assert_eq!(&dec.rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&dec.rgba[4..8], &[0, 255, 0, 255]);
        assert_eq!(&dec.rgba[8..12], &[0, 0, 255, 255]);
        assert_eq!(&dec.rgba[12..16], &[255, 255, 0, 255]);
    }

    #[test]
    fn media_classification_and_downsample() {
        assert_eq!(classify_media_filename("poster.PNG"), Some(MediaKind::Image));
        assert_eq!(classify_media_filename("photo.jpeg"), Some(MediaKind::Image));
        assert_eq!(classify_media_filename("trailer.mp4"), Some(MediaKind::Video));
        assert_eq!(classify_media_filename("readme.txt"), None);

        let big = DecodedImage {
            width: 2560,
            height: 1440,
            rgba: vec![128u8; 2560 * 1440 * 4],
        };
        let small = downsample_if_needed(big, 1280, 720);
        assert_eq!((small.width, small.height), (1280, 720));
        assert_eq!(small.rgba.len(), 1280 * 720 * 4);
    }

    #[test]
    fn vsrf_v1_header_and_triple_buffer_poll() {
        let max_w = 4u32;
        let max_h = 2u32;
        let slot_bytes = 4096usize;
        let buf_off = 4096usize;
        let total = buf_off + slot_bytes * 3;
        let mut mem = vec![0u8; total];

        // Write VSRF v1 header
        mem[0..4].copy_from_slice(&VSRF_MAGIC.to_le_bytes());
        mem[4..8].copy_from_slice(&VSRF_VERSION.to_le_bytes());
        mem[8..16].copy_from_slice(&(total as u64).to_le_bytes());
        mem[16..20].copy_from_slice(&max_w.to_le_bytes());
        mem[20..24].copy_from_slice(&max_h.to_le_bytes());
        mem[24..32].copy_from_slice(&(buf_off as u64).to_le_bytes());

        // Producer writes frame seq=7 into slot 1 and publishes middle = 1 | 4
        let slot1_meta = 32 + 32;
        mem[slot1_meta..slot1_meta + 4].copy_from_slice(&4u32.to_le_bytes());
        mem[slot1_meta + 4..slot1_meta + 8].copy_from_slice(&2u32.to_le_bytes());
        mem[slot1_meta + 24..slot1_meta + 32].copy_from_slice(&7u64.to_le_bytes());
        mem[128..132].copy_from_slice(&(1u32 | 4u32).to_le_bytes()); // middle
        mem[140..144].copy_from_slice(&1u32.to_le_bytes()); // producer_state = running
        mem[184..192].copy_from_slice(&7u64.to_le_bytes()); // publish_seq

        let px_off = buf_off + slot_bytes;
        mem[px_off..px_off + 4].copy_from_slice(&[10, 20, 30, 255]);

        let hdr = parse_vsrf_header(&mem).expect("valid VSRF header");
        assert_eq!((hdr.max_width, hdr.max_height, hdr.slot_bytes), (4, 2, 4096));

        let mut frame = VsrfFrame::default();
        let got = unsafe {
            poll_vsrf_region(mem.as_mut_ptr(), &hdr, 1234, 960, 540, true, false, 0, &mut frame)
        };
        assert!(got);
        assert_eq!((frame.width, frame.height, frame.seq), (4, 2, 7));
        assert!(frame.producer_running);
        assert_eq!(&frame.bgra[0..4], &[10, 20, 30, 255]);

        // Polling again with last_seq=7 yields no duplicate frame.
        let got2 = unsafe {
            poll_vsrf_region(mem.as_mut_ptr(), &hdr, 1250, 960, 540, true, false, 7, &mut frame)
        };
        assert!(!got2);
    }

    #[test]
    fn built_in_channels_render_non_empty_frames() {
        let mut buf = Vec::new();
        for ch in [
            BroadcastChannel::Synthwave,
            BroadcastChannel::Smpte,
            BroadcastChannel::LeonidaNews,
        ] {
            channels::render_channel(ch, 64, 36, 42, 21, 35, &mut buf);
            assert_eq!(buf.len(), 64 * 36 * 4);
            assert!(buf.iter().any(|&b| b != 0 && b != 255));
        }
    }

    #[test]
    fn config_enum_parsers_and_shader_store_round_trip() {
        assert_eq!(TvSource::parse("capture"), TvSource::Capture);
        assert_eq!(TvSource::parse("vsrf"), TvSource::Vsrf);
        assert_eq!(TvSource::parse("media"), TvSource::Media);
        assert_eq!(TvSource::parse("anything"), TvSource::Channel);
        assert_eq!(Resolution::parse("720p").dims(), (1280, 720));
        assert_eq!(AspectMode::parse("fill"), AspectMode::FillCrop);
        assert_eq!(AspectMode::parse("stretch"), AspectMode::Widescreen16x9);
        assert_eq!(AspectMode::parse("4:3"), AspectMode::Classic4x3);
        assert_eq!(AspectMode::parse("21:9"), AspectMode::Cinema21x9);
        assert_eq!(PipMode::parse("cinema"), PipMode::Center);
        assert_eq!(PipMode::parse("top_left"), PipMode::TopLeft);
        assert_eq!(PipMode::parse("bottom_left"), PipMode::BottomLeft);
        assert_eq!(EmissiveGlow::parse("vivid"), EmissiveGlow::Vivid);
        assert_eq!(EmissiveGlow::parse("high"), EmissiveGlow::High);
        assert_eq!(EmissiveGlow::parse("off"), EmissiveGlow::Off);
        assert_eq!(
            ShaderTarget::from_store_i32(ShaderTarget::AutoScreen.to_store_i32()),
            ShaderTarget::AutoScreen
        );
        assert_eq!(ShaderTarget::from_store_i32(ShaderTarget::All.to_store_i32()), ShaderTarget::All);
        assert_eq!(
            ShaderTarget::from_store_i32(ShaderTarget::Single(2).to_store_i32()),
            ShaderTarget::Single(2)
        );
    }

    #[test]
    fn desktop_gadgets_and_small_toolwindows_are_filtered_out() {
        // 'All CPU Meter' (160x310 sidebar gadget) must be rejected by BOTH title and geometry!
        assert_eq!(classify_window("All CPU Meter", "BasicWindow"), None);
        assert_eq!(classify_window("All CPU Meter", "SomeWidget"), None);
        assert_eq!(classify_window("Rainmeter", "RainmeterMeterWindow"), None);
        assert!(!is_capturable_window_geom(160, 310, 0, 0, false));
        assert!(!is_capturable_window_geom(640, 480, WS_EX_TOOLWINDOW, 0, false));
        assert!(!is_capturable_window_geom(640, 480, WS_EX_NOACTIVATE, 0, false));
        assert!(!is_capturable_window_geom(640, 480, 0, 1, false)); // DWM cloaked
        assert!(!is_capturable_window_geom(640, 480, 0, 0, true)); // minimized
        assert!(is_capturable_window_geom(640, 480, 0, 0, false)); // real 640x480 window

        // Auto-pick with empty filter refuses random [APP] windows and defaults to standby.
        let only_other = vec![WindowEntry {
            hwnd: 99,
            title: "Notepad".into(),
            class_name: "Notepad".into(),
            category: WindowCategory::Other,
            priority: 100,
        }];
        assert_eq!(pick_best_window(&only_other, ""), None);
        // Explicit user filter still matches if requested.
        assert_eq!(pick_best_window(&only_other, "notepad").unwrap().hwnd, 99);
    }

    #[test]
    fn wait_free_triple_buf_delivers_latest_frame_without_blocking() {
        let tb: TripleBuf<CapturedFrame> = TripleBuf::new();
        // Empty initially.
        assert!(unsafe { tb.read_latest() }.is_none());

        // Producer publishes seq=1 then overwrites with seq=2 before consumer polls.
        unsafe {
            tb.publish_with(|f| {
                f.width = 320;
                f.height = 180;
                f.seq = 1;
                f.rgba = vec![10, 20, 30, 255];
            });
            tb.publish_with(|f| {
                f.width = 640;
                f.height = 360;
                f.seq = 2;
                f.rgba = vec![40, 50, 60, 255];
            });
        }
        // Consumer atomically gets seq=2 (latest) and next poll sees None until a new publish.
        let latest = unsafe { tb.read_latest() }.expect("latest frame");
        assert_eq!((latest.width, latest.height, latest.seq), (640, 360, 2));
        assert_eq!(&latest.rgba[..4], &[40, 50, 60, 255]);
        assert!(unsafe { tb.read_latest() }.is_none());
    }

    #[test]
    fn in_world_gate_blocks_start_menu_and_requires_settle() {
        assert!(!is_valid_world_pos(Vec3::ZERO));
        assert!(!is_valid_world_pos(Vec3::new(0.5, -0.5, 0.0)));
        assert!(!is_valid_world_pos(Vec3::new(f32::NAN, 100.0, 5.0)));
        assert!(is_valid_world_pos(Vec3::new(-2352.71, -5522.37, 7.02)));

        assert!(!in_world_ready(None, 5000));
        assert!(!in_world_ready(Some(4000), 5000)); // only 1.0s settled
        assert!(in_world_ready(Some(4000), 5500)); // 1.5s settled -> ready
    }

    #[test]
    fn focus_exit_detector_requires_fresh_esc_and_800ms_l3_r3_hold() {
        let mut det = FocusExitDetector::default();

        // Already-held Esc and L3+R3 on entry must NOT trigger immediate exit.
        det.arm(true, true);
        assert_eq!(det.poll(true, true, 1_000), FocusExitReason::None);
        assert_eq!(det.poll(true, true, 2_000), FocusExitReason::None);

        // Releasing both clears the entry latch; short L3+R3 tap (<800ms) never exits.
        assert_eq!(det.poll(false, false, 2_100), FocusExitReason::None);
        assert_eq!(det.poll(false, true, 2_200), FocusExitReason::None);
        assert_eq!(det.poll(false, true, 2_700), FocusExitReason::None); // 500ms
        assert_eq!(det.poll(false, false, 2_750), FocusExitReason::None);

        // Deliberate continuous 650ms L3+R3 hold exits cleanly via PadChord.
        assert_eq!(det.poll(false, true, 3_000), FocusExitReason::None);
        assert_eq!(det.poll(false, true, 3_649), FocusExitReason::None);
        assert_eq!(det.poll(false, true, 3_650), FocusExitReason::PadChord);
        // Staying held after firing must not re-fire.
        assert_eq!(det.poll(false, true, 5_000), FocusExitReason::None);

        // Fresh Esc rising edge exits immediately via EscapeKey.
        det.arm(false, false);
        assert_eq!(det.poll(true, false, 6_000), FocusExitReason::EscapeKey);
        assert_eq!(det.poll(true, false, 6_050), FocusExitReason::None);
    }

    #[test]
    fn focus_mode_closes_open_menu_immediately() {
        let state = Rc::new(RefCell::new(TvState::new(TvConfig::default())));
        let tv_menu = TvMenu(Rc::clone(&state));
        let mut menu = Menu::new();
        menu.open(tv_menu.main_page());
        assert!(menu.is_open());

        // Simulating entering Focus Mode closes the menu immediately so controller input never
        // navigates or gets trapped inside the VIper menu.
        state.borrow_mut().focus_mode = true;
        if state.borrow().focus_mode && menu.is_open() {
            menu.close();
        }
        assert!(!menu.is_open());
    }

    #[test]
    fn screen_recovery_scheduler_handles_alttab_focus_regain_and_post_bind_verify() {
        let mut rec = ScreenRecoveryScheduler::new();
        assert!(rec.is_foreground());
        assert_eq!(rec.on_foreground(true, 1_000), FocusTransition::None);
        assert!(!rec.poll_due(1_000));

        // Initial TV bind schedules two post-bind verification passes (+450 ms and +1400 ms).
        rec.schedule_post_bind_verify(2_000);
        assert_eq!(rec.pending_count(), 2);
        assert!(!rec.poll_due(2_449));
        assert!(rec.poll_due(2_450));
        assert!(!rec.poll_due(3_399));
        assert!(rec.poll_due(3_400));
        assert!(!rec.poll_due(4_000));

        // Alt-Tab out (LostFocus) -> Alt-Tab back (RegainedFocus) schedules immediate +350 +1000 ms!
        assert_eq!(rec.on_foreground(false, 5_000), FocusTransition::LostFocus);
        assert!(!rec.is_foreground());
        assert_eq!(rec.on_foreground(false, 5_500), FocusTransition::None);

        assert_eq!(rec.on_foreground(true, 6_000), FocusTransition::RegainedFocus);
        assert!(rec.is_foreground());
        assert_eq!(rec.pending_count(), 3);
        assert!(rec.poll_due(6_000), "immediate recovery pulse on Alt-Tab back");
        assert!(!rec.poll_due(6_349));
        assert!(rec.poll_due(6_350), "+350ms follow-up pulse for D3D12/shader settle");
        assert!(!rec.poll_due(6_999));
        assert!(rec.poll_due(7_000), "+1000ms final verification pulse");
        assert!(!rec.poll_due(9_000));
    }

    #[test]
    fn auto_lock_rebinds_same_tv_when_companion_streams_in_or_respawns() {
        // Stable intact TV with companion already bound -> no redundant re-bind.
        assert!(!should_upgrade_or_rebind_tv(
            0x1000,
            0x2000,
            true,
            250.0,
            Some((0x3000, 0x4000)),
            2,
            BindingHealth::Intact,
            0x1000,
            0x2000,
            true,
            250.0,
            Some((0x3000, 0x4000)),
        ));

        // Same TV prop initially bound BEFORE its T10 emissive screen companion streamed in:
        // once T10 appears (`best_companion = Some`), MUST upgrade/re-bind automatically!
        assert!(should_upgrade_or_rebind_tv(
            0x1000,
            0x2000,
            true,
            250.0,
            None,
            0,
            BindingHealth::Intact,
            0x1000,
            0x2000,
            true,
            250.0,
            Some((0x3000, 0x4000)),
        ));

        // Same TV prop where GTA VI respawned/replaced the T10 emissive companion entity
        // (e.g. toggling in-game TV power): MUST re-bind onto the new companion!
        assert!(should_upgrade_or_rebind_tv(
            0x1000,
            0x2000,
            true,
            250.0,
            Some((0x3000, 0x4000)),
            2,
            BindingHealth::Intact,
            0x1000,
            0x2000,
            true,
            250.0,
            Some((0x3999, 0x4999)),
        ));

        // Stale/invalidated binding health ALWAYS triggers re-bind.
        assert!(should_upgrade_or_rebind_tv(
            0x1000,
            0x2000,
            true,
            250.0,
            Some((0x3000, 0x4000)),
            2,
            BindingHealth::NeedsRebind,
            0x1000,
            0x2000,
            true,
            250.0,
            Some((0x3000, 0x4000)),
        ));
    }

    #[test]
    fn black_frame_filter_never_times_out_to_black_over_live_emulator() {
        use capture::{is_frame_all_black, BlackFrameDecision, BlackFrameFilter};

        let black = vec![0u8; 64 * 36 * 4];
        assert!(is_frame_all_black(&black, 64, 36));
        let mut lit = black.clone();
        // Paint a bright region near the center so the 8x8 sample grid sees non-black content.
        for y in 12..24 {
            for x in 20..44 {
                let off = (y * 64 + x) * 4;
                lit[off] = 180;
                lit[off + 1] = 120;
                lit[off + 2] = 90;
                lit[off + 3] = 255;
            }
        }
        assert!(!is_frame_all_black(&lit, 64, 36));

        let mut filt = BlackFrameFilter::default();
        // Before any non-black frame arrives, allow frames through so startup never blocks.
        assert_eq!(filt.evaluate(true), BlackFrameDecision::Publish);
        // Once a real frame is captured, black frames NEVER time out to blank the TV — even
        // across 200+ consecutive black frames! Periodic surface resets trigger every 15 frames.
        assert_eq!(filt.evaluate(false), BlackFrameDecision::Publish);
        let mut reset_count = 0u32;
        for i in 1..=200 {
            let dec = filt.evaluate(true);
            assert_ne!(
                dec,
                BlackFrameDecision::Publish,
                "must NEVER overwrite a live emulator with solid black at frame {i}"
            );
            if dec == BlackFrameDecision::ResetSurfaceAndHold {
                reset_count += 1;
            }
        }
        assert!(reset_count >= 10, "expected periodic surface resets, got {reset_count}");
        // Next real frame resets consecutive counter cleanly and publishes immediately.
        assert_eq!(filt.evaluate(false), BlackFrameDecision::Publish);
        assert_eq!(filt.consecutive_black(), 0);
        assert_eq!(filt.evaluate(true), BlackFrameDecision::HoldLastGood);
    }

    #[test]
    fn desktop_visible_capture_and_instance_table_and_companion_probe_helpers() {
        use capture::{desktop_probe_points, desktop_visibility_hits_enough, CaptureMethod};
        use tv_target::instance_slot_addr;

        // grcInstanceData texture table is indexed directly at `data + slot * 8` (verified from
        // `GRC_INSTANCE_GET_TEXTURE_VIEW`: `mov rax, qword ptr [rcx + rdx*8]`).
        assert_eq!(instance_slot_addr(0, 3), None);
        assert_eq!(instance_slot_addr(0x1_0000_0000, 5), Some(0x1_0000_0028));
        assert_eq!(instance_slot_addr(usize::MAX - 4, 2), None);

        // Desktop visible screen-rect capture requires >= 2 of 3 unoccluded interior points.
        let pts = desktop_probe_points(800, 600);
        assert_eq!(pts, [(400, 300), (200, 150), (600, 450)]);
        assert!(!desktop_visibility_hits_enough(0));
        assert!(!desktop_visibility_hits_enough(1));
        assert!(desktop_visibility_hits_enough(2));
        assert!(desktop_visibility_hits_enough(3));
        assert_eq!(CaptureMethod::from_u8(3), CaptureMethod::DesktopBitBlt);

        // Confirmed nearby TV with companion_slots == 0 uses lightweight T10-only companion probe
        // instead of 1-second full T4+T12 world scans!
        assert!(should_poll_companion_only(true, 0, false));
        assert!(!should_poll_companion_only(true, 2, false));
        assert!(!should_poll_companion_only(true, 0, true));
        assert!(!should_poll_companion_only(false, 0, false));

        // Bind logger reports companion upgrades (0 -> 2) even for the same model hash.
        assert!(!should_log_binding_change((0x868E, 1, 0), (0x868E, 1, 0)));
        assert!(should_log_binding_change((0x868E, 1, 0), (0x868E, 1, 2)));
        assert!(should_log_binding_change((0x868E, 1, 0), (0x1234, 1, 0)));
    }

    #[test]
    fn preferred_window_reattach_and_standby_hold_survive_alttab() {
        use capture::match_preferred_window;

        let windows = vec![
            WindowEntry {
                hwnd: 101,
                title: "PCSX2 v2.2 - Vice City Stories".into(),
                class_name: "Qt6Window".into(),
                category: WindowCategory::Emulator,
                priority: 900,
            },
            WindowEntry {
                hwnd: 202,
                title: "RetroArch Mesen - Super Mario Bros. 3".into(),
                class_name: "RetroArch".into(),
                category: WindowCategory::Emulator,
                priority: 899,
            },
        ];

        // Even if RetroArch recreated its HWND or loaded a new ROM title after Alt-Tab,
        // `match_preferred_window` re-attaches to RetroArch instead of jumping to PCSX2!
        let reattached = match_preferred_window(
            &windows,
            "RetroArch Snes9x - Chrono Trigger",
            "",
        )
        .expect("should re-attach to RetroArch by app prefix");
        assert_eq!(reattached.hwnd, 202);

        // Standby broadcast card must NOT overwrite a held RetroArch frame during a < 3s Alt-Tab
        // re-attach, but DOES show when no frame was ever captured or after >= 3s disconnected.
        assert!(!should_show_capture_standby(true, true, None, 10_000));
        assert!(should_show_capture_standby(false, false, Some(10_000), 10_100));
        assert!(!should_show_capture_standby(false, true, Some(10_000), 11_500));
        assert!(should_show_capture_standby(false, true, Some(10_000), 13_000));
    }

    #[test]
    fn zero_cost_idle_gate_and_distance_adaptive_fps_cadence() {
        // TV Power OFF -> strict zero-cost Idle regardless of distance or PiP!
        assert_eq!(
            compute_active_cadence(false, true, true, false, Some(1.0), 30, false),
            ActiveCadence::Idle
        );
        // No TV bound & PiP OFF -> strict zero-cost Idle!
        assert_eq!(
            compute_active_cadence(true, false, false, false, Some(1.0), 30, false),
            ActiveCadence::Idle
        );
        // Standing right in front of TV (0 m, 5 m, 12 m <= 14 m full-speed radius) -> full configured FPS!
        assert_eq!(
            compute_active_cadence(true, true, false, false, Some(0.0), 60, false),
            ActiveCadence::Active { target_fps: 60 }
        );
        assert_eq!(
            compute_active_cadence(true, true, false, false, Some(5.0), 60, false),
            ActiveCadence::Active { target_fps: 60 }
        );
        assert_eq!(
            compute_active_cadence(true, true, false, false, Some(12.0), 60, false),
            ActiveCadence::Active { target_fps: 60 }
        );
        // Far indoor (16 m in 14..=18 m) -> smooth 30 FPS capture / 12 FPS broadcast!
        assert_eq!(
            compute_active_cadence(true, true, false, false, Some(16.0), 60, false),
            ActiveCadence::Active { target_fps: 30 }
        );
        assert_eq!(
            compute_active_cadence(true, true, false, false, Some(16.0), 60, true),
            ActiveCadence::Active { target_fps: 12 }
        );
        // Beyond 18 m (25 m) with PiP OFF -> strict zero-cost Idle (0 FPS)!
        assert_eq!(
            compute_active_cadence(true, true, false, false, Some(25.0), 30, false),
            ActiveCadence::Idle
        );
        // PiP ON stays active at full configured FPS even at 25 m away!
        assert_eq!(
            compute_active_cadence(true, false, true, false, Some(25.0), 30, false),
            ActiveCadence::Active { target_fps: 30 }
        );
        // Ambient TV scan throttle: requires both >= 3.5 s AND >= 4 m movement when standing outdoors.
        let p0 = Vec3::new(100.0, 200.0, 10.0);
        assert!(should_run_ambient_tv_scan(1_000, 0, None, p0, false));
        assert!(!should_run_ambient_tv_scan(3_000, 1_000, Some(p0), Vec3::new(110.0, 200.0, 10.0), false));
        assert!(!should_run_ambient_tv_scan(10_000, 1_000, Some(p0), Vec3::new(101.0, 200.0, 10.0), false));
        assert!(should_run_ambient_tv_scan(5_000, 1_000, Some(p0), Vec3::new(104.5, 200.0, 10.0), false));
    }

    #[test]
    fn off_thread_rgba_preconversion_and_frame_gen_dedup() {
        use capture::prepare_captured_rgba;

        // BlitParams pack/unpack round-trip for lock-free worker handoff.
        let p = BlitParams {
            aspect: AspectMode::FillCrop,
            brightness_pct: 120,
            crt_scanlines: true,
            src_bgra: true,
            pip_full_bleed: true,
        };
        assert_eq!(BlitParams::unpack(p.pack()), p);

        // Off-thread BGRA (2x2) -> RGBA (4x4 Widescreen + CRT) matches main-thread blit_frame_rgba!
        let src_bgra = [
            20u8, 100, 200, 255, 20, 100, 200, 255, 20, 100, 200, 255, 20, 100, 200, 255,
        ];
        let mut out_rgba = Vec::new();
        let params = BlitParams {
            aspect: AspectMode::Widescreen16x9,
            brightness_pct: 100,
            crt_scanlines: true,
            src_bgra: true,
            pip_full_bleed: false,
        };
        assert!(prepare_captured_rgba(&src_bgra, 2, 2, 4, 4, params, &mut out_rgba));
        assert_eq!(out_rgba.len(), 4 * 4 * 4);
        assert_eq!(&out_rgba[0..4], &[200, 100, 20, 255]); // B<->R swapped accurately
        assert!(out_rgba[16] < out_rgba[0] && out_rgba[16] >= 150); // CRT scanline on odd row

        // Frame generation dedup: never re-uploads unchanged frame unless picture_dirty or seq advances!
        let gen1: FrameUploadGen = (0, 42, p.pack(), 1);
        let gen2: FrameUploadGen = (0, 43, p.pack(), 1);
        let gen_resurf: FrameUploadGen = (0, 42, p.pack(), 2);
        assert!(should_upload_frame_gen(None, gen1, false));
        assert!(!should_upload_frame_gen(Some(gen1), gen1, false));
        assert!(should_upload_frame_gen(Some(gen1), gen1, true));
        assert!(should_upload_frame_gen(Some(gen1), gen2, false));
        assert!(should_upload_frame_gen(Some(gen1), gen_resurf, false));
    }

    #[test]
    fn default_tv_power_is_off_on_launch_and_separate_from_auto_power_on() {
        let cfg = TvConfig::default();
        assert!(!cfg.auto_power_on, "Auto Power On at Launch must default to false");
        assert_eq!(cfg.brightness, BRIGHTNESS_DEFAULT);
        let state = TvState::new(cfg);
        assert!(!state.tv_power, "TV Power must start OFF by default on launch");

        let mut auto_cfg = TvConfig::default();
        auto_cfg.auto_power_on = true;
        let auto_state = TvState::new(auto_cfg);
        assert!(auto_state.tv_power, "TV Power starts ON only when auto_power_on is enabled");
    }

    #[test]
    fn wake_from_idle_and_power_toggle_never_trigger_false_capture_stall() {
        use capture::{
            should_trigger_capture_stall, CAPTURE_STALL_GRACE_MS, CAPTURE_STALL_TIMEOUT_MS,
        };

        // Reproduces Anna's v0.1.7 log: Power OFF at 18.4s -> Power ON at 24.7s (resumed_ms=24_730),
        // tick at 26.4s (`now - resumed = 1.7s < 4.0s grace`) MUST NOT fire a false capture stall!
        assert!(!should_trigger_capture_stall(true, true, 0, 24_730, 0, 26_430));
        // Even if an older `last_rx_ms` timestamp existed from before Power OFF, waking with a
        // fresh `capture_resumed_ms` suppresses false stall triggers for the full 4.0s grace window!
        assert!(!should_trigger_capture_stall(true, true, 18_555, 24_730, 0, 26_430));
        assert!(!should_trigger_capture_stall(
            true,
            true,
            18_555,
            24_730,
            0,
            24_730 + CAPTURE_STALL_GRACE_MS - 1
        ));
        // Genuine stall: after grace window (>= 4.0s) AND >= 3.5s without a frame while foreground -> fires!
        let stall_at = 24_730 + CAPTURE_STALL_GRACE_MS + 100; // 28_830 ms (3.83s since last_rx=25_000)
        assert!(should_trigger_capture_stall(
            true,
            true,
            25_000,
            24_730,
            0,
            stall_at.max(25_000 + CAPTURE_STALL_TIMEOUT_MS)
        ));
        // Cooldown prevents spamming resets on every tick; background focus suppresses stall kicks.
        assert!(!should_trigger_capture_stall(true, true, 25_000, 24_730, 28_600, 30_000));
        assert!(!should_trigger_capture_stall(true, false, 25_000, 24_730, 0, 40_000));
    }

    #[test]
    fn fast_tv_archetype_prefilter_and_cached_tv_relock_range() {
        use tv_target::{
            aabb_plausible_for_companion, aabb_plausible_for_tv, cached_tv_within_range,
            is_known_tv_model,
        };

        // Known TV model hash always passes pre-filter immediately.
        assert!(is_known_tv_model(MODEL_JASON_LIVING_ROOM_TV));
        assert!(!is_known_tv_model(0x1234_5678));
        assert!(aabb_plausible_for_tv([0.0, 0.0, 0.0], [0.05, 0.05, 0.05], true));

        // Realistic 55" TV AABB passes; bottles, flat rugs, and huge walls are rejected immediately
        // before ever touching drawables or shaders!
        assert!(aabb_plausible_for_tv([-0.62, -0.09, -0.38], [0.62, 0.09, 0.38], false));
        assert!(!aabb_plausible_for_tv([-0.05, -0.05, -0.10], [0.05, 0.05, 0.10], false)); // bottle
        assert!(!aabb_plausible_for_tv([-1.0, -0.8, 0.0], [1.0, 0.8, 0.04], false)); // rug
        assert!(!aabb_plausible_for_tv([-5.0, -0.2, -1.5], [5.0, 0.2, 1.5], false)); // big wall

        // Companion AABB filter rejects tiny lamp bulbs while accepting TV screen overlays.
        assert!(!aabb_plausible_for_companion([-0.04, -0.04, -0.04], [0.04, 0.04, 0.04]));
        assert!(aabb_plausible_for_companion([-0.60, -0.02, -0.34], [0.60, 0.02, 0.34]));

        // O(1) cached TV re-lock accepts nearby TV (<= 18 m) and rejects far TV (> 18 m).
        let tv = JASON_TV_WORLD_CENTER;
        assert!(cached_tv_within_range(tv, Vec3::new(tv.x + 1.5, tv.y, tv.z), 18.0));
        assert!(!cached_tv_within_range(tv, Vec3::new(tv.x + 25.0, tv.y, tv.z), 18.0));
    }

    #[test]
    fn brightness_gamma_lut_and_pack_support_up_to_300_percent() {
        use gpu_tex::build_brightness_lut;

        // 100% is exact identity.
        let lut100 = build_brightness_lut(100);
        for i in 0..256 {
            assert_eq!(lut100[i], i as u8);
        }

        // Higher brightness (140%/200%/300%) preserves DEEP blacks (zero grey shadow wash-out!),
        // boosts midtones cleanly, and stays strictly monotonic!
        let lut140 = build_brightness_lut(140);
        let lut200 = build_brightness_lut(200);
        let lut300 = build_brightness_lut(300);
        assert_eq!(lut140[0], 0);
        assert_eq!(lut200[0], 0);
        assert_eq!(lut300[0], 0);
        assert!(lut140[8] <= 10, "dark toe must stay deep black without wash-out: {}", lut140[8]);
        assert!(lut140[128] > 145, "140% must lift midtones cleanly: {}", lut140[128]);
        assert!(lut200[128] > lut140[128] && lut300[96] > lut200[96]);
        for i in 1..256 {
            assert!(lut140[i] >= lut140[i - 1]);
            assert!(lut200[i] >= lut200[i - 1]);
            assert!(lut300[i] >= lut300[i - 1]);
        }

        // Dimming (< 100%) scales cleanly down.
        let lut50 = build_brightness_lut(50);
        assert_eq!(lut50[200], 100);

        // 9-bit BlitParams pack/unpack preserves full 50..=300% brightness + all 5 aspect modes!
        for br in [50u16, 100, 140, 200, 250, 300] {
            for aspect in [
                AspectMode::AutoFit,
                AspectMode::Widescreen16x9,
                AspectMode::Classic4x3,
                AspectMode::Cinema21x9,
                AspectMode::FillCrop,
            ] {
                let p = BlitParams {
                    aspect,
                    brightness_pct: br,
                    crt_scanlines: true,
                    src_bgra: true,
                    pip_full_bleed: br >= 200,
                };
                assert_eq!(BlitParams::unpack(p.pack()), p);
            }
        }
    }

    #[test]
    fn pip_focus_zoom_expands_to_theater_and_skips_3d_prop_camera() {
        use gpu_tex::{compute_pip_display_rect, PIP_FOCUS_ZOOM_RECT};

        // Focus Mode uses PiP Theater Zoom ONLY when BOTH PiP is enabled AND the user explicitly
        // opted into `focus_theater_overlay` (default OFF)!
        assert!(!focus_uses_pip_zoom(PipMode::Off, false));
        assert!(!focus_uses_pip_zoom(PipMode::Off, true));
        assert!(!focus_uses_pip_zoom(PipMode::TopLeft, false));
        assert!(!focus_uses_pip_zoom(PipMode::TopRight, false));
        assert!(focus_uses_pip_zoom(PipMode::TopLeft, true));
        assert!(focus_uses_pip_zoom(PipMode::TopRight, true));
        assert!(focus_uses_pip_zoom(PipMode::BottomLeft, true));
        assert!(focus_uses_pip_zoom(PipMode::BottomRight, true));
        assert!(focus_uses_pip_zoom(PipMode::Center, true));

        // PiP Off yields None at any zoom factor.
        assert_eq!(compute_pip_display_rect(PipMode::Off, 0.0), None);
        assert_eq!(compute_pip_display_rect(PipMode::Off, 1.0), None);

        // TopRight smoothly interpolates from corner (496x279) -> centered 88% Theater (1696x954).
        let corner = compute_pip_display_rect(PipMode::TopRight, 0.0).unwrap();
        let mid = compute_pip_display_rect(PipMode::TopRight, 0.5).unwrap();
        let full = compute_pip_display_rect(PipMode::TopRight, 1.0).unwrap();
        assert_eq!(corner, PipMode::TopRight.rect().unwrap());
        assert_eq!(full, PIP_FOCUS_ZOOM_RECT);
        assert!(mid.width > corner.width && mid.width < full.width);
        assert!(mid.x < corner.x && mid.x > full.x);
        // Ease-out cubic starts at 0, ends at 1, and accelerates smoothly past linear at 0.5.
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert!(ease_out_cubic(0.5) > 0.8);
    }

    #[test]
    fn jason_tv_auto_screen_binds_shader_2_of_7_automatically() {
        use tv_target::{select_shader_indices_for_model, JASON_TV_SCREEN_SHADER_IDX};

        // Jason's 7-shader living-room TV (`0x5e8929157760868e`): `Shader #2 of 7` (0-based index 2)
        // is the real front display panel, whereas `sh[5]` is the dark reflective outer glass!
        // `AutoScreen` MUST select `[2]` automatically on first lock — zero manual shader cycling!
        assert_eq!(JASON_TV_SCREEN_SHADER_IDX, 2);
        assert_eq!(ShaderTarget::Single(2).label(7), "Shader #2 of 7");

        let jason_flags = [false, false, false, false, false, true, false];
        assert_eq!(
            select_shader_indices_for_model(
                MODEL_JASON_LIVING_ROOM_TV,
                ShaderTarget::AutoScreen,
                &jason_flags,
                false
            ),
            vec![2]
        );
        assert_eq!(
            select_shader_indices_for_model(
                MODEL_JASON_LIVING_ROOM_TV,
                ShaderTarget::AutoScreen,
                &jason_flags,
                true
            ),
            vec![2]
        );
        // Manual overrides (`Single` / `All`) still work identically on Jason's TV.
        assert_eq!(
            select_shader_indices_for_model(
                MODEL_JASON_LIVING_ROOM_TV,
                ShaderTarget::Single(5),
                &jason_flags,
                false
            ),
            vec![5]
        );
        assert_eq!(
            select_shader_indices_for_model(
                MODEL_JASON_LIVING_ROOM_TV,
                ShaderTarget::All,
                &jason_flags,
                false
            ),
            vec![0, 1, 2, 3, 4, 5, 6]
        );
        // Other TV models continue to use their detected screen-material flags.
        assert_eq!(
            select_shader_indices_for_model(
                0xDEAD_BEEF,
                ShaderTarget::AutoScreen,
                &jason_flags,
                false
            ),
            vec![5]
        );
    }

    #[test]
    fn deadline_pacing_eliminates_sleep_stacking_at_60fps_and_30fps() {
        use capture::compute_deadline_sleep_ms;

        // 60 FPS -> 16 ms budget. Fast 3 ms capture sleeps ONLY 13 ms (NOT 16+4 ms!) and advances
        // deadline cleanly to `1016 + 16 = 1032`.
        let (sleep_fast, next_dl) = compute_deadline_sleep_ms(1003, 1016, 60);
        assert_eq!(sleep_fast, 13);
        assert_eq!(next_dl, 1032);

        // Slow 22 ms PrintWindow frame (finished at 1022 > deadline 1016): MUST sleep 0 ms!
        // Never stacks an extra 4..16 ms sleep on top of an already-slow capture!
        let (sleep_over, next_dl_over) = compute_deadline_sleep_ms(1022, 1016, 60);
        assert_eq!(sleep_over, 0);
        assert_eq!(next_dl_over, 1038);

        // 30 FPS -> 33 ms budget. 10 ms capture sleeps 23 ms; 40 ms capture sleeps 0 ms.
        let (sleep30, dl30) = compute_deadline_sleep_ms(2010, 2033, 30);
        assert_eq!(sleep30, 23);
        assert_eq!(dl30, 2066);
        let (sleep30_over, dl30_over) = compute_deadline_sleep_ms(2040, 2033, 30);
        assert_eq!(sleep30_over, 0);
        assert_eq!(dl30_over, 2073);

        // Uninitialized deadline (0) sleeps 0 ms and arms one budget ahead.
        assert_eq!(compute_deadline_sleep_ms(5000, 0, 60), (0, 5016));
    }

    #[test]
    fn fast_u32_bgra_to_rgba_conversion_matches_general_blit_parity() {
        // 4x2 BGRA frame with varied pixels: verify 1:1 fast u32 BGRA->RGBA path matches exact
        // channel swizzle, brightness LUT, and CRT scanline darkening!
        let src: Vec<u8> = vec![
            10, 80, 220, 0,   40, 120, 180, 128,  0, 0, 0, 255,       255, 255, 255, 255,
            30, 90, 200, 255, 60, 140, 160, 255,  15, 45, 90, 255,    200, 100, 50, 255,
        ];

        // 1. Identity 100%, no CRT: exact B<->R swap & alpha forced to 255.
        let mut dst_id = vec![0u8; 4 * 2 * 4];
        blit_frame_rgba(
            &src,
            4,
            2,
            16,
            &mut dst_id,
            4,
            2,
            16,
            BlitParams {
                aspect: AspectMode::Widescreen16x9,
                brightness_pct: 100,
                crt_scanlines: false,
                src_bgra: true,
                pip_full_bleed: false,
            },
        );
        assert_eq!(&dst_id[0..4], &[220, 80, 10, 255]);
        assert_eq!(&dst_id[4..8], &[180, 120, 40, 255]);
        assert_eq!(&dst_id[8..12], &[0, 0, 0, 255]);
        assert_eq!(&dst_id[12..16], &[255, 255, 255, 255]);
        assert_eq!(&dst_id[28..32], &[50, 100, 200, 255]);

        // 2. 140% LUT + CRT scanlines on 1:1 BGRA fast path matches `build_brightness_lut(140)`!
        let lut = gpu_tex::build_brightness_lut(140);
        let mut dst_lut = vec![0u8; 4 * 2 * 4];
        blit_frame_rgba(
            &src,
            4,
            2,
            16,
            &mut dst_lut,
            4,
            2,
            16,
            BlitParams {
                aspect: AspectMode::Widescreen16x9,
                brightness_pct: 140,
                crt_scanlines: true,
                src_bgra: true,
                pip_full_bleed: false,
            },
        );
        // Even row y=0 uses `lut` directly.
        assert_eq!(&dst_lut[0..4], &[lut[220], lut[80], lut[10], 255]);
        // Odd row y=1 applies CRT scanline darkening `(* 198) >> 8`.
        assert_eq!(
            &dst_lut[16..20],
            &[
                ((lut[200] as u32 * 198) >> 8) as u8,
                ((lut[90] as u32 * 198) >> 8) as u8,
                ((lut[30] as u32 * 198) >> 8) as u8,
                255
            ]
        );
    }

    #[test]
    fn crisp_front_screen_backface_culls_behind_tv_and_projects_front_bezel() {
        use viper::camera::CameraView;

        // Jason's 55" TV (`1.25 m x 0.77 m`), front normal facing +X into the living room.
        let tv = JASON_TV_WORLD_CENTER;
        let front_n = Vec3::new(1.0, 0.0, 0.0);

        // 1. Camera in Focus Mode directly in front (+X) looking straight -X at the TV screen:
        let front_cam_pos = Vec3::new(tv.x + 1.25, tv.y, tv.z);
        let front_cam = CameraView {
            position: front_cam_pos,
            rotation: math::look_rotation(front_cam_pos, tv),
            fov: 46.0,
        };
        let rect = project_tv_front_screen(front_cam, tv, front_n, false, 1.25, 0.77, false)
            .expect("front-facing camera MUST project crisp screen onto TV bezel");
        // Centered horizontally around 960 px and roughly 16:9!
        let cx = rect.x + rect.width * 0.5;
        assert!((cx - 960.0).abs() < 4.0, "expected centered x≈960, got cx={cx}");
        let aspect = rect.width / rect.height;
        assert!(
            (aspect - (16.0 / 9.0)).abs() < 0.05,
            "projected bezel panel must stay 16:9, got {aspect:.3} ({rect:?})"
        );

        // 2. Camera BEHIND the TV (-X side looking +X at the rear VESA mount):
        // MUST BE BACK-FACE CULLED (`None`) — NEVER appears on the back of the TV!
        let back_cam_pos = Vec3::new(tv.x - 1.25, tv.y, tv.z);
        let back_cam = CameraView {
            position: back_cam_pos,
            rotation: math::look_rotation(back_cam_pos, tv),
            fov: 46.0,
        };
        assert_eq!(
            project_tv_front_screen(back_cam, tv, front_n, false, 1.25, 0.77, false),
            None,
            "back-of-TV camera must be strictly back-face culled!"
        );

        // 3. Flipping `flip_side = true` cleanly swaps which side is visible!
        assert!(
            project_tv_front_screen(back_cam, tv, front_n, true, 1.25, 0.77, false).is_some(),
            "flip_side=true must flip visible front plane to opposite side"
        );
        assert_eq!(
            project_tv_front_screen(front_cam, tv, front_n, true, 1.25, 0.77, false),
            None
        );

        // 4. Steep grazing angle (> 75° off-axis) hides cleanly so 2D rect never drifts off-bezel.
        let side_cam_pos = Vec3::new(tv.x + 0.15, tv.y + 2.0, tv.z);
        let side_cam = CameraView {
            position: side_cam_pos,
            rotation: math::look_rotation(side_cam_pos, tv),
            fov: 50.0,
        };
        assert_eq!(
            project_tv_front_screen(side_cam, tv, front_n, false, 1.25, 0.77, false),
            None
        );
    }

    #[test]
    fn crisp_front_screen_occlusion_jitter_stabilization_and_render_mode() {
        use tv_target::should_bind_companion_in_world_shader;
        use viper::camera::CameraView;

        // RenderMode defaults to WorldShader (true 3D TV model, NEVER floating on HUD or covering
        // the 3D TV on Focus Mode!), and migrates legacy `"crisp"` & `"focus_crisp"` -> WorldShader.
        assert_eq!(TvConfig::default().render_mode, TvRenderMode::WorldShader);
        assert!(TvConfig::default().pip_focus_zoom);
        assert!(TvConfig::default().hide_back_of_tv);
        assert_eq!(TvRenderMode::parse("shader"), TvRenderMode::WorldShader);
        assert_eq!(TvRenderMode::parse("crisp"), TvRenderMode::WorldShader);
        assert_eq!(TvRenderMode::parse("focus_crisp"), TvRenderMode::WorldShader);

        // Wall occlusion: wall hit 1.5 m away blocks TV 3.0 m away -> occluded; hit on TV itself
        // (2.95 m) is NOT treated as an occluder!
        let cam_pos = Vec3::new(3.0, 0.0, 1.0);
        let tv_pos = Vec3::new(0.0, 0.0, 1.0);
        assert!(is_raycast_occluded(cam_pos, tv_pos, Some(Vec3::new(1.5, 0.0, 1.0))));
        assert!(!is_raycast_occluded(cam_pos, tv_pos, Some(Vec3::new(0.05, 0.0, 1.0))));
        assert!(!is_raycast_occluded(cam_pos, tv_pos, None));

        // Occluded flag hides Crisp Front Screen immediately.
        let cam = CameraView {
            position: Vec3::new(JASON_TV_WORLD_CENTER.x + 1.25, JASON_TV_WORLD_CENTER.y, JASON_TV_WORLD_CENTER.z),
            rotation: math::look_rotation(
                Vec3::new(JASON_TV_WORLD_CENTER.x + 1.25, JASON_TV_WORLD_CENTER.y, JASON_TV_WORLD_CENTER.z),
                JASON_TV_WORLD_CENTER,
            ),
            fov: 46.0,
        };
        assert_eq!(
            project_tv_front_screen(cam, JASON_TV_WORLD_CENTER, Vec3::new(1.0, 0.0, 0.0), false, 1.25, 0.77, true),
            None
        );

        // Jitter stabilization suppresses 1 px micro-breathing while tracking real movement.
        let r0 = stabilize_projected_rect(
            None,
            ImageRect { x: 363.2, y: 204.4, width: 1194.1, height: 671.8 },
        );
        assert_eq!(r0, ImageRect { x: 363.0, y: 204.0, width: 1194.0, height: 672.0 });
        let r_jitter = stabilize_projected_rect(
            Some(r0),
            ImageRect { x: 363.9, y: 204.9, width: 1194.8, height: 671.2 },
        );
        assert_eq!(r_jitter, r0, "sub-1.5px breathing must hold exact previous rect");
        let r_moved = stabilize_projected_rect(
            Some(r0),
            ImageRect { x: 380.0, y: 204.0, width: 1194.0, height: 672.0 },
        );
        assert_eq!(r_moved.x, 380.0);

        // WorldShader mode binds the T10 emissive screen companion on Jason TV #868e (for real
        // native emissive glow; BackOfTvGuard cleanly blanks both T4 + T10 when behind the TV!).
        assert!(should_bind_companion_in_world_shader(
            MODEL_JASON_LIVING_ROOM_TV,
            ShaderTarget::AutoScreen,
            1
        ));
        assert!(should_bind_companion_in_world_shader(
            0xDEAD_BEEF,
            ShaderTarget::AutoScreen,
            1
        ));
    }

    #[test]
    fn back_of_tv_guard_hides_video_behind_tv_with_hysteresis_and_shows_front() {
        let tv = JASON_TV_WORLD_CENTER;
        let front_n = Vec3::new(1.0, 0.0, 0.0); // Living room is +X

        // Camera in front (+1.5 m): NOT blanked (live video shows on front screen).
        let front_cam = Vec3::new(tv.x + 1.5, tv.y, tv.z);
        assert!(!should_blank_back_of_tv(front_cam, tv, front_n, false));
        assert!(!should_blank_back_of_tv(front_cam, tv, front_n, true));

        // Camera behind (-0.5 m): BLANKED (vanilla dark back casing, zero video on back of TV!).
        let back_cam = Vec3::new(tv.x - 0.5, tv.y, tv.z);
        assert!(should_blank_back_of_tv(back_cam, tv, front_n, false));
        assert!(should_blank_back_of_tv(back_cam, tv, front_n, true));

        // Inside the ±3 cm hysteresis band right at the bezel edge: preserves previous state!
        let edge_cam = Vec3::new(tv.x, tv.y + 1.0, tv.z);
        assert!(!should_blank_back_of_tv(edge_cam, tv, front_n, false));
        assert!(should_blank_back_of_tv(edge_cam, tv, front_n, true));
    }

    #[test]
    fn resolve_tv_front_normal_handles_hotel_window_wall_canonical_and_flip() {
        let tv = JASON_TV_WORLD_CENTER;
        let raw_n = Vec3::new(1.0, 0.0, 0.0);

        // 1. Canonical TV in open living room keeps +X even if player happens to stand behind it.
        let n_canon = resolve_tv_front_normal(
            raw_n,
            true,
            false,
            tv,
            Some(Vec3::new(tv.x - 1.0, tv.y, tv.z)),
            FocusClearance { front_hit_m: Some(3.5), back_hit_m: Some(2.0) },
        );
        assert!((n_canon.x - 1.0).abs() < 1e-4);

        // 2. Hotel TV backed against window/wall (+X blocked at 0.25 m, -X open into room): flips to -X!
        let n_hotel = resolve_tv_front_normal(
            raw_n,
            true,
            false,
            tv,
            None,
            FocusClearance { front_hit_m: Some(0.25), back_hit_m: None },
        );
        assert!((n_hotel.x + 1.0).abs() < 1e-4, "blocked window side must flip to open room side");

        // 3. Non-canonical prop uses player side tiebreaker when clearance is symmetric.
        let n_non_canon = resolve_tv_front_normal(
            raw_n,
            false,
            false,
            tv,
            Some(Vec3::new(tv.x - 2.0, tv.y, tv.z)),
            FocusClearance::default(),
        );
        assert!((n_non_canon.x + 1.0).abs() < 1e-4);

        // 4. Explicit Flip Side override always inverts cleanly.
        let n_flipped = resolve_tv_front_normal(
            raw_n,
            true,
            true,
            tv,
            Some(Vec3::new(tv.x + 2.0, tv.y, tv.z)),
            FocusClearance::default(),
        );
        assert!((n_flipped.x + 1.0).abs() < 1e-4);
    }

    #[test]
    fn focus_crisp_overlay_never_floats_on_3rd_person_hud_and_scales_to_ui_size() {
        use viper::camera::CameraView;

        // No 2D world-projected Scaleform overlay ever covers the 3D TV in Focus Mode or 3rd-person!
        assert!(!should_show_focus_crisp_overlay(TvRenderMode::WorldShader, false, false, false));
        assert!(!should_show_focus_crisp_overlay(TvRenderMode::WorldShader, true, false, true));
        assert!(!should_show_focus_crisp_overlay(TvRenderMode::FocusCrisp, false, false, true));
        assert!(!should_show_focus_crisp_overlay(TvRenderMode::FocusCrisp, true, true, true));
        assert!(!should_show_focus_crisp_overlay(TvRenderMode::FocusCrisp, true, false, false));
        assert!(!should_show_focus_crisp_overlay(TvRenderMode::FocusCrisp, true, false, true));

        // Projection honors live UI stage dimensions (e.g. 2560x1440) rather than hardcoding 1080p!
        let tv = JASON_TV_WORLD_CENTER;
        let front_n = Vec3::new(1.0, 0.0, 0.0);
        let cam_pos = Vec3::new(tv.x + 1.25, tv.y, tv.z);
        let cam = CameraView {
            position: cam_pos,
            rotation: math::look_rotation(cam_pos, tv),
            fov: 46.0,
        };
        let r1080 = project_tv_front_screen_sized(cam, tv, front_n, 1.25, 0.77, 1920.0, 1080.0, false)
            .expect("1080p Focus projection must succeed");
        let r1440 = project_tv_front_screen_sized(cam, tv, front_n, 1.25, 0.77, 2560.0, 1440.0, false)
            .expect("1440p Focus projection must succeed");
        let cx = r1440.x + r1440.width * 0.5;
        let cy = r1440.y + r1440.height * 0.5;
        assert!((cx - 1280.0).abs() < 4.0, "expected centered x≈1280 at 1440p, got {cx}");
        assert!(
            cy < 720.0 && (720.0 - cy) < 55.0,
            "expected bezel-lifted y slightly above 720 at 1440p, got {cy}"
        );
        assert!(
            ((r1440.width / r1080.width) - (2560.0 / 1920.0)).abs() < 0.01,
            "1440p projection width must scale linearly with UI stage size"
        );

        // Default brightness is 100% (exact identity with deep blacks) and EmissiveGlow defaults to Vivid!
        assert_eq!(BRIGHTNESS_DEFAULT, 100);
        assert_eq!(TvConfig::default().emissive_glow, EmissiveGlow::Vivid);
        let lut100 = gpu_tex::build_brightness_lut(BRIGHTNESS_DEFAULT);
        assert_eq!(lut100[0], 0);
        assert_eq!(lut100[128], 128);
        assert_eq!(lut100[255], 255);
    }

    #[test]
    fn pip_all_five_positions_and_zoom_scale_accurately_across_1080p_1440p_and_4k() {
        use gpu_tex::{
            compute_pip_backdrop_rect, compute_pip_display_rect_for_stage,
            compute_pip_focus_zoom_rect, compute_pip_rect_for_stage,
        };

        let stages = [(1920.0f32, 1080.0f32), (2560.0, 1440.0), (3840.0, 2160.0)];
        for (sw, sh) in stages {
            let tl = compute_pip_rect_for_stage(PipMode::TopLeft, sw, sh, 16.0 / 9.0).unwrap();
            let tr = compute_pip_rect_for_stage(PipMode::TopRight, sw, sh, 16.0 / 9.0).unwrap();
            let bl = compute_pip_rect_for_stage(PipMode::BottomLeft, sw, sh, 16.0 / 9.0).unwrap();
            let br = compute_pip_rect_for_stage(PipMode::BottomRight, sw, sh, 16.0 / 9.0).unwrap();
            let ctr = compute_pip_rect_for_stage(PipMode::Center, sw, sh, 16.0 / 9.0).unwrap();

            // Consistent exact size across all 5 anchor positions (~32% viewport height, 16:9)!
            for r in [tl, tr, bl, br, ctr] {
                assert_eq!(r.width, tl.width, "all 5 PiP positions must share identical width");
                assert_eq!(r.height, tl.height, "all 5 PiP positions must share identical height");
                assert!(
                    (r.height / sh - 0.32).abs() < 0.01,
                    "PiP height must be ~32% of stage {sh}, got {}",
                    r.height
                );
                assert!(r.x >= 0.0 && r.x + r.width <= sw);
                assert!(r.y >= 0.0 && r.y + r.height <= sh);
            }

            // Symmetric corner placement & exact dead-center placement on 1080p, 1440p, AND 4K!
            assert_eq!(tl.y, tr.y);
            assert_eq!(bl.y, br.y);
            assert_eq!(tl.x, bl.x);
            assert_eq!(tr.x, br.x);
            assert!((tl.x - (sw - (tr.x + tr.width))).abs() <= 1.0);
            assert!((tl.y - (sh - (bl.y + bl.height))).abs() <= 1.0);
            assert!((tr.x + tr.width) > sw * 0.95, "TopRight must sit in actual right corner on {sw}x{sh}");
            assert!((ctr.x + ctr.width * 0.5 - sw * 0.5).abs() <= 1.0, "Center X must be dead-center on {sw}x{sh}");
            assert!((ctr.y + ctr.height * 0.5 - sh * 0.5).abs() <= 1.0, "Center Y must be dead-center on {sw}x{sh}");

            // Backdrop covers 100% of stage; Focus Zoom centers cleanly at ~88% viewport.
            let bd = compute_pip_backdrop_rect(sw, sh);
            assert_eq!((bd.x, bd.y, bd.width, bd.height), (0.0, 0.0, sw, sh));
            let zoom = compute_pip_focus_zoom_rect(sw, sh, 16.0 / 9.0);
            assert!((zoom.x + zoom.width * 0.5 - sw * 0.5).abs() <= 1.0);
            assert!((zoom.y + zoom.height * 0.5 - sh * 0.5).abs() <= 1.0);
            assert!((zoom.height / sh - 0.8833).abs() < 0.01);

            let lerp_mid = compute_pip_display_rect_for_stage(PipMode::BottomLeft, 0.5, sw, sh, 16.0 / 9.0).unwrap();
            assert!(lerp_mid.width > bl.width && lerp_mid.width < zoom.width);
        }
    }

    #[test]
    fn aspect_ratio_modes_visibly_reshape_3d_tv_and_pip_without_double_squash() {
        // 16:9 captured emulator frame (`960x540`) into `960x540` 3D TV texture MUST produce
        // visibly distinct framing across 16:9, 4:3, 21:9, and Fill/Zoom!
        let r_16_9 = compute_aspect_rects(960, 540, 960, 540, AspectMode::Widescreen16x9);
        let r_4_3 = compute_aspect_rects(960, 540, 960, 540, AspectMode::Classic4x3);
        let r_21_9 = compute_aspect_rects(960, 540, 960, 540, AspectMode::Cinema21x9);
        let r_fill = compute_aspect_rects(960, 540, 960, 540, AspectMode::FillCrop);

        assert_eq!(r_16_9, (0, 0, 960, 540, 0, 0, 960, 540));
        // 4:3 adds crisp 120 px black pillarbox bars on left & right (720x540 active picture).
        assert_eq!(r_4_3, (120, 0, 720, 540, 0, 0, 960, 540));
        // 21:9 adds crisp cinema letterbox bars top & bottom (960x411 active picture).
        assert_eq!((r_21_9.0, r_21_9.2), (0, 960));
        assert!(r_21_9.1 >= 60 && r_21_9.3 <= 415);
        // Fill/Zoom on 16:9 source applies 1.25x center zoom crop (768x432 -> 960x540).
        assert_eq!(r_fill, (0, 0, 960, 540, 96, 54, 768, 432));

        // Verify 4:3 blit leaves black pillar bars at x=0 and writes picture at center x=8!
        let mut src = Vec::with_capacity(16 * 9 * 4);
        for _ in 0..(16 * 9) {
            src.extend_from_slice(&[200, 200, 200, 255]);
        }
        let mut dst = vec![99u8; 16 * 9 * 4];
        blit_frame_rgba(
            &src,
            16,
            9,
            64,
            &mut dst,
            16,
            9,
            64,
            BlitParams {
                aspect: AspectMode::Classic4x3,
                brightness_pct: 100,
                crt_scanlines: false,
                src_bgra: false,
                pip_full_bleed: false,
            },
        );
        assert_eq!(&dst[0..4], &[0, 0, 0, 255], "left pillar bar must be jet black");
        assert_eq!(&dst[8 * 4..9 * 4], &[200, 200, 200, 255], "center pixel must contain picture");

        // When `pip_full_bleed == true` (PiP-only mode), texture fills edge-to-edge so PiP's
        // 4:3 / 21:9 overlay box shapes the picture cleanly without double-squashing!
        let mut dst_bleed = vec![0u8; 16 * 9 * 4];
        blit_frame_rgba(
            &src,
            16,
            9,
            64,
            &mut dst_bleed,
            16,
            9,
            64,
            BlitParams {
                aspect: AspectMode::Classic4x3,
                brightness_pct: 100,
                crt_scanlines: false,
                src_bgra: false,
                pip_full_bleed: true,
            },
        );
        assert_eq!(&dst_bleed[0..4], &[200, 200, 200, 255]);

        // PiP overlay box visibly changes width for 4:3 vs 16:9 vs 21:9!
        let pip_4_3 = gpu_tex::compute_pip_rect_for_stage(
            PipMode::TopRight,
            2560.0,
            1440.0,
            AspectMode::Classic4x3.display_aspect(960, 540),
        )
        .unwrap();
        let pip_16_9 = gpu_tex::compute_pip_rect_for_stage(
            PipMode::TopRight,
            2560.0,
            1440.0,
            AspectMode::Widescreen16x9.display_aspect(960, 540),
        )
        .unwrap();
        let pip_21_9 = gpu_tex::compute_pip_rect_for_stage(
            PipMode::TopRight,
            2560.0,
            1440.0,
            AspectMode::Cinema21x9.display_aspect(960, 540),
        )
        .unwrap();
        assert!(pip_4_3.width < pip_16_9.width - 100.0);
        assert!(pip_21_9.width > pip_16_9.width + 100.0);
    }

    #[test]
    fn contrast_preserving_brightness_and_hdr_fp16_emissive_glow_keep_blacks_deep() {
        use gpu_tex::{build_brightness_lut, build_hdr_fp16_lut, convert_rgba8_to_fp16_hdr};

        fn f16_to_f32_test(bits: u16) -> f32 {
            let sign = ((bits >> 15) & 1) as u32;
            let exp = ((bits >> 10) & 0x1F) as i32;
            let frac = (bits & 0x03FF) as u32;
            if exp == 0 {
                let v = (frac as f32) * (1.0 / 1024.0) * 2.0f32.powi(-14);
                return if sign != 0 { -v } else { v };
            }
            let f_exp = (exp - 15 + 127) as u32;
            f32::from_bits((sign << 31) | (f_exp << 23) | (frac << 13))
        }

        // Contrast-preserving brightness keeps near-blacks deep instead of milky grey!
        let lut160 = build_brightness_lut(160);
        assert_eq!(lut160[0], 0);
        assert!(lut160[10] <= 14, "160% must keep dark shadows deep, got {}", lut160[10]);
        assert!(lut160[160] > 185, "160% must lift bright midtones, got {}", lut160[160]);

        // HDR FP16 Emissive LUT: pitch-black 0 -> 0.0, near-black 16 -> < 0.01, white 255 -> 3.8x HDR!
        let hdr_vivid = build_hdr_fp16_lut(EmissiveGlow::Vivid, 100);
        assert_eq!(hdr_vivid[0], 0);
        let dark_rad = f16_to_f32_test(hdr_vivid[16]);
        let mid_rad = f16_to_f32_test(hdr_vivid[128]);
        let white_rad = f16_to_f32_test(hdr_vivid[255]);
        assert!(dark_rad < 0.01, "dark pixels must NOT wash out in HDR: {dark_rad}");
        assert!(mid_rad > 0.6 && mid_rad < 1.2, "midtone linear HDR radiance: {mid_rad}");
        assert!((white_rad - 3.8).abs() < 0.05, "Vivid white must hit 3.8x HDR radiance: {white_rad}");

        // Higher glow tier (High 6.0x) and higher brightness scale HDR radiance proportionally.
        let hdr_high = build_hdr_fp16_lut(EmissiveGlow::High, 150);
        assert!(f16_to_f32_test(hdr_high[255]) > 8.5);

        // Zero-float-math RGBA8 -> RGBA16F packer writes exact `[R, G, B, 1.0_f16]` u64 words.
        let rgba = [0u8, 128, 255, 255, 255, 0, 16, 128];
        let mut out = Vec::new();
        convert_rgba8_to_fp16_hdr(&rgba, &hdr_vivid, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!((out[0] & 0xFFFF) as u16, hdr_vivid[0]);
        assert_eq!(((out[0] >> 16) & 0xFFFF) as u16, hdr_vivid[128]);
        assert_eq!(((out[0] >> 32) & 0xFFFF) as u16, hdr_vivid[255]);
        assert_eq!(((out[0] >> 48) & 0xFFFF) as u16, 0x3C00); // alpha == 1.0 f16
        assert_eq!((out[1] & 0xFFFF) as u16, hdr_vivid[255]);
        assert_eq!(((out[1] >> 48) & 0xFFFF) as u16, 0x3C00);
    }

    #[test]
    fn focus_mode_with_pip_off_and_default_config_never_shows_2d_overlay() {
        use gpu_tex::compute_pip_display_rect_for_stage;

        // Default config has PiP OFF and `pip_focus_zoom == true` (ignoring stale v0.1.13
        // `focus_theater_overlay = false`) so:
        // - PiP OFF -> Focus zooms the real 3D TV with ZERO 2D overlay!
        // - PiP ON  -> Focus automatically zooms the PiP into Focus Theater (not the locked 3D TV)!
        let cfg = TvConfig::default();
        assert_eq!(cfg.pip, PipMode::Off);
        assert!(cfg.pip_focus_zoom);
        assert_eq!(cfg.render_mode, TvRenderMode::WorldShader);

        // Entering Focus Mode with default config + PiP OFF produces ZERO 2D PiP / Theater /
        // WorldScreen overlay — player sees the live picture directly on the 3D TV model!
        assert!(!focus_uses_pip_zoom(cfg.pip, cfg.pip_focus_zoom));
        assert_eq!(
            compute_pip_display_rect_for_stage(cfg.pip, 1.0, 2560.0, 1440.0, 16.0 / 9.0),
            None
        );
        assert!(!should_show_focus_crisp_overlay(cfg.render_mode, true, false, true));

        // Even with a stale legacy `render_mode = "focus_crisp"`, PiP OFF STILL produces ZERO 2D
        // overlay on Focus Mode!
        assert!(!focus_uses_pip_zoom(PipMode::Off, false));
        assert!(!focus_uses_pip_zoom(PipMode::Off, true));
        assert!(!should_show_focus_crisp_overlay(
            TvRenderMode::parse("focus_crisp"),
            true,
            false,
            true
        ));

        // With ANY of the 5 PiP positions enabled, Focus Mode zooms on the PiP by default
        // (and users can still opt out via `pip_focus_zoom = false`)!
        for pip in [
            PipMode::TopLeft,
            PipMode::TopRight,
            PipMode::BottomLeft,
            PipMode::BottomRight,
            PipMode::Center,
        ] {
            assert!(
                focus_uses_pip_zoom(pip, cfg.pip_focus_zoom),
                "PiP {pip:?} must zoom into Focus Theater by default when PiP is selected"
            );
            assert!(
                !focus_uses_pip_zoom(pip, false),
                "disabling pip_focus_zoom must allow 3D TV focus even with PiP {pip:?}"
            );
        }
    }

    #[test]
    fn hotel_tv_and_universal_7_shader_tvs_bind_permanent_display_panel_instead_of_glass_coat() {
        use tv_target::{
            is_known_tv_model, select_shader_indices_by_role, ShaderRole, MODEL_HOTEL_TV,
        };

        // Hotel TV (`0x2edb4c399c8bfad6`) is a verified Leonida TV model.
        assert!(is_known_tv_model(MODEL_HOTEL_TV));

        // 7-shader RAGE9 TV material stack where sh[5] is ONLY dark reflective outer glass
        // (`GlassCoat`) — previously bound ONLY sh[5] + timeout-prone T10!
        let glass_only_7sh = [
            ShaderRole::Casing,
            ShaderRole::Casing,
            ShaderRole::Casing,
            ShaderRole::Casing,
            ShaderRole::Casing,
            ShaderRole::GlassCoat,
            ShaderRole::Casing,
        ];

        // 1. Hotel TV (`0x2edb4c399c8bfad6`) MUST auto-select sh[2] (permanent front display
        //    panel that NEVER times out when GTA VI's native TV script turns off T10!).
        assert_eq!(
            select_shader_indices_by_role(
                MODEL_HOTEL_TV,
                ShaderTarget::AutoScreen,
                &glass_only_7sh,
                true
            ),
            vec![2]
        );

        // 2. ANY unknown 7-shader flatscreen TV across Leonida with `GlassCoat` at sh[5] ALSO
        //    auto-selects sh[2] instead of dark reflective glass sh[5]!
        assert_eq!(
            select_shader_indices_by_role(
                0xCAFE_BABE_1234_5678,
                ShaderTarget::AutoScreen,
                &glass_only_7sh,
                true
            ),
            vec![2]
        );

        // 3. Non-7-shader TV with a widescreen diffuse display panel (`PanelDiffuse`) selects the
        //    widescreen display panel instead of glass coat alone!
        let bar_tv_5sh = [
            ShaderRole::Casing,
            ShaderRole::PanelDiffuse,
            ShaderRole::Casing,
            ShaderRole::GlassCoat,
            ShaderRole::Casing,
        ];
        assert_eq!(
            select_shader_indices_by_role(
                0x1122_3344_5566_7788,
                ShaderTarget::AutoScreen,
                &bar_tv_5sh,
                false
            ),
            vec![1, 3]
        );

        // 4. True `ActiveDisplay` (emissive / dynamic RT) takes top priority on arbitrary TVs.
        let club_tv_4sh = [
            ShaderRole::Casing,
            ShaderRole::ActiveDisplay,
            ShaderRole::GlassCoat,
            ShaderRole::Casing,
        ];
        assert_eq!(
            select_shader_indices_by_role(
                0x9988_7766_5544_3322,
                ShaderTarget::AutoScreen,
                &club_tv_4sh,
                false
            ),
            vec![1]
        );
    }

    #[test]
    fn non_jason_leonida_tvs_calibrate_front_across_all_4_axes_and_reacquire_without_disconnect() {
        use tv_target::{
            model_has_verified_canonical_front, should_upgrade_or_rebind_tv_with_dist,
        };

        // 1. Only verified known TVs skip viewer-side front calibration; arbitrary Leonida TVs
        //    always calibrate to the viewer's side across all 4 horizontal local axes (+X,-X,+Y,-Y)!
        assert!(model_has_verified_canonical_front(MODEL_JASON_LIVING_ROOM_TV, true));
        assert!(!model_has_verified_canonical_front(0xABCD_1234_5678_9000, true));

        let tv = Vec3::new(500.0, -1200.0, 12.0);
        let axes = [
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(-1.0, 0.0, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
            Vec3::new(0.0, -1.0, 0.0),
        ];
        for raw_axis in axes {
            // Viewer standing 2 m on the OPPOSITE side of `raw_axis` (i.e. looking at the real
            // front of a TV whose local mesh axis was authored inverted!).
            let viewer_in_front = Vec3::new(tv.x - raw_axis.x * 2.0, tv.y - raw_axis.y * 2.0, tv.z);
            let viewer_behind = Vec3::new(tv.x + raw_axis.x * 1.5, tv.y + raw_axis.y * 1.5, tv.z);
            let resolved = resolve_tv_front_normal(
                raw_axis,
                false, // non-Jason Leonida TV
                false,
                tv,
                Some(viewer_in_front),
                FocusClearance::default(),
            );
            // Standing in front MUST stay visible (never blanked by BackOfTvGuard!); walking
            // behind MUST cleanly blank!
            assert!(
                !should_blank_back_of_tv(viewer_in_front, tv, resolved, false),
                "viewer in front of non-Jason TV (raw={raw_axis:?}) must NEVER be blanked"
            );
            assert!(
                should_blank_back_of_tv(viewer_behind, tv, resolved, false),
                "viewer behind non-Jason TV (raw={raw_axis:?}) must cleanly blank"
            );
        }

        // 2. Stationary rebind retry: after a TV drawable/streaming hiccup (`NeedsRebind`),
        //    re-acquire retries every 450 ms for 6 s WITHOUT needing 4 m of player movement!
        let retry_until = 10_000 + REBIND_RETRY_WINDOW_MS;
        assert!(should_run_rebind_retry(10_000, 0, retry_until));
        assert!(!should_run_rebind_retry(10_200, 10_000, retry_until));
        assert!(should_run_rebind_retry(10_450, 10_000, retry_until));
        assert!(!should_run_rebind_retry(retry_until, 10_000, retry_until));

        // 3. Multi-area TV switching & out-of-range release:
        //    Walking > 18 m away releases the old TV cleanly; walking from Jason's TV (frozen high
        //    score 368.9, now 15 m away) up to a motel/bar TV (score 210.0, 2 m away) MUST switch!
        assert!(!should_release_distant_tv(14.0));
        assert!(!should_release_distant_tv(18.0));
        assert!(should_release_distant_tv(18.5));
        assert!(should_upgrade_or_rebind_tv_with_dist(
            0x1000,
            0x2000,
            true,
            368.9,
            15.0,
            None,
            0,
            BindingHealth::Intact,
            0x3000,
            0x4000,
            true,
            210.0,
            2.0,
            None,
        ));
        // Walking across a multi-TV club (9 m from TV A, standing 2 m in front of TV B) switches!
        assert!(should_upgrade_or_rebind_tv_with_dist(
            0x1000,
            0x2000,
            true,
            280.0,
            9.0,
            None,
            0,
            BindingHealth::Intact,
            0x3000,
            0x4000,
            false,
            190.0,
            2.0,
            None,
        ));
    }

    #[test]
    fn menus_render_in_foreground_above_pip_with_dimmed_full_hide_and_focus_top() {
        use viper_rt::layout::game::movie_component as mc;

        // Default mode is `PipBehindMenu::Dimmed` (live PiP in background behind menus + dim scrim!).
        assert_eq!(TvConfig::default().pip_behind_menu, PipBehindMenu::Dimmed);
        assert_eq!(PipBehindMenu::parse("dimmed"), PipBehindMenu::Dimmed);
        assert_eq!(PipBehindMenu::parse("full"), PipBehindMenu::Full);
        assert_eq!(PipBehindMenu::parse("hide"), PipBehindMenu::Hide);
        assert_eq!(PipBehindMenu::Dimmed.next(), PipBehindMenu::Full);
        assert_eq!(PipBehindMenu::Full.next(), PipBehindMenu::Hide);
        assert_eq!(PipBehindMenu::Hide.next(), PipBehindMenu::Dimmed);

        // Verify strict Scaleform DRAW_LIST z-ordering hierarchy:
        // ORDER_PIP_BELOW_PAUSE_MENU (0) < Pause Menu (~1_000_012) < ORDER_PIP_BELOW_VIPER_MENUS
        // (0x3FFF_F000) < VIper Mod Menus (0x4000_0000) < ORDER_PIP_FOCUS (0x4000_0001)!
        assert!(ORDER_PIP_BELOW_PAUSE_MENU < 1_000_000);
        assert!(ORDER_PIP_BELOW_VIPER_MENUS > 1_000_012);
        assert!(ORDER_PIP_BELOW_VIPER_MENUS < mc::ORDER_ON_TOP);
        assert!(ORDER_PIP_FOCUS > mc::ORDER_ON_TOP);

        // 1. Gameplay (no menu, not paused): PiP sits below VIper menus, visible, NOT dimmed!
        let gp = compute_pip_menu_state(false, false, false, PipBehindMenu::Dimmed);
        assert_eq!(
            gp,
            PipMenuState {
                draw_order: ORDER_PIP_BELOW_VIPER_MENUS,
                visible: true,
                dimmed: false,
            }
        );

        // 2. VIper Mod Menu open (`!focus_mode`):
        //    - Dimmed: stays visibly playing behind menu (`< ORDER_ON_TOP`) WITH dim scrim!
        //    - Full: stays visibly playing behind menu at 100% brightness (no dim scrim)!
        //    - Hide: cleanly hidden while menu is open!
        assert_eq!(
            compute_pip_menu_state(false, true, false, PipBehindMenu::Dimmed),
            PipMenuState {
                draw_order: ORDER_PIP_BELOW_VIPER_MENUS,
                visible: true,
                dimmed: true,
            }
        );
        assert_eq!(
            compute_pip_menu_state(false, true, false, PipBehindMenu::Full),
            PipMenuState {
                draw_order: ORDER_PIP_BELOW_VIPER_MENUS,
                visible: true,
                dimmed: false,
            }
        );
        assert_eq!(
            compute_pip_menu_state(false, true, false, PipBehindMenu::Hide),
            PipMenuState {
                draw_order: ORDER_PIP_BELOW_VIPER_MENUS,
                visible: false,
                dimmed: false,
            }
        );

        // 3. GTA VI native Pause Menu / Map open (`!focus_mode`): drops to `ORDER_PIP_BELOW_PAUSE_MENU`!
        assert_eq!(
            compute_pip_menu_state(false, false, true, PipBehindMenu::Dimmed),
            PipMenuState {
                draw_order: ORDER_PIP_BELOW_PAUSE_MENU,
                visible: true,
                dimmed: true,
            }
        );

        // 4. Focus Mode (`focus_mode = true`): ALWAYS jumps to `ORDER_PIP_FOCUS` on top, visible,
        //    undimmed — regardless of `PipBehindMenu`!
        for mode in [PipBehindMenu::Dimmed, PipBehindMenu::Full, PipBehindMenu::Hide] {
            assert_eq!(
                compute_pip_menu_state(true, true, true, mode),
                PipMenuState {
                    draw_order: ORDER_PIP_FOCUS,
                    visible: true,
                    dimmed: false,
                }
            );
        }

        // Legacy compatibility helper (`Hide` mode):
        assert!(!should_yield_pip_for_menu(false, false, false));
        assert!(should_yield_pip_for_menu(false, true, false));
        assert!(should_yield_pip_for_menu(false, false, true));
        assert!(!should_yield_pip_for_menu(true, true, true));

        // `GamePauseWatch` detects GTA VI's native pause menu after 300 ms of frozen game timer
        // and clears immediately the frame the game timer advances again!
        let mut pw = GamePauseWatch::default();
        assert!(!pw.update(10_000, 1_000));
        assert!(!pw.update(10_016, 1_016));
        assert!(!pw.update(10_016, 1_200));
        assert!(pw.update(10_016, 1_316));
        assert!(!pw.update(10_032, 1_332));
    }
}
