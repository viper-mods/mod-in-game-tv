//! In-world TV prop discovery, aim-aligned & geometric scoring, selective per-shader binding,
//! safehouse TV teleports, and clean vanilla restoration.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use viper::native_mesh::{
    instance_get_texture_view, plausible, shader_set_texture_by_slot, shader_var_slot,
};
use viper::native_vehicle::{is_readable, looks_like_drawable, read_geom, shader_group_shaders};
use viper::Vec3;
use viper_rt::engine::{self, Pool};
use viper_rt::layout::game::{self as g, native_mesh as nm};

/// Sampler hashes commonly used by RAGE9 prop & screen shaders.
const TV_SAMPLER_HASHES: &[u32] = &[
    nm::HASH_DIFFUSE_TEX, // DiffuseTex (0xC8E8C282)
    0x0DF4_7048,          // DiffuseTex2
    0x0149_D3C3,          // Alternate diffuse sampler
    0x8E0D_63EE,          // EmissiveTex
    0x7ED3_18C5,          // ScreenTex
    0xB672_60E6,          // VideoTex
    0x4546_57CF,          // TvTex
];

/// Verified Leonida safehouse / motel interiors with TVs.
pub struct SafehouseSpot {
    pub id: &'static str,
    pub name: &'static str,
    pub pos: Vec3,
}

pub const SAFEHOUSE_SPOTS: &[SafehouseSpot] = &[
    SafehouseSpot {
        id: "jason_house",
        name: "Jason's House TV",
        pos: Vec3::new(-2351.63, -5522.83, 8.42),
    },
    SafehouseSpot {
        id: "ch4_hotel_suite_701",
        name: "Ch.4 Hotel - Suite 701",
        pos: Vec3::new(2001.47, 1588.82, 25.72),
    },
    SafehouseSpot {
        id: "watson_bay",
        name: "Watson Bay Safehouse",
        pos: Vec3::new(-2202.06, -5238.58, 3.50),
    },
    SafehouseSpot {
        id: "raul_houseboat",
        name: "Raul's Houseboat",
        pos: Vec3::new(-785.47, -1984.69, 1.31),
    },
    SafehouseSpot {
        id: "big_day_motel",
        name: "Big Day Motel",
        pos: Vec3::new(-2787.20, 4519.99, 24.24),
    },
    SafehouseSpot {
        id: "sunrise_motel",
        name: "Sunrise Motel",
        pos: Vec3::new(-947.42, -930.32, 3.20),
    },
];

/// Discovered candidate in-world TV / monitor / screen prop.
#[derive(Clone, Debug)]
pub struct TvCandidate {
    pub entity_ptr: usize,
    pub is_building: bool,
    pub model_hash: u64,
    pub pos: Vec3,
    pub distance: f32,
    pub drawable: usize,
    pub shader_group: usize,
    pub shader_count: usize,
    /// Sorted bounding extents `(thin, height, width)` in metres.
    pub extents: [f32; 3],
    pub score: f32,
}

impl TvCandidate {
    pub fn short_label(&self) -> String {
        let kind = if self.is_building { "Wall" } else { "Prop" };
        format!(
            "{kind} #{:04x} ({:.1}m, {:.2}x{:.2}m, {} sh)",
            self.model_hash & 0xFFFF,
            self.distance,
            self.extents[2],
            self.extents[1],
            self.shader_count
        )
    }
}

/// Which shaders on the locked TV prop receive the live video feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderTarget {
    All,
    Single(usize),
}

impl ShaderTarget {
    pub fn label(self, count: usize) -> String {
        match self {
            Self::All => format!("All Shaders ({count})"),
            Self::Single(i) => format!("Shader #{i} of {count}"),
        }
    }

    pub fn next(self, count: usize) -> Self {
        if count <= 1 {
            return Self::All;
        }
        match self {
            Self::All => Self::Single(0),
            Self::Single(i) if i + 1 < count => Self::Single(i + 1),
            Self::Single(_) => Self::All,
        }
    }

    pub fn to_store_i32(self) -> i32 {
        match self {
            Self::All => -1,
            Self::Single(i) => i as i32,
        }
    }

    pub fn from_store_i32(v: i32) -> Self {
        if v < 0 {
            Self::All
        } else {
            Self::Single(v as usize)
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SavedSlot {
    shader: usize,
    slot: u16,
    prev_view: usize,
    bound_view: usize,
}

/// Active shader texture binding on one in-world TV prop, with full clean restoration.
pub struct ActiveTvBinding {
    pub candidate: TvCandidate,
    pub target: ShaderTarget,
    saved: Vec<SavedSlot>,
    last_view: usize,
}

impl ActiveTvBinding {
    /// Binds `sga_image` (using its `SgaTextureView*` at `+0x28`) onto the target TV's shader(s),
    /// recording original views so [`restore`](Self::restore) always returns the vanilla TV.
    pub fn bind(cand: TvCandidate, target: ShaderTarget, sga_image: usize) -> Option<Self> {
        let view = image_view(sga_image)?;
        let shaders = shader_group_shaders(cand.shader_group);
        if shaders.is_empty() {
            return None;
        }
        let mut saved = Vec::new();
        for (si, &sh) in shaders.iter().enumerate() {
            if let ShaderTarget::Single(want) = target {
                if si != want {
                    continue;
                }
            }
            if !plausible(sh) || !is_readable(sh, 0x40) {
                continue;
            }
            let data = unsafe { rd::<usize>(sh + nm::SHADER_DATA) }.unwrap_or(0);
            if !plausible(data) || !is_readable(data, 0x20) {
                continue;
            }
            for &vh in TV_SAMPLER_HASHES {
                let Some(slot) = shader_var_slot(sh, vh, 0) else {
                    continue;
                };
                if saved.iter().any(|s: &SavedSlot| s.shader == sh && s.slot == slot) {
                    continue;
                }
                let prev_view = instance_get_texture_view(data, slot);
                shader_set_texture_by_slot(sh, slot, 0, view, 0);
                saved.push(SavedSlot {
                    shader: sh,
                    slot,
                    prev_view,
                    bound_view: view,
                });
            }
        }
        if saved.is_empty() {
            return None;
        }
        Some(Self {
            candidate: cand,
            target,
            saved,
            last_view: view,
        })
    }

    pub fn bound_slot_count(&self) -> usize {
        self.saved.len()
    }

    /// Updates all bound slots to point at the newly flipped front `sga_image`'s view.
    /// Returns `false` if the prop streamed out or is no longer alive.
    pub fn update_image(&mut self, sga_image: usize) -> bool {
        let Some(view) = image_view(sga_image) else {
            return false;
        };
        if view == self.last_view {
            return self.still_alive();
        }
        if !self.still_alive() {
            return false;
        }
        for s in &mut self.saved {
            if !plausible(s.shader) || !is_readable(s.shader, 0x40) {
                return false;
            }
            shader_set_texture_by_slot(s.shader, s.slot, 0, view, 0);
            s.bound_view = view;
        }
        self.last_view = view;
        true
    }

    pub fn still_alive(&self) -> bool {
        let sg = self.candidate.shader_group;
        if !plausible(sg) || !is_readable(sg, 0x20) {
            return false;
        }
        self.saved.iter().all(|s| {
            plausible(s.shader)
                && is_readable(s.shader, 0x40)
                && unsafe { rd::<usize>(s.shader + nm::SHADER_DATA) }
                    .is_some_and(|d| plausible(d) && is_readable(d, 0x20))
        })
    }

    /// Restores every patched shader slot back to its original vanilla `SgaTextureView*`.
    pub fn restore(&mut self) {
        for s in self.saved.drain(..) {
            if !plausible(s.shader) || !is_readable(s.shader, 0x40) {
                continue;
            }
            let Some(data) = (unsafe { rd::<usize>(s.shader + nm::SHADER_DATA) }) else {
                continue;
            };
            if !plausible(data) || !is_readable(data, 0x20) {
                continue;
            }
            let cur = instance_get_texture_view(data, s.slot);
            if cur == s.bound_view {
                shader_set_texture_by_slot(s.shader, s.slot, 0, s.prev_view, 0);
            }
        }
        self.last_view = 0;
    }
}

impl Drop for ActiveTvBinding {
    fn drop(&mut self) {
        self.restore();
    }
}

#[inline]
unsafe fn rd<T: Copy>(a: usize) -> Option<T> {
    if is_readable(a, core::mem::size_of::<T>()) {
        Some(core::ptr::read_unaligned(a as *const T))
    } else {
        None
    }
}

fn image_view(sga_image: usize) -> Option<usize> {
    if !plausible(sga_image) || !is_readable(sga_image, 0x30) {
        return None;
    }
    let v = unsafe { rd::<usize>(sga_image + 0x28)? };
    plausible(v).then_some(v)
}

fn entity_drawable(ent_ptr: usize) -> Option<usize> {
    let dh = unsafe { rd::<usize>(ent_ptr + g::ENTITY_DRAWABLE)? };
    if looks_like_drawable(dh) {
        return Some(dh);
    }
    if plausible(dh) {
        if let Some(d8) = unsafe { rd::<usize>(dh + nm::DH_DRAWABLE) } {
            if looks_like_drawable(d8) {
                return Some(d8);
            }
        }
        for off in (0..0x80).step_by(8) {
            if let Some(p) = unsafe { rd::<usize>(dh + off) } {
                if looks_like_drawable(p) {
                    return Some(p);
                }
            }
        }
    }
    if let Some(arch) = unsafe { rd::<usize>(ent_ptr + g::entity::ARCHETYPE) } {
        if plausible(arch) {
            for off in (0..0x100).step_by(8) {
                if let Some(p) = unsafe { rd::<usize>(arch + off) } {
                    if looks_like_drawable(p) {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

fn drawable_extents(drw: usize) -> [f32; 3] {
    let lod0 = unsafe { rd::<usize>(drw + nm::DRAWABLE_LODS) }.unwrap_or(0);
    let mcnt = if plausible(lod0) {
        unsafe { rd::<u16>(lod0 + nm::LOD_COUNT) }.unwrap_or(0)
    } else {
        0
    };
    let marr = if plausible(lod0) {
        unsafe { rd::<usize>(lod0 + nm::LOD_MODELS) }.unwrap_or(0)
    } else {
        0
    };
    let mut bmin = [f32::MAX; 3];
    let mut bmax = [f32::MIN; 3];
    for mi in 0..(mcnt as usize).min(6) {
        let m = unsafe { rd::<usize>(marr + mi * 8) }.unwrap_or(0);
        if !plausible(m) {
            continue;
        }
        let gc = unsafe { rd::<u16>(m + nm::MODEL_GEOM_COUNT) }.unwrap_or(0) as usize;
        let garr = unsafe { rd::<usize>(m + nm::MODEL_GEOMS) }.unwrap_or(0);
        for gi in 0..gc.min(12) {
            let gp = unsafe { rd::<usize>(garr + gi * 8) }.unwrap_or(0);
            if let Some(gd) = read_geom(gp) {
                if gd.attr_mask & 1 != 0
                    && gd.strides[0] == 8
                    && gd.verts > 0
                    && is_readable(gd.vb_cpu, 128)
                {
                    let f = |w: usize| f32::from_bits(gd.header[w]);
                    let off = [f(24), f(25), f(26)];
                    let scv = [f(28), f(29), f(30)];
                    let ext = [
                        scv[0] * 16_777_215.0,
                        scv[1] * 16_777_215.0,
                        scv[2] * 65_535.0,
                    ];
                    for a in 0..3 {
                        if off[a].is_finite() && ext[a].is_finite() {
                            bmin[a] = bmin[a].min(off[a]);
                            bmax[a] = bmax[a].max(off[a] + ext[a]);
                        }
                    }
                }
            }
        }
    }
    let mut ext = if bmin[0] < bmax[0] {
        [bmax[0] - bmin[0], bmax[1] - bmin[1], bmax[2] - bmin[2]]
    } else {
        [0.0; 3]
    };
    ext.sort_by(|a, b| a.total_cmp(b));
    ext
}

/// Pure geometric + aim + shader score for ranking TV/monitor props (higher = better TV match).
pub fn score_tv_candidate(
    extents: [f32; 3],
    shader_count: usize,
    distance: f32,
    aim_dot: Option<f32>,
    is_building: bool,
) -> f32 {
    let (thin, mid, wide) = (extents[0], extents[1], extents[2]);
    let mut score = 0.0f32;

    // Flat rectangular screen panel bonus (typical TV/monitor: 0.45..2.6m wide, 0.28..1.6m tall, <= 0.45m deep).
    let flat_panel = thin > 0.005
        && thin <= 0.48
        && mid >= 0.25
        && mid <= 1.75
        && wide >= 0.45
        && wide <= 2.80;
    if flat_panel {
        score += 35.0;
        let aspect = wide / mid.max(0.01);
        // Closest to 16:9 (1.778) or 4:3 (1.333)
        let diff_16_9 = (aspect - 1.778).abs();
        let diff_4_3 = (aspect - 1.333).abs();
        let best_diff = diff_16_9.min(diff_4_3);
        if best_diff < 0.35 {
            score += 25.0 * (1.0 - best_diff / 0.35);
        }
        // Thin flatscreen bonus
        if thin <= 0.22 {
            score += 12.0;
        }
    } else if wide >= 0.35 && wide <= 4.0 && mid >= 0.20 {
        score += 8.0;
    }

    // Multi-shader props (bezel + screen glass) are very frequently TVs/monitors.
    if (2..=6).contains(&shader_count) {
        score += 16.0;
    } else if shader_count >= 1 {
        score += 4.0;
    }

    // Prefer dynamic objects over huge building chunks.
    if !is_building {
        score += 10.0;
    }

    // Proximity bonus (within 15 m).
    score += (18.0 - distance).clamp(0.0, 18.0) * 1.4;

    // Camera aim alignment bonus when player is looking right at the TV.
    if let Some(dot) = aim_dot {
        if dot > 0.5 {
            score += (dot - 0.5) * 90.0;
        }
    }

    score
}

/// Scans nearby objects (and optionally buildings) around `center` within `radius` metres,
/// returning TV candidates sorted best-first.
pub fn scan_nearby_tvs(
    center: Vec3,
    cam_pos: Option<Vec3>,
    cam_fwd: Option<Vec3>,
    radius: f32,
    include_buildings: bool,
) -> Vec<TvCandidate> {
    let mut out = Vec::new();
    let mut scan_pool = |pool: Pool, is_building: bool| {
        for ptr in pool.live() {
            let pos = unsafe { engine::position(ptr) };
            let dist = pos.distance(center);
            if dist > radius || dist < 0.01 {
                continue;
            }
            let Some(drw) = entity_drawable(ptr) else {
                continue;
            };
            let sg = unsafe { rd::<usize>(drw + nm::DRAWABLE_SHADER_GROUP) }.unwrap_or(0);
            if !plausible(sg) {
                continue;
            }
            let shaders = shader_group_shaders(sg);
            if shaders.is_empty() {
                continue;
            }
            // Must have at least one bindable diffuse/screen/emissive sampler.
            let has_sampler = shaders.iter().any(|&sh| {
                TV_SAMPLER_HASHES
                    .iter()
                    .any(|&vh| shader_var_slot(sh, vh, 0).is_some())
            });
            if !has_sampler {
                continue;
            }
            let extents = drawable_extents(drw);
            // Skip tiny clutter (< 25 cm) or massive terrain/building shells (> 4.5 m).
            if extents[2] < 0.25 || extents[2] > 4.5 {
                continue;
            }
            let aim_dot = match (cam_pos, cam_fwd) {
                (Some(cp), Some(cf)) => {
                    let to = Vec3::new(pos.x - cp.x, pos.y - cp.y, pos.z - cp.z);
                    let len = viper::glb::sqrt_f32(to.x * to.x + to.y * to.y + to.z * to.z);
                    if len > 0.1 {
                        Some((to.x * cf.x + to.y * cf.y + to.z * cf.z) / len)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            let mh = unsafe {
                rd::<usize>(ptr + g::entity::ARCHETYPE)
                    .and_then(|a| rd::<u64>(a + g::archetype::MODEL_HASH))
                    .unwrap_or(0)
            };
            let score = score_tv_candidate(extents, shaders.len(), dist, aim_dot, is_building);
            out.push(TvCandidate {
                entity_ptr: ptr,
                is_building,
                model_hash: mh,
                pos,
                distance: dist,
                drawable: drw,
                shader_group: sg,
                shader_count: shaders.len(),
                extents,
                score,
            });
        }
    };

    scan_pool(Pool::Objects, false);
    if include_buildings {
        scan_pool(Pool::Buildings, true);
    }

    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    // Deduplicate identical shader_group addresses while keeping closest instance.
    let mut dedup: Vec<TvCandidate> = Vec::new();
    for c in out {
        if !dedup.iter().any(|x| x.shader_group == c.shader_group) {
            dedup.push(c);
            if dedup.len() >= 24 {
                break;
            }
        }
    }
    dedup
}
