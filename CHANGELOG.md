# Changelog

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
