# Changelog

## v0.1.17

- **True Foreground Menus Above Live Background PiP (`DRAW_LIST` Native Z-Ordering + Optional Dim Overlay)**:
  - Discovered the exact Scaleform z-order mechanism in GTA VI 1.0.2.1 (`g::DRAW_LIST` ascending `mc::ORDER`): VIper Mod Menus render at `ORDER_ON_TOP = 0x4000_0000`, GTA VI's native Pause Menu / Map renders below `~1_000_012`, and `ImageRuntime` (`viper_images_<slot>`) also registered at `0x4000_0000` (causing it to paint over menus).
  - Re-orders `in-game-tv`'s own `viper_images_<slot>` `MovieComponent` cleanly inside `g::DRAW_LIST` under `g::DRAW_LIST_LOCK`:
    - **Gameplay & VIper Mod Menus (`!focus_mode`)**: `0x3FFF_F000` (`ORDER_PIP_BELOW_VIPER_MENUS`) — strictly ABOVE gameplay HUD and strictly **BELOW** every VIper Mod Menu (`0x4000_0000`), so menus render natively in the foreground directly on top of the live playing PiP window (and you can watch PiP reposition/resize live behind the menu!).
    - **GTA VI Pause Menu / Map (`!focus_mode`)**: `0` (`ORDER_PIP_BELOW_PAUSE_MENU`) — strictly **BELOW** GTA VI's native Pause Menu & Map!
    - **Focus Mode (`focus_mode`)**: `0x4000_0001` (`ORDER_PIP_FOCUS`) — jumps cleanly back on top for Focus Theater Zoom!
  - Added **`PiP Behind Menus`** setting (`Dimmed (Background)` default with a crisp ~57% dark scrim `TV_PIP_MENU_DIM_ID` over ONLY the PiP rect for maximum menu readability at 0 ms CPU cost & zero impact on the 3D TV, `Full Brightness (Background)`, or `Hide While Menu Open`) in both the in-game menu and `viper_in_game_tv.ui.html`.

## v0.1.16

- **Fixed: Menus Are Never Covered or Cut Off by PiP Windows (Unless in Focus Mode)**:
  - Because VIper's `ImageRuntime` (`Game::show_image`) composites in Scaleform scene `slot + 0x100` above VIper's Mod Menu (`slot`) and GTA VI's native Pause Menu / Map, `in-game-tv` now automatically yields (hides) PiP instantaneously whenever **ANY** VIper Mod Menu (`TvMenu` or `viper_rt::bus::any_menu_blocking`) OR GTA VI's native Pause Menu / Map (`GamePauseWatch` on `GET_GAME_TIMER`) is open while outside Focus Mode, and restores PiP on the exact frame the menu closes — while keeping the 3D in-world TV and capture pipeline running smoothly uninterrupted!
  - In **Focus Mode**, PiP Focus Theater Zoom remains visible and uninterrupted.

## v0.1.15

- **Fixed: Focus Mode With PiP Active Now Cleanly Zooms PiP Instead of Yanking to the Locked 3D TV**:
  - Migrated the Focus PiP Zoom setting to clean key **`pip_focus_zoom`** (default **`true`**), ignoring stale `focus_theater_overlay = false` entries saved by `v0.1.13` so every upgrading user gets the exact right behavior out of the box: **PiP ON -> Focus zooms PiP into 88% Theater** (destroying any active 3D TV focus camera!), **PiP OFF -> Focus zooms straight onto the real 3D TV** (zero 2D overlay!).
  - Also cleanly switches between PiP Focus Zoom and 3D TV Focus Camera if PiP is toggled while already in Focus Mode.
- **Fixed: Hotel TV (`0x2edb4c399c8bfad6`) & Other 7-Shader Leonida TVs Timing Out While Still Bound**:
  - Diagnosed from live Hotel TV logs (`TV #fad6 (7 sh)`, `slots=13, comp=11`): non-Jason 7-shader TVs previously fell through `select_shader_indices_for_model` and bound ONLY `sh[5]` (dark reflective outer glass coat, 2 slots) + `T10` (`11` slots) — so when GTA VI's native TV script turned off `T10` after ~30 seconds, the Hotel TV went dark even while `alive=true`!
  - Added **`MODEL_HOTEL_TV` (`0x2edb4c399c8bfad6`)** to verified Leonida TV models and upgraded shader auto-selection to **`ShaderRole` classification** (`ActiveDisplay`, `PanelDiffuse` widescreen texture detection, `GlassCoat`, `Casing`) so **BOTH** the Hotel TV AND every other 7-shader flatscreen / widescreen multi-shader TV across Leonida automatically bind their permanent front display panel (`sh[2]` / `ActiveDisplay` / `PanelDiffuse`) instead of dark outer glass `sh[5]` alone!
  - Appended live TV state (`tv`, `slots`, `comp`, `blank`, `hdr`) to the existing 10 s capture perf heartbeat and shader role tags (`A/P/G/C`) to bind diagnostics.

## v0.1.14

- **Best-of-Both-Worlds Focus Mode (PiP ON -> Zooms PiP; PiP OFF -> Zooms Real 3D TV)**:
  - Defaulted `focus_theater_overlay` to **`true`**: when Picture-in-Picture is **Off**, Focus Mode zooms straight onto the real 3D in-world TV with zero 2D overlay; when Picture-in-Picture is **On** (any of the 5 positions), Focus Mode automatically zooms the PiP into centered 88% Focus Theater instead of yanking the 3D camera onto an in-world TV! (Users can still toggle `Focus Theater 2D Overlay` Off anytime.)
- **Fixed Other TVs Across Leonida Disconnecting or Dropping Screens in Different Areas**:
  - **Viewer-Calibrated Front Normal for All Leonida TVs**: `BackOfTvGuard` previously assumed every prop with `ly < lx` faced `-basis[1]` like Jason's TV, causing non-Jason TVs authored facing `+basis[1]`/`+X`/`-X` to be falsely blanked from the front! Now only verified known TVs (or props refined by a `T10` emissive glass offset) skip viewer-side calibration — every other TV prop in Leonida calibrates its front normal dynamically from the viewer/camera side on bind so the front always stays lit while walking behind still cleanly blanks the back.
  - **Stationary Re-Acquire Burst (`rebind_retry_until_ms`)**: Previously, if a TV drawable/entity hiccuped (`NeedsRebind`) while you stood still watching it, the 4 m movement gate in `should_run_ambient_tv_scan` prevented re-binding until you walked 4 m away! Now a `6 s` stationary retry burst (`450 ms` cadence) auto-recovers any hiccuping TV in `< 0.5 s` while standing still.
  - **Graceful `T10` Companion Detach**: When an optional `T10` emissive screen companion despawns while the main TV prop is still live, only the dead companion's slots are detached — keeping the main TV playing with zero disconnect or flicker.
  - **Multi-Area TV Switching & Out-of-Range Release**: Automatically releases any TV once you walk/drive `> 18 m` away (even if previously manually locked) and uses distance-aware switching (`should_upgrade_or_rebind_tv_with_dist`) so walking from Jason's house or one room to another TV in a bar/motel/club seamlessly switches onto the TV right in front of you (with explicit disconnect/rebind diagnostic reason logging).

## v0.1.13

- **Fixed: Focus / Zoom Mode No Longer Draws a Giant 2D PiP Overlay Over the 3D TV When PiP Is Off**:
  - Retired the legacy `FocusCrisp` (`TV_WORLD_SCREEN_ID`) 2D Scaleform overlay over the 3D TV and automatically migrated any stale `render_mode = "focus_crisp"` configs back to the true 3D TV model (`WorldShader`), so zooming in on the TV with PiP Off ALWAYS shows the live HDR picture directly on the 3D TV glass with zero 2D overlay!
  - Made the centered 88% **Focus Theater 2D Overlay** strictly **opt-in** (`focus_theater_overlay`, **OFF by default** in both the in-game menu and `viper_in_game_tv.ui.html`), and strictly gated so it **NEVER** triggers when Picture-in-Picture is Off.

## v0.1.12

- **Fixed Picture-in-Picture Positioning & Sizing Across 1080p, 1440p, and 4K + All 5 Positions**:
  - Diagnosed the exact coordinate bug: Scaleform's `SfMovieView` stage (`viper_rt::ui::ui_size()`) uses native viewport pixels (`2560×1440` on 1440p, `3840×2160` on 4K), so hardcoded `1920×1080` coordinates placed `Top-Right` (`x=1384`) dead-center on 4K and `Center` (`x=320`) in the top-left!
  - Replaced hardcoded 1080p PiP coordinates with live `ui_size()`-scaled layout across **all 5 anchor positions** (**Top-Left**, **Top-Right**, **Bottom-Left**, **Bottom-Right**, and **Center**), with consistent ~32% viewport height sizing, symmetric margins, and full-stage Focus Theater Zoom + dimmed backdrop. Simultaneous PiP + 3D TV continues working seamlessly.
- **Fixed Aspect Ratio Visibly Applying to BOTH the 3D TV & PiP**:
  - Upgraded **Aspect Ratio** to 5 visibly distinct modes: **`Auto (Fit Source)`**, **`16:9 Widescreen`**, **`4:3 Classic`** (jet-black side pillars on 16:9 3D TV, 4:3 frame in PiP-only), **`21:9 Cinema`** (cinema letterbox bars on 16:9 3D TV, 21:9 frame in PiP-only), and **`Fill / Zoom (Crop)`** (center-crops non-16:9 sources and applies a clean `1.25×` zoom crop on 16:9 emulator windows with baked-in bars).
  - Added `pip_full_bleed` coordination so PiP-only reshapes cleanly to `4:3`/`21:9` borderlessly while simultaneous 3D TV + PiP avoids double-squashing.
- **3D TV Speed Matching PiP Speed**:
  - Switched main-loop scheduling from `g.every(16, ...)` to `g.every(0, ...)` to eliminate 60 Hz → 30 Hz beat-frequency frame skipping.
  - Added zero-syscall `ActiveTvBinding::update_image_fast` (`< 1 µs` per frame vs ~500 `VirtualQuery` syscalls/sec on 3D TV flips), keeping full pool/memory integrity validation on the periodic `350 ms` `check_health()` cadence.
  - Expanded full-speed `60 FPS` 3D TV radius from `8 m` to `14 m` (and `30 FPS` from `14–18 m`).
- **True HDR Emissive Glow on 3D TV (Replaced Washed-Out Shadow-Lift Brightness LUT)**:
  - Replaced the `sqrt`-based shadow-lifting brightness LUT (which washed blacks into grey haze) with a **contrast-preserving black-anchored brightness curve** (`100%` default identity; deep blacks stay inky black even at `150–300%`).
  - Added **`TV Emissive Glow (HDR)`** (`Off / Soft 2.2× / Vivid 3.8× (Default) / High 6.0×`) backed by a dedicated **`DXGI_FORMAT_R16G16B16A16_FLOAT` (`0x0A`) linear-HDR `SgaImage` double-buffer** for the 3D TV (with precomputed zero-float-math `t^2.25 * gain` FP16 LUT, `SGA_IMAGE_MAP` pitch validation, silent fallback to `0x1C` if rejected, and PiP kept on crisp `0x1C` SDR), plus re-enabled `T10` emissive companion binding on Jason's TV (still cleanly front-only via `BackOfTvGuard`).

## v0.1.11

- **Restored True 3D TV Model (`3D TV Model (In-World)`) as Default — Eliminated Floating HUD Mini-PiP**:
  - Fixed `v0.1.10`'s `CrispScreen` mode appearing attached to the player's HUD like a floating mini-PiP (caused by Scaleform `ImageLayer` rendering in the 2D HUD pass on top of Jason's body/world, destroying/reloading its `Loader` on every >1.5 px camera move, and hardcoding `1920×1080` instead of live `ui_size()`).
  - Default render mode is now **`3D TV Model (In-World)`** (`TvRenderMode::WorldShader`, auto-migrating legacy `"crisp"` configs) so the live stream is 100% physically attached to the 3D TV prop with true perspective and GPU depth occlusion behind Jason, chairs, and walls.
  - Replaced always-on 2D HUD projection with opt-in **`3D TV + Crisp Focus Overlay`** (`TvRenderMode::FocusCrisp`): renders on the real 3D TV model while walking around in 3rd-person, and switches to a pixel-locked, `ui_size()`-scaled post-TAA overlay ONLY while stationary in settled Focus / Emulator Mode (`!cam.is_blending()`, PiP off).
- **Fixed Back-of-TV Rendering on `WorldShader` (`Hide Back of TV (Front-Only)`, Default ON)**:
  - On `Jason TV #868e` (`0x5e8929157760868e`), `Shader #2 of 7` (`sh[2]`) maps UVs onto both the front screen and rear surface. Added zero-rebind **Front-Only Back-of-TV Gating** (`ActiveTvBinding::set_backface_blanked` + `resolve_tv_front_normal` + `should_blank_back_of_tv` with `±3 cm` hysteresis): walking behind the TV instantly restores the vanilla dark plastic texture on the back casing while keeping the TV lock & streaming refs intact, and walking back in front restores the live video in `< 0.005 ms`!
  - Resolves each TV's authoritative room-facing front normal once on lock using canonical `-basis[1]`, `T10` companion offset, `Hits::MAP` room-clearance raycasts (for hotel/motel window TVs), and live `Flip Focus Side` override, and logs `LOD0` geometry-to-shader mappings once per lock.
- **Brighter In-World TV Picture with Soft-Shoulder Highlight Protection**:
  - Restored default brightness to **`145%`** (`BRIGHTNESS_DEFAULT = 145`) with an upgraded soft-shoulder shadow/midtone lift LUT that lifts dim indoor ACES-tonemapped PBR midtones without harsh white clipping (keeping both the 3D TV model and PiP crisp and colorful).

## v0.1.10

- **NEW Default Render Mode: Crisp Front Screen (Post-TAA, Zero Ghosting, Full Vivid Brightness)**:
  - Solves the root cause of TAA/DLSS/FSR temporal ghosting, slow-motion smearing, ACES PBR glass darkening, and back-of-TV bleed on static TV prop shaders by projecting the live 60 FPS `SgaImage` post-TAA onto the exact 3D front bezel of the locked TV prop (matching PiP's instant responsiveness and vivid brightness!).
  - **Strictly Front-Side Only**: Back-face culled (`dot(to_cam, front_normal) >= 0.42`) so the video NEVER appears on the back of the TV, with `Hits::MAP` wall/door occlusion raycasting (never bleeds through walls/floors) and integer-pixel jitter stabilization (`1.5 px` deadzone for zero Scaleform `Loader` flicker).
  - **Works Immediately Even When GTA VI's Vanilla TV Is OFF**: No need to press GTA VI's native "Turn on TV" prompt, and GTA VI's native TV script can never dim or time out the display!
- **Optional `World Shader (PBR Prop)` Mode Preserved & Polished**:
  - Switchable anytime via **Picture, PiP & Performance -> TV Render Mode** (or `viper_in_game_tv.ui.html`).
  - Eliminated redundant `T10` companion double-binding on `Jason TV #868e` (`0x5e8929157760868e`) when `Shader #2 of 7` (`sh[2]`) is already bound in `AutoScreen`.

## v0.1.9

- **Auto-Bind `Shader #2 of 7` on Jason's Living Room TV (`0x5e8929157760868e`)**:
  - `Auto (Screen Only)` now automatically binds `Shader #2 of 7` (0-based shader index `2` — the actual front display panel on `Jason TV #868e`, leaving the dark reflective outer glass `sh[5]` and plastic casing untouched) on first lock, with zero manual shader cycling needed!
- **Real-Time 60 FPS Screen Capture (Eliminated Slow-Motion Playback)**:
  - **Fastest Capture Path First**: Prioritizes direct single-call `DesktopBitBlt` (`GetDC(NULL)` straight into the DIB section at ~1–3 ms for true 60 FPS when visible on screen / 2nd monitor), with seamless fallback to `PrintWindow(PW_CLIENTONLY | PW_RENDERFULLCONTENT)` (capturing directly into `dst_dc` when 1:1!) when occluded on a single monitor.
  - **Switched `StretchBlt` from `HALFTONE` to `COLORONCOLOR`** (~10× faster scaling, eliminating 20–35 ms/frame software dithering).
  - **Eliminated Per-Frame `SendMessageTimeoutW` Stalls**: Throttled window-responsiveness probes from every single frame (~16 ms message-pump stall per frame against RetroArch!) to once every `1.5 s`.
  - **Strict Deadline Pacing + 1 ms Timer Resolution**: Replaced `.max(4)` post-capture sleep stacking (which rounded up to 15.6 ms on Windows!) with drift-free `compute_deadline_sleep_ms` (`0 ms` sleep whenever capture meets/exceeds budget) plus dynamic `winmm.dll` `timeBeginPeriod(1)` while capturing.
  - **Zero Main-Thread Beat-Frequency Skipping**: `TvSource::Capture` & `Vsrf` now drain & upload every newly captured frame on the exact tick it arrives (default `60 FPS`, full-FPS range expanded to `8 m` + Focus/PiP), paired with a zero-allocation packed `u32` 1:1 BGRA→RGBA fast path and periodic capture throughput logs (`fps`, `cap_ms`, `conv_ms`, `method`).

## v0.1.8

- **Default TV Power OFF on Launch (`auto_power_on = false`) & Instant Toggle Feedback**:
  - Separated live session **TV Power** (always starts `OFF` on launch for zero boot scan and `0.0 FPS` idle impact) from the optional **Auto Power On at Launch** setting (default `OFF` in both the in-game menu and `viper_in_game_tv.ui.html`), so toggling TV Power ON during a session never forces auto-start on the next launch.
  - Added clear status toast notifications whenever **TV Power** is toggled ON/OFF.
- **Eliminated 1.1–1.4 Second TV Scan Freezes (< 5 ms Scan & < 0.2 ms Cached Re-Lock)**:
  - Replaced the 48-offset brute-force `entity_drawable` scan (~240,000 `VirtualQuery` syscalls in cluttered interiors!) with a single-read `CBaseModelInfo` (`archetype`) AABB + known-TV model hash pre-filter, duplicate-archetype skip cache, 2-pointer `entity_drawable` lookup (`dh` / `dh+0x08`), and candidate-anchored `T10` emissive companion matching.
  - Added O(1) cached TV entity re-lock (`try_revalidate_cached_tv`) so toggling **TV Power** OFF -> ON re-binds Jason's TV in `< 0.2 ms` with zero pool scan.
- **PiP Focus / Emulator Pass-Through Theater Zoom**:
  - When **Picture-in-Picture (PiP)** is active and you enter **Focus / Emulator Pass-Through Mode**, instead of aiming the 3D world camera at a TV prop, the PiP screen smoothly animates (`180 ms` cubic ease-out) into a crisp centered **88% 16:9 Theater view** (`1696×954`) over a dimmed backdrop with full controller pass-through, and smoothly shrinks back to corner PiP on exit (`Esc` or hold `L3+R3`).
- **Fixed Brighter In-World TV Picture (50%–300% Gamma-Lift LUT) & Direct `grcInstanceData` Slot Addressing**:
  - Fixed `grcInstanceData` slot addressing to index `data + slot * 8` directly (matching GTA VI 1.0.2.1's `GRC_INSTANCE_GET_TEXTURE_VIEW`: `mov rax, [rcx + rdx*8]`), added `HASH_ALT_DIFFUSE` (`0x0149_D3C3`), optimized `check_health()` to zero allocations, and added one-shot shader/format diagnostics on bind.
  - Replaced linear `50–150%` brightness with a fast 256-byte shadow/midtone gamma-lift LUT (`50%–300%`, default **`140%`**, 9-bit `BlitParams` packing, and persisted `desired_blit_params` across worker restarts) so reflective ACES-tone-mapped TV glass looks bright and vivid instead of subdued.
- **Fixed False `capture stall` Reset on Power Toggle & Idle Wake**:
  - Armed a clean `4.0 s` warmup grace window (`should_trigger_capture_stall`) whenever capture resumes from Power OFF, `> 18 m` Idle sleep, window switch, or Alt-Tab back so freshly started capture threads never falsely trigger `capture stall — resetting surfaces`.

## v0.1.7

- **Major Performance Overhaul: 0.0 FPS Idle Overhead & 5–10× Lower Active Main-Thread CPU Cost.**
  - **Strict Zero-Cost Idle Gate**: When `TV Power` is OFF, returns on line 1 of `tick()` with zero Win32, entity, or GPU calls. When `TV Power` is ON with no bound TV (and PiP OFF) OR the player is `> 18 m` away from the locked TV, sleeps the background capture thread, skips broadcast rendering, and performs zero `SGA_IMAGE_MAP` / `UNMAP` GPU uploads.
  - **Movement-Gated Ambient TV Discovery**: When no TV is bound, ambient scans now run at most every `3.5 s` AND only after moving `>= 4 m` (eliminating continuous entity-pool walks when standing outdoors or in TV-less rooms).
  - **100% Off-Thread Pixel Resize & BGRA→RGBA Conversion + Zero-Copy Handoff**: Moved all `960×540` aspect Fit/Fill/Stretch scaling, brightness, CRT scanlines, and BGRA→RGBA conversion onto the background capture thread (`prepare_captured_rgba`), switched `TripleBuf` handoff to O(1) pointer swap (`read_latest_mut` — eliminating the 2 MB/frame main-thread memcpy), and switched `TvGpuSurface` to burst `copy_nonoverlapping` into `SgaImage` (eliminating 2,073,600 byte-by-byte writes/frame to uncached D3D12 write-combined upload memory).
  - **Eliminated 60 Hz PEB Walks & Per-Frame Shader Allocations**: Cached `GetForegroundWindow` / `GetWindowThreadProcessId` function pointers in atomics and throttled focus polling to 6 Hz (`150 ms`), removed per-slot `shader_group_shaders` heap allocations from 30–60 FPS `ActiveTvBinding::update_image_ex`, added frame-generation dedup (`should_upload_frame_gen`) so unchanged frames never re-upload, and added distance-adaptive FPS throttling (`30 FPS` within `6 m` / Focus / PiP, `15 FPS` at `6–18 m`, `0 FPS` beyond `18 m`).

## v0.1.6

- **Fixed: 1.5-second RetroArch screen timeout & hardware-emulator capture blackouts (even while visible on screen or across Alt-Tab).**
  - Removed the 45-frame (~1.5 s) timeout in `BlackFrameFilter` that previously overwrote a live emulator stream with solid black — once an emulator frame is captured, the last good frame is held cleanly across any DWM/Alt-Tab black frames while periodically rebuilding capture surfaces (`GetDC(NULL)` screen-compatible bitmaps, immune to RetroArch `CS_OWNDC` swapchain resets).
  - Upgraded `WindowCapturer` to a 5-tier cascade: `PrintWindow(PW_CLIENTONLY | PW_RENDERFULLCONTENT)`, `PrintWindow(PW_RENDERFULLCONTENT)`, **Visible Desktop Screen-Rect `BitBlt`** (`GetDC(NULL)` + `ClientToScreen` + 2-of-3 `WindowFromPoint` / `GetAncestor` unoccluded check — captures hardware-accelerated Vulkan/D3D12/D3D11/GL/Mist RetroArch windows on screen or a 2nd monitor even while GTA VI has focus!), `PrintWindow(0)`, and foreground `BitBlt`.
  - On Alt-Tab back (`game regained focus`), immediately re-locks onto the nearby TV if unbound and logs concise capture/binding diagnostics.
- **Fixed: `grcInstanceData` texture-table dereference & eliminated 1-second recurring `slow TV scan` stalls.**
  - Fixed `bind_entity_shaders` and `slot_still_valid` to dereference `table = *(data + 0x10)` before indexing `table + slot * 8` (matching `viper::native_mesh`), ensuring accurate streaming-ref retention and slot validation.
  - Reordered `scan_nearby_tvs` to reject wrong-floor and non-TV-sized props **before** probing shader groups/samplers, widened `T10` emissive screen companion pairing to `0.85 m`, and replaced repeated 1-second full `T4`/`T12` scans while already locked onto a confirmed TV with a `< 2 ms` targeted `T10`-only companion probe (`find_companion_for_tv`).
  - Added rate-limited capture-method & binding-change logging (including `companion_slots` upgrades) with zero log spam.

## v0.1.5

- **Fixed: TV screen staying dark/invisible on first load until toggling TV power on and off again.**
  - `bind_candidate` now immediately seeds BOTH `SgaImage` double-buffer slots via `SGA_IMAGE_MAP` / `SGA_IMAGE_UNMAP` before binding so the TV shader never points at an unmapped black SRV on startup.
  - Added automatic post-bind verification (`+450 ms`, `+1400 ms`) and live shader-slot integrity checking (`ActiveTvBinding::check_health`), automatically restoring overwritten shader slots (from GTA VI's streaming/TV script) and automatically upgrading the binding as soon as a late-streaming or respawned `T10` emissive screen companion appears.
- **Fixed: Alt-Tab immediately killing the TV screen until manually power-cycling the TV.**
  - Added non-blocking foreground focus-transition tracking (`GetForegroundWindow` via PEB, zero static imports) with staggered auto-recovery pulses (`+0 ms`, `+350 ms`, `+1000 ms`) on Alt-Tab back: rebuilds GDI capture surfaces, force-reuploads the latest/held frame through `SGA_IMAGE_MAP`/`UNMAP` (recreating `SgaImage` automatically if mapping fails), and force-reasserts every TV + `T10` shader slot.
  - Added `BlackFrameFilter` (`8×8` pixel check) in `WindowCapturer` so transient all-black DWM / `PrintWindow` frames during Alt-Tab hold the last good RetroArch/emulator frame instead of blanking the TV, stopped `BitBlt` fallback from capturing black occluded background windows, pruned dead HWNDs instead of looping on them when an emulator recreates its window, and auto-reattached by preferred app name (`RetroArch`, `PCSX2`, etc.).
- **Added RetroArch background-input tip** (`pause_nonactive = "false"`, `input_joypad_background = "true"`) in the VIper Launcher settings UI (`viper_in_game_tv.ui.html`).

## v0.1.4

- **Fixed: Focus Camera zooming onto the back of TVs or clipping outside hotel windows.**
  - Fixed RAGE TV prop canonical front-normal sign (`-basis[1]` / `-Forward` instead of `+basis[1]` when `ly < lx`), plus `T10` emissive screen companion front-glass offset refinement.
  - Added **Smart Player-Side Auto-Facing**: when entering Focus Mode within 12 m of a TV, if the candidate normal points away from the player (`dot(front_normal, player_pos - tv_pos) < 0`), Focus Mode automatically orients to the player's room side so hotel/motel TVs backed against exterior windows never push the camera outside.
  - Added **Small-Room / Window-Safe Camera Distance & Raycast Clearance**: tightened the Focus Camera distance curve (`0.95–1.75 m`) and added `Game::raycast(..., Hits::MAP)` wall/window probes with a `0.28 m` safety margin (plus an open-room tiebreaker when edge-on or far) so the camera stays cleanly inside cramped motel/hotel rooms.
  - Made **Flip Focus Side (Front / Back)** apply live to the active Focus Camera (with a new optional unbound `flip_focus_side` action), reset stale `v0.1.3` flip-side overrides (`tv_flip_v2`), and turned the player directly toward Jason's TV on **Go to: Jason's Living Room TV**.

## v0.1.3

- **Fixed: Focus / Emulator Pass-Through no longer leaves the VIper Mod Menu open or traps controller input.**
  - Toggling **Focus / Emulator Pass-Through** ON from the VIper Mod Menu now immediately closes the menu (`menu.close()`) on the exact same tick, and `TvMenu::open` / `TvMenu::tick` enforce keeping the menu closed while Focus Mode is active so D-Pad, face buttons, and sticks never navigate or reopen the menu while playing PCSX2, RetroArch, Dolphin, or PPSSPP.
  - Added full controller exit support (**hold `L3 + R3` for `0.65 s`** across XInput, DualSense, GameInput, and GTA VI `PAD_DEVICES`) alongside **`Esc`** on keyboard and the `focus_tv` hotkey, with an on-screen hint (`"Focus / Emulator Pass-Through ON — Press Esc or hold L3+R3 to exit"`) and a brief exit grace window so releasing `Esc` or `L3 + R3` never opens GTA VI's Pause Menu or triggers Special Ability.
- **Fixed: Focus Camera facing the back of Jason's TV (VESA mount / power cord) instead of the front screen.**
  - `compute_focus_camera` now trusts the TV prop's canonical RAGE `+Forward` front normal (`basis[1]`, `+X` on Jason's 55" TV) instead of flipping behind the TV when the player stood on the rear side.
  - Updated **Go to: Jason's Living Room TV** teleport (`-2349.85, -5527.26, 7.02`) to drop you directly on the front screen side of Jason's TV, and added a per-model **Flip Focus Side (Front / Back)** toggle in **TV Target & Safehouses**.
- **Fixed: video texture overwriting the TV's back plastic casing, stand, and rear ports.**
  - Switched the default shader target to **`Auto (Screen Only)`** (`ShaderTarget::AutoScreen`), which detects dedicated front-screen glass / emissive display shaders (binding only `sh[5]` on Jason's 7-shader TV `0x5e8929157760868e`) and leaves the TV casing, vents, rear sticker, and stand completely untouched.

## v0.1.2

- **Fixed ~19-Second Game Freeze / Start-Menu Hang on Windows**:
  - **Root cause #1 (200,000+ `VirtualQuery` syscalls per TV scan)**: Replaced per-slot memory validation inside `walk_type_pool` with 64 KiB chunk-cached pool scanning (`walk_type_pool_near`) + early radius culling, reducing nearby TV scans from ~19 seconds on Windows 11 down to `< 1 ms` (~60,000× faster!).
  - **Root cause #2 (Start-Menu initialization & blocking window calls)**: `on_start` no longer allocates `SgaImage`, scans entity pools, or captures windows on the Start Menu or loading screens — the mod stays completely idle until the player has spawned in-world and settled for 1.5 s, and pauses window capture automatically whenever no TV or PiP surface is active.
  - **Root cause #3 (Desktop gadgets & Win32 capture blocking)**: Moved `EnumWindows` scanning completely off the game script thread onto the background worker thread, switched frame & window-list handoff to wait-free atomic triple-buffers (`TripleBuf<T>`), added a 50 ms `SendMessageTimeoutW(WM_NULL, SMTO_ABORTIFHUNG)` hang guard before `PrintWindow`, and filtered out desktop gadgets/widgets (`WS_EX_TOOLWINDOW`, `WS_EX_NOACTIVATE`, cloaked DWM windows, `< 320x240` widgets like `'All CPU Meter'`). Auto-pick now attaches only to genuine emulators, media players, or browsers (defaulting cleanly to the standby broadcast channel if none are open).

## v0.1.1

- **Fixed Real In-World TV Display (Jason's Living Room TV & Leonida TVs)**:
  - Fixed a bug in `v0.1.0` where prop bounds were read from the wrong offset and sorted without preserving vertical height or floor elevation — causing `Auto-Lock` to grab an under-floor prop (`z = 4.53m`) instead of Jason's actual 55" living-room TV (`model=0x5e8929157760868e` at `z = 6.62m`).
  - Now reads true `rmcDrawable` 3D bounding boxes (`+0x30/+0x40`), preserves vertical Z height (rejecting flat rugs/tables and strongly penalizing props on other floors), scans `T4` objects + `T12` static interior props + `T10` emissive screen overlays, and automatically pairs and binds co-located **`T10` emissive TV screen companions** (`DiffuseTex`, `EmissiveTexture`, `0xe5b043d3`) alongside the main TV screen glass so video displays brightly right on the real in-world TV.
  - Updated **Go to: Jason's Living Room TV** teleport to drop you directly in front of Jason's 55" living-room TV.
- **Fixed Focus Camera Framing**:
  - Focus / Emulator Pass-Through Mode now positions the camera strictly level at `screen_center.z` along the TV's screen normal on the viewer's side, looking dead-center at the TV's true 3D `rmcDrawable` bounding-box center (no longer pointing at the floor!).
- **Fixed Teleport / Stream-Out Crash on Bound TVs**:
  - Properly retains and releases RAGE9 streaming texture references (bit 63 on shader texture slots) via `streaming_tex_ref_addref` / `streaming_tex_ref_release` and performs O(1) entity pool + drawable + shader-group liveness checks before every frame update and restore, eliminating crashes when teleporting away from a bound TV.

## v0.1.0

- **Initial release of In-Game TV for GTA VI.**
- **Native RAGE9 Double-Buffered Dynamic GPU Texture Engine**: Allocates a live double-buffered pair of native `SgaImage` GPU textures (`SgaImage_Create` + `SGA_IMAGE_MAP` / `SGA_IMAGE_UNMAP`, zero vtable hooks, zero conflicts with phone surfaces) and binds them directly onto in-world TV prop shaders across VIctory, Vodka/LARP, and all supported runtimes.
- **Live Emulator & Desktop Window Capture**: Dynamically enumerates open Windows desktop windows (`EnumWindows`), prioritizing emulators (**PCSX2**, **RetroArch**, **PPSSPP**, **Dolphin**, **RPCS3**, **DuckStation**, **Ryujinx/Eden/Sudachi/Yuzu**, **Cemu**, **Xemu**, **mGBA**, **melonDS**) and media players/browsers (**VLC**, **mpv**, **Chrome**, **Edge**, **Firefox**, **Brave**, **YouTube**, **Twitch**, **Plex**, **Jellyfin**), and captures frames asynchronously on a background thread (`PrintWindow(PW_RENDERFULLCONTENT)` with `BitBlt` fallback) at 15–60 FPS.
- **Interactive Focus / Emulator Pass-Through Mode**: Smoothly aims a living-room camera at the locked TV while suppressing GTA VI gameplay/camera controls so your controller drives an emulator (like PCSX2 playing GTA Vice City Stories) right on Jason's TV.
- **Local Media Slideshow & VSRF Shared-Memory Stream**: Built-in `no_std` PNG/JPEG decoder and slideshow for `<game>/mods/tv_media/`, plus a dedicated `<game>/tv_surface.shm` (`VSRF` v1) consumer for external FFmpeg/mpv/CEF/web stream producers without conflicting with `phone_surface.shm`.
- **Built-In Leonida Broadcast Channels**: Live animated *Vice City Synthwave*, *SMPTE HD Test Card*, and *Leonida 24/7 News & Weather* (synced to in-game time of day and weather).
- **Smart In-World TV Targeting & Picture-in-Picture**: Aim-aligned & geometric TV prop finder, per-shader screen-glass selector (remembered per prop model), safehouse TV teleports (starting with Jason's House), Picture-in-Picture / Cinema Wall fallback, Fit/Fill/Stretch aspect modes, brightness control, optional retro CRT scanlines, clean vanilla TV restore on toggle/unload, and a custom VIper Launcher HTML settings UI (`viper_in_game_tv.ui.html`).
