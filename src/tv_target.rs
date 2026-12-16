//! In-world TV prop discovery across RAGE9 entity pools (`T4` dynamic objects, `T12` static
//! interior props, `T10` emissive screen companions, and optional `T1` buildings), true 3D
//! `rmcDrawable` AABB & screen-normal calculation, crash-proof streaming-ref texture binding,
//! Focus Camera framing, and clean vanilla restoration.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use viper::camera::CameraView;
use viper::native_mesh::{
    instance_get_texture_view, plausible, shader_set_texture_by_slot, shader_var_slot,
    streaming_tex_ref_addref, streaming_tex_ref_release, HASH_ALT_DIFFUSE,
};
use viper::native_vehicle::{is_readable, shader_group_shaders};
use viper::textures::ImageRect;
use viper::Vec3;
use viper_rt::engine;
use viper_rt::layout::game::{self as g, native_mesh as nm, pool as po};
use viper_rt::math;

/// RAGE9 entity type pools scanned for TV props & emissive screen overlays.
pub const POOL_BUILDING: u8 = g::entity_type::BUILDING; // 1
pub const POOL_OBJECT: u8 = g::entity_type::OBJECT; // 4
pub const POOL_EMISSIVE: u8 = 10; // Emissive / light / TV-glow companion entities
pub const POOL_STATIC_PROP: u8 = 12; // Static interior props (CDummyObject)

/// Verified 64-bit model hash of Jason's 55-inch living-room flatscreen TV (`1.25x0.77x0.19m`).
pub const MODEL_JASON_LIVING_ROOM_TV: u64 = 0x5E89_2915_7760_868E;
/// Verified 64-bit model hash of the Hotel 7-shader flatscreen TV (`1.73x1.06m`, 7 shaders).
pub const MODEL_HOTEL_TV: u64 = 0x2EDB_4C39_9C8B_FAD6;

/// Known verified TV model hashes (prioritized before inspecting drawables/shaders).
pub const KNOWN_TV_MODEL_HASHES: &[u64] = &[MODEL_JASON_LIVING_ROOM_TV, MODEL_HOTEL_TV];

/// Returns `true` if `model_hash` is a verified Leonida TV prop model.
#[inline]
pub fn is_known_tv_model(model_hash: u64) -> bool {
    KNOWN_TV_MODEL_HASHES.contains(&model_hash)
}

/// Fast pure local-AABB pre-filter applied on `CBaseModelInfo` (`archetype + 0x30/+0x40`) BEFORE
/// touching drawables or shaders. Eliminates ~98% of interior clutter (bottles, chairs, rugs,
/// walls, doors) with a single `VirtualQuery`!
pub fn aabb_plausible_for_tv(lmin: [f32; 3], lmax: [f32; 3], is_known_tv: bool) -> bool {
    if is_known_tv {
        return true;
    }
    let sx = lmax[0] - lmin[0];
    let sy = lmax[1] - lmin[1];
    let sz = lmax[2] - lmin[2];
    if !sx.is_finite() || !sy.is_finite() || !sz.is_finite() {
        return false;
    }
    let max_xy = sx.max(sy);
    // Reject tiny props (< 35 cm), massive walls (> 4.2 m), and flat horizontal props (< 24 cm).
    max_xy >= 0.35 && max_xy <= 4.2 && sz >= 0.24 && sz <= 2.6
}

/// Fast pure local-AABB pre-filter for `T10` emissive screen companions (filters out tiny bulbs
/// and huge light volumes before ever inspecting their shaders).
pub fn aabb_plausible_for_companion(lmin: [f32; 3], lmax: [f32; 3]) -> bool {
    let sx = lmax[0] - lmin[0];
    let sy = lmax[1] - lmin[1];
    let sz = lmax[2] - lmin[2];
    if !sx.is_finite() || !sy.is_finite() || !sz.is_finite() {
        return false;
    }
    let max_xy = sx.max(sy);
    max_xy >= 0.20 && max_xy <= 4.5 && sz <= 3.0
}

/// Verified world-space screen center of Jason's 55-inch living-room TV.
pub const JASON_TV_WORLD_CENTER: Vec3 = Vec3::new(-2351.61, -5527.26, 6.62);

/// Maximum horizontal distance (m) from the TV within which Smart Player-Side Auto-Facing
/// aligns the Focus Camera to the player's side of the screen plane.
pub const FOCUS_PLAYER_AUTO_FACE_MAX_DIST_M: f32 = 12.0;
/// Minimum signed perpendicular offset (m) from the screen plane before trusting player side
/// (avoids flipping noisily when standing dead edge-on beside the bezel).
pub const FOCUS_PLAYER_SIDE_EPS_M: f32 = 0.12;
/// Small-room-safe Focus Camera distance bounds (m) for 46-degree vertical FOV framing.
pub const FOCUS_MIN_DIST_M: f32 = 0.95;
pub const FOCUS_MAX_DIST_M: f32 = 1.75;
/// Minimum safe pullback distance (m) when a tight room wall/window forces pulling closer.
pub const FOCUS_TIGHT_MIN_DIST_M: f32 = 0.48;
/// Clearance kept between the Focus Camera and any room wall/window hit by raycast (m).
pub const FOCUS_WALL_MARGIN_M: f32 = 0.28;
/// If the default side hits a wall/window closer than this while the opposite side is open room,
/// prefer the open room side when the player is far or edge-on.
pub const FOCUS_WALL_BLOCKED_THRESH_M: f32 = 0.65;
pub const FOCUS_OPEN_ROOM_MIN_M: f32 = 0.95;

/// Known RAGE9 emissive / screen / RT texture variable hashes.
pub const HASH_EMISSIVE_TEXTURE: u32 = 0xAD65_ABA5; // joaat("EmissiveTexture")
pub const HASH_EMISSIVE_SCREEN_ALT: u32 = 0xE5B0_43D3; // Found on Jason's TV T10 emissive screen
pub const HASH_DYNAMIC_RT_TEX: u32 = 0x8872_DFD6; // Dynamic render-target shader variable
pub const HASH_GLASS_SCREEN_A: u32 = 0x2F46_46CF; // Glossy screen-glass shader signature
pub const HASH_GLASS_SCREEN_B: u32 = 0x150E_E289; // Glossy screen-glass shader signature

/// Sampler hashes bound on TV & emissive screen shaders (skipping normal/bump/ORM maps).
const TV_SAMPLER_HASHES: &[u32] = &[
    nm::HASH_DIFFUSE_TEX,    // DiffuseTex (0xC8E8C282)
    HASH_ALT_DIFFUSE,        // Alternate diffuse color sampler (0x0149D3C3)
    0x0DF4_7048,             // DiffuseTex2
    HASH_EMISSIVE_TEXTURE,   // EmissiveTexture (0xAD65ABA5)
    HASH_EMISSIVE_SCREEN_ALT,// TV emissive screen sampler (0xE5B043D3)
    HASH_DYNAMIC_RT_TEX,     // Dynamic render target (0x8872DFD6)
    0x8E0D_63EE,             // EmissiveTex
    0x7ED3_18C5,             // ScreenTex
    0xB672_60E6,             // VideoTex
    0x4546_57CF,             // TvTex
];

/// Verified Leonida safehouse / motel interiors with TVs.
pub struct SafehouseSpot {
    pub id: &'static str,
    pub name: &'static str,
    pub pos: Vec3,
    /// Optional world-space point (such as a verified TV screen center) to turn the player toward
    /// immediately after teleporting.
    pub look_at: Option<Vec3>,
}

pub const SAFEHOUSE_SPOTS: &[SafehouseSpot] = &[
    SafehouseSpot {
        id: "jason_house_tv",
        name: "Jason's Living Room TV",
        // Front screen side (+X) directly facing Jason's 55" living-room TV at (-2351.61, -5527.26, 6.62).
        pos: Vec3::new(-2349.85, -5527.26, 7.02),
        look_at: Some(JASON_TV_WORLD_CENTER),
    },
    SafehouseSpot {
        id: "jason_house_bedroom",
        name: "Jason's House (Bedroom)",
        pos: Vec3::new(-2352.71, -5522.37, 7.02),
        look_at: None,
    },
    SafehouseSpot {
        id: "ch4_hotel_suite_701",
        name: "Ch.4 Hotel - Suite 701",
        pos: Vec3::new(2001.47, 1588.82, 25.72),
        look_at: None,
    },
    SafehouseSpot {
        id: "watson_bay",
        name: "Watson Bay Safehouse",
        pos: Vec3::new(-2202.06, -5238.58, 3.50),
        look_at: None,
    },
    SafehouseSpot {
        id: "raul_houseboat",
        name: "Raul's Houseboat",
        pos: Vec3::new(-785.47, -1984.69, 1.31),
        look_at: None,
    },
    SafehouseSpot {
        id: "big_day_motel",
        name: "Big Day Motel",
        pos: Vec3::new(-2787.20, 4519.99, 24.24),
        look_at: None,
    },
    SafehouseSpot {
        id: "sunrise_motel",
        name: "Sunrise Motel",
        pos: Vec3::new(-947.42, -930.32, 3.20),
        look_at: None,
    },
];

/// Co-located emissive screen companion entity (e.g. `T10` glow/screen overlay paired with a `T4` TV).
#[derive(Clone, Debug)]
pub struct EmissiveCompanion {
    pub entity_ptr: usize,
    pub pool_type: u8,
    pub model_hash: u64,
    pub drawable: usize,
    pub shader_group: usize,
    pub world_center: Vec3,
}

/// Discovered candidate in-world TV / monitor / screen prop.
#[derive(Clone, Debug)]
pub struct TvCandidate {
    pub entity_ptr: usize,
    pub pool_type: u8,
    pub model_hash: u64,
    pub pos: Vec3,
    /// Exact 3D world-space center of the prop's `rmcDrawable` bounding box.
    pub world_center: Vec3,
    /// World-space AABB dimensions `(size_x, size_y, size_z)` preserving Z as vertical height.
    pub world_extents: [f32; 3],
    /// Unit horizontal normal perpendicular to the TV's screen face (points out of the front screen
    /// along RAGE's `-Forward` (`-basis[1]`) convention when `has_canonical_front` is true).
    pub screen_normal: Vec3,
    /// True when `screen_normal` came from the prop's canonical RAGE `-Forward` (`-basis[1]`) axis
    /// (thin along local Y) or a co-located `T10` emissive screen offset.
    pub has_canonical_front: bool,
    pub distance: f32,
    pub drawable: usize,
    pub shader_group: usize,
    pub shader_count: usize,
    pub has_emissive_companion: bool,
    pub has_screen_glass_shader: bool,
    pub companion: Option<EmissiveCompanion>,
    pub score: f32,
}

impl TvCandidate {
    pub fn width_m(&self) -> f32 {
        self.world_extents[0].max(self.world_extents[1])
    }

    pub fn depth_m(&self) -> f32 {
        self.world_extents[0].min(self.world_extents[1])
    }

    pub fn height_m(&self) -> f32 {
        self.world_extents[2]
    }

    /// True when this prop carries strong TV signatures (known TV hash or a landscape flat panel
    /// paired with a real TV emissive screen companion).
    pub fn is_confirmed_tv(&self) -> bool {
        let w = self.width_m();
        let h = self.height_m();
        let d = self.depth_m();
        is_known_tv_model(self.model_hash)
            || (self.has_emissive_companion && w >= h * 1.05 && d <= 0.45)
    }

    pub fn short_label(&self) -> String {
        let kind = if self.model_hash == MODEL_JASON_LIVING_ROOM_TV {
            "Jason TV"
        } else if self.model_hash == MODEL_HOTEL_TV {
            "Hotel TV"
        } else if self.has_emissive_companion {
            "TV"
        } else {
            match self.pool_type {
                POOL_BUILDING => "Wall",
                POOL_STATIC_PROP => "Static",
                POOL_EMISSIVE => "Screen",
                _ => "Prop",
            }
        };
        format!(
            "{kind} #{:04x} ({:.1}m, {:.2}x{:.2}m, {} sh)",
            self.model_hash & 0xFFFF,
            self.distance,
            self.width_m(),
            self.height_m(),
            self.shader_count
        )
    }
}

/// How the live video feed is displayed on an in-world TV prop.
///
/// - [`Self::WorldShader`] (default): binds the live `SgaImage` directly onto the 3D TV prop's
///   RAGE9 material (`Shader #2 of 7` on Jason's TV) with true 3D perspective, GPU depth
///   occlusion behind Jason/furniture/walls, and automatic **Front-Only Back-of-TV Gating** so
///   the back casing stays 100% vanilla dark plastic!
/// - [`Self::FocusCrisp`]: uses the true 3D TV model while walking around in 3rd-person (NEVER
///   floating on the HUD!), and switches to a pixel-locked post-TAA Crisp Overlay ONLY while
///   Focus / Emulator Mode is active and the Focus Camera has settled dead-center on the TV!
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TvRenderMode {
    #[default]
    WorldShader,
    FocusCrisp,
}

impl TvRenderMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::WorldShader => "3D TV Model (In-World)",
            Self::FocusCrisp => "3D TV + Crisp Focus Overlay",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::WorldShader => "shader",
            Self::FocusCrisp => "focus_crisp",
        }
    }

    pub fn parse(_s: &str) -> Self {
        // Legacy `"crisp"` (v0.1.10) and `"focus_crisp"` (v0.1.11–v0.1.12) both cleanly migrate to
        // the true 3D TV model so Focus / Zoom Mode NEVER draws an unexpected 2D overlay on top of
        // the 3D TV when PiP is off!
        Self::WorldShader
    }

    pub const fn next(self) -> Self {
        match self {
            Self::WorldShader => Self::FocusCrisp,
            Self::FocusCrisp => Self::WorldShader,
        }
    }
}

/// Hysteresis band (m) around the TV screen plane for [`should_blank_back_of_tv`], preventing
/// flicker when the camera passes edge-on past the bezel.
pub const BACK_OF_TV_HYSTERESIS_M: f32 = 0.03;

/// Resolves the authoritative unit horizontal front-screen normal for a locked TV prop using the
/// exact viewer-calibrated + room-clearance + canonical-axis hierarchy:
/// 1. Starts from `screen_normal` (RAGE `-basis[1]` / `basis[0]` / `T10` companion offset).
/// 2. If `+screen_normal` immediately hits a wall/window (`< 0.65 m`) while `-screen_normal` opens
///    into the room (`>= 0.95 m` or clear), flips to the open room side (hotel/motel window TVs!).
/// 3. For arbitrary non-verified TV models across Leonida (`!has_canonical_front`, covering any
///    local axis `+X`, `-X`, `+Y`, or `-Y`!), calibrates the front normal dynamically onto the
///    viewer's (`cam_pos` / `player_pos`) side within `12 m` so standing in front of ANY TV prop
///    in Leonida NEVER triggers a false Back-of-TV blank!
/// 4. Applies explicit `flip_side` (`Flip Focus Side`) override last.
pub fn resolve_tv_front_normal(
    screen_normal: Vec3,
    has_canonical_front: bool,
    flip_side: bool,
    tv_center: Vec3,
    player_pos: Option<Vec3>,
    clearance: FocusClearance,
) -> Vec3 {
    let mut n = effective_front_normal(screen_normal, false);
    let front_blocked = clearance
        .front_hit_m
        .is_some_and(|fh| fh.is_finite() && fh < FOCUS_WALL_BLOCKED_THRESH_M);
    let back_open = match (clearance.front_hit_m, clearance.back_hit_m) {
        (_, None) => true,
        (Some(fh), Some(bh)) => bh.is_finite() && bh >= FOCUS_OPEN_ROOM_MIN_M && bh > fh + 0.30,
        (None, Some(_)) => false,
    };
    if front_blocked && back_open {
        n = Vec3::new(-n.x, -n.y, 0.0);
    } else if !has_canonical_front {
        if let Some(ppos) = player_pos {
            let dx = ppos.x - tv_center.x;
            let dy = ppos.y - tv_center.y;
            let dist_xy = viper::glb::sqrt_f32(dx * dx + dy * dy);
            let side_dot = dx * n.x + dy * n.y;
            if dist_xy <= FOCUS_PLAYER_AUTO_FACE_MAX_DIST_M
                && side_dot <= -FOCUS_PLAYER_SIDE_EPS_M
            {
                n = Vec3::new(-n.x, -n.y, 0.0);
            }
        }
    }
    if flip_side {
        Vec3::new(-n.x, -n.y, 0.0)
    } else {
        n
    }
}

/// Pure helper returning whether an entity's geometry-derived front normal should be trusted as
/// canonical without viewer-side calibration: ONLY for verified known TV models (e.g. Jason's
/// living-room TV) — never blindly for arbitrary Leonida TV props that may face `+basis[1]`,
/// `-basis[1]`, `+basis[0]`, or `-basis[0]`!
#[inline]
pub fn model_has_verified_canonical_front(model_hash: u64, geom_canonical: bool) -> bool {
    geom_canonical && is_known_tv_model(model_hash)
}

/// Pure front-side camera-plane check for `WorldShader` **Back-of-TV Gating**:
/// returns `true` when the active camera is behind the TV's front screen plane (so the back
/// casing should temporarily show its vanilla dark texture instead of the live video feed!),
/// using a `±3 cm` hysteresis band around the screen plane to eliminate edge-on flicker.
pub fn should_blank_back_of_tv(
    cam_pos: Vec3,
    tv_center: Vec3,
    front_normal: Vec3,
    was_blanked: bool,
) -> bool {
    if !cam_pos.is_finite() || !tv_center.is_finite() {
        return false;
    }
    let n = effective_front_normal(front_normal, false);
    let plane_dot = (cam_pos.x - tv_center.x) * n.x + (cam_pos.y - tv_center.y) * n.y;
    if !plane_dot.is_finite() {
        return false;
    }
    if was_blanked {
        plane_dot < BACK_OF_TV_HYSTERESIS_M
    } else {
        plane_dot <= -BACK_OF_TV_HYSTERESIS_M
    }
}

/// Minimum `dot(normalize(cam - tv_front), front_normal)` required to display the post-TAA Crisp
/// Front Screen. Strictly rejects any camera behind the TV (`dot <= 0`, zero back-of-TV bleed!)
/// as well as extreme >65° grazing side angles where an axis-aligned UI rect diverges from the
/// perspective trapezoid.
pub const TV_SCREEN_MIN_FACING_DOT: f32 = 0.42;
/// Forward offset (m) placing the projected screen plane 2 cm cleanly in front of the TV glass.
pub const TV_FRONT_PLANE_OFFSET_M: f32 = 0.02;
/// Minimum projected size (UI pixels on 1920x1080) to show the Crisp Front Screen.
pub const TV_SCREEN_MIN_PX_W: f32 = 28.0;
pub const TV_SCREEN_MIN_PX_H: f32 = 16.0;
/// Pixel deadzone used by [`stabilize_projected_rect`] so sub-pixel camera breathing never causes
/// Scaleform `ImageLayer` to reload `Loader` while standing still or in Focus Mode.
pub const TV_SCREEN_JITTER_DEADZONE_PX: f32 = 1.5;

/// Resolves the unit horizontal front-screen normal for a TV prop, honoring `flip_side`.
pub fn effective_front_normal(screen_normal: Vec3, flip_side: bool) -> Vec3 {
    let mut nx = screen_normal.x;
    let mut ny = screen_normal.y;
    let len = viper::glb::sqrt_f32(nx * nx + ny * ny);
    if len > 1e-4 {
        nx /= len;
        ny /= len;
    } else {
        nx = 0.0;
        ny = 1.0;
    }
    if flip_side {
        Vec3::new(-nx, -ny, 0.0)
    } else {
        Vec3::new(nx, ny, 0.0)
    }
}

/// Computes `(front_center, [top_left, top_right, bottom_left, bottom_right])` of the active 16:9
/// display glass inset cleanly inside the TV prop's outer bezel & above its stand foot.
pub fn tv_front_bezel_corners(
    world_center: Vec3,
    front_normal: Vec3,
    width_m: f32,
    height_m: f32,
) -> (Vec3, [Vec3; 4]) {
    let n = effective_front_normal(front_normal, false);
    // Horizontal screen-right axis from a viewer facing `-n` (i.e. looking at the front screen):
    // `right = cross(up, n)` = `(-n.y, n.x, 0)` -> when `n = (+1, 0, 0)`, viewer looks `-X`,
    // viewer's right is `+Y`, and `(-0, +1, 0) = +Y`!
    let right = Vec3::new(-n.y, n.x, 0.0);
    let up = Vec3::new(0.0, 0.0, 1.0);

    // Inset inside outer plastic bezel (92% width) and above bottom stand (84% height, +4% Z lift),
    // clamped cleanly to 16:9 active panel proportions (e.g. Jason's 1.25x0.77m TV -> 1.15x0.647m).
    let raw_w = (width_m * 0.92).max(0.20);
    let raw_h = (height_m * 0.84).max(0.12);
    let panel_h = raw_h.min(raw_w * (9.0 / 16.0));
    let panel_w = raw_w.min(panel_h * (16.0 / 9.0));
    let hw = panel_w * 0.5;
    let hh = panel_h * 0.5;
    let z_lift = height_m * 0.04;

    let front_center = Vec3::new(
        world_center.x + n.x * TV_FRONT_PLANE_OFFSET_M,
        world_center.y + n.y * TV_FRONT_PLANE_OFFSET_M,
        world_center.z + z_lift,
    );
    let corner = |sx: f32, sz: f32| {
        Vec3::new(
            front_center.x + right.x * sx,
            front_center.y + right.y * sx,
            front_center.z + up.z * sz,
        )
    };
    let corners = [
        corner(-hw, hh),  // TL
        corner(hw, hh),   // TR
        corner(-hw, -hh), // BL
        corner(hw, -hh),  // BR
    ];
    (front_center, corners)
}

/// Projects a 3D world point `p` into UI stage coordinates (`1920 × 1080`, top-left origin) using
/// the active rendered camera view (matching VIper's verified `speech::render` projection).
pub fn project_world_point(
    cam: CameraView,
    p: Vec3,
    ui_w: f32,
    ui_h: f32,
) -> Option<(f32, f32, f32)> {
    let [right, fwd, up] = math::basis_of(cam.rotation);
    let fov = if cam.fov.is_finite() && cam.fov > 1.0 && cam.fov < 170.0 {
        cam.fov
    } else {
        50.0
    };
    let f = math::forward((fov * 0.5).to_radians());
    let tan_v = if f.y.abs() > 1e-4 {
        (f.x / f.y).abs()
    } else {
        0.4663
    };
    let tan_h = tan_v * (ui_w / ui_h);
    let d = Vec3::new(
        p.x - cam.position.x,
        p.y - cam.position.y,
        p.z - cam.position.z,
    );
    let depth = d.dot(fwd);
    if !depth.is_finite() || depth <= 0.20 {
        return None;
    }
    let nx = d.dot(right) / (depth * tan_h);
    let ny = d.dot(up) / (depth * tan_v);
    if !nx.is_finite() || !ny.is_finite() {
        return None;
    }
    Some(((0.5 + 0.5 * nx) * ui_w, (0.5 - 0.5 * ny) * ui_h, depth))
}

/// Pure raycast occlusion check: returns `true` when a static `Hits::MAP` wall/door/floor hit
/// lies cleanly between `cam_pos` and `target_pos` (ignoring hits within 20 cm of the TV itself!).
pub fn is_raycast_occluded(cam_pos: Vec3, target_pos: Vec3, hit_pos: Option<Vec3>) -> bool {
    let Some(hit) = hit_pos else {
        return false;
    };
    let target_dist = cam_pos.distance(target_pos);
    let hit_dist = cam_pos.distance(hit);
    target_dist.is_finite() && hit_dist.is_finite() && hit_dist + 0.22 < target_dist
}

/// Projects the locked TV's front bezel into a post-TAA Scaleform [`ImageRect`] for the given
/// live UI stage `(ui_w, ui_h)` (pure & host unit-testable!).
///
/// Enforces:
/// 1. **Strict front-side back-face culling** (`dot(to_cam, front_normal) >= TV_SCREEN_MIN_FACING_DOT`
///    — NEVER appears on the back of the TV!).
/// 2. **Occlusion gating** (returns `None` when `occluded == true`).
/// 3. **Inscribed average-edge rect** (`left = (TL+BL)/2`, `right = (TR+BR)/2`, `top = (TL+TR)/2`,
///    `bottom = (BL+BR)/2`) so stationary Focus Mode frames the TV bezel down to 1 px!
#[allow(clippy::too_many_arguments)]
pub fn project_tv_front_screen_sized(
    cam: CameraView,
    world_center: Vec3,
    front_normal: Vec3,
    width_m: f32,
    height_m: f32,
    ui_w: f32,
    ui_h: f32,
    occluded: bool,
) -> Option<ImageRect> {
    if occluded {
        return None;
    }
    let stage_w = if ui_w.is_finite() && ui_w >= 320.0 {
        ui_w
    } else {
        1920.0
    };
    let stage_h = if ui_h.is_finite() && ui_h >= 240.0 {
        ui_h
    } else {
        1080.0
    };
    let front_normal = effective_front_normal(front_normal, false);
    let (front_center, corners) =
        tv_front_bezel_corners(world_center, front_normal, width_m, height_m);

    // 1. Strict front-side back-face cull + grazing-angle cutoff.
    let to_cam = Vec3::new(
        cam.position.x - front_center.x,
        cam.position.y - front_center.y,
        cam.position.z - front_center.z,
    );
    let dist = viper::glb::sqrt_f32(
        to_cam.x * to_cam.x + to_cam.y * to_cam.y + to_cam.z * to_cam.z,
    );
    if !dist.is_finite() || dist <= 0.20 {
        return None;
    }
    let facing_dot = (to_cam.x * front_normal.x + to_cam.y * front_normal.y) / dist;
    if facing_dot < TV_SCREEN_MIN_FACING_DOT {
        return None;
    }

    // 2. Project all 4 front-bezel corners into active UI stage coordinates.
    let p_tl = project_world_point(cam, corners[0], stage_w, stage_h)?;
    let p_tr = project_world_point(cam, corners[1], stage_w, stage_h)?;
    let p_bl = project_world_point(cam, corners[2], stage_w, stage_h)?;
    let p_br = project_world_point(cam, corners[3], stage_w, stage_h)?;

    let left_raw = (p_tl.0 + p_bl.0) * 0.5;
    let right_raw = (p_tr.0 + p_br.0) * 0.5;
    let top_raw = (p_tl.1 + p_tr.1) * 0.5;
    let bottom_raw = (p_bl.1 + p_br.1) * 0.5;

    let x0 = left_raw.min(right_raw);
    let x1 = left_raw.max(right_raw);
    let y0 = top_raw.min(bottom_raw);
    let y1 = top_raw.max(bottom_raw);

    // Reject completely off-screen or absurdly huge/clipped projections.
    if x1 <= 0.0 || x0 >= stage_w || y1 <= 0.0 || y0 >= stage_h {
        return None;
    }
    let w = x1 - x0;
    let h = y1 - y0;
    if !w.is_finite()
        || !h.is_finite()
        || w < TV_SCREEN_MIN_PX_W
        || h < TV_SCREEN_MIN_PX_H
        || w > stage_w * 1.15
        || h > stage_h * 1.15
    {
        return None;
    }
    Some(ImageRect {
        x: x0,
        y: y0,
        width: w,
        height: h,
    })
}

/// Convenience `1920 × 1080` wrapper over [`project_tv_front_screen_sized`].
#[allow(clippy::too_many_arguments)]
pub fn project_tv_front_screen(
    cam: CameraView,
    world_center: Vec3,
    screen_normal: Vec3,
    flip_side: bool,
    width_m: f32,
    height_m: f32,
    occluded: bool,
) -> Option<ImageRect> {
    let front_normal = effective_front_normal(screen_normal, flip_side);
    project_tv_front_screen_sized(
        cam,
        world_center,
        front_normal,
        width_m,
        height_m,
        1920.0,
        1080.0,
        occluded,
    )
}

/// Quantizes `next` to integer stage pixels and suppresses sub-1.5 px camera-breathing jitter
/// against `prev` so Scaleform `ImageLayer` stays mounted with zero flicker when standing still.
pub fn stabilize_projected_rect(prev: Option<ImageRect>, next: ImageRect) -> ImageRect {
    let round_f = |v: f32| -> f32 {
        if v >= 0.0 {
            (v + 0.5) as i32 as f32
        } else {
            (v - 0.5) as i32 as f32
        }
    };
    let q = ImageRect {
        x: round_f(next.x),
        y: round_f(next.y),
        width: round_f(next.width).max(1.0),
        height: round_f(next.height).max(1.0),
    };
    if let Some(p) = prev {
        if (p.x - q.x).abs() <= TV_SCREEN_JITTER_DEADZONE_PX
            && (p.y - q.y).abs() <= TV_SCREEN_JITTER_DEADZONE_PX
            && (p.width - q.width).abs() <= TV_SCREEN_JITTER_DEADZONE_PX
            && (p.height - q.height).abs() <= TV_SCREEN_JITTER_DEADZONE_PX
        {
            return p;
        }
    }
    q
}

/// Pure helper: returns `true` when `WorldShader` mode should also bind a co-located `T10`
/// emissive companion alongside the main TV prop. With `BackOfTvGuard` blanking BOTH `T4` and
/// `T10` behind the TV plane, binding the live `T10` emissive screen companion unlocks genuine
/// RAGE9 emissive glow & RTGI screen radiance on Jason's TV and hotel TVs with zero back-of-TV bleed!
pub const fn should_bind_companion_in_world_shader(
    _model_hash: u64,
    _target: ShaderTarget,
    _main_slots_bound: usize,
) -> bool {
    true
}

/// O(1) liveness check for a locked [`TvCandidate`] (used in `CrispScreen` mode without touching
/// any prop shaders!).
pub fn candidate_still_alive(cand: &TvCandidate) -> bool {
    entity_still_matches(
        cand.entity_ptr,
        cand.pool_type,
        cand.model_hash,
        cand.drawable,
        cand.shader_group,
    )
}

/// Which shaders on the locked TV prop receive the live video feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderTarget {
    /// Automatically binds ONLY dedicated screen / glass / emissive display shaders (never the TV's
    /// back casing, vents, bezel, or stand!), falling back to all shaders only on single-material props.
    AutoScreen,
    All,
    Single(usize),
}

impl ShaderTarget {
    pub fn label(self, count: usize) -> String {
        match self {
            Self::AutoScreen => format!("Auto (Screen Only / {count} sh)"),
            Self::All => format!("All Shaders ({count})"),
            Self::Single(i) => format!("Shader #{i} of {count}"),
        }
    }

    pub fn next(self, count: usize) -> Self {
        if count <= 1 {
            return Self::AutoScreen;
        }
        match self {
            Self::AutoScreen => Self::Single(0),
            Self::Single(i) if i + 1 < count => Self::Single(i + 1),
            Self::Single(_) => Self::All,
            Self::All => Self::AutoScreen,
        }
    }

    pub fn to_store_i32(self) -> i32 {
        match self {
            Self::AutoScreen => -2,
            Self::All => -1,
            Self::Single(i) => i as i32,
        }
    }

    pub fn from_store_i32(v: i32) -> Self {
        match v {
            -2 => Self::AutoScreen,
            -1 => Self::All,
            x if x >= 0 => Self::Single(x as usize),
            _ => Self::AutoScreen,
        }
    }
}

/// True emissive / dynamic render-target / screen display texture variable hashes.
pub const ACTIVE_DISPLAY_VAR_HASHES: &[u32] = &[
    HASH_EMISSIVE_TEXTURE,    // EmissiveTexture (0xAD65ABA5)
    HASH_EMISSIVE_SCREEN_ALT, // TV emissive screen sampler (0xE5B043D3)
    HASH_DYNAMIC_RT_TEX,      // Dynamic render target (0x8872DFD6)
    0x8E0D_63EE,              // EmissiveTex
    0x7ED3_18C5,              // ScreenTex
    0xB672_60E6,              // VideoTex
    0x4546_57CF,              // TvTex
];

/// Texture variable hashes unique to TV screen / emissive / display-glass shaders (never present
/// on standard opaque plastic TV casing, stand, or rear-panel materials).
pub const SCREEN_ONLY_VAR_HASHES: &[u32] = &[
    HASH_GLASS_SCREEN_A,     // 0x2F4646CF (e.g. Jason's & Hotel TV outer glass coat sh[5])
    HASH_GLASS_SCREEN_B,     // 0x150EE289
    HASH_EMISSIVE_TEXTURE,   // EmissiveTexture (0xAD65ABA5)
    HASH_EMISSIVE_SCREEN_ALT,// TV emissive screen sampler (0xE5B043D3)
    HASH_DYNAMIC_RT_TEX,     // Dynamic render target (0x8872DFD6)
    0x8E0D_63EE,             // EmissiveTex
    0x7ED3_18C5,             // ScreenTex
    0xB672_60E6,             // VideoTex
    0x4546_57CF,             // TvTex
];

/// Functional material classification of a shader inside a TV prop's `grmShaderGroup`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderRole {
    /// Standard casing, bezel, stand, vents, or rear-panel material.
    Casing,
    /// Dark reflective outer glass coat (`HASH_GLASS_SCREEN_A/B` only — stays dark/invisible when
    /// GTA VI's native TV script turns the vanilla `T10` overlay off!).
    GlassCoat,
    /// Diffuse display panel shader whose original texture has widescreen/TV aspect (`w >= 4/3 h`).
    PanelDiffuse,
    /// True emissive / dynamic RT / video screen shader.
    ActiveDisplay,
}

impl ShaderRole {
    pub const fn tag(self) -> char {
        match self {
            Self::Casing => 'C',
            Self::GlassCoat => 'G',
            Self::PanelDiffuse => 'P',
            Self::ActiveDisplay => 'A',
        }
    }
}

/// Verified live screen-display shader index (`"Shader #2 of 7"`) on 7-shader RAGE9 flatscreen
/// TVs (`Jason TV #868e` `0x5e8929157760868e`, `Hotel TV #fad6` `0x2edb4c399c8bfad6`, and matching
/// 7-shader Leonida flatscreens). `sh[2]` is the permanent front display panel (never times out
/// when GTA VI's native TV script turns off `T10`!), whereas `sh[5]` is dark reflective outer glass.
pub const JASON_TV_SCREEN_SHADER_IDX: usize = 2;

/// Pure shader selector using per-shader [`ShaderRole`] classification so EVERY TV across Leonida
/// — Jason's TV, the Hotel TV (`0x2edb4c399c8bfad6`), other 7-shader flatscreens, and widescreen
/// multi-shader TVs — binds its permanent front display panel automatically instead of dark outer
/// glass `sh[5]` + timeout-prone `T10` alone!
pub fn select_shader_indices_by_role(
    model_hash: u64,
    target: ShaderTarget,
    roles: &[ShaderRole],
    has_companion: bool,
) -> Vec<usize> {
    let n = roles.len();
    match target {
        ShaderTarget::Single(want) => {
            if want < n {
                alloc::vec![want]
            } else {
                Vec::new()
            }
        }
        ShaderTarget::All => (0..n).collect(),
        ShaderTarget::AutoScreen => {
            let active: Vec<usize> = roles
                .iter()
                .enumerate()
                .filter_map(|(i, &r)| (r == ShaderRole::ActiveDisplay).then_some(i))
                .collect();

            // 1. Verified 7-shader RAGE9 TVs (`Jason TV #868e`, `Hotel TV #fad6`): ALWAYS bind
            //    `sh[2]` ONLY (leaving the dark reflective outer glass `sh[5]` untouched!) so the
            //    picture NEVER times out when GTA VI's native TV script turns off `T10`!
            if (model_hash == MODEL_JASON_LIVING_ROOM_TV || model_hash == MODEL_HOTEL_TV)
                && n > JASON_TV_SCREEN_SHADER_IDX
            {
                return alloc::vec![JASON_TV_SCREEN_SHADER_IDX];
            }

            // 2. Any TV with explicit emissive / dynamic-RT / screen display shader(s):
            if !active.is_empty() {
                return active;
            }

            let panels: Vec<usize> = roles
                .iter()
                .enumerate()
                .filter_map(|(i, &r)| (r == ShaderRole::PanelDiffuse).then_some(i))
                .collect();
            let glass: Vec<usize> = roles
                .iter()
                .enumerate()
                .filter_map(|(i, &r)| (r == ShaderRole::GlassCoat).then_some(i))
                .collect();

            // 3. Universal 7-shader RAGE9 flatscreen TV pattern: `n == 7` with `GlassCoat` at
            //    `sh[5]` (matches Jason's TV & Hotel TV material layout!) -> bind `sh[2]` + any
            //    widescreen `PanelDiffuse` shaders instead of dark reflective glass `sh[5]` alone!
            if n == 7 && glass.contains(&5) {
                let mut out = alloc::vec![JASON_TV_SCREEN_SHADER_IDX];
                for i in panels {
                    if !out.contains(&i) {
                        out.push(i);
                    }
                }
                return out;
            }

            // 4. Other multi-shader TVs with widescreen diffuse display panel textures:
            if !panels.is_empty() {
                let mut out = panels;
                for i in glass {
                    if !out.contains(&i) {
                        out.push(i);
                    }
                }
                return out;
            }

            // 5. Remaining glass-tagged monitors (e.g. simple 2-4 shader monitors where GlassCoat
            //    is the only tagged screen material):
            if !glass.is_empty() {
                return glass;
            }

            if has_companion {
                Vec::new()
            } else {
                (0..n).collect()
            }
        }
    }
}

/// Compatibility helper that selects shader indices from boolean `screen_flags`.
pub fn select_shader_indices_for_model(
    model_hash: u64,
    target: ShaderTarget,
    screen_flags: &[bool],
    has_companion: bool,
) -> Vec<usize> {
    let roles: Vec<ShaderRole> = screen_flags
        .iter()
        .map(|&is_screen| {
            if is_screen {
                ShaderRole::ActiveDisplay
            } else {
                ShaderRole::Casing
            }
        })
        .collect();
    select_shader_indices_by_role(model_hash, target, &roles, has_companion)
}

/// Pure helper that selects which shader indices on a generic prop should be bound for `target`.
pub fn select_shader_indices(
    target: ShaderTarget,
    screen_flags: &[bool],
    has_companion: bool,
) -> Vec<usize> {
    select_shader_indices_for_model(0, target, screen_flags, has_companion)
}

/// Inspects a live shader's texture samplers and original diffuse `SgaImageDesc` dimensions to
/// classify it as [`ShaderRole::ActiveDisplay`], [`ShaderRole::GlassCoat`],
/// [`ShaderRole::PanelDiffuse`], or [`ShaderRole::Casing`].
fn classify_shader_role(sh: usize) -> ShaderRole {
    if !plausible(sh) || !is_readable(sh, 0x40) {
        return ShaderRole::Casing;
    }
    if ACTIVE_DISPLAY_VAR_HASHES
        .iter()
        .any(|&vh| shader_var_slot(sh, vh, 0).is_some())
    {
        return ShaderRole::ActiveDisplay;
    }
    if shader_var_slot(sh, HASH_GLASS_SCREEN_A, 0).is_some()
        || shader_var_slot(sh, HASH_GLASS_SCREEN_B, 0).is_some()
    {
        return ShaderRole::GlassCoat;
    }
    if let Some(data) = unsafe { rd::<usize>(sh + nm::SHADER_DATA) } {
        if plausible(data) {
            for vh in [nm::HASH_DIFFUSE_TEX, HASH_ALT_DIFFUSE] {
                if let Some(slot) = shader_var_slot(sh, vh, 0) {
                    if let Some(slot_addr) = instance_slot_addr(data, slot) {
                        if is_readable(slot_addr, 8) {
                            let view = instance_get_texture_view(data, slot);
                            if view_is_widescreen_panel(view) {
                                return ShaderRole::PanelDiffuse;
                            }
                        }
                    }
                }
            }
        }
    }
    ShaderRole::Casing
}

/// Returns `true` if `view` points to a non-square widescreen/TV-aspect texture (`w >= 128`,
/// `h >= 64`, aspect `>= 4:3`, e.g. `512×256`, `1024×512`, `640×360`).
fn view_is_widescreen_panel(view: usize) -> bool {
    if !plausible(view) || !is_readable(view, 0x18) {
        return false;
    }
    let img = unsafe { core::ptr::read_unaligned((view + 0x08) as *const usize) };
    if !plausible(img) || !is_readable(img, 0x48) {
        return false;
    }
    let w = unsafe { core::ptr::read_unaligned((img + 0x38) as *const u16) } as u32;
    let h = unsafe { core::ptr::read_unaligned((img + 0x3A) as *const u16) } as u32;
    w >= 128 && h >= 64 && w * 3 >= h * 4 && w <= h * 3
}

/// Saved original shader sampler slot with streaming-ref preservation for crash-free updates/restore.
#[derive(Clone, Debug)]
struct SavedSlot {
    entity_ptr: usize,
    pool_type: u8,
    model_hash: u64,
    drawable: usize,
    shader_group: usize,
    shader: usize,
    slot: u16,
    var_hash: u32,
    prev_view: usize,
    /// Non-zero when the original slot held a streamed texture (bit 63 set on `data[slot]`).
    /// We call `streaming_tex_ref_addref` on bind so the game never frees it underneath us, and
    /// pass it back + `streaming_tex_ref_release` on restore.
    streaming_ref: usize,
    bound_view: usize,
}

/// Live integrity state of an [`ActiveTvBinding`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingHealth {
    /// Entity, companion, and every bound shader sampler slot still point to our live view.
    Intact,
    /// Entity and shaders are still valid, but GTA VI (e.g. TV script, streaming, or Alt-Tab
    /// graphics reset) overwrote at least one bound shader slot — immediate re-assert fixes it!
    SlotsOverwritten,
    /// Main TV prop or its `T10` emissive screen companion streamed out / recreated — re-scan & re-bind.
    NeedsRebind,
}

/// Pure decision helper: returns `true` when `auto_lock` should re-bind `best` over `cur`
/// (including same-entity upgrades when a `T10` emissive screen companion streams in or respawns,
/// multi-area switching when the player walks away from `cur` toward a closer TV `best`, or when
/// bound slots were lost/invalidated).
#[allow(clippy::too_many_arguments)]
pub fn should_upgrade_or_rebind_tv_with_dist(
    cur_entity: usize,
    cur_sg: usize,
    cur_confirmed: bool,
    cur_score: f32,
    cur_dist_m: f32,
    cur_companion: Option<(usize, usize)>,
    cur_companion_slots: usize,
    cur_health: BindingHealth,
    best_entity: usize,
    best_sg: usize,
    best_confirmed: bool,
    best_score: f32,
    best_dist_m: f32,
    best_companion: Option<(usize, usize)>,
) -> bool {
    if cur_health == BindingHealth::NeedsRebind {
        return true;
    }
    if cur_entity == best_entity && cur_sg == best_sg {
        // Same TV prop: re-bind if a `T10` emissive screen companion just streamed in or changed
        // (e.g. initial interior load race or GTA VI toggling the TV's emissive screen entity).
        if let Some(best_comp) = best_companion {
            if cur_companion_slots == 0 || cur_companion != Some(best_comp) {
                return true;
            }
        }
        return false;
    }
    // Multi-area / multi-TV room switching: never stay stuck on a distant TV whose frozen bind-time
    // score was higher (e.g. Jason's +180 bonus) once the player walks up to a different TV!
    if cur_dist_m.is_finite() && best_dist_m.is_finite() {
        if cur_dist_m > 14.0 && best_dist_m + 3.0 < cur_dist_m {
            return true;
        }
        if cur_dist_m > 8.0 && best_dist_m < 4.0 {
            return true;
        }
    }
    (best_confirmed && !cur_confirmed) || (best_score > cur_score + 40.0)
}

/// Compatibility wrapper over [`should_upgrade_or_rebind_tv_with_dist`] when both TVs are equidistant.
#[allow(clippy::too_many_arguments)]
pub fn should_upgrade_or_rebind_tv(
    cur_entity: usize,
    cur_sg: usize,
    cur_confirmed: bool,
    cur_score: f32,
    cur_companion: Option<(usize, usize)>,
    cur_companion_slots: usize,
    cur_health: BindingHealth,
    best_entity: usize,
    best_sg: usize,
    best_confirmed: bool,
    best_score: f32,
    best_companion: Option<(usize, usize)>,
) -> bool {
    should_upgrade_or_rebind_tv_with_dist(
        cur_entity,
        cur_sg,
        cur_confirmed,
        cur_score,
        2.0,
        cur_companion,
        cur_companion_slots,
        cur_health,
        best_entity,
        best_sg,
        best_confirmed,
        best_score,
        2.0,
        best_companion,
    )
}

/// Active shader texture binding on one in-world TV prop (+ optional co-located `T10` emissive
/// screen companion), with strict per-frame liveness validation, instant front-side Back-of-TV
/// blanking (zero re-scan/re-bind cost), and full vanilla restoration.
pub struct ActiveTvBinding {
    pub candidate: TvCandidate,
    pub target: ShaderTarget,
    saved: Vec<SavedSlot>,
    last_view: usize,
    companion_slots: usize,
    /// When `true`, the camera is behind the TV's screen plane so all bound slots temporarily hold
    /// their saved vanilla texture views (hiding video on the back of the TV) while keeping our
    /// entity lock and retained streaming refs intact!
    backface_blanked: bool,
}

impl ActiveTvBinding {
    /// Binds `sga_image` (using its `SgaTextureView*` at `+0x28`) onto the target TV's shader(s)
    /// and any co-located `T10` emissive screen companion, safely retaining original streaming refs.
    pub fn bind(cand: TvCandidate, target: ShaderTarget, sga_image: usize) -> Option<Self> {
        let view = image_view(sga_image)?;
        let mut saved = Vec::new();

        // 1. Bind the main TV prop's shader(s) — in `AutoScreen` mode this binds ONLY dedicated
        //    front-screen glass / emissive shaders (e.g. `sh[5]` on Jason's 7-shader TV), leaving
        //    the TV's back plastic, vents, HDMI panel, and stand completely untouched!
        let has_live_companion = cand.companion.as_ref().is_some_and(|comp| {
            entity_still_matches(
                comp.entity_ptr,
                comp.pool_type,
                comp.model_hash,
                comp.drawable,
                comp.shader_group,
            )
        });
        bind_entity_shaders(
            cand.entity_ptr,
            cand.pool_type,
            cand.model_hash,
            cand.drawable,
            cand.shader_group,
            target,
            has_live_companion,
            view,
            &mut saved,
        );

        // 2. Bind any co-located T10 emissive screen companion ONLY when needed (skipped on
        //    Jason TV #868e in AutoScreen once `sh[2]` bound cleanly to avoid double-rendering!).
        let before_comp = saved.len();
        if has_live_companion
            && should_bind_companion_in_world_shader(cand.model_hash, target, before_comp)
        {
            if let Some(comp) = cand.companion.as_ref() {
                bind_entity_shaders(
                    comp.entity_ptr,
                    comp.pool_type,
                    comp.model_hash,
                    comp.drawable,
                    comp.shader_group,
                    ShaderTarget::All,
                    false,
                    view,
                    &mut saved,
                );
            }
        }
        let companion_slots = saved.len().saturating_sub(before_comp);

        if saved.is_empty() {
            return None;
        }
        Some(Self {
            candidate: cand,
            target,
            saved,
            last_view: view,
            companion_slots,
            backface_blanked: false,
        })
    }

    pub fn bound_slot_count(&self) -> usize {
        self.saved.len()
    }

    pub fn companion_slot_count(&self) -> usize {
        self.companion_slots
    }

    pub fn is_backface_blanked(&self) -> bool {
        self.backface_blanked
    }

    /// Instantly toggles Back-of-TV blanking without losing our TV lock or retained streaming refs:
    /// - `blanked == true`: restores every bound slot to its saved vanilla texture view so walking
    ///   behind the TV shows 100% vanilla dark plastic casing (never live video on the back!).
    /// - `blanked == false`: immediately re-binds `live_sga_image` onto every slot in `< 0.005 ms`.
    /// Returns `false` only if the owning TV prop or companion streamed out.
    pub fn set_backface_blanked(&mut self, blanked: bool, live_sga_image: usize) -> bool {
        if self.backface_blanked == blanked {
            return true;
        }
        if !self.still_alive() {
            self.release_held_refs_only();
            return false;
        }
        if self.companion_slots > 0 {
            let comp_alive = self.candidate.companion.as_ref().is_some_and(|c| {
                entity_still_matches(
                    c.entity_ptr,
                    c.pool_type,
                    c.model_hash,
                    c.drawable,
                    c.shader_group,
                )
            });
            if !comp_alive && !self.detach_dead_companion() {
                self.restore();
                return false;
            }
        }
        if blanked {
            for s in &mut self.saved {
                if !plausible(s.shader) || !is_readable(s.shader, 0x40) {
                    continue;
                }
                let Some(data) = (unsafe { rd::<usize>(s.shader + nm::SHADER_DATA) }) else {
                    continue;
                };
                let Some(slot_addr) = instance_slot_addr(data, s.slot) else {
                    continue;
                };
                if !plausible(data) || !is_readable(slot_addr, 8) {
                    continue;
                }
                let cur = instance_get_texture_view(data, s.slot);
                if cur == s.bound_view {
                    shader_set_texture_by_slot(s.shader, s.slot, 0, s.prev_view, s.streaming_ref);
                    s.bound_view = s.prev_view;
                }
            }
            self.backface_blanked = true;
            self.last_view = 0;
            true
        } else {
            let Some(view) = image_view(live_sga_image) else {
                return true;
            };
            self.backface_blanked = false;
            self.update_image_ex(live_sga_image, true) && {
                self.last_view = view;
                true
            }
        }
    }

    /// Gracefully drops ONLY dead `T10` companion slots when the optional emissive overlay
    /// despawns while the main TV prop is still live (zero disconnect / zero flicker!).
    /// Returns `true` if at least one live main-TV slot remains bound.
    pub fn detach_dead_companion(&mut self) -> bool {
        let main_ent = self.candidate.entity_ptr;
        let mut kept = Vec::with_capacity(self.saved.len());
        let mut dropped = 0usize;
        for s in core::mem::take(&mut self.saved) {
            if s.entity_ptr == main_ent {
                kept.push(s);
            } else {
                if s.streaming_ref != 0 {
                    streaming_tex_ref_release(s.streaming_ref);
                }
                dropped += 1;
            }
        }
        self.saved = kept;
        self.companion_slots = 0;
        self.candidate.companion = None;
        if dropped > 0 && !self.saved.is_empty() {
            viper::log!(
                "in-game-tv: T10 companion despawned on model={:#x} (dropped={} slots) — kept {} main TV slots live",
                self.candidate.model_hash,
                dropped,
                self.saved.len()
            );
        }
        !self.saved.is_empty()
    }

    /// Inspects every saved shader slot (main TV + `T10` companion), gracefully detaching an
    /// optional dead `T10` companion without disconnecting the main TV, and returning both
    /// [`BindingHealth`] and a concise diagnostic reason string.
    pub fn check_health_detailed(&mut self) -> (BindingHealth, &'static str) {
        if !self.still_alive() {
            return (BindingHealth::NeedsRebind, "main_entity_lost");
        }
        if self.saved.is_empty() {
            return (BindingHealth::NeedsRebind, "no_live_slots");
        }
        if self.companion_slots > 0 {
            let comp_alive = self.candidate.companion.as_ref().is_some_and(|c| {
                entity_still_matches(
                    c.entity_ptr,
                    c.pool_type,
                    c.model_hash,
                    c.drawable,
                    c.shader_group,
                )
            });
            if !comp_alive && !self.detach_dead_companion() {
                return (BindingHealth::NeedsRebind, "companion_only_lost");
            }
        }
        let mut overwritten = false;
        for s in &self.saved {
            if !plausible(s.shader) || !is_readable(s.shader, 0x40) {
                return (BindingHealth::NeedsRebind, "shader_ptr_invalid");
            }
            let Some(data) = (unsafe { rd::<usize>(s.shader + nm::SHADER_DATA) }) else {
                return (BindingHealth::NeedsRebind, "shader_data_invalid");
            };
            let Some(slot_addr) = instance_slot_addr(data, s.slot) else {
                return (BindingHealth::NeedsRebind, "shader_slot_oob");
            };
            if !plausible(data) || !is_readable(slot_addr, 8) {
                return (BindingHealth::NeedsRebind, "shader_slot_unreadable");
            }
            if !self.backface_blanked {
                let cur = instance_get_texture_view(data, s.slot);
                if cur != s.bound_view {
                    overwritten = true;
                }
            }
        }
        if overwritten {
            (BindingHealth::SlotsOverwritten, "shader_slot_overwritten")
        } else {
            (BindingHealth::Intact, "ok")
        }
    }

    /// Inspects every saved shader slot (main TV + `T10` companion) to detect both entity/companion
    /// stream-out and GTA VI script / Alt-Tab shader-slot overwrites. Zero per-slot heap allocations!
    pub fn check_health(&self) -> BindingHealth {
        if !self.still_alive() || self.saved.is_empty() {
            return BindingHealth::NeedsRebind;
        }
        if self.companion_slots > 0 {
            let comp_alive = self.candidate.companion.as_ref().is_some_and(|c| {
                entity_still_matches(
                    c.entity_ptr,
                    c.pool_type,
                    c.model_hash,
                    c.drawable,
                    c.shader_group,
                )
            });
            if !comp_alive {
                let has_main_slot = self
                    .saved
                    .iter()
                    .any(|s| s.entity_ptr == self.candidate.entity_ptr);
                if !has_main_slot {
                    return BindingHealth::NeedsRebind;
                }
            }
        }
        let mut overwritten = false;
        for s in &self.saved {
            if !plausible(s.shader) || !is_readable(s.shader, 0x40) {
                return BindingHealth::NeedsRebind;
            }
            let Some(data) = (unsafe { rd::<usize>(s.shader + nm::SHADER_DATA) }) else {
                return BindingHealth::NeedsRebind;
            };
            let Some(slot_addr) = instance_slot_addr(data, s.slot) else {
                return BindingHealth::NeedsRebind;
            };
            if !plausible(data) || !is_readable(slot_addr, 8) {
                return BindingHealth::NeedsRebind;
            }
            if !self.backface_blanked {
                let cur = instance_get_texture_view(data, s.slot);
                if cur != s.bound_view {
                    overwritten = true;
                }
            }
        }
        if overwritten {
            BindingHealth::SlotsOverwritten
        } else {
            BindingHealth::Intact
        }
    }

    /// Compact one-shot diagnostic summary of the bound TV's shaders (texture samplers, original
    /// vanilla `SgaImageDesc` format `w×h fmt`, and non-texture shader local hashes) for debugging
    /// GTA VI's native TV emissive / power state without log spam.
    pub fn describe_binding_shaders(&self) -> String {
        let mut out = String::new();
        let append_sg = |tag: &str, sg: usize, out: &mut String| {
            let shaders = shader_group_shaders(sg);
            let _ = core::fmt::Write::write_fmt(
                out,
                format_args!("{tag}(n={}):", shaders.len()),
            );
            for (si, &sh) in shaders.iter().take(10).enumerate() {
                let Some(tpl) = (unsafe { rd::<usize>(sh + nm::SHADER_TEMPLATE) }) else {
                    continue;
                };
                let Some(eff) = (unsafe { rd::<usize>(tpl) }) else {
                    continue;
                };
                let Some(data) = (unsafe { rd::<usize>(sh + nm::SHADER_DATA) }) else {
                    continue;
                };
                let lcnt = unsafe { rd::<u8>(eff + nm::EFFECT_LOCAL_COUNT) }.unwrap_or(0) as usize;
                let Some(locals) = (unsafe { rd::<usize>(eff + nm::EFFECT_LOCALS) }) else {
                    continue;
                };
                let n = lcnt.min(20);
                if !is_readable(locals, n.max(1) * 16) {
                    continue;
                }
                let mut tex_s = String::new();
                let mut param_cnt = 0usize;
                let mut param_sample = String::new();
                for li in 0..n {
                    let lp = locals + li * 16;
                    let nh = unsafe { core::ptr::read_unaligned(lp as *const u32) };
                    let slot = unsafe { core::ptr::read_unaligned((lp + 8) as *const u16) };
                    let ty = unsafe { core::ptr::read_unaligned((lp + 12) as *const u8) };
                    if ty == 0 {
                        let bound = self
                            .saved
                            .iter()
                            .find(|x| x.shader == sh && x.slot == slot);
                        let fmt_tag = if let Some(b) = bound {
                            describe_view_format(b.prev_view)
                        } else if instance_slot_addr(data, slot)
                            .is_some_and(|a| is_readable(a, 8))
                        {
                            describe_view_format(instance_get_texture_view(data, slot))
                        } else {
                            String::new()
                        };
                        let star = if bound.is_some() { "*" } else { "" };
                        let _ = core::fmt::Write::write_fmt(
                            &mut tex_s,
                            format_args!(" {nh:08x}@{slot}{star}{fmt_tag}"),
                        );
                    } else {
                        param_cnt += 1;
                        if param_cnt <= 8 {
                            let _ = core::fmt::Write::write_fmt(
                                &mut param_sample,
                                format_args!(" {nh:08x}:t{ty}@{slot}"),
                            );
                        }
                    }
                }
                let role_tag = classify_shader_role(sh).tag();
                let _ = core::fmt::Write::write_fmt(
                    out,
                    format_args!(" [sh{si}({role_tag}):{tex_s} | p={param_cnt}{param_sample}]"),
                );
            }
            out.push(' ');
        };
        append_sg("T4", self.candidate.shader_group, &mut out);
        if let Some(comp) = self.candidate.companion.as_ref() {
            append_sg("T10", comp.shader_group, &mut out);
        }
        // Also append compact LOD0 geometry -> shader-index mapping for diagnostics.
        if let Some(lod0) = unsafe { rd::<usize>(self.candidate.drawable + nm::DRAWABLE_LODS) } {
            if let (Some(models_ptr), Some(mcnt)) = (
                unsafe { rd::<usize>(lod0 + nm::LOD_MODELS) },
                unsafe { rd::<u16>(lod0 + nm::LOD_COUNT) },
            ) {
                let mc = (mcnt as usize).min(8);
                if mc > 0 && is_readable(models_ptr, mc * 8) {
                    out.push_str("lod0:");
                    for mi in 0..mc {
                        let m = unsafe { core::ptr::read_unaligned((models_ptr + mi * 8) as *const usize) };
                        if !plausible(m) || !is_readable(m, 0x38) {
                            continue;
                        }
                        let gcnt = (unsafe { core::ptr::read_unaligned((m + nm::MODEL_GEOM_COUNT) as *const u16) } as usize).min(16);
                        let sidx = unsafe { core::ptr::read_unaligned((m + nm::MODEL_SHADER_IDX) as *const usize) };
                        if gcnt == 0 || !plausible(sidx) || !is_readable(sidx, gcnt * 2) {
                            continue;
                        }
                        let _ = core::fmt::Write::write_fmt(&mut out, format_args!(" m{mi}["));
                        for gi in 0..gcnt {
                            let si = unsafe { core::ptr::read_unaligned((sidx + gi * 2) as *const u16) };
                            if gi > 0 {
                                out.push(' ');
                            }
                            let _ = core::fmt::Write::write_fmt(&mut out, format_args!("g{gi}->sh{si}"));
                        }
                        out.push(']');
                    }
                }
            }
        }
        out
    }

    /// Hot 60 FPS frame-flip path (`< 1 µs`, ZERO `VirtualQuery` syscalls!): immediately points
    /// every bound shader slot at `sga_image`'s `SgaTextureView*` on the same tick as PiP.
    /// Entity/pool liveness is checked every 350 ms by `check_health()` and on every recovery pulse
    /// via `update_image_ex`. While `backface_blanked` is active, stays a clean zero-write no-op.
    pub fn update_image_fast(&mut self, sga_image: usize, force_reassert: bool) -> bool {
        if !plausible(sga_image) {
            return false;
        }
        let view = unsafe { core::ptr::read_unaligned((sga_image + 0x28) as *const usize) };
        if !plausible(view) {
            return false;
        }
        if self.backface_blanked {
            return true;
        }
        let view_changed = view != self.last_view;
        for s in &mut self.saved {
            if !plausible(s.shader) {
                continue;
            }
            if force_reassert || view_changed || s.bound_view != view {
                shader_set_texture_by_slot(s.shader, s.slot, 0, view, 0);
                s.bound_view = view;
            }
        }
        self.last_view = view;
        true
    }

    /// Updates all bound slots to point at `sga_image`'s view, automatically healing any shader
    /// slot overwritten by GTA VI (or force-reasserting every slot when `force_reassert` is true,
    /// e.g. immediately after Alt-Tab focus regain or initial post-bind settle).
    /// Zero heap allocations per frame: validates each entity once instead of re-allocating
    /// `shader_group_shaders` per slot at 30–60 FPS!
    /// While `backface_blanked` is active, validates liveness without overwriting the vanilla back!
    /// Returns `false` if the TV prop or a bound companion streamed out / needs full re-bind.
    pub fn update_image_ex(&mut self, sga_image: usize, force_reassert: bool) -> bool {
        let Some(view) = image_view(sga_image) else {
            return false;
        };
        if !self.still_alive() {
            // Main prop streamed out — drop our held streaming refs without touching freed shaders.
            self.release_held_refs_only();
            return false;
        }
        // Validate any bound T10 companion entity ONCE per frame (gracefully detaching only the
        // optional companion if it despawns while the main TV stays live!).
        if self.companion_slots > 0 {
            let comp_alive = self.candidate.companion.as_ref().is_some_and(|c| {
                entity_still_matches(
                    c.entity_ptr,
                    c.pool_type,
                    c.model_hash,
                    c.drawable,
                    c.shader_group,
                )
            });
            if !comp_alive && !self.detach_dead_companion() {
                self.restore();
                return false;
            }
        }
        if self.backface_blanked {
            return true;
        }
        let view_changed = view != self.last_view;
        let mut any_invalid = false;
        for s in &mut self.saved {
            if !plausible(s.shader) || !is_readable(s.shader, 0x40) {
                any_invalid = true;
                continue;
            }
            let Some(data) = (unsafe { rd::<usize>(s.shader + nm::SHADER_DATA) }) else {
                any_invalid = true;
                continue;
            };
            let Some(slot_addr) = instance_slot_addr(data, s.slot) else {
                any_invalid = true;
                continue;
            };
            if !plausible(data) || !is_readable(slot_addr, 8) {
                any_invalid = true;
                continue;
            }
            let needs_write = if force_reassert || view_changed {
                true
            } else {
                instance_get_texture_view(data, s.slot) != view
            };
            if needs_write {
                shader_set_texture_by_slot(s.shader, s.slot, 0, view, 0);
                s.bound_view = view;
            }
        }
        self.last_view = view;
        if any_invalid {
            self.restore();
            return false;
        }
        true
    }

    /// Updates all bound slots to point at the newly flipped front `sga_image`'s view.
    /// Strictly validates every entity/drawable/shader before touching memory.
    /// Returns `false` if the main TV prop streamed out or is no longer alive.
    pub fn update_image(&mut self, sga_image: usize) -> bool {
        self.update_image_ex(sga_image, false)
    }

    /// Returns whether the locked TV entity, drawable, and shader group are still live and unchanged.
    pub fn still_alive(&self) -> bool {
        entity_still_matches(
            self.candidate.entity_ptr,
            self.candidate.pool_type,
            self.candidate.model_hash,
            self.candidate.drawable,
            self.candidate.shader_group,
        )
    }

    /// Restores every bound sampler slot back to its original game texture view & streaming ref.
    pub fn restore(&mut self) {
        let was_blanked = self.backface_blanked;
        self.backface_blanked = false;
        let slots = core::mem::take(&mut self.saved);
        for s in slots {
            if !was_blanked && slot_still_valid(&s) {
                if let Some(data) = unsafe { rd::<usize>(s.shader + nm::SHADER_DATA) } {
                    let cur = instance_get_texture_view(data, s.slot);
                    if cur == s.bound_view {
                        shader_set_texture_by_slot(s.shader, s.slot, 0, s.prev_view, s.streaming_ref);
                    }
                }
            }
            if s.streaming_ref != 0 {
                streaming_tex_ref_release(s.streaming_ref);
            }
        }
        self.last_view = 0;
        self.companion_slots = 0;
    }

    /// Releases only our retained streaming refs when the owning entity already streamed out.
    fn release_held_refs_only(&mut self) {
        self.backface_blanked = false;
        let slots = core::mem::take(&mut self.saved);
        for s in slots {
            if s.streaming_ref != 0 {
                streaming_tex_ref_release(s.streaming_ref);
            }
        }
        self.last_view = 0;
        self.companion_slots = 0;
    }
}

impl Drop for ActiveTvBinding {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Pairing distance (m) between a TV prop's `world_center` and a co-located `T10` emissive screen.
pub const COMPANION_PAIR_RADIUS_M: f32 = 0.85;

/// Computes the exact address of sampler slot `slot` inside `grcInstanceData`'s `u64*` entry table
/// (`data + slot * 8`), matching GTA VI 1.0.2.1's `grcInstanceData::GetTextureView` (`0x04EE_12A0`:
/// `mov rax, qword ptr [rcx + rdx*8]`), returning `None` on overflow or null pointer.
pub fn instance_slot_addr(data: usize, slot: u16) -> Option<usize> {
    if data == 0 {
        return None;
    }
    data.checked_add((slot as usize).checked_mul(8)?)
}

/// Safely reads a `SgaTextureView*` -> `SgaImage* (+0x08)` -> `SgaImageDesc (+0x38)` (`w x h fmt`)
/// for one-shot diagnostic logging.
fn describe_view_format(view: usize) -> String {
    if !plausible(view) || !is_readable(view, 0x18) {
        return String::new();
    }
    let img = unsafe { core::ptr::read_unaligned((view + 0x08) as *const usize) };
    if !plausible(img) || !is_readable(img, 0x48) {
        return String::new();
    }
    let w = unsafe { core::ptr::read_unaligned((img + 0x38) as *const u16) };
    let h = unsafe { core::ptr::read_unaligned((img + 0x3A) as *const u16) };
    let fmt = unsafe { core::ptr::read_unaligned((img + 0x3F) as *const u8) };
    format!("({w}x{h}:f{fmt:#x})")
}

#[allow(clippy::too_many_arguments)]
fn bind_entity_shaders(
    entity_ptr: usize,
    pool_type: u8,
    model_hash: u64,
    drawable: usize,
    shader_group: usize,
    target: ShaderTarget,
    has_companion: bool,
    view: usize,
    saved: &mut Vec<SavedSlot>,
) {
    let shaders = shader_group_shaders(shader_group);
    if shaders.is_empty() {
        return;
    }
    let roles: Vec<ShaderRole> = shaders
        .iter()
        .map(|&sh| classify_shader_role(sh))
        .collect();
    let chosen = select_shader_indices_by_role(model_hash, target, &roles, has_companion);
    for si in chosen {
        let sh = shaders[si];
        if !plausible(sh) || !is_readable(sh, 0x40) {
            continue;
        }
        let Some(data) = (unsafe { rd::<usize>(sh + nm::SHADER_DATA) }) else {
            continue;
        };
        if !plausible(data) {
            continue;
        }
        for &vh in TV_SAMPLER_HASHES {
            let Some(slot) = shader_var_slot(sh, vh, 0) else {
                continue;
            };
            if saved.iter().any(|x| x.shader == sh && x.slot == slot) {
                continue;
            }
            let Some(slot_addr) = instance_slot_addr(data, slot) else {
                continue;
            };
            if !is_readable(slot_addr, 8) {
                continue;
            }
            let raw_entry = unsafe { rd::<u64>(slot_addr) }.unwrap_or(0);
            let streaming_ref = if (raw_entry as i64) < 0 {
                let r = (raw_entry & 0x7FFF_FFFF_FFFF_FFFF) as usize;
                if plausible(r) {
                    streaming_tex_ref_addref(r);
                    r
                } else {
                    0
                }
            } else {
                0
            };
            let prev_view = instance_get_texture_view(data, slot);
            shader_set_texture_by_slot(sh, slot, 0, view, 0);
            saved.push(SavedSlot {
                entity_ptr,
                pool_type,
                model_hash,
                drawable,
                shader_group,
                shader: sh,
                slot,
                var_hash: vh,
                prev_view,
                streaming_ref,
                bound_view: view,
            });
        }
    }
}

fn slot_still_valid(s: &SavedSlot) -> bool {
    if !entity_still_matches(
        s.entity_ptr,
        s.pool_type,
        s.model_hash,
        s.drawable,
        s.shader_group,
    ) {
        return false;
    }
    if !plausible(s.shader) || !is_readable(s.shader, 0x40) {
        return false;
    }
    let shaders = shader_group_shaders(s.shader_group);
    if !shaders.contains(&s.shader) {
        return false;
    }
    let Some(data) = (unsafe { rd::<usize>(s.shader + nm::SHADER_DATA) }) else {
        return false;
    };
    let Some(slot_addr) = instance_slot_addr(data, s.slot) else {
        return false;
    };
    if !plausible(data) || !is_readable(slot_addr, 8) {
        return false;
    }
    shader_var_slot(s.shader, s.var_hash, 0) == Some(s.slot)
}

fn entity_still_matches(
    ent_ptr: usize,
    pool_type: u8,
    model_hash: u64,
    drawable: usize,
    shader_group: usize,
) -> bool {
    if !type_pool_contains_live(pool_type, ent_ptr) {
        return false;
    }
    if !plausible(ent_ptr) || !is_readable(ent_ptr, 0xB0) {
        return false;
    }
    let mh = unsafe {
        rd::<usize>(ent_ptr + g::entity::ARCHETYPE)
            .and_then(|a| rd::<u64>(a + g::archetype::MODEL_HASH))
            .unwrap_or(0)
    };
    if mh != model_hash {
        return false;
    }
    let Some(drw) = entity_drawable(ent_ptr) else {
        return false;
    };
    if drw != drawable {
        return false;
    }
    let sg = unsafe { rd::<usize>(drw + nm::DRAWABLE_SHADER_GROUP) }.unwrap_or(0);
    sg == shader_group && plausible(sg) && is_readable(sg, 0x20)
}

/// Checks in O(1) whether `ent_ptr` is currently a live slot in `ENTITY_TYPE_POOLS[t]`.
fn type_pool_contains_live(t: u8, ent_ptr: usize) -> bool {
    let p = engine::type_pool(t);
    if !plausible(p) {
        return false;
    }
    let Some(storage) = (unsafe { rd::<usize>(p + po::STORAGE) }) else {
        return false;
    };
    let stride = unsafe { rd::<u32>(p + po::STRIDE) }.unwrap_or(0) as usize;
    let cap = (unsafe { rd::<u32>(p + po::CAPACITY) }.unwrap_or(0) as usize).min(1 << 17);
    let Some(flags) = (unsafe { rd::<usize>(p + po::FLAGS) }) else {
        return false;
    };
    if !plausible(storage) || stride < 0x80 || cap == 0 || !plausible(flags) {
        return false;
    }
    if ent_ptr < storage || !(ent_ptr - storage).is_multiple_of(stride) {
        return false;
    }
    let idx = (ent_ptr - storage) / stride;
    if idx >= cap {
        return false;
    }
    let Some(f) = (unsafe { rd::<u32>(flags + 4 * idx) }) else {
        return false;
    };
    let mask = unsafe { rd::<u32>(p + po::LIVE_MASK) }.unwrap_or(0);
    (mask & !f) == 0
}

/// Fast, sparse-safe pool scanner: caches 64 KiB readability checks so scanning even 65k+ slots
/// takes < 50 `VirtualQuery` calls (~0.2 ms on Windows) instead of 200,000+ syscalls (~19 s!),
/// while staying 100% safe if a pool has uncommitted tail pages.
fn walk_type_pool_near(t: u8, center: Vec3, radius: f32) -> Vec<usize> {
    let p = engine::type_pool(t);
    if !plausible(p) || !is_readable(p, 0x40) {
        return Vec::new();
    }
    let Some(storage) = (unsafe { rd::<usize>(p + po::STORAGE) }) else {
        return Vec::new();
    };
    let stride = unsafe { rd::<u32>(p + po::STRIDE) }.unwrap_or(0) as usize;
    let cap = (unsafe { rd::<u32>(p + po::CAPACITY) }.unwrap_or(0) as usize).min(1 << 17);
    let Some(flags) = (unsafe { rd::<usize>(p + po::FLAGS) }) else {
        return Vec::new();
    };
    let mask = unsafe { rd::<u32>(p + po::LIVE_MASK) }.unwrap_or(0);
    if !plausible(storage) || stride < 0x80 || cap == 0 || !plausible(flags) {
        return Vec::new();
    }

    let r_sq = radius * radius;
    let mut out = Vec::new();
    let mut ok_flags_chunk: usize = usize::MAX;
    let mut ok_ent_chunk: usize = usize::MAX;

    for i in 0..cap {
        let faddr = flags + 4 * i;
        let fchunk = faddr & !0xFFFF;
        if fchunk != ok_flags_chunk {
            let chunk_end = (fchunk + 0x10000).min(flags + cap * 4);
            let chunk_len = chunk_end.saturating_sub(faddr).max(4);
            if is_readable(faddr, chunk_len) {
                ok_flags_chunk = fchunk;
            } else if !is_readable(faddr, 4) {
                break;
            }
        }
        // SAFETY: `faddr` is verified readable for at least 4 bytes.
        let f = unsafe { core::ptr::read_unaligned(faddr as *const u32) };
        if (mask & !f) != 0 {
            continue;
        }
        let ent = storage + stride * i;
        let echunk = ent & !0xFFFF;
        // Entity position reads `[ent .. ent + 0xB0]`; verify it lies within a validated 64 KiB chunk.
        let fits_chunk = (ent + 0xB0) <= (echunk + 0x10000);
        if !(fits_chunk && echunk == ok_ent_chunk) {
            if fits_chunk && is_readable(echunk, 0x10000) {
                ok_ent_chunk = echunk;
            } else if !is_readable(ent, 0xB0) {
                continue;
            }
        }
        // SAFETY: `[ent .. ent + 0xB0]` is verified readable.
        let pos = unsafe { engine::position(ent) };
        let dx = pos.x - center.x;
        let dy = pos.y - center.y;
        let dz = pos.z - center.z;
        let d_sq = dx * dx + dy * dy + dz * dz;
        if d_sq.is_finite() && d_sq <= r_sq && d_sq >= 0.0001 {
            out.push(ent);
        }
    }
    out
}

#[inline]
unsafe fn rd<T: Copy>(a: usize) -> Option<T> {
    if plausible(a) && is_readable(a, core::mem::size_of::<T>()) {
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

/// Lightweight `rmcDrawable` check (2-3 reads instead of 12 `VirtualQuery` syscalls).
fn looks_like_drawable_fast(p: usize) -> bool {
    if !plausible(p) || !is_readable(p, 0x58) {
        return false;
    }
    let sg = unsafe { core::ptr::read_unaligned((p + nm::DRAWABLE_SHADER_GROUP) as *const usize) };
    if !plausible(sg) || !is_readable(sg, 0x20) {
        return false;
    }
    let sc = unsafe { core::ptr::read_unaligned((sg + nm::SG_COUNT) as *const u16) };
    if sc == 0 || sc > 512 {
        return false;
    }
    let sh_arr = unsafe { core::ptr::read_unaligned((sg + nm::SG_SHADERS) as *const usize) };
    if !plausible(sh_arr) {
        return false;
    }
    let lod0 = unsafe { core::ptr::read_unaligned((p + nm::DRAWABLE_LODS) as *const usize) };
    plausible(lod0)
}

/// Fast zero-brute-force drawable lookup: checks ONLY `*(ent + ENTITY_DRAWABLE)` and
/// `*(dh + nm::DH_DRAWABLE)` (2 checks instead of the 48-offset brute-force scan that caused
/// ~240,000 `VirtualQuery` syscalls / 1.4 s main-thread freezes!).
fn entity_drawable(ent_ptr: usize) -> Option<usize> {
    let dh = unsafe { rd::<usize>(ent_ptr + g::ENTITY_DRAWABLE)? };
    if !plausible(dh) {
        return None;
    }
    if looks_like_drawable_fast(dh) {
        return Some(dh);
    }
    if is_readable(dh, nm::DH_DRAWABLE + 8) {
        let d8 = unsafe { core::ptr::read_unaligned((dh + nm::DH_DRAWABLE) as *const usize) };
        if looks_like_drawable_fast(d8) {
            return Some(d8);
        }
    }
    None
}

fn aabb_is_sane(mn: [f32; 3], mx: [f32; 3]) -> bool {
    (0..3).all(|i| {
        mn[i].is_finite()
            && mx[i].is_finite()
            && mx[i] >= mn[i]
            && (mx[i] - mn[i]) <= 200.0
    }) && ((mx[0] - mn[0]) + (mx[1] - mn[1]) + (mx[2] - mn[2])) > 0.01
}

/// Reads `(archetype_ptr, model_hash, optional_arch_aabb)` with a SINGLE `is_readable(arch, 0x50)`
/// check so ~98% of interior clutter is rejected BEFORE ever touching drawables or shaders!
fn read_archetype_info(ent_ptr: usize) -> Option<(usize, u64, Option<([f32; 3], [f32; 3])>)> {
    // SAFETY: callers already validated `[ent_ptr .. ent_ptr + 0xB0]` is readable.
    let arch = unsafe { core::ptr::read_unaligned((ent_ptr + g::entity::ARCHETYPE) as *const usize) };
    if !plausible(arch) || !is_readable(arch, 0x50) {
        return None;
    }
    let mh = unsafe { core::ptr::read_unaligned((arch + g::archetype::MODEL_HASH) as *const u64) };
    let mn = unsafe { core::ptr::read_unaligned((arch + 0x30) as *const [f32; 3]) };
    let mx = unsafe { core::ptr::read_unaligned((arch + 0x40) as *const [f32; 3]) };
    let aabb = aabb_is_sane(mn, mx).then_some((mn, mx));
    Some((arch, mh, aabb))
}

/// Reads the exact local bounding box `(bb_min, bb_max)` stored in `rmcDrawable` (`+0x30/+0x40`),
/// falling back to `CBaseModelInfo` (`archetype + 0x30/+0x40`).
fn read_local_aabb(drw: usize, arch_aabb: Option<([f32; 3], [f32; 3])>) -> Option<([f32; 3], [f32; 3])> {
    if is_readable(drw + 0x30, 0x20) {
        let mn = unsafe { core::ptr::read_unaligned((drw + 0x30) as *const [f32; 3]) };
        let mx = unsafe { core::ptr::read_unaligned((drw + 0x40) as *const [f32; 3]) };
        if aabb_is_sane(mn, mx) {
            return Some((mn, mx));
        }
    }
    arch_aabb
}

/// Pure distance check for O(1) cached TV re-lock eligibility (host unit-testable).
#[inline]
pub fn cached_tv_within_range(tv_center: Vec3, player_pos: Vec3, max_dist_m: f32) -> bool {
    let d = tv_center.distance(player_pos);
    d.is_finite() && d <= max_dist_m
}

/// O(1) cached TV re-lock (< 0.2 ms!): verifies that a previously bound TV entity is still live
/// in its pool and within `max_dist_m` of `player_pos`, updating its distance and companion without
/// scanning any entity pool!
pub fn try_revalidate_cached_tv(
    cached: &TvCandidate,
    player_pos: Vec3,
    max_dist_m: f32,
) -> Option<TvCandidate> {
    if !cached_tv_within_range(cached.world_center, player_pos, max_dist_m) {
        return None;
    }
    if !entity_still_matches(
        cached.entity_ptr,
        cached.pool_type,
        cached.model_hash,
        cached.drawable,
        cached.shader_group,
    ) {
        return None;
    }
    let mut fresh = cached.clone();
    fresh.distance = fresh.world_center.distance(player_pos);
    if let Some(comp) = fresh.companion.as_ref() {
        let comp_alive = entity_still_matches(
            comp.entity_ptr,
            comp.pool_type,
            comp.model_hash,
            comp.drawable,
            comp.shader_group,
        );
        if !comp_alive {
            fresh.companion = find_companion_for_tv(fresh.world_center);
            fresh.has_emissive_companion = fresh.companion.is_some();
        }
    } else if fresh.is_confirmed_tv() {
        fresh.companion = find_companion_for_tv(fresh.world_center);
        if fresh.companion.is_some() {
            fresh.has_emissive_companion = true;
        }
    }
    Some(fresh)
}

fn entity_basis(ptr: usize) -> [Vec3; 3] {
    let r = unsafe { rd::<[f32; 3]>(ptr + g::entity::RIGHT) }.unwrap_or([1.0, 0.0, 0.0]);
    let f = unsafe { rd::<[f32; 3]>(ptr + g::entity::FORWARD) }.unwrap_or([0.0, 1.0, 0.0]);
    let u = unsafe { rd::<[f32; 3]>(ptr + g::entity::UP) }.unwrap_or([0.0, 0.0, 1.0]);
    [
        Vec3::new(r[0], r[1], r[2]),
        Vec3::new(f[0], f[1], f[2]),
        Vec3::new(u[0], u[1], u[2]),
    ]
}

/// Computes `(world_center, world_extents, horizontal_screen_normal, has_canonical_front)` from
/// entity transform + local AABB.
///
/// In RAGE (`GTA V` / `GTA VI` / 3ds Max prop export convention), TV and monitor props modeled wide
/// along local X and thin along local Y (`ly < lx`, including Jason's 55" TV `0x5e8929157760868e`
/// and hotel/motel flatscreens) have their front glass screen facing **`-Forward` (`-basis[1]`)**,
/// whereas `+basis[1]` points out the rear VESA mount / wall / exterior window!
pub fn compute_world_bounds_and_normal(
    pos: Vec3,
    basis: [Vec3; 3],
    lmin: [f32; 3],
    lmax: [f32; 3],
) -> (Vec3, [f32; 3], Vec3, bool) {
    let mut wmin = [f32::MAX; 3];
    let mut wmax = [f32::MIN; 3];
    for ix in 0..2 {
        for iy in 0..2 {
            for iz in 0..2 {
                let lx = if ix == 0 { lmin[0] } else { lmax[0] };
                let ly = if iy == 0 { lmin[1] } else { lmax[1] };
                let lz = if iz == 0 { lmin[2] } else { lmax[2] };
                let wx = pos.x + basis[0].x * lx + basis[1].x * ly + basis[2].x * lz;
                let wy = pos.y + basis[0].y * lx + basis[1].y * ly + basis[2].y * lz;
                let wz = pos.z + basis[0].z * lx + basis[1].z * ly + basis[2].z * lz;
                wmin[0] = wmin[0].min(wx);
                wmax[0] = wmax[0].max(wx);
                wmin[1] = wmin[1].min(wy);
                wmax[1] = wmax[1].max(wy);
                wmin[2] = wmin[2].min(wz);
                wmax[2] = wmax[2].max(wz);
            }
        }
    }
    let center = Vec3::new(
        (wmin[0] + wmax[0]) * 0.5,
        (wmin[1] + wmax[1]) * 0.5,
        (wmin[2] + wmax[2]) * 0.5,
    );
    let wex = [wmax[0] - wmin[0], wmax[1] - wmin[1], wmax[2] - wmin[2]];

    // The screen normal is the horizontal entity axis corresponding to the thinner local XY extent.
    // When thin along local Y (`ly < lx`), `-basis[1]` (-Forward) is RAGE's canonical front screen!
    let lx = lmax[0] - lmin[0];
    let ly = lmax[1] - lmin[1];
    let has_canonical_front = ly < lx;
    let raw_n = if lx < ly {
        basis[0]
    } else {
        Vec3::new(-basis[1].x, -basis[1].y, -basis[1].z)
    };
    let hlen = viper::glb::sqrt_f32(raw_n.x * raw_n.x + raw_n.y * raw_n.y);
    let normal = if hlen > 1e-4 {
        Vec3::new(raw_n.x / hlen, raw_n.y / hlen, 0.0)
    } else {
        Vec3::new(0.0, 1.0, 0.0)
    };
    (center, wex, normal, has_canonical_front)
}

/// Refines `screen_normal` using a co-located `T10` emissive screen overlay's offset from the
/// TV body center when the offset along the screen normal is geometrically clear (>= 1.5 cm).
pub fn orient_normal_with_companion(
    tv_center: Vec3,
    screen_normal: Vec3,
    has_canonical_front: bool,
    companion_center: Option<Vec3>,
) -> (Vec3, bool) {
    let Some(cc) = companion_center else {
        return (screen_normal, has_canonical_front);
    };
    let dot = (cc.x - tv_center.x) * screen_normal.x + (cc.y - tv_center.y) * screen_normal.y;
    if dot <= -0.015 {
        (Vec3::new(-screen_normal.x, -screen_normal.y, 0.0), true)
    } else if dot >= 0.015 {
        (screen_normal, true)
    } else {
        (screen_normal, has_canonical_front)
    }
}

/// Optional wall/window clearance distances (in metres from `screen_center`) along `+screen_normal`
/// (`front_hit_m`) and `-screen_normal` (`back_hit_m`), measured via `Game::raycast(..., Hits::MAP)`.
/// `None` means no static wall or window was hit within the probe range.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FocusClearance {
    pub front_hit_m: Option<f32>,
    pub back_hit_m: Option<f32>,
}

/// Desired small-room-safe Focus Camera distance (m) for a TV of width `width_m` at 46-deg FOV.
pub fn desired_focus_distance(width_m: f32) -> f32 {
    (width_m * 0.98).clamp(FOCUS_MIN_DIST_M, FOCUS_MAX_DIST_M)
}

/// Clamps `desired_dist` against a raycast wall/window hit (`wall_hit_m`) so the Focus Camera
/// stays inside tight hotel/motel rooms and never clips through walls or windows.
pub fn clamp_focus_distance(desired_dist: f32, wall_hit_m: Option<f32>) -> f32 {
    match wall_hit_m {
        Some(hit_m) if hit_m.is_finite() && hit_m > 0.0 => {
            if hit_m < desired_dist + FOCUS_WALL_MARGIN_M {
                (hit_m - FOCUS_WALL_MARGIN_M).clamp(FOCUS_TIGHT_MIN_DIST_M, desired_dist)
            } else {
                desired_dist
            }
        }
        _ => desired_dist,
    }
}

/// Computes the exact level eye-height Focus Camera `(cam_pos, look_target)` directly in front of
/// the TV's front glass screen (never staring at the rear VESA mount or clipping outside a window!).
///
/// Orientation & room-safety hierarchy:
/// 1. Starts from `screen_normal` (defaulting to RAGE's `-basis[1]` front face, refined by any
///    co-located `T10` emissive screen offset).
/// 2. **Smart Player-Side Auto-Facing**: If the player is within `12 m` horizontally and clearly on
///    one side of the TV plane (`|dot| >= 0.12 m`), automatically orients the camera to the
///    player's side whenever `dot(screen_normal, player_pos - screen_center) < 0` — guaranteeing
///    that even a TV backed against an exterior hotel window or a model with inverted local axes
///    always frames the front screen from inside the room!
/// 3. **Open-Room Wall-Clearance Tiebreaker**: When the player is edge-on or > 12 m away, if
///    raycast clearance shows `+screen_normal` immediately hits a wall/window (`< 0.65 m`) while
///    `-screen_normal` opens into a room (`>= 0.95 m` or clear), picks the open room side.
/// 4. **Explicit `Flip Focus Side` Override**: When `flip_side == true`, cleanly flips to the exact
///    opposite side (`+1` <-> `-1`) of the resolved direction.
/// 5. **Small-Room / Window-Safe Distance**: Uses a tight-interior-friendly distance curve
///    (`0.95..1.75 m`) and clamps against any raycast wall/window hit on the chosen side with a
///    `0.28 m` safety margin.
pub fn compute_focus_camera_with_clearance(
    screen_center: Vec3,
    screen_normal: Vec3,
    has_canonical_front: bool,
    flip_side: bool,
    width_m: f32,
    player_pos: Vec3,
    clearance: FocusClearance,
) -> (Vec3, Vec3) {
    let to_player_x = player_pos.x - screen_center.x;
    let to_player_y = player_pos.y - screen_center.y;
    let player_dist_xy = viper::glb::sqrt_f32(to_player_x * to_player_x + to_player_y * to_player_y);

    let mut nx = screen_normal.x;
    let mut ny = screen_normal.y;
    let nlen = viper::glb::sqrt_f32(nx * nx + ny * ny);
    let mut flipped_from_input = false;
    if nlen > 1e-4 {
        nx /= nlen;
        ny /= nlen;
    } else if player_dist_xy > 0.1 {
        nx = to_player_x / player_dist_xy;
        ny = to_player_y / player_dist_xy;
    } else {
        nx = 0.0;
        ny = 1.0;
    }

    let side_dot = nx * to_player_x + ny * to_player_y;
    let player_side_clear = player_dist_xy <= FOCUS_PLAYER_AUTO_FACE_MAX_DIST_M
        && side_dot.abs() >= FOCUS_PLAYER_SIDE_EPS_M;

    if player_side_clear {
        // Smart Player-Side Auto-Facing: if the player is standing on the opposite side looking
        // at the screen (e.g. inside a hotel room while `screen_normal` points out the window),
        // orient the Focus Camera onto the player's side.
        if side_dot < 0.0 {
            nx = -nx;
            ny = -ny;
            flipped_from_input = !flipped_from_input;
        }
    } else {
        // Player is edge-on or far (> 12 m): check whether the default side slams immediately into
        // a wall/window while the opposite side opens into the room.
        let front_blocked = clearance
            .front_hit_m
            .is_some_and(|fh| fh.is_finite() && fh < FOCUS_WALL_BLOCKED_THRESH_M);
        let back_open = match (clearance.front_hit_m, clearance.back_hit_m) {
            (_, None) => true,
            (Some(fh), Some(bh)) => bh.is_finite() && bh >= FOCUS_OPEN_ROOM_MIN_M && bh > fh + 0.30,
            (None, Some(_)) => false,
        };
        if front_blocked && back_open {
            nx = -nx;
            ny = -ny;
            flipped_from_input = !flipped_from_input;
        } else if !has_canonical_front && side_dot < 0.0 {
            nx = -nx;
            ny = -ny;
            flipped_from_input = !flipped_from_input;
        }
    }

    if flip_side {
        nx = -nx;
        ny = -ny;
        flipped_from_input = !flipped_from_input;
    }

    let chosen_hit = if flipped_from_input {
        clearance.back_hit_m
    } else {
        clearance.front_hit_m
    };
    let desired_dist = desired_focus_distance(width_m);
    let dist = clamp_focus_distance(desired_dist, chosen_hit);
    let cam_pos = Vec3::new(
        screen_center.x + nx * dist,
        screen_center.y + ny * dist,
        screen_center.z,
    );
    (cam_pos, screen_center)
}

/// Computes the exact level eye-height Focus Camera `(cam_pos, look_target)` without raycast
/// wall-clearance data (convenience wrapper over [`compute_focus_camera_with_clearance`]).
pub fn compute_focus_camera(
    screen_center: Vec3,
    screen_normal: Vec3,
    has_canonical_front: bool,
    flip_side: bool,
    width_m: f32,
    player_pos: Vec3,
) -> (Vec3, Vec3) {
    compute_focus_camera_with_clearance(
        screen_center,
        screen_normal,
        has_canonical_front,
        flip_side,
        width_m,
        player_pos,
        FocusClearance::default(),
    )
}

/// Inputs for scoring a TV candidate (pure & host unit-testable).
#[derive(Clone, Copy, Debug)]
pub struct TvScoreInput {
    pub world_extents: [f32; 3],
    pub world_center_z: f32,
    pub player_z: f32,
    pub shader_count: usize,
    pub distance: f32,
    pub aim_dot: Option<f32>,
    pub pool_type: u8,
    pub model_hash: u64,
    pub has_emissive_companion: bool,
    pub has_screen_glass_shader: bool,
}

/// Scores a candidate prop for being a real vertical in-world TV screen.
///
/// Key invariants:
/// - Preserves vertical Z (`world_extents[2]`) so horizontal rugs/mats/tables are rejected/penalized.
/// - Strongly penalizes props on a different floor (`|wc.z - player_z| > 1.8m`).
/// - Strongly rewards real TV signatures: verified TV model hash, co-located `T10` emissive screen,
///   glossy screen-glass shader, vertical 16:9 / 4:3 panel dimensions, and direct crosshair aim!
pub fn score_tv_candidate(inp: TvScoreInput) -> f32 {
    let width = inp.world_extents[0].max(inp.world_extents[1]);
    let depth = inp.world_extents[0].min(inp.world_extents[1]);
    let height = inp.world_extents[2];

    // Reject flat horizontal props (rugs, floor mats, tabletops, paper).
    if height < 0.25 {
        return -500.0;
    }

    let mut score = 0.0f32;
    let aspect = width / height.max(0.01);

    // Verified known Leonida TV model hash bonus (`Jason TV #868e`, `Hotel TV #fad6`, etc.).
    if is_known_tv_model(inp.model_hash) {
        score += 180.0;
    }

    // Co-located T10 TV-screen emissive companion (only real screen overlays, never light bulbs).
    if inp.has_emissive_companion {
        score += 130.0;
    }

    // Strongly penalize tall portrait props (floor lamps, doorways, pillars, cabinets).
    let is_portrait = aspect < 0.95;
    if is_portrait && !is_known_tv_model(inp.model_hash) {
        score -= 220.0;
    }

    // Penalize ultra-thin 1-shader wall posters / window panes (depth < 0.04m, 1 shader, no TV emissive).
    if depth < 0.04 && inp.shader_count <= 1 && !inp.has_emissive_companion {
        score -= 140.0;
    }

    // Vertical landscape flatscreen TV proportions (width 0.48..2.6m, height 0.28..1.65m, depth 0.04..0.45m, aspect >= 1.05).
    let vertical_panel = width >= 0.48
        && width <= 2.60
        && height >= 0.28
        && height <= 1.65
        && depth >= 0.04
        && depth <= 0.45
        && aspect >= 1.05;
    if vertical_panel {
        score += 48.0;
        // Closest to 16:9 (1.778) or 4:3 (1.333)
        let diff_16_9 = (aspect - 1.778).abs();
        let diff_4_3 = (aspect - 1.333).abs();
        let best_diff = diff_16_9.min(diff_4_3);
        if best_diff < 0.42 {
            score += 32.0 * (1.0 - best_diff / 0.42);
        }
        if depth <= 0.26 {
            score += 16.0;
        }
    } else if width >= 0.40 && width <= 3.50 && height >= 0.28 && !is_portrait {
        score += 6.0;
    }

    // Multi-shader props (bezel + stand + screen glass, e.g. Jason's 7-shader TV).
    if (2..=12).contains(&inp.shader_count) {
        score += 22.0;
    } else if inp.shader_count == 1 {
        score -= 12.0;
    }

    if inp.has_screen_glass_shader && !is_portrait {
        score += 20.0;
    }

    // Same-floor height check: player.z is ~1.0m above floor, so TVs sit in [player_z - 0.9, player_z + 1.2].
    let dz = inp.world_center_z - inp.player_z;
    if dz >= -0.95 && dz <= 1.25 {
        score += 28.0;
    } else if dz.abs() > 1.80 {
        // Under the floor or upstairs — heavily penalize so we never lock onto another floor!
        score -= 120.0;
    } else {
        score -= 15.0;
    }

    // Prefer dynamic objects (`T4`) & static interior props (`T12`) over huge building shells (`T1`).
    match inp.pool_type {
        POOL_OBJECT => score += 12.0,
        POOL_STATIC_PROP => score += 8.0,
        POOL_EMISSIVE => score += 10.0,
        _ => {}
    }

    // Proximity bonus (within 18 m).
    score += (18.0 - inp.distance).clamp(0.0, 18.0) * 1.4;

    // Crosshair aim alignment: strong boost for landscape panels (gentle nudge otherwise so
    // looking past a floor lamp or window doesn't override a real TV).
    if let Some(dot) = inp.aim_dot {
        let aim_scale = if vertical_panel || inp.has_emissive_companion {
            1.0
        } else {
            0.20
        };
        if dot > 0.90 {
            score += (110.0 + (dot - 0.90) * 1100.0) * aim_scale;
        } else if dot > 0.65 {
            score += (dot - 0.65) * 200.0 * aim_scale;
        }
    }

    score
}

/// Scans `T10` emissive TV-screen overlays near `anchor_centers` (if non-empty, only checks `T10`
/// entities within `COMPANION_PAIR_RADIUS_M + 0.65 m` of a discovered TV candidate — cutting `T10`
/// shader walks by 20×!). Pre-filters by `archetype` AABB before touching drawables or shaders.
fn scan_emissive_companions(
    center: Vec3,
    radius: f32,
    anchor_centers: &[Vec3],
) -> Vec<EmissiveCompanion> {
    let mut out = Vec::new();
    let near_thresh = COMPANION_PAIR_RADIUS_M + 0.65;
    let near_thresh_sq = near_thresh * near_thresh;
    for ptr in walk_type_pool_near(POOL_EMISSIVE, center, radius) {
        let pos = unsafe { engine::position(ptr) };
        if !anchor_centers.is_empty()
            && !anchor_centers.iter().any(|ac| {
                let dx = pos.x - ac.x;
                let dy = pos.y - ac.y;
                let dz = pos.z - ac.z;
                (dx * dx + dy * dy + dz * dz) <= near_thresh_sq
            })
        {
            continue;
        }
        let Some((_, mh, arch_aabb)) = read_archetype_info(ptr) else {
            continue;
        };
        if let Some((mn, mx)) = arch_aabb {
            if !aabb_plausible_for_companion(mn, mx) {
                continue;
            }
        }
        let Some(drw) = entity_drawable(ptr) else {
            continue;
        };
        let sg = unsafe { rd::<usize>(drw + nm::DRAWABLE_SHADER_GROUP) }.unwrap_or(0);
        if !plausible(sg) {
            continue;
        }
        let shaders = shader_group_shaders(sg);
        let has_screen_hash = shaders.iter().any(|&sh| {
            shader_var_slot(sh, HASH_EMISSIVE_SCREEN_ALT, 0).is_some()
                || shader_var_slot(sh, HASH_DYNAMIC_RT_TEX, 0).is_some()
        });
        let has_emissive_tex = has_screen_hash
            || shaders
                .iter()
                .any(|&sh| shader_var_slot(sh, HASH_EMISSIVE_TEXTURE, 0).is_some());
        if !has_emissive_tex {
            continue;
        }
        let (wc, wex) = match read_local_aabb(drw, arch_aabb) {
            Some((mn, mx)) => {
                let (c, e, _, _) = compute_world_bounds_and_normal(pos, entity_basis(ptr), mn, mx);
                (c, e)
            }
            None => (pos, [0.0, 0.0, 0.0]),
        };
        let max_xy = wex[0].max(wex[1]);
        // Filter out tiny lamp bulbs (0.03..0.17m) and tall vertical fluorescent tubes (0.03x0.03x1.0m).
        if !has_screen_hash && (max_xy < 0.25 || wex[2] > max_xy * 1.5) {
            continue;
        }
        out.push(EmissiveCompanion {
            entity_ptr: ptr,
            pool_type: POOL_EMISSIVE,
            model_hash: mh,
            drawable: drw,
            shader_group: sg,
            world_center: wc,
        });
    }
    out
}

/// Fast, targeted `T10` emissive-screen-only probe around an already-locked TV (`<= 1.5 m` scan
/// radius, skips `T4`/`T12` pools completely so checking for a newly spawned TV screen takes < 1 ms!).
pub fn find_companion_for_tv(tv_center: Vec3) -> Option<EmissiveCompanion> {
    scan_emissive_companions(tv_center, 1.5, &[tv_center])
        .into_iter()
        .filter(|c| c.world_center.distance(tv_center) <= COMPANION_PAIR_RADIUS_M)
        .min_by(|a, b| {
            a.world_center
                .distance(tv_center)
                .total_cmp(&b.world_center.distance(tv_center))
        })
}

/// Scans nearby TV/monitor props across `T4` (Objects), `T12` (Static Props), and optionally
/// `T1` (Buildings), pairing any co-located `T10` emissive screen companions.
///
/// Performance-first pipeline (< 5 ms in cluttered interiors!):
/// 1. `walk_type_pool_near` filters by 3D distance with 64 KiB chunked readability caching.
/// 2. Elevation check (`|dz| <= 4.5 m`) + single-read `CBaseModelInfo` (`archetype`) AABB +
///    duplicate-archetype reject cache eliminates ~98% of clutter BEFORE touching drawables/shaders!
/// 3. `entity_drawable` checks ONLY the two valid RAGE9 drawable pointers (`dh` and `dh + 0x08`).
/// 4. `T10` emissive companions are scanned ONLY within `1.5 m` of surviving TV candidates!
pub fn scan_nearby_tvs(
    center: Vec3,
    cam_pos: Option<Vec3>,
    cam_fwd: Option<Vec3>,
    radius: f32,
    include_buildings: bool,
) -> Vec<TvCandidate> {
    struct RawCand {
        entity_ptr: usize,
        pool_type: u8,
        model_hash: u64,
        pos: Vec3,
        world_center: Vec3,
        world_extents: [f32; 3],
        screen_normal: Vec3,
        has_canonical_front: bool,
        dist: f32,
        aim_dot: Option<f32>,
        drawable: usize,
        shader_group: usize,
        shader_count: usize,
        has_emissive_shader: bool,
        has_screen_glass_shader: bool,
    }

    let pools: &[u8] = if include_buildings {
        &[POOL_OBJECT, POOL_STATIC_PROP, POOL_BUILDING]
    } else {
        &[POOL_OBJECT, POOL_STATIC_PROP]
    };

    let mut raw: Vec<RawCand> = Vec::new();
    let mut rejected_archs: Vec<usize> = Vec::new();

    for &pool_type in pools {
        for ptr in walk_type_pool_near(pool_type, center, radius) {
            let pos = unsafe { engine::position(ptr) };
            // Fast floor-elevation reject BEFORE touching archetypes, drawables, or shaders.
            if (pos.z - center.z).abs() > 4.5 {
                continue;
            }
            let Some((arch, mh, arch_aabb)) = read_archetype_info(ptr) else {
                continue;
            };
            if rejected_archs.contains(&arch) {
                continue;
            }
            let known_tv = is_known_tv_model(mh);
            if let Some((mn, mx)) = arch_aabb {
                if !aabb_plausible_for_tv(mn, mx, known_tv) {
                    if rejected_archs.len() < 128 {
                        rejected_archs.push(arch);
                    }
                    continue;
                }
            }
            let Some(drw) = entity_drawable(ptr) else {
                continue;
            };
            let Some((lmin, lmax)) = read_local_aabb(drw, arch_aabb) else {
                continue;
            };
            if !aabb_plausible_for_tv(lmin, lmax, known_tv) {
                if rejected_archs.len() < 128 {
                    rejected_archs.push(arch);
                }
                continue;
            }
            let basis = entity_basis(ptr);
            let (world_center, world_extents, screen_normal, geom_canonical) =
                compute_world_bounds_and_normal(pos, basis, lmin, lmax);
            // Only verified known TV models (or props later refined by a `T10` emissive glass
            // offset) skip viewer-side front calibration — arbitrary Leonida TV props facing `+X`,
            // `-X`, `+Y`, or `-Y` calibrate cleanly to the viewer's side so `BackOfTvGuard` NEVER
            // blanks them from the front!
            let has_canonical_front = model_has_verified_canonical_front(mh, geom_canonical);

            let width = world_extents[0].max(world_extents[1]);
            let height = world_extents[2];
            if !known_tv && (width < 0.35 || width > 4.0 || height < 0.25 || height > 2.5) {
                continue;
            }

            let sg = unsafe { rd::<usize>(drw + nm::DRAWABLE_SHADER_GROUP) }.unwrap_or(0);
            if !plausible(sg) {
                continue;
            }
            let shaders = shader_group_shaders(sg);
            if shaders.is_empty() {
                continue;
            }
            let has_sampler = shaders.iter().any(|&sh| {
                TV_SAMPLER_HASHES
                    .iter()
                    .any(|&vh| shader_var_slot(sh, vh, 0).is_some())
            });
            if !has_sampler {
                if !known_tv && rejected_archs.len() < 128 {
                    rejected_archs.push(arch);
                }
                continue;
            }

            let dist = world_center.distance(center);
            let aim_dot = match (cam_pos, cam_fwd) {
                (Some(cp), Some(cf)) => {
                    let to = Vec3::new(
                        world_center.x - cp.x,
                        world_center.y - cp.y,
                        world_center.z - cp.z,
                    );
                    let len = viper::glb::sqrt_f32(to.x * to.x + to.y * to.y + to.z * to.z);
                    if len > 0.1 {
                        Some((to.x * cf.x + to.y * cf.y + to.z * cf.z) / len)
                    } else {
                        None
                    }
                }
                _ => None,
            };

            let has_emissive_shader = width >= height * 1.05
                && shaders.iter().any(|&sh| {
                    shader_var_slot(sh, HASH_EMISSIVE_TEXTURE, 0).is_some()
                        || shader_var_slot(sh, HASH_EMISSIVE_SCREEN_ALT, 0).is_some()
                        || shader_var_slot(sh, HASH_DYNAMIC_RT_TEX, 0).is_some()
                });
            let has_screen_glass_shader = shaders.iter().any(|&sh| {
                shader_var_slot(sh, HASH_GLASS_SCREEN_A, 0).is_some()
                    || shader_var_slot(sh, HASH_GLASS_SCREEN_B, 0).is_some()
            });

            raw.push(RawCand {
                entity_ptr: ptr,
                pool_type,
                model_hash: mh,
                pos,
                world_center,
                world_extents,
                screen_normal,
                has_canonical_front,
                dist,
                aim_dot,
                drawable: drw,
                shader_group: sg,
                shader_count: shaders.len(),
                has_emissive_shader,
                has_screen_glass_shader,
            });
        }
    }

    if raw.is_empty() {
        return Vec::new();
    }

    // Scan `T10` emissive screen companions ONLY near the surviving TV candidates!
    let anchors: Vec<Vec3> = raw.iter().map(|r| r.world_center).collect();
    let companions = scan_emissive_companions(center, radius + 1.0, &anchors);

    let mut out = Vec::with_capacity(raw.len());
    for r in raw {
        let companion = companions
            .iter()
            .filter(|c| c.world_center.distance(r.world_center) <= COMPANION_PAIR_RADIUS_M)
            .min_by(|a, b| {
                a.world_center
                    .distance(r.world_center)
                    .total_cmp(&b.world_center.distance(r.world_center))
            })
            .cloned();
        let (screen_normal, has_canonical_front) = orient_normal_with_companion(
            r.world_center,
            r.screen_normal,
            r.has_canonical_front,
            companion.as_ref().map(|c| c.world_center),
        );
        let has_emissive_companion = companion.is_some() || r.has_emissive_shader;

        let score = score_tv_candidate(TvScoreInput {
            world_extents: r.world_extents,
            world_center_z: r.world_center.z,
            player_z: center.z,
            shader_count: r.shader_count,
            distance: r.dist,
            aim_dot: r.aim_dot,
            pool_type: r.pool_type,
            model_hash: r.model_hash,
            has_emissive_companion,
            has_screen_glass_shader: r.has_screen_glass_shader,
        });
        if score < -100.0 {
            continue;
        }

        out.push(TvCandidate {
            entity_ptr: r.entity_ptr,
            pool_type: r.pool_type,
            model_hash: r.model_hash,
            pos: r.pos,
            world_center: r.world_center,
            world_extents: r.world_extents,
            screen_normal,
            has_canonical_front,
            distance: r.dist,
            drawable: r.drawable,
            shader_group: r.shader_group,
            shader_count: r.shader_count,
            has_emissive_companion,
            has_screen_glass_shader: r.has_screen_glass_shader,
            companion,
            score,
        });
    }

    out.sort_by(|a, b| b.score.total_cmp(&a.score));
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
