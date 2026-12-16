//! Live desktop & emulator window capture (PCSX2, RetroArch, PPSSPP, Dolphin, RPCS3, VLC,
//! browsers, or any visible Windows application).
//!
//! Uses 100% dynamic PEB-resolved Win32 APIs (`kernel32.dll`, `user32.dll`, `gdi32.dll`, optional
//! `dwmapi.dll`) so the compiled DLL keeps a strictly empty PE import table (`imports = 0`).
//!
//! **Zero-Stall Architecture (`v0.1.2+`)**:
//! - **ALL** Win32 window enumeration (`EnumWindows`), responsiveness checks (`SendMessageTimeoutW`),
//!   and frame capture (`PrintWindow(PW_RENDERFULLCONTENT)` / `BitBlt` / `StretchBlt`) run on a
//!   dedicated background OS worker thread — the game script thread **NEVER** calls a blocking Win32
//!   window or GDI API and **NEVER** acquires a blocking mutex.
//! - Completed frames and scanned window lists transfer to the game thread through wait-free SPSC
//!   atomic triple-buffers (`TripleBuf<T>`).
//! - Desktop gadgets / widgets (`WS_EX_TOOLWINDOW`, `WS_EX_NOACTIVATE`, cloaked DWM windows,
//!   windows smaller than `320x240`, sidebar/CPU meters like `'All CPU Meter'`) are filtered out
//!   and auto-pick only attaches to genuine emulators, media players, or browsers.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::gpu_tex::{blit_frame_rgba, BlitParams};

/// High-level category for prioritising emulators and media players at the top of the window list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowCategory {
    Emulator,
    MediaPlayer,
    Browser,
    Other,
}

impl WindowCategory {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Emulator => "EMU",
            Self::MediaPlayer => "MEDIA",
            Self::Browser => "WEB",
            Self::Other => "APP",
        }
    }
}

/// One visible capturable desktop window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowEntry {
    pub hwnd: usize,
    pub title: String,
    pub class_name: String,
    pub category: WindowCategory,
    /// Higher score sorts first in the picker.
    pub priority: u16,
}

impl WindowEntry {
    pub fn display_label(&self) -> String {
        let max_chars = 38;
        let mut short = String::new();
        for (i, ch) in self.title.chars().enumerate() {
            if i >= max_chars {
                short.push_str("...");
                break;
            }
            short.push(ch);
        }
        alloc::format!("[{}] {}", self.category.tag(), short)
    }
}

/// Captured frame pre-converted & resized to exact TV texture `width × height` RGBA8 on the
/// background capture thread (so GTA VI's main thread does ZERO pixel conversion/resizing and
/// ZERO 2 MB frame copying!).
#[derive(Clone, Debug, Default)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    /// Packed [`BlitParams`] used when pre-formatting `rgba` on the capture worker.
    pub params_packed: u32,
    /// Pre-formatted top-down `width × height` RGBA8 pixel buffer (ready for burst `memcpy` into
    /// `SgaImage`).
    pub rgba: Vec<u8>,
}

/// Pure off-thread frame formatter: converts raw BGRA8 (`src_w × src_h`) into exact TV texture
/// dimensions (`dst_w × dst_h` RGBA8) with aspect Fit/Fill/Stretch, brightness, and optional CRT
/// scanlines, reusing `out_rgba` without reallocating when dimensions stay constant.
pub fn prepare_captured_rgba(
    src_bgra: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    mut params: BlitParams,
    out_rgba: &mut Vec<u8>,
) -> bool {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return false;
    }
    let src_stride = (src_w as usize).saturating_mul(4);
    let need_src = (src_h as usize).saturating_mul(src_stride);
    let dst_pitch = (dst_w as usize).saturating_mul(4);
    let need_dst = (dst_h as usize).saturating_mul(dst_pitch);
    if need_src == 0 || need_dst == 0 || src_bgra.len() < need_src {
        return false;
    }
    if out_rgba.len() != need_dst {
        *out_rgba = vec![0u8; need_dst];
    }
    params.src_bgra = true;
    blit_frame_rgba(
        src_bgra,
        src_w,
        src_h,
        src_stride,
        out_rgba,
        dst_w,
        dst_h,
        dst_pitch,
        params,
    );
    true
}

/// Wait-free single-producer / single-consumer atomic triple-buffer.
///
/// The background worker exclusively owns `writer_idx`; the game thread exclusively owns
/// `reader_idx`. Neither thread ever blocks or spins waiting for the other.
pub struct TripleBuf<T> {
    slots: [UnsafeCell<T>; 3],
    /// Low 2 bits = middle slot index (`0..=2`), bit 2 (`0x4`) = fresh unread value present.
    middle: AtomicU32,
    writer_idx: UnsafeCell<usize>,
    reader_idx: UnsafeCell<usize>,
}

// SAFETY: `publish` is called exclusively by the single producer thread; `take_latest` is called
// exclusively by the single consumer thread; `middle` synchronizes slot ownership via `AcqRel`.
unsafe impl<T: Send> Sync for TripleBuf<T> {}
unsafe impl<T: Send> Send for TripleBuf<T> {}

impl<T: Default> TripleBuf<T> {
    pub fn new() -> Self {
        Self {
            slots: [
                UnsafeCell::new(T::default()),
                UnsafeCell::new(T::default()),
                UnsafeCell::new(T::default()),
            ],
            middle: AtomicU32::new(1), // slot 0 = writer, slot 1 = middle, slot 2 = reader
            writer_idx: UnsafeCell::new(0),
            reader_idx: UnsafeCell::new(2),
        }
    }

    /// Producer-only: mutates the private write slot in place and publishes it atomically.
    pub unsafe fn publish_with(&self, f: impl FnOnce(&mut T)) {
        let wi = *self.writer_idx.get();
        f(&mut *self.slots[wi].get());
        let prev = self.middle.swap((wi as u32) | 4, Ordering::AcqRel);
        *self.writer_idx.get() = (prev & 3) as usize;
    }

    /// Consumer-only: returns `Some(&T)` if a fresh value was published since the last call.
    /// Wait-free (one atomic load + swap; never blocks).
    pub unsafe fn read_latest(&self) -> Option<&T> {
        self.read_latest_mut().map(|r| &*r)
    }

    /// Consumer-only: returns `Some(&mut T)` for the exclusively owned reader slot so the consumer
    /// can swap large `Vec<u8>` buffers in O(1) with ZERO 2 MB memcpy on GTA VI's main thread!
    pub unsafe fn read_latest_mut(&self) -> Option<&mut T> {
        let cur = self.middle.load(Ordering::Acquire);
        if (cur & 4) == 0 {
            return None;
        }
        let ri = *self.reader_idx.get();
        let prev = self.middle.swap(ri as u32, Ordering::AcqRel);
        let next_ri = (prev & 3) as usize;
        *self.reader_idx.get() = next_ri;
        Some(&mut *self.slots[next_ri].get())
    }
}

/// Win32 extended window styles for tool/widget/gadget windows that must be ignored.
pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;

/// Minimum client dimensions (`320x240`) required for a real capturable window (rejects desktop
/// sidebar gadgets like `'All CPU Meter'` `160x310`, tiny HUD tickers, and system strips).
pub const MIN_CAPTURABLE_WIDTH: i32 = 320;
pub const MIN_CAPTURABLE_HEIGHT: i32 = 240;

/// Pure geometry & style filter: returns `true` only for real non-gadget, non-cloaked app windows.
pub fn is_capturable_window_geom(
    width: i32,
    height: i32,
    ex_style: u32,
    cloaked: u32,
    iconic: bool,
) -> bool {
    if cloaked != 0 || iconic {
        return false;
    }
    if (ex_style & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE)) != 0 {
        return false;
    }
    width >= MIN_CAPTURABLE_WIDTH && height >= MIN_CAPTURABLE_HEIGHT
}

const EMULATOR_PATTERNS: &[&str] = &[
    "pcsx2",
    "retroarch",
    "ppsspp",
    "dolphin",
    "rpcs3",
    "duckstation",
    "ryujinx",
    "yuzu",
    "sudachi",
    "eden",
    "cemu",
    "xemu",
    "xenia",
    "mgba",
    "melonds",
    "bizhawk",
    "flycast",
    "snes9x",
    "project64",
    "citra",
    "azahar",
    "lime3ds",
    "scummvm",
    "dosbox",
    "mednafen",
    "ares",
    "bsnes",
    "mesen",
    "vita3k",
    "vice city stories",
    "liberty city stories",
];

const MEDIA_PATTERNS: &[&str] = &[
    "vlc media player",
    "vlc",
    "mpv",
    "mpc-hc",
    "mpc-be",
    "media player classic",
    "potplayer",
    "kodi",
    "plex",
    "jellyfin",
    "stremio",
    "windows media player",
    "movies & tv",
];

const BROWSER_PATTERNS: &[&str] = &[
    "youtube",
    "twitch",
    "netflix",
    "crunchyroll",
    "prime video",
    "disney+",
    "hulu",
    "vimeo",
    "google chrome",
    "microsoft edge",
    "mozilla firefox",
    "brave",
    "opera",
    "vivaldi",
    "obs studio",
];

const IGNORE_TITLE_EXACT: &[&str] = &[
    "",
    "program manager",
    "windows input experience",
    "msctfime ui",
    "default ime",
    "settings",
    "sidebar",
];

const IGNORE_TITLE_CONTAINS: &[&str] = &[
    "grand theft auto vi",
    "gta vi",
    "gta6",
    "victory",
    "nvidia geforce overlay",
    "amd software",
    "all cpu meter",
    "cpu meter",
    "gpu meter",
    "network meter",
    "drives meter",
    "rainmeter",
    "desktop gadget",
    "8gadgetpack",
];

const IGNORE_CLASSES: &[&str] = &[
    "progman",
    "workerw",
    "shell_traywnd",
    "shell_secondarytraywnd",
    "windows.ui.core.corewindow",
    "dv2controlhost",
    "basicwindow",
    "sidebars_appbar",
    "rainmetermeterwindow",
    "applicationframewindow",
];

/// Classifies a window title/class and computes a priority score (`None` if it should be hidden).
pub fn classify_window(title: &str, class_name: &str) -> Option<(WindowCategory, u16)> {
    let t = title.trim();
    if t.is_empty() {
        return None;
    }
    let tl = t.to_ascii_lowercase();
    let cl = class_name.trim().to_ascii_lowercase();

    if IGNORE_TITLE_EXACT.iter().any(|&ex| tl == ex) {
        return None;
    }
    if IGNORE_CLASSES.iter().any(|&c| cl == c) {
        return None;
    }
    if IGNORE_TITLE_CONTAINS.iter().any(|&pat| tl.contains(pat)) {
        return None;
    }

    for (idx, pat) in EMULATOR_PATTERNS.iter().enumerate() {
        if tl.contains(pat) || cl.contains(pat) {
            return Some((WindowCategory::Emulator, 900u16.saturating_sub(idx as u16)));
        }
    }
    for (idx, pat) in MEDIA_PATTERNS.iter().enumerate() {
        if tl.contains(pat) || cl.contains(pat) {
            return Some((WindowCategory::MediaPlayer, 700u16.saturating_sub(idx as u16)));
        }
    }
    for (idx, pat) in BROWSER_PATTERNS.iter().enumerate() {
        if tl.contains(pat) || cl.contains(pat) {
            return Some((WindowCategory::Browser, 500u16.saturating_sub(idx as u16)));
        }
    }
    Some((WindowCategory::Other, 100))
}

/// Sorts discovered windows with optional substring filter boosting matches to the top.
pub fn rank_windows(mut entries: Vec<WindowEntry>, filter: &str) -> Vec<WindowEntry> {
    let fl = filter.trim().to_ascii_lowercase();
    if !fl.is_empty() {
        for e in &mut entries {
            let tl = e.title.to_ascii_lowercase();
            let cl = e.class_name.to_ascii_lowercase();
            if tl.contains(&fl) || cl.contains(&fl) {
                e.priority = e.priority.saturating_add(1000);
            }
        }
    }
    entries.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.title.cmp(&b.title))
    });
    entries
}

/// Finds the best window matching `filter`.
///
/// When `filter` is empty, **only** auto-picks genuine Emulators, Media Players, or Browsers
/// (`category != WindowCategory::Other`) — never random desktop utilities or widgets!
/// Users can still select any `[APP]` window manually in the menu or via `window_filter`.
pub fn pick_best_window<'a>(entries: &'a [WindowEntry], filter: &str) -> Option<&'a WindowEntry> {
    let fl = filter.trim().to_ascii_lowercase();
    if !fl.is_empty() {
        entries.iter().find(|e| {
            e.title.to_ascii_lowercase().contains(&fl)
                || e.class_name.to_ascii_lowercase().contains(&fl)
        })
    } else {
        entries
            .iter()
            .find(|e| e.category != WindowCategory::Other)
    }
}

/// Extracts the leading application prefix from a window title (e.g. `"RetroArch"` from
/// `"RetroArch PCSX-ReARMed - Gran Turismo"` or `"PCSX2"` from `"PCSX2 v2.2 - VCS"`).
fn title_app_prefix(title: &str) -> &str {
    let t = title.trim();
    let base = t.split(" - ").next().unwrap_or(t).trim();
    base.split_whitespace().next().unwrap_or(base)
}

/// Re-attaches to the user's preferred window after an Alt-Tab / HWND recreation (matching exact
/// title first, then app-prefix such as `"RetroArch"`, before falling back to [`pick_best_window`]).
pub fn match_preferred_window<'a>(
    entries: &'a [WindowEntry],
    preferred_title: &str,
    filter: &str,
) -> Option<&'a WindowEntry> {
    let pref = preferred_title.trim().to_ascii_lowercase();
    if !pref.is_empty() {
        if let Some(exact) = entries
            .iter()
            .find(|e| e.title.trim().to_ascii_lowercase() == pref)
        {
            return Some(exact);
        }
        let app = title_app_prefix(&pref);
        if app.len() >= 3 {
            if let Some(by_app) = entries.iter().find(|e| {
                let tl = e.title.to_ascii_lowercase();
                let cl = e.class_name.to_ascii_lowercase();
                tl.contains(app) || cl.contains(app)
            }) {
                return Some(by_app);
            }
        }
    }
    pick_best_window(entries, filter)
}

/// Samples an 8×8 interior grid across a tightly packed BGRA8 frame (`width * height * 4` bytes)
/// and returns `true` when every sampled pixel is effectively pitch-black (`R,G,B <= 4`).
///
/// Used to reject transient DWM / `PrintWindow` black frames produced when Alt-Tabbing between
/// GTA VI and GPU-accelerated emulators (RetroArch, PCSX2, Dolphin, PPSSPP).
pub fn is_frame_all_black(bgra: &[u8], width: u32, height: u32) -> bool {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || bgra.len() < w.saturating_mul(h).saturating_mul(4) {
        return true;
    }
    let cols = w.min(8);
    let rows = h.min(8);
    for ry in 0..rows {
        let y = (ry * h) / rows + (h / (rows * 2)).min(h.saturating_sub(1) - (ry * h) / rows);
        let row_off = y * w * 4;
        for rx in 0..cols {
            let x = (rx * w) / cols + (w / (cols * 2)).min(w.saturating_sub(1) - (rx * w) / cols);
            let off = row_off + x * 4;
            if bgra[off] > 4 || bgra[off + 1] > 4 || bgra[off + 2] > 4 {
                return false;
            }
        }
    }
    true
}

/// Decision returned by [`BlackFrameFilter`] for each captured frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlackFrameDecision {
    /// Publish this frame normally to the TV.
    Publish,
    /// Transient all-black frame (e.g. during Alt-Tab): hold the last good frame on screen.
    HoldLastGood,
    /// Repeated all-black frames: hold the last good frame AND recreate GDI capture surfaces.
    ResetSurfaceAndHold,
}

/// Which capture backend last delivered a non-black frame on the background worker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum CaptureMethod {
    #[default]
    None = 0,
    PrintWindowClientFull = 1,
    PrintWindowFull = 2,
    DesktopBitBlt = 3,
    PrintWindowBasic = 4,
    WindowBitBlt = 5,
}

impl CaptureMethod {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::PrintWindowClientFull,
            2 => Self::PrintWindowFull,
            3 => Self::DesktopBitBlt,
            4 => Self::PrintWindowBasic,
            5 => Self::WindowBitBlt,
            _ => Self::None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::PrintWindowClientFull => "PrintWindow(client+full)",
            Self::PrintWindowFull => "PrintWindow(full)",
            Self::DesktopBitBlt => "DesktopBitBlt(visible)",
            Self::PrintWindowBasic => "PrintWindow(basic)",
            Self::WindowBitBlt => "WindowBitBlt(fg)",
        }
    }
}

/// Lightweight atomic diagnostics snapshot from [`WindowCapturer`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureStats {
    pub published_frames: u64,
    pub black_held: u64,
    pub unresponsive_skips: u64,
    pub method: CaptureMethod,
}

/// Snapshot of capture throughput since the last telemetry sample (for periodic FPS logging).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapturePerfSample {
    pub frames: u64,
    pub cap_ms_sum: u64,
    pub conv_ms_sum: u64,
    pub method: CaptureMethod,
}

/// Strict deadline pacer for real-time 30–60 FPS capture (pure & host unit-testable).
///
/// Given current wall-clock `now_ms`, previous `next_deadline_ms`, and `target_fps`, returns
/// `(sleep_ms, updated_next_deadline_ms)`:
/// - If `now_ms >= next_deadline_ms` (capture already met/exceeded its frame budget): returns
///   `sleep_ms = 0` (ZERO sleep-stacking!) and advances deadline to `now_ms + budget`.
/// - Otherwise sleeps ONLY the exact remaining `next_deadline_ms - now_ms` (capped to `budget`)
///   and advances the deadline by `budget` (drift-free real-time cadence!).
pub fn compute_deadline_sleep_ms(
    now_ms: u64,
    next_deadline_ms: u64,
    target_fps: u32,
) -> (u32, u64) {
    let budget = (1000 / target_fps.clamp(5, 60)).max(1) as u64;
    if next_deadline_ms == 0 || now_ms >= next_deadline_ms {
        (0, now_ms.saturating_add(budget))
    } else {
        let rem = next_deadline_ms.saturating_sub(now_ms).min(budget);
        (rem as u32, next_deadline_ms.saturating_add(budget))
    }
}

/// Three interior client-space probe points used to verify that a target window is visibly
/// unoccluded on the desktop (e.g. side-by-side or on a second monitor) before screen-DC `BitBlt`.
pub fn desktop_probe_points(cw: i32, ch: i32) -> [(i32, i32); 3] {
    let w = cw.max(4);
    let h = ch.max(4);
    [(w / 2, h / 2), (w / 4, h / 4), ((w * 3) / 4, (h * 3) / 4)]
}

/// Requires at least 2 of the 3 interior client probe points to hit the target window (or a child
/// owned by it) so we never accidentally capture GTA VI overlapping an occluded emulator window.
pub const fn desktop_visibility_hits_enough(hits: u8) -> bool {
    hits >= 2
}

/// Grace window after starting/resuming capture (TV Power ON, Idle->Active wake, or Alt-Tab back)
/// during which stall detection never fires while the capture worker warms up its first frames.
pub const CAPTURE_STALL_GRACE_MS: u64 = 4000;
/// Genuine capture stall threshold while actively capturing in the foreground.
pub const CAPTURE_STALL_TIMEOUT_MS: u64 = 3500;
/// Minimum cooldown between consecutive capture-surface reset kicks.
pub const CAPTURE_STALL_KICK_COOLDOWN_MS: u64 = 4000;

/// Pure capture-stall decision helper (host unit-testable).
///
/// Prevents false `capture stall (7875ms since frame)` resets when toggling TV Power OFF -> ON,
/// waking from `> 18 m` idle sleep, switching windows, or returning from Alt-Tab!
pub fn should_trigger_capture_stall(
    is_capturing: bool,
    is_foreground: bool,
    last_rx_ms: u64,
    capture_resumed_ms: u64,
    last_kick_ms: u64,
    now_ms: u64,
) -> bool {
    if !is_capturing || !is_foreground {
        return false;
    }
    if now_ms.saturating_sub(capture_resumed_ms) < CAPTURE_STALL_GRACE_MS {
        return false;
    }
    if last_kick_ms != 0 && now_ms.saturating_sub(last_kick_ms) < CAPTURE_STALL_KICK_COOLDOWN_MS {
        return false;
    }
    let ref_ms = last_rx_ms.max(capture_resumed_ms);
    ref_ms != 0 && now_ms.saturating_sub(ref_ms) >= CAPTURE_STALL_TIMEOUT_MS
}

/// Holds the last good captured frame indefinitely across Alt-Tab / DWM / hardware-emulator
/// black-frame glitches — NEVER times out to overwrite a live emulator with solid black!
/// Periodically requests a GDI surface rebuild so stale surfaces self-heal automatically.
#[derive(Clone, Copy, Debug, Default)]
pub struct BlackFrameFilter {
    had_non_black: bool,
    consecutive_black: u32,
}

impl BlackFrameFilter {
    pub const RESET_SURFACE_AT: u32 = 6;
    pub const RESET_EVERY: u32 = 15;

    pub fn reset_for_new_target(&mut self) {
        self.had_non_black = false;
        self.consecutive_black = 0;
    }

    pub fn had_non_black(&self) -> bool {
        self.had_non_black
    }

    pub fn consecutive_black(&self) -> u32 {
        self.consecutive_black
    }

    pub fn evaluate(&mut self, is_black: bool) -> BlackFrameDecision {
        if !is_black {
            self.had_non_black = true;
            self.consecutive_black = 0;
            return BlackFrameDecision::Publish;
        }
        if !self.had_non_black {
            return BlackFrameDecision::Publish;
        }
        self.consecutive_black = self.consecutive_black.saturating_add(1);
        if self.consecutive_black == Self::RESET_SURFACE_AT
            || (self.consecutive_black > Self::RESET_SURFACE_AT
                && (self.consecutive_black - Self::RESET_SURFACE_AT)
                    .is_multiple_of(Self::RESET_EVERY))
        {
            BlackFrameDecision::ResetSurfaceAndHold
        } else {
            BlackFrameDecision::HoldLastGood
        }
    }
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
mod win_impl {
    use super::*;
    use alloc::string::ToString;
    use alloc::sync::Arc;
    use core::ffi::c_void;
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use viper_rt::sys::{self, Mutex, WidePath};
    use viper_rt::win32;

    type Hwnd = *mut c_void;
    type Hdc = *mut c_void;
    type Hbitmap = *mut c_void;
    type Hgdiobj = *mut c_void;
    type Handle = *mut c_void;
    type EnumWindowsProc = unsafe extern "system" fn(Hwnd, isize) -> i32;
    type ThreadProc = unsafe extern "system" fn(*mut c_void) -> u32;

    const PW_CLIENTONLY: u32 = 1;
    const PW_RENDERFULLCONTENT: u32 = 2;
    const PW_CLIENT_FULL: u32 = PW_CLIENTONLY | PW_RENDERFULLCONTENT;
    const GA_ROOT: u32 = 2;
    const SRCCOPY: u32 = 0x00CC_0020;
    /// `COLORONCOLOR` (3) is ~10x faster than `HALFTONE` (4) in GDI `StretchBlt` with crisp edges!
    const COLORONCOLOR: i32 = 3;
    const DIB_RGB_COLORS: u32 = 0;
    const BI_RGB: u32 = 0;
    const GWL_EXSTYLE: i32 = -20;
    const DWMWA_CLOAKED: u32 = 14;
    const WM_NULL: u32 = 0x0000;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;
    const RESPONSIVE_TIMEOUT_MS: u32 = 150;
    /// Probe `SendMessageTimeoutW` at most once every 1.5 s (never every frame — avoids 16 ms/frame
    /// synchronous message-pump round-trip stalls against RetroArch/PCSX2!).
    const RESPONSIVE_PROBE_INTERVAL_MS: u64 = 1500;
    const STOP_WAIT_MS: u32 = 200;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct BitmapInfoHeader {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct BitmapInfo {
        bmi_header: BitmapInfoHeader,
        bmi_colors: [u32; 3],
    }

    struct CaptureApis {
        // kernel32
        create_thread: unsafe extern "system" fn(
            *mut c_void,
            usize,
            ThreadProc,
            *mut c_void,
            u32,
            *mut u32,
        ) -> Handle,
        wait_for_single_object: unsafe extern "system" fn(Handle, u32) -> u32,
        close_handle: unsafe extern "system" fn(Handle) -> i32,
        sleep: unsafe extern "system" fn(u32),
        // user32
        enum_windows: unsafe extern "system" fn(EnumWindowsProc, isize) -> i32,
        is_window: unsafe extern "system" fn(Hwnd) -> i32,
        is_window_visible: unsafe extern "system" fn(Hwnd) -> i32,
        is_iconic: unsafe extern "system" fn(Hwnd) -> i32,
        get_window_long_ptr_w: Option<unsafe extern "system" fn(Hwnd, i32) -> isize>,
        get_window_text_w: unsafe extern "system" fn(Hwnd, *mut u16, i32) -> i32,
        get_class_name_w: unsafe extern "system" fn(Hwnd, *mut u16, i32) -> i32,
        get_client_rect: unsafe extern "system" fn(Hwnd, *mut Rect) -> i32,
        get_window_thread_process_id: unsafe extern "system" fn(Hwnd, *mut u32) -> u32,
        get_foreground_window: Option<unsafe extern "system" fn() -> Hwnd>,
        client_to_screen: Option<unsafe extern "system" fn(Hwnd, *mut Point) -> i32>,
        window_from_point: Option<unsafe extern "system" fn(u64) -> Hwnd>,
        get_ancestor: Option<unsafe extern "system" fn(Hwnd, u32) -> Hwnd>,
        send_message_timeout_w: Option<
            unsafe extern "system" fn(Hwnd, u32, usize, isize, u32, u32, *mut usize) -> usize,
        >,
        print_window: unsafe extern "system" fn(Hwnd, Hdc, u32) -> i32,
        get_dc: unsafe extern "system" fn(Hwnd) -> Hdc,
        release_dc: unsafe extern "system" fn(Hwnd, Hdc) -> i32,
        // optional dwmapi
        dwm_get_window_attribute:
            Option<unsafe extern "system" fn(Hwnd, u32, *mut c_void, u32) -> i32>,
        // optional winmm (1ms timer resolution so Sleep(1..15) hits true 60 FPS!)
        time_begin_period: Option<unsafe extern "system" fn(u32) -> u32>,
        time_end_period: Option<unsafe extern "system" fn(u32) -> u32>,
        // gdi32
        create_compatible_dc: unsafe extern "system" fn(Hdc) -> Hdc,
        delete_dc: unsafe extern "system" fn(Hdc) -> i32,
        create_compatible_bitmap: unsafe extern "system" fn(Hdc, i32, i32) -> Hbitmap,
        create_dib_section: unsafe extern "system" fn(
            Hdc,
            *const BitmapInfo,
            u32,
            *mut *mut c_void,
            Handle,
            u32,
        ) -> Hbitmap,
        select_object: unsafe extern "system" fn(Hdc, Hgdiobj) -> Hgdiobj,
        delete_object: unsafe extern "system" fn(Hgdiobj) -> i32,
        bit_blt: unsafe extern "system" fn(Hdc, i32, i32, i32, i32, Hdc, i32, i32, u32) -> i32,
        stretch_blt: unsafe extern "system" fn(
            Hdc,
            i32,
            i32,
            i32,
            i32,
            Hdc,
            i32,
            i32,
            i32,
            i32,
            u32,
        ) -> i32,
        set_stretch_blt_mode: unsafe extern "system" fn(Hdc, i32) -> i32,
    }

    unsafe fn ensure_module(name: &str, ansi: &[u8]) -> Option<*const u8> {
        if let Some(m) = win32::find_module(name) {
            return Some(m);
        }
        let wp = WidePath::join(&[], name);
        let _ = sys::load_library(&wp, Some(ansi));
        win32::find_module(name)
    }

    unsafe fn resolve_fn<T: Copy>(base: *const u8, name: &str) -> Option<T> {
        let p = win32::find_export(base, name)?;
        Some(core::mem::transmute_copy::<*const c_void, T>(&p))
    }

    fn resolve_apis() -> Option<CaptureApis> {
        unsafe {
            let k32 = ensure_module("kernel32.dll", b"kernel32.dll\0")?;
            let u32_mod = ensure_module("user32.dll", b"user32.dll\0")?;
            let g32 = ensure_module("gdi32.dll", b"gdi32.dll\0")?;
            let dwm = win32::find_module("dwmapi.dll")
                .or_else(|| ensure_module("dwmapi.dll", b"dwmapi.dll\0"));
            let winmm = win32::find_module("winmm.dll")
                .or_else(|| ensure_module("winmm.dll", b"winmm.dll\0"));
            Some(CaptureApis {
                create_thread: resolve_fn(k32, "CreateThread")?,
                wait_for_single_object: resolve_fn(k32, "WaitForSingleObject")?,
                close_handle: resolve_fn(k32, "CloseHandle")?,
                sleep: resolve_fn(k32, "Sleep")?,
                enum_windows: resolve_fn(u32_mod, "EnumWindows")?,
                is_window: resolve_fn(u32_mod, "IsWindow")?,
                is_window_visible: resolve_fn(u32_mod, "IsWindowVisible")?,
                is_iconic: resolve_fn(u32_mod, "IsIconic")?,
                get_window_long_ptr_w: resolve_fn(u32_mod, "GetWindowLongPtrW"),
                get_window_text_w: resolve_fn(u32_mod, "GetWindowTextW")?,
                get_class_name_w: resolve_fn(u32_mod, "GetClassNameW")?,
                get_client_rect: resolve_fn(u32_mod, "GetClientRect")?,
                get_window_thread_process_id: resolve_fn(u32_mod, "GetWindowThreadProcessId")?,
                get_foreground_window: resolve_fn(u32_mod, "GetForegroundWindow"),
                client_to_screen: resolve_fn(u32_mod, "ClientToScreen"),
                window_from_point: resolve_fn(u32_mod, "WindowFromPoint"),
                get_ancestor: resolve_fn(u32_mod, "GetAncestor"),
                send_message_timeout_w: resolve_fn(u32_mod, "SendMessageTimeoutW"),
                print_window: resolve_fn(u32_mod, "PrintWindow")?,
                get_dc: resolve_fn(u32_mod, "GetDC")?,
                release_dc: resolve_fn(u32_mod, "ReleaseDC")?,
                dwm_get_window_attribute: dwm
                    .and_then(|m| resolve_fn(m, "DwmGetWindowAttribute")),
                time_begin_period: winmm.and_then(|m| resolve_fn(m, "timeBeginPeriod")),
                time_end_period: winmm.and_then(|m| resolve_fn(m, "timeEndPeriod")),
                create_compatible_dc: resolve_fn(g32, "CreateCompatibleDC")?,
                delete_dc: resolve_fn(g32, "DeleteDC")?,
                create_compatible_bitmap: resolve_fn(g32, "CreateCompatibleBitmap")?,
                create_dib_section: resolve_fn(g32, "CreateDIBSection")?,
                select_object: resolve_fn(g32, "SelectObject")?,
                delete_object: resolve_fn(g32, "DeleteObject")?,
                bit_blt: resolve_fn(g32, "BitBlt")?,
                stretch_blt: resolve_fn(g32, "StretchBlt")?,
                set_stretch_blt_mode: resolve_fn(g32, "SetStretchBltMode")?,
            })
        }
    }

    struct EnumCtx<'a> {
        apis: &'a CaptureApis,
        self_pid: u32,
        out: Vec<WindowEntry>,
    }

    unsafe extern "system" fn enum_cb(hwnd: Hwnd, lparam: isize) -> i32 {
        let ctx = &mut *(lparam as *mut EnumCtx<'_>);
        if hwnd.is_null() {
            return 1;
        }
        if (ctx.apis.is_window_visible)(hwnd) == 0 {
            return 1;
        }
        let mut pid = 0u32;
        (ctx.apis.get_window_thread_process_id)(hwnd, &mut pid);
        if pid != 0 && pid == ctx.self_pid {
            return 1;
        }
        let iconic = (ctx.apis.is_iconic)(hwnd) != 0;
        let ex_style = ctx
            .apis
            .get_window_long_ptr_w
            .map(|f| f(hwnd, GWL_EXSTYLE) as u32)
            .unwrap_or(0);
        let mut cloaked: u32 = 0;
        if let Some(dwm_attr) = ctx.apis.dwm_get_window_attribute {
            let _ = dwm_attr(
                hwnd,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut c_void,
                core::mem::size_of::<u32>() as u32,
            );
        }
        let mut rect = Rect::default();
        if (ctx.apis.get_client_rect)(hwnd, &mut rect) == 0 {
            return 1;
        }
        let cw = rect.right - rect.left;
        let ch = rect.bottom - rect.top;
        if !is_capturable_window_geom(cw, ch, ex_style, cloaked, iconic) {
            return 1;
        }

        let mut tbuf = [0u16; 256];
        let tlen = (ctx.apis.get_window_text_w)(hwnd, tbuf.as_mut_ptr(), tbuf.len() as i32);
        if tlen <= 0 {
            return 1;
        }
        let title = String::from_utf16_lossy(&tbuf[..tlen as usize]);
        let mut cbuf = [0u16; 128];
        let clen = (ctx.apis.get_class_name_w)(hwnd, cbuf.as_mut_ptr(), cbuf.len() as i32);
        let class_name = if clen > 0 {
            String::from_utf16_lossy(&cbuf[..clen as usize])
        } else {
            String::new()
        };

        if let Some((category, priority)) = classify_window(&title, &class_name) {
            ctx.out.push(WindowEntry {
                hwnd: hwnd as usize,
                title,
                class_name,
                category,
                priority,
            });
        }
        if ctx.out.len() >= 128 {
            return 0;
        }
        1
    }

    fn scan_windows_on_worker(apis: &CaptureApis, filter: &str) -> Vec<WindowEntry> {
        let mut ctx = EnumCtx {
            apis,
            self_pid: win32::current_process_id(),
            out: Vec::new(),
        };
        unsafe {
            (apis.enum_windows)(enum_cb, &mut ctx as *mut EnumCtx<'_> as isize);
        }
        rank_windows(ctx.out, filter)
    }

    /// Probes whether `hwnd` responds to messages within `RESPONSIVE_TIMEOUT_MS` (50 ms) so
    /// `PrintWindow` never hangs even the background worker thread on a stalled window.
    unsafe fn window_is_responsive(apis: &CaptureApis, hwnd: Hwnd) -> bool {
        let Some(smt) = apis.send_message_timeout_w else {
            return true;
        };
        let mut res = 0usize;
        smt(
            hwnd,
            WM_NULL,
            0,
            0,
            SMTO_ABORTIFHUNG,
            RESPONSIVE_TIMEOUT_MS,
            &mut res,
        ) != 0
    }

    static CACHED_GET_FG_WND: AtomicUsize = AtomicUsize::new(0);
    static CACHED_GET_WND_PID: AtomicUsize = AtomicUsize::new(0);

    /// Returns `true` when the current foreground window belongs to the GTA VI process.
    /// Function pointers are cached once in atomics (zero PEB/PE export walks per tick!).
    pub fn is_game_foreground() -> bool {
        unsafe {
            let mut fg_fn = CACHED_GET_FG_WND.load(Ordering::Relaxed);
            let mut pid_fn = CACHED_GET_WND_PID.load(Ordering::Relaxed);
            if fg_fn == 0 || pid_fn == 0 {
                let Some(u32_mod) = win32::find_module("user32.dll") else {
                    return true;
                };
                let Some(p_fg) = win32::find_export(u32_mod, "GetForegroundWindow") else {
                    return true;
                };
                let Some(p_pid) = win32::find_export(u32_mod, "GetWindowThreadProcessId") else {
                    return true;
                };
                fg_fn = p_fg as usize;
                pid_fn = p_pid as usize;
                CACHED_GET_FG_WND.store(fg_fn, Ordering::Relaxed);
                CACHED_GET_WND_PID.store(pid_fn, Ordering::Relaxed);
            }
            let get_fg: unsafe extern "system" fn() -> Hwnd = core::mem::transmute(fg_fn);
            let get_pid: unsafe extern "system" fn(Hwnd, *mut u32) -> u32 =
                core::mem::transmute(pid_fn);
            let fg = get_fg();
            if fg.is_null() {
                return false;
            }
            let mut pid = 0u32;
            get_pid(fg, &mut pid);
            pid != 0 && pid == win32::current_process_id()
        }
    }

    /// Packs a Win32 `POINT { x, y }` into the 64-bit register layout expected by x64 `WindowFromPoint`.
    #[inline]
    fn pack_point(pt: Point) -> u64 {
        (pt.x as u32 as u64) | ((pt.y as u32 as u64) << 32)
    }

    /// Returns `Some((screen_x, screen_y))` of `hwnd`'s client origin when `hwnd` is visibly
    /// unoccluded on the desktop (e.g. side-by-side or on a second monitor, even while GTA VI has
    /// foreground focus!). Works with Vulkan, D3D12, D3D11, OpenGL, and Mist RetroArch windows.
    unsafe fn visible_client_origin_on_desktop(
        apis: &CaptureApis,
        hwnd: Hwnd,
        cw: i32,
        ch: i32,
    ) -> Option<(i32, i32)> {
        let c2s = apis.client_to_screen?;
        let wfp = apis.window_from_point?;
        let mut origin = Point { x: 0, y: 0 };
        if c2s(hwnd, &mut origin) == 0 {
            return None;
        }
        let mut hits = 0u8;
        for (px, py) in desktop_probe_points(cw, ch) {
            let mut pt = Point { x: px, y: py };
            if c2s(hwnd, &mut pt) == 0 {
                continue;
            }
            let hit = wfp(pack_point(pt));
            if hit == hwnd
                || (!hit.is_null()
                    && apis
                        .get_ancestor
                        .is_some_and(|ga| ga(hit, GA_ROOT) == hwnd))
            {
                hits += 1;
            }
        }
        desktop_visibility_hits_enough(hits).then_some((origin.x, origin.y))
    }

    struct SharedState {
        apis: CaptureApis,
        stop: AtomicBool,
        paused: AtomicBool,
        scan_requested: AtomicBool,
        reset_surfaces: AtomicBool,
        target_hwnd: AtomicUsize,
        target_w: AtomicU32,
        target_h: AtomicU32,
        target_fps: AtomicU32,
        blit_params_packed: AtomicU32,
        target_alive: AtomicBool,
        seq: AtomicU64,
        black_held: AtomicU64,
        unresponsive_skips: AtomicU64,
        last_method: AtomicU32,
        perf_frames: AtomicU64,
        perf_cap_ms: AtomicU64,
        perf_conv_ms: AtomicU64,
        filter: Mutex<String>,
        frames: TripleBuf<CapturedFrame>,
        windows_out: TripleBuf<Vec<WindowEntry>>,
    }

    // SAFETY: `SharedState` fields are atomics, `Mutex<String>`, wait-free `TripleBuf`, or pure function pointers.
    unsafe impl Send for SharedState {}
    unsafe impl Sync for SharedState {}

    /// Background window scanner & frame capturer. All Win32 calls happen strictly off-thread.
    pub struct WindowCapturer {
        shared: Option<Arc<SharedState>>,
        thread: Handle,
        active_title: String,
        desired_blit_params: BlitParams,
    }

    // SAFETY: only accessed from the game thread via `&mut self`.
    unsafe impl Send for WindowCapturer {}

    impl WindowCapturer {
        pub fn new() -> Self {
            Self {
                shared: None,
                thread: core::ptr::null_mut(),
                active_title: String::new(),
                desired_blit_params: BlitParams {
                    src_bgra: true,
                    ..BlitParams::default()
                },
            }
        }

        /// Lazily spawns the persistent background OS worker thread (non-blocking).
        fn ensure_worker(&mut self) -> bool {
            if self.shared.is_some() {
                return true;
            }
            let Some(apis) = resolve_apis() else {
                return false;
            };
            let create_thread = apis.create_thread;
            let shared = Arc::new(SharedState {
                apis,
                stop: AtomicBool::new(false),
                paused: AtomicBool::new(true),
                scan_requested: AtomicBool::new(false),
                reset_surfaces: AtomicBool::new(false),
                target_hwnd: AtomicUsize::new(0),
                target_w: AtomicU32::new(960),
                target_h: AtomicU32::new(540),
                target_fps: AtomicU32::new(30),
                blit_params_packed: AtomicU32::new(self.desired_blit_params.pack()),
                target_alive: AtomicBool::new(false),
                seq: AtomicU64::new(0),
                black_held: AtomicU64::new(0),
                unresponsive_skips: AtomicU64::new(0),
                last_method: AtomicU32::new(0),
                perf_frames: AtomicU64::new(0),
                perf_cap_ms: AtomicU64::new(0),
                perf_conv_ms: AtomicU64::new(0),
                filter: Mutex::new(String::new()),
                frames: TripleBuf::new(),
                windows_out: TripleBuf::new(),
            });
            let worker_arg = Arc::into_raw(Arc::clone(&shared)) as *mut c_void;
            let h = unsafe {
                create_thread(
                    core::ptr::null_mut(),
                    0,
                    capture_thread_main,
                    worker_arg,
                    0,
                    core::ptr::null_mut(),
                )
            };
            if h.is_null() {
                unsafe {
                    drop(Arc::from_raw(worker_arg as *const SharedState));
                }
                return false;
            }
            self.shared = Some(shared);
            self.thread = h;
            true
        }

        /// Requests an asynchronous off-thread `EnumWindows` scan (0 µs on the game thread!).
        pub fn request_window_scan(&mut self, filter: &str) -> bool {
            if !self.ensure_worker() {
                return false;
            }
            if let Some(s) = self.shared.as_ref() {
                // `filter` is only locked briefly by worker when `scan_requested` flips; fast copy.
                let mut f = s.filter.lock();
                f.clear();
                f.push_str(filter);
                drop(f);
                s.scan_requested.store(true, Ordering::Release);
                true
            } else {
                false
            }
        }

        /// Wait-free poll for the latest async window scan result from the background worker.
        pub fn poll_windows(&mut self) -> Option<Vec<WindowEntry>> {
            let s = self.shared.as_ref()?;
            unsafe { s.windows_out.read_latest().cloned() }
        }

        pub fn start(
            &mut self,
            hwnd: usize,
            title: &str,
            width: u32,
            height: u32,
            fps: u32,
        ) -> bool {
            if !self.ensure_worker() {
                return false;
            }
            self.active_title = title.to_string();
            let fps = fps.clamp(5, 60);
            let width = width.clamp(160, 1280);
            let height = height.clamp(90, 720);
            if let Some(s) = self.shared.as_ref() {
                s.target_hwnd.store(hwnd, Ordering::Release);
                s.target_w.store(width, Ordering::Release);
                s.target_h.store(height, Ordering::Release);
                s.target_fps.store(fps, Ordering::Release);
                s.target_alive.store(true, Ordering::Release);
                s.paused.store(false, Ordering::Release);
                true
            } else {
                false
            }
        }

        /// Pauses capture without tearing down the worker thread (zero CPU/GDI while idle).
        pub fn set_paused(&mut self, paused: bool) {
            if let Some(s) = self.shared.as_ref() {
                s.paused.store(paused, Ordering::Release);
            }
        }

        /// Requests a clean GDI capture-surface rebuild on the background worker (used after
        /// Alt-Tab focus transitions or capture stalls so stale DWM/GDI surfaces recover).
        pub fn request_surface_reset(&mut self) {
            if let Some(s) = self.shared.as_ref() {
                s.reset_surfaces.store(true, Ordering::Release);
            }
        }

        pub fn update_params(&mut self, width: u32, height: u32, fps: u32) {
            if let Some(s) = self.shared.as_ref() {
                s.target_w.store(width.clamp(160, 1280), Ordering::Release);
                s.target_h.store(height.clamp(90, 720), Ordering::Release);
                s.target_fps.store(fps.clamp(5, 60), Ordering::Release);
            }
        }

        pub fn set_effective_fps(&mut self, fps: u32) {
            if let Some(s) = self.shared.as_ref() {
                s.target_fps.store(fps.clamp(5, 60), Ordering::Release);
            }
        }

        pub fn update_blit_params(&mut self, mut params: BlitParams) {
            params.src_bgra = true;
            self.desired_blit_params = params;
            if let Some(s) = self.shared.as_ref() {
                s.blit_params_packed.store(params.pack(), Ordering::Release);
            }
        }

        /// Stops capture & tears down the worker thread cleanly (bounded wait, Arc-safe).
        pub fn stop(&mut self) {
            let Some(s) = self.shared.take() else {
                return;
            };
            s.paused.store(true, Ordering::Release);
            s.target_hwnd.store(0, Ordering::Release);
            s.stop.store(true, Ordering::Release);
            if !self.thread.is_null() {
                unsafe {
                    (s.apis.wait_for_single_object)(self.thread, STOP_WAIT_MS);
                    (s.apis.close_handle)(self.thread);
                }
                self.thread = core::ptr::null_mut();
            }
            self.active_title.clear();
        }

        pub fn is_capturing(&self) -> bool {
            self.shared.as_ref().is_some_and(|s| {
                s.target_hwnd.load(Ordering::Acquire) != 0 && !s.paused.load(Ordering::Acquire)
            })
        }

        pub fn target_hwnd(&self) -> usize {
            self.shared
                .as_ref()
                .map(|s| s.target_hwnd.load(Ordering::Acquire))
                .unwrap_or(0)
        }

        pub fn target_title(&self) -> &str {
            &self.active_title
        }

        pub fn target_alive(&self) -> bool {
            self.shared
                .as_ref()
                .is_some_and(|s| s.target_alive.load(Ordering::Acquire))
        }

        pub fn stats(&self) -> CaptureStats {
            match self.shared.as_ref() {
                Some(s) => CaptureStats {
                    published_frames: s.seq.load(Ordering::Acquire),
                    black_held: s.black_held.load(Ordering::Acquire),
                    unresponsive_skips: s.unresponsive_skips.load(Ordering::Acquire),
                    method: CaptureMethod::from_u8(s.last_method.load(Ordering::Acquire) as u8),
                },
                None => CaptureStats::default(),
            }
        }

        /// Atomically reads and resets the capture performance counters for periodic throughput logs.
        pub fn take_perf_sample(&self) -> CapturePerfSample {
            match self.shared.as_ref() {
                Some(s) => CapturePerfSample {
                    frames: s.perf_frames.swap(0, Ordering::AcqRel),
                    cap_ms_sum: s.perf_cap_ms.swap(0, Ordering::AcqRel),
                    conv_ms_sum: s.perf_conv_ms.swap(0, Ordering::AcqRel),
                    method: CaptureMethod::from_u8(s.last_method.load(Ordering::Acquire) as u8),
                },
                None => CapturePerfSample::default(),
            }
        }

        /// Wait-free O(1) pointer swap: exchanges `out.rgba` with the newest pre-formatted RGBA8
        /// frame from the background worker if `seq > last_seq`. ZERO 2 MB memcpy on GTA VI's main
        /// thread!
        pub fn poll_frame(&mut self, last_seq: u64, out: &mut CapturedFrame) -> bool {
            let Some(s) = self.shared.as_ref() else {
                return false;
            };
            let seq = s.seq.load(Ordering::Acquire);
            if seq == 0 || seq == last_seq {
                return false;
            }
            let Some(src) = (unsafe { s.frames.read_latest_mut() }) else {
                return false;
            };
            if src.seq == 0 || src.seq == last_seq || src.rgba.is_empty() {
                return false;
            }
            out.width = src.width;
            out.height = src.height;
            out.seq = src.seq;
            out.params_packed = src.params_packed;
            core::mem::swap(&mut out.rgba, &mut src.rgba);
            true
        }
    }

    impl Drop for WindowCapturer {
        fn drop(&mut self) {
            self.stop();
        }
    }

    unsafe extern "system" fn capture_thread_main(param: *mut c_void) -> u32 {
        // Reclaim our Arc clone so `SharedState` stays valid until this thread exits cleanly.
        let s = Arc::from_raw(param as *const SharedState);
        let apis = &s.apis;

        let mut dst_dc: Hdc = core::ptr::null_mut();
        let mut dst_bmp: Hbitmap = core::ptr::null_mut();
        let mut dst_bits: *mut u8 = core::ptr::null_mut();
        let mut dst_w = 0u32;
        let mut dst_h = 0u32;

        let mut src_dc: Hdc = core::ptr::null_mut();
        let mut src_bmp: Hbitmap = core::ptr::null_mut();
        let mut src_w = 0i32;
        let mut src_h = 0i32;
        let mut last_hwnd: Hwnd = core::ptr::null_mut();
        let mut black_filter = BlackFrameFilter::default();
        let mut next_deadline_ms: u64 = 0;
        let mut last_responsive_ms: u64 = 0;
        let mut cached_responsive = true;
        let mut high_res_timer = false;

        let mut seq = 0u64;

        while !s.stop.load(Ordering::Acquire) {
            // 1. Handle any pending off-thread EnumWindows scan request first.
            if s.scan_requested.swap(false, Ordering::AcqRel) {
                let fl = s.filter.lock().clone();
                let found = scan_windows_on_worker(apis, &fl);
                s.windows_out.publish_with(|slot| *slot = found);
            }

            // 2. Stay completely idle when paused or when no target HWND is attached.
            if s.paused.load(Ordering::Acquire) {
                if high_res_timer {
                    if let Some(end_p) = apis.time_end_period {
                        end_p(1);
                    }
                    high_res_timer = false;
                }
                next_deadline_ms = 0;
                (apis.sleep)(40);
                continue;
            }
            let hwnd = s.target_hwnd.load(Ordering::Acquire) as Hwnd;
            if hwnd.is_null() {
                if high_res_timer {
                    if let Some(end_p) = apis.time_end_period {
                        end_p(1);
                    }
                    high_res_timer = false;
                }
                next_deadline_ms = 0;
                (apis.sleep)(40);
                continue;
            }

            if !high_res_timer {
                if let Some(begin_p) = apis.time_begin_period {
                    if begin_p(1) == 0 {
                        high_res_timer = true;
                    }
                }
            }

            let fps = s.target_fps.load(Ordering::Acquire).clamp(5, 60);
            let t0 = sys::now_ms();
            if next_deadline_ms == 0 {
                let budget = (1000 / fps).max(1) as u64;
                next_deadline_ms = t0.saturating_add(budget);
            }

            if (apis.is_window)(hwnd) == 0 {
                s.target_alive.store(false, Ordering::Release);
                next_deadline_ms = 0;
                (apis.sleep)(120);
                continue;
            }
            if (apis.is_iconic)(hwnd) != 0 {
                s.target_alive.store(true, Ordering::Release);
                next_deadline_ms = 0;
                (apis.sleep)(100);
                continue;
            }

            let mut rect = Rect::default();
            if (apis.get_client_rect)(hwnd, &mut rect) == 0 {
                s.target_alive.store(false, Ordering::Release);
                next_deadline_ms = 0;
                (apis.sleep)(100);
                continue;
            }
            let cw = (rect.right - rect.left).clamp(0, 4096);
            let ch = (rect.bottom - rect.top).clamp(0, 2160);
            if cw < 32 || ch < 32 {
                next_deadline_ms = 0;
                (apis.sleep)(80);
                continue;
            }
            s.target_alive.store(true, Ordering::Release);

            // Preserve source aspect ratio while bounding to the configured texture resolution.
            let max_w = s.target_w.load(Ordering::Acquire).clamp(160, 1280);
            let max_h = s.target_h.load(Ordering::Acquire).clamp(90, 720);
            let (cap_w, cap_h) = fit_capture_dims(cw as u32, ch as u32, max_w, max_h);

            // Lazily create/recreate GDI destination DIB section (fast COLORONCOLOR scaling!).
            if dst_dc.is_null() || dst_w != cap_w || dst_h != cap_h {
                if !dst_bmp.is_null() {
                    (apis.delete_object)(dst_bmp);
                    dst_bmp = core::ptr::null_mut();
                }
                if !dst_dc.is_null() {
                    (apis.delete_dc)(dst_dc);
                }
                let screen_dc = (apis.get_dc)(core::ptr::null_mut());
                dst_dc = (apis.create_compatible_dc)(screen_dc);
                if !screen_dc.is_null() {
                    (apis.release_dc)(core::ptr::null_mut(), screen_dc);
                }
                if !dst_dc.is_null() {
                    let mut bmi = BitmapInfo::default();
                    bmi.bmi_header.bi_size = core::mem::size_of::<BitmapInfoHeader>() as u32;
                    bmi.bmi_header.bi_width = cap_w as i32;
                    bmi.bmi_header.bi_height = -(cap_h as i32); // top-down BGRA32
                    bmi.bmi_header.bi_planes = 1;
                    bmi.bmi_header.bi_bit_count = 32;
                    bmi.bmi_header.bi_compression = BI_RGB;
                    let mut raw_bits: *mut c_void = core::ptr::null_mut();
                    dst_bmp = (apis.create_dib_section)(
                        dst_dc,
                        &bmi,
                        DIB_RGB_COLORS,
                        &mut raw_bits,
                        core::ptr::null_mut(),
                        0,
                    );
                    if !dst_bmp.is_null() && !raw_bits.is_null() {
                        (apis.select_object)(dst_dc, dst_bmp);
                        (apis.set_stretch_blt_mode)(dst_dc, COLORONCOLOR);
                        dst_bits = raw_bits as *mut u8;
                        dst_w = cap_w;
                        dst_h = cap_h;
                    }
                }
            }

            if dst_dc.is_null() || dst_bits.is_null() {
                next_deadline_ms = 0;
                (apis.sleep)(100);
                continue;
            }

            let hwnd_changed = hwnd != last_hwnd;
            let force_reset = s.reset_surfaces.swap(false, Ordering::AcqRel);
            if hwnd_changed {
                last_hwnd = hwnd;
                last_responsive_ms = 0;
                cached_responsive = true;
                black_filter.reset_for_new_target();
            }

            // Helper: blits directly from `from_dc` (`(sx, sy, cw, ch)`) straight into `dst_dc`
            // (`(0, 0, dst_w, dst_h)`) using fast `SRCCOPY` / `COLORONCOLOR` in ONE GDI call!
            let direct_blit = |apis: &CaptureApis,
                               from_dc: Hdc,
                               sx: i32,
                               sy: i32,
                               cw: i32,
                               ch: i32,
                               dst_dc: Hdc,
                               dst_w: u32,
                               dst_h: u32|
             -> bool {
                if cw as u32 == dst_w && ch as u32 == dst_h {
                    (apis.bit_blt)(
                        dst_dc,
                        0,
                        0,
                        dst_w as i32,
                        dst_h as i32,
                        from_dc,
                        sx,
                        sy,
                        SRCCOPY,
                    ) != 0
                } else {
                    (apis.stretch_blt)(
                        dst_dc,
                        0,
                        0,
                        dst_w as i32,
                        dst_h as i32,
                        from_dc,
                        sx,
                        sy,
                        cw,
                        ch,
                        SRCCOPY,
                    ) != 0
                }
            };

            let byte_len = (dst_w as usize) * (dst_h as usize) * 4;
            let mut captured = false;
            let mut frame_black = true;
            let mut used_method = CaptureMethod::None;

            // Tier 1 (FASTEST — ~1-3 ms -> true 60 FPS!): Direct Desktop Screen-Rect BitBlt when
            // the target window is visibly unoccluded (2nd monitor or side-by-side). Blits straight
            // from `screen_dc` into `dst_dc` in a SINGLE call with ZERO PrintWindow DWM recomposition!
            if let Some((sx, sy)) = visible_client_origin_on_desktop(apis, hwnd, cw, ch) {
                let screen_dc = (apis.get_dc)(core::ptr::null_mut());
                if !screen_dc.is_null() {
                    if direct_blit(apis, screen_dc, sx, sy, cw, ch, dst_dc, dst_w, dst_h) {
                        let slice = core::slice::from_raw_parts(dst_bits, byte_len);
                        frame_black = is_frame_all_black(slice, dst_w, dst_h);
                        captured = true;
                        used_method = CaptureMethod::DesktopBitBlt;
                    }
                    (apis.release_dc)(core::ptr::null_mut(), screen_dc);
                }
            }

            // Only create/use `src_dc` when PrintWindow fallback is needed and client size != dst size.
            if !captured || frame_black {
                // Probe responsiveness at most once every 1.5 s (NOT every frame — avoids ~16 ms
                // message-pump round-trip stalls against RetroArch!).
                if last_responsive_ms == 0
                    || t0.saturating_sub(last_responsive_ms) >= RESPONSIVE_PROBE_INTERVAL_MS
                {
                    cached_responsive = window_is_responsive(apis, hwnd);
                    last_responsive_ms = t0;
                    if !cached_responsive {
                        s.unresponsive_skips.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let responsive = cached_responsive;
                let exact_size = cw as u32 == dst_w && ch as u32 == dst_h;
                if !exact_size
                    && (src_dc.is_null()
                        || src_w != cw
                        || src_h != ch
                        || hwnd_changed
                        || force_reset)
                {
                    if !src_bmp.is_null() {
                        (apis.delete_object)(src_bmp);
                        src_bmp = core::ptr::null_mut();
                    }
                    if !src_dc.is_null() {
                        (apis.delete_dc)(src_dc);
                        src_dc = core::ptr::null_mut();
                    }
                    src_w = 0;
                    src_h = 0;
                    let screen_dc = (apis.get_dc)(core::ptr::null_mut());
                    if !screen_dc.is_null() {
                        src_dc = (apis.create_compatible_dc)(screen_dc);
                        if !src_dc.is_null() {
                            src_bmp = (apis.create_compatible_bitmap)(screen_dc, cw, ch);
                            if !src_bmp.is_null() {
                                (apis.select_object)(src_dc, src_bmp);
                                src_w = cw;
                                src_h = ch;
                            }
                        }
                        (apis.release_dc)(core::ptr::null_mut(), screen_dc);
                    }
                }

                let pw_dc = if exact_size { dst_dc } else { src_dc };
                let pw_ready = exact_size || (!src_dc.is_null() && !src_bmp.is_null());

                // Tier 2: PrintWindow(PW_CLIENTONLY | PW_RENDERFULLCONTENT) — works even when
                // RetroArch is completely behind GTA VI on a single monitor!
                if responsive && pw_ready && (apis.print_window)(hwnd, pw_dc, PW_CLIENT_FULL) != 0 {
                    if !exact_size {
                        let _ = direct_blit(apis, src_dc, 0, 0, cw, ch, dst_dc, dst_w, dst_h);
                    }
                    let slice = core::slice::from_raw_parts(dst_bits, byte_len);
                    frame_black = is_frame_all_black(slice, dst_w, dst_h);
                    captured = true;
                    used_method = CaptureMethod::PrintWindowClientFull;
                }
                // Tier 3: PrintWindow(PW_RENDERFULLCONTENT)
                if (!captured || frame_black)
                    && responsive
                    && pw_ready
                    && (apis.print_window)(hwnd, pw_dc, PW_RENDERFULLCONTENT) != 0
                {
                    if !exact_size {
                        let _ = direct_blit(apis, src_dc, 0, 0, cw, ch, dst_dc, dst_w, dst_h);
                    }
                    let slice = core::slice::from_raw_parts(dst_bits, byte_len);
                    frame_black = is_frame_all_black(slice, dst_w, dst_h);
                    captured = true;
                    used_method = CaptureMethod::PrintWindowFull;
                }
                // Tier 4: PrintWindow(0)
                if (!captured || frame_black)
                    && responsive
                    && pw_ready
                    && (apis.print_window)(hwnd, pw_dc, 0) != 0
                {
                    if !exact_size {
                        let _ = direct_blit(apis, src_dc, 0, 0, cw, ch, dst_dc, dst_w, dst_h);
                    }
                    let slice = core::slice::from_raw_parts(dst_bits, byte_len);
                    frame_black = is_frame_all_black(slice, dst_w, dst_h);
                    captured = true;
                    used_method = CaptureMethod::PrintWindowBasic;
                }
                // Tier 5: Direct window DC BitBlt when target is foreground.
                if !captured || frame_black {
                    let is_target_fg = apis
                        .get_foreground_window
                        .is_some_and(|f| f() == hwnd);
                    if is_target_fg {
                        let wnd_dc = (apis.get_dc)(hwnd);
                        if !wnd_dc.is_null() {
                            if direct_blit(apis, wnd_dc, 0, 0, cw, ch, dst_dc, dst_w, dst_h) {
                                let slice = core::slice::from_raw_parts(dst_bits, byte_len);
                                frame_black = is_frame_all_black(slice, dst_w, dst_h);
                                captured = true;
                                used_method = CaptureMethod::WindowBitBlt;
                            }
                            (apis.release_dc)(hwnd, wnd_dc);
                        }
                    }
                }
            }

            let t_cap_done = sys::now_ms();
            if captured {
                match black_filter.evaluate(frame_black) {
                    BlackFrameDecision::Publish => {
                        s.last_method.store(used_method as u32, Ordering::Release);
                        let packed = s.blit_params_packed.load(Ordering::Acquire);
                        let params = BlitParams::unpack(packed);
                        let raw_bgra = core::slice::from_raw_parts(dst_bits, byte_len);
                        seq = seq.wrapping_add(1).max(1);
                        s.frames.publish_with(|slot| {
                            // Perform ALL resize, aspect Fit/Fill/Stretch, brightness LUT, CRT
                            // scanlines, and fast u32 BGRA->RGBA conversion right here off-thread!
                            if prepare_captured_rgba(
                                raw_bgra,
                                dst_w,
                                dst_h,
                                max_w,
                                max_h,
                                params,
                                &mut slot.rgba,
                            ) {
                                slot.width = max_w;
                                slot.height = max_h;
                                slot.params_packed = packed;
                                slot.seq = seq;
                            }
                        });
                        s.seq.store(seq, Ordering::Release);
                        let t_conv_done = sys::now_ms();
                        s.perf_frames.fetch_add(1, Ordering::Relaxed);
                        s.perf_cap_ms
                            .fetch_add(t_cap_done.saturating_sub(t0), Ordering::Relaxed);
                        s.perf_conv_ms
                            .fetch_add(t_conv_done.saturating_sub(t_cap_done), Ordering::Relaxed);
                    }
                    BlackFrameDecision::HoldLastGood => {
                        s.black_held.fetch_add(1, Ordering::Relaxed);
                    }
                    BlackFrameDecision::ResetSurfaceAndHold => {
                        s.black_held.fetch_add(1, Ordering::Relaxed);
                        s.reset_surfaces.store(true, Ordering::Release);
                    }
                }
            }

            // Strict deadline pacing: ZERO sleep if capture took >= frame budget (no sleep-stacking!).
            let now_end = sys::now_ms();
            let (sleep_ms, next_dl) = compute_deadline_sleep_ms(now_end, next_deadline_ms, fps);
            next_deadline_ms = next_dl;
            if sleep_ms > 0 {
                (apis.sleep)(sleep_ms);
            }
        }

        if high_res_timer {
            if let Some(end_p) = apis.time_end_period {
                end_p(1);
            }
        }

        if !src_bmp.is_null() {
            (apis.delete_object)(src_bmp);
        }
        if !src_dc.is_null() {
            (apis.delete_dc)(src_dc);
        }
        if !dst_bmp.is_null() {
            (apis.delete_object)(dst_bmp);
        }
        if !dst_dc.is_null() {
            (apis.delete_dc)(dst_dc);
        }
        0
    }
}

#[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
mod win_impl {
    use super::*;
    use alloc::string::ToString;

    pub struct WindowCapturer {
        active_title: String,
    }

    impl WindowCapturer {
        pub fn new() -> Self {
            Self {
                active_title: String::new(),
            }
        }

        pub fn request_window_scan(&mut self, _filter: &str) -> bool {
            false
        }

        pub fn poll_windows(&mut self) -> Option<Vec<WindowEntry>> {
            None
        }

        pub fn start(&mut self, _hwnd: usize, title: &str, _w: u32, _h: u32, _fps: u32) -> bool {
            self.active_title = title.to_string();
            false
        }

        pub fn set_paused(&mut self, _paused: bool) {}
        pub fn request_surface_reset(&mut self) {}
        pub fn update_params(&mut self, _w: u32, _h: u32, _fps: u32) {}
        pub fn set_effective_fps(&mut self, _fps: u32) {}
        pub fn update_blit_params(&mut self, _params: BlitParams) {}
        pub fn stop(&mut self) {
            self.active_title.clear();
        }
        pub fn is_capturing(&self) -> bool {
            false
        }
        pub fn target_hwnd(&self) -> usize {
            0
        }
        pub fn target_title(&self) -> &str {
            &self.active_title
        }
        pub fn target_alive(&self) -> bool {
            false
        }
        pub fn stats(&self) -> CaptureStats {
            CaptureStats::default()
        }
        pub fn take_perf_sample(&self) -> CapturePerfSample {
            CapturePerfSample::default()
        }
        pub fn poll_frame(&mut self, _last_seq: u64, _out: &mut CapturedFrame) -> bool {
            false
        }
    }
    pub fn is_game_foreground() -> bool {
        true
    }
}

pub use win_impl::{is_game_foreground, WindowCapturer};

/// Computes scaled capture dimensions preserving aspect ratio within `(max_w, max_h)`.
pub fn fit_capture_dims(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || max_w == 0 || max_h == 0 {
        return (max_w.max(2), max_h.max(2));
    }
    if src_w <= max_w && src_h <= max_h {
        return (src_w.max(2), src_h.max(2));
    }
    let scale_w = max_w as f32 / src_w as f32;
    let scale_h = max_h as f32 / src_h as f32;
    let scale = if scale_w < scale_h { scale_w } else { scale_h };
    let w = ((src_w as f32 * scale) as u32).clamp(2, max_w);
    let h = ((src_h as f32 * scale) as u32).clamp(2, max_h);
    (w, h)
}
