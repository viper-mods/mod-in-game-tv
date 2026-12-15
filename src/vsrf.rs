//! Independent VIper Surface Protocol v1 (`VSRF`) consumer for `<game>\tv_surface.shm`.
//!
//! Uses a dedicated region file (`tv_surface.shm`) — completely separate from `phone_surface.shm`
//! and `surfaces/active_phone.toml` — so any external video player, FFmpeg/mpv bridge, or
//! `viper-cef-host` instance can stream web pages (YouTube, Twitch, Plex, Jellyfin) or local
//! videos onto the in-world TV without ever colliding with `viper-phone-os`.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// `"VSRF"` in little-endian (`surface/PROTOCOL.md`).
pub const VSRF_MAGIC: u32 = 0x4652_5356;
pub const VSRF_VERSION: u32 = 1;
pub const HEADER_SIZE: usize = 4096;

// Byte offsets from `surface/PROTOCOL.md`.
const OFF_MAGIC: usize = 0;
const OFF_VERSION: usize = 4;
const OFF_REGION_SIZE: usize = 8;
const OFF_MAX_WIDTH: usize = 16;
const OFF_MAX_HEIGHT: usize = 20;
const OFF_BUFFERS_OFFSET: usize = 24;
const OFF_SLOTS: usize = 32;
const SLOT_STRIDE: usize = 32;
const OFF_MIDDLE: usize = 128;
const OFF_CONSUMER_FRONT: usize = 136;
const OFF_PRODUCER_STATE: usize = 140;
const OFF_CONSUMER_HB: usize = 160;
const OFF_REQ_WIDTH: usize = 168;
const OFF_REQ_HEIGHT: usize = 172;
const OFF_VISIBLE: usize = 176;
const OFF_FOCUSED: usize = 180;
const OFF_PUBLISH_SEQ: usize = 184;

/// Parsed immutable fields from a `VSRF` v1 header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VsrfHeader {
    pub version: u32,
    pub region_size: u64,
    pub max_width: u32,
    pub max_height: u32,
    pub buffers_offset: u64,
    pub slot_bytes: usize,
}

/// Validates and parses a `VSRF` v1 header from raw bytes.
pub fn parse_vsrf_header(bytes: &[u8]) -> Option<VsrfHeader> {
    if bytes.len() < HEADER_SIZE {
        return None;
    }
    let magic = u32::from_le_bytes(bytes[OFF_MAGIC..OFF_MAGIC + 4].try_into().ok()?);
    let version = u32::from_le_bytes(bytes[OFF_VERSION..OFF_VERSION + 4].try_into().ok()?);
    if magic != VSRF_MAGIC || version != VSRF_VERSION {
        return None;
    }
    let region_size = u64::from_le_bytes(bytes[OFF_REGION_SIZE..OFF_REGION_SIZE + 8].try_into().ok()?);
    let max_width = u32::from_le_bytes(bytes[OFF_MAX_WIDTH..OFF_MAX_WIDTH + 4].try_into().ok()?);
    let max_height = u32::from_le_bytes(bytes[OFF_MAX_HEIGHT..OFF_MAX_HEIGHT + 4].try_into().ok()?);
    let buffers_offset =
        u64::from_le_bytes(bytes[OFF_BUFFERS_OFFSET..OFF_BUFFERS_OFFSET + 8].try_into().ok()?);
    if max_width == 0 || max_height == 0 || max_width > 4096 || max_height > 4096 {
        return None;
    }
    let raw_slot = (max_width as usize)
        .checked_mul(max_height as usize)?
        .checked_mul(4)?;
    let slot_bytes = (raw_slot + 4095) & !4095;
    let min_end = (buffers_offset as usize).checked_add(slot_bytes.checked_mul(3)?)?;
    if (region_size as usize) < min_end {
        return None;
    }
    Some(VsrfHeader {
        version,
        region_size,
        max_width,
        max_height,
        buffers_offset,
        slot_bytes,
    })
}

/// Frame snapshot read from a `VSRF` region (BGRA8 top-down).
#[derive(Clone, Debug, Default)]
pub struct VsrfFrame {
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub producer_running: bool,
    pub bgra: Vec<u8>,
}

/// Pure lock-free triple-buffer consumer poll operating on a mapped `VSRF` byte region.
///
/// # Safety
/// `base` must point to a valid mapped `VSRF` v1 region of at least `hdr.region_size` bytes.
pub unsafe fn poll_vsrf_region(
    base: *mut u8,
    hdr: &VsrfHeader,
    now_ms: u64,
    req_w: u32,
    req_h: u32,
    visible: bool,
    focused: bool,
    last_seq: u64,
    out: &mut VsrfFrame,
) -> bool {
    let hb = &*(base.add(OFF_CONSUMER_HB) as *const AtomicU64);
    hb.store(now_ms, Ordering::Relaxed);
    let rw = &*(base.add(OFF_REQ_WIDTH) as *const AtomicU32);
    let rh = &*(base.add(OFF_REQ_HEIGHT) as *const AtomicU32);
    rw.store(req_w, Ordering::Relaxed);
    rh.store(req_h, Ordering::Relaxed);
    let vis = &*(base.add(OFF_VISIBLE) as *const AtomicU32);
    let foc = &*(base.add(OFF_FOCUSED) as *const AtomicU32);
    vis.store(u32::from(visible), Ordering::Relaxed);
    foc.store(u32::from(focused), Ordering::Relaxed);

    let pstate = (&*(base.add(OFF_PRODUCER_STATE) as *const AtomicU32)).load(Ordering::Acquire);
    out.producer_running = pstate == 1;

    let middle = &*(base.add(OFF_MIDDLE) as *const AtomicU32);
    let front_cell = &*(base.add(OFF_CONSUMER_FRONT) as *const AtomicU32);
    let mut front = front_cell.load(Ordering::Relaxed) & 3;
    if front >= 3 {
        front = 0;
    }

    let mid = middle.load(Ordering::Acquire);
    if (mid & 4) != 0 {
        let prev = middle.swap(front, Ordering::AcqRel);
        let next_front = prev & 3;
        if next_front < 3 {
            front = next_front;
            front_cell.store(front, Ordering::Relaxed);
        }
    }

    let slot_off = OFF_SLOTS + (front as usize) * SLOT_STRIDE;
    let sw = (&*(base.add(slot_off) as *const AtomicU32)).load(Ordering::Acquire);
    let sh = (&*(base.add(slot_off + 4) as *const AtomicU32)).load(Ordering::Acquire);
    let slot_seq = (&*(base.add(slot_off + 24) as *const AtomicU64)).load(Ordering::Acquire);
    let pub_seq = (&*(base.add(OFF_PUBLISH_SEQ) as *const AtomicU64)).load(Ordering::Acquire);
    let effective_seq = slot_seq.max(pub_seq);

    if effective_seq == 0 || effective_seq == last_seq {
        return false;
    }
    let w = sw.clamp(1, hdr.max_width);
    let h = sh.clamp(1, hdr.max_height);
    let buf_off = (hdr.buffers_offset as usize) + (front as usize) * hdr.slot_bytes;
    let src_stride = (hdr.max_width as usize) * 4;
    let row_bytes = (w as usize) * 4;
    let need = row_bytes * (h as usize);
    if out.bgra.len() != need {
        out.bgra.resize(need, 0);
    }
    let src_base = base.add(buf_off);
    for y in 0..h as usize {
        core::ptr::copy_nonoverlapping(
            src_base.add(y * src_stride),
            out.bgra.as_mut_ptr().add(y * row_bytes),
            row_bytes,
        );
    }
    out.width = w;
    out.height = h;
    out.seq = effective_seq;
    true
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
mod win_impl {
    use super::*;
    use alloc::format;
    use alloc::string::String;
    use core::ffi::c_void;
    use viper_rt::sys::{self, WidePath};
    use viper_rt::win32;

    type Handle = *mut c_void;
    const INVALID_HANDLE: isize = -1;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_RW: u32 = 0x0000_0007;
    const OPEN_EXISTING: u32 = 3;
    const PAGE_READWRITE: u32 = 0x04;
    const FILE_MAP_ALL_ACCESS: u32 = 0x000F_001F;

    struct ShmApis {
        create_file_w: unsafe extern "system" fn(
            *const u16,
            u32,
            u32,
            *mut c_void,
            u32,
            u32,
            Handle,
        ) -> Handle,
        create_file_mapping_w:
            unsafe extern "system" fn(Handle, *mut c_void, u32, u32, u32, *const u16) -> Handle,
        map_view_of_file: unsafe extern "system" fn(Handle, u32, u32, u32, usize) -> *mut c_void,
        unmap_view_of_file: unsafe extern "system" fn(*const c_void) -> i32,
        close_handle: unsafe extern "system" fn(Handle) -> i32,
    }

    unsafe fn resolve_fn<T: Copy>(base: *const u8, name: &str) -> Option<T> {
        let p = win32::find_export(base, name)?;
        Some(core::mem::transmute_copy::<*const c_void, T>(&p))
    }

    fn resolve_apis() -> Option<ShmApis> {
        unsafe {
            let k32 = win32::find_module("kernel32.dll")?;
            Some(ShmApis {
                create_file_w: resolve_fn(k32, "CreateFileW")?,
                create_file_mapping_w: resolve_fn(k32, "CreateFileMappingW")?,
                map_view_of_file: resolve_fn(k32, "MapViewOfFile")?,
                unmap_view_of_file: resolve_fn(k32, "UnmapViewOfFile")?,
                close_handle: resolve_fn(k32, "CloseHandle")?,
            })
        }
    }

    pub struct VsrfConsumer {
        apis: Option<ShmApis>,
        file: Handle,
        mapping: Handle,
        view: *mut u8,
        header: Option<VsrfHeader>,
        last_probe_ms: u64,
    }

    impl VsrfConsumer {
        pub fn new() -> Self {
            Self {
                apis: None,
                file: core::ptr::null_mut(),
                mapping: core::ptr::null_mut(),
                view: core::ptr::null_mut(),
                header: None,
                last_probe_ms: 0,
            }
        }

        pub fn is_connected(&self) -> bool {
            !self.view.is_null() && self.header.is_some()
        }

        pub fn disconnect(&mut self) {
            if let Some(apis) = self.apis.as_ref() {
                unsafe {
                    if !self.view.is_null() {
                        (apis.unmap_view_of_file)(self.view as *const c_void);
                    }
                    if !self.mapping.is_null() {
                        (apis.close_handle)(self.mapping);
                    }
                    if !self.file.is_null() {
                        (apis.close_handle)(self.file);
                    }
                }
            }
            self.view = core::ptr::null_mut();
            self.mapping = core::ptr::null_mut();
            self.file = core::ptr::null_mut();
            self.header = None;
        }

        fn try_connect(&mut self, now_ms: u64) -> bool {
            if now_ms.saturating_sub(self.last_probe_ms) < 1000 {
                return false;
            }
            self.last_probe_ms = now_ms;
            if self.apis.is_none() {
                self.apis = resolve_apis();
            }
            let Some(apis) = self.apis.as_ref() else {
                return false;
            };
            let dir = sys::exe_dir();
            if dir.is_empty() {
                return false;
            }
            let base = String::from_utf16_lossy(&dir);
            let trimmed = base.trim_end_matches(|c| c == '\\' || c == '/' || c == '\0');
            let path = WidePath::join(&[], &format!("{trimmed}\\tv_surface.shm"));
            let Some((file_size, _)) = sys::file_stamp(&path) else {
                return false;
            };
            if file_size < HEADER_SIZE as u64 {
                return false;
            }
            unsafe {
                let file = (apis.create_file_w)(
                    path.units().as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_RW,
                    core::ptr::null_mut(),
                    OPEN_EXISTING,
                    0,
                    core::ptr::null_mut(),
                );
                if file.is_null() || file as isize == INVALID_HANDLE {
                    return false;
                }
                let mapping = (apis.create_file_mapping_w)(
                    file,
                    core::ptr::null_mut(),
                    PAGE_READWRITE,
                    0,
                    0,
                    core::ptr::null(),
                );
                if mapping.is_null() {
                    (apis.close_handle)(file);
                    return false;
                }
                let view = (apis.map_view_of_file)(mapping, FILE_MAP_ALL_ACCESS, 0, 0, 0) as *mut u8;
                if view.is_null() {
                    (apis.close_handle)(mapping);
                    (apis.close_handle)(file);
                    return false;
                }
                let hdr_slice = core::slice::from_raw_parts(view, HEADER_SIZE);
                let Some(hdr) = parse_vsrf_header(hdr_slice) else {
                    (apis.unmap_view_of_file)(view as *const c_void);
                    (apis.close_handle)(mapping);
                    (apis.close_handle)(file);
                    return false;
                };
                if file_size < hdr.region_size {
                    (apis.unmap_view_of_file)(view as *const c_void);
                    (apis.close_handle)(mapping);
                    (apis.close_handle)(file);
                    return false;
                }
                self.file = file;
                self.mapping = mapping;
                self.view = view;
                self.header = Some(hdr);
                true
            }
        }

        pub fn poll(
            &mut self,
            now_ms: u64,
            req_w: u32,
            req_h: u32,
            visible: bool,
            focused: bool,
            last_seq: u64,
            out: &mut VsrfFrame,
        ) -> bool {
            if !self.is_connected() && !self.try_connect(now_ms) {
                return false;
            }
            let Some(hdr) = self.header else {
                return false;
            };
            unsafe {
                poll_vsrf_region(
                    self.view,
                    &hdr,
                    now_ms,
                    req_w,
                    req_h,
                    visible,
                    focused,
                    last_seq,
                    out,
                )
            }
        }
    }

    impl Drop for VsrfConsumer {
        fn drop(&mut self) {
            self.disconnect();
        }
    }
}

#[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
mod win_impl {
    use super::*;

    pub struct VsrfConsumer;

    impl VsrfConsumer {
        pub fn new() -> Self {
            Self
        }
        pub fn is_connected(&self) -> bool {
            false
        }
        pub fn disconnect(&mut self) {}
        pub fn poll(
            &mut self,
            _now_ms: u64,
            _req_w: u32,
            _req_h: u32,
            _visible: bool,
            _focused: bool,
            _last_seq: u64,
            _out: &mut VsrfFrame,
        ) -> bool {
            false
        }
    }
}

pub use win_impl::VsrfConsumer;
