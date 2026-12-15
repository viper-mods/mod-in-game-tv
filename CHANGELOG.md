# Changelog

## v0.1.0

- **Initial release of In-Game TV for GTA VI.**
- **Native RAGE9 Double-Buffered Dynamic GPU Texture Engine**: Allocates a live double-buffered pair of native `SgaImage` GPU textures (`SgaImage_Create` + `SGA_IMAGE_MAP` / `SGA_IMAGE_UNMAP`, zero vtable hooks, zero conflicts with phone surfaces) and binds them directly onto in-world TV prop shaders across VIctory, Vodka/LARP, and all supported runtimes.
- **Live Emulator & Desktop Window Capture**: Dynamically enumerates open Windows desktop windows (`EnumWindows`), prioritizing emulators (**PCSX2**, **RetroArch**, **PPSSPP**, **Dolphin**, **RPCS3**, **DuckStation**, **Ryujinx/Eden/Sudachi/Yuzu**, **Cemu**, **Xemu**, **mGBA**, **melonDS**) and media players/browsers (**VLC**, **mpv**, **Chrome**, **Edge**, **Firefox**, **Brave**, **YouTube**, **Twitch**, **Plex**, **Jellyfin**), and captures frames asynchronously on a background thread (`PrintWindow(PW_RENDERFULLCONTENT)` with `BitBlt` fallback) at 15–60 FPS.
- **Interactive Focus / Emulator Pass-Through Mode**: Smoothly aims a living-room camera at the locked TV while suppressing GTA VI gameplay/camera controls so your controller drives an emulator (like PCSX2 playing GTA Vice City Stories) right on Jason's TV.
- **Local Media Slideshow & VSRF Shared-Memory Stream**: Built-in `no_std` PNG/JPEG decoder and slideshow for `<game>/mods/tv_media/`, plus a dedicated `<game>/tv_surface.shm` (`VSRF` v1) consumer for external FFmpeg/mpv/CEF/web stream producers without conflicting with `phone_surface.shm`.
- **Built-In Leonida Broadcast Channels**: Live animated *Vice City Synthwave*, *SMPTE HD Test Card*, and *Leonida 24/7 News & Weather* (synced to in-game time of day and weather).
- **Smart In-World TV Targeting & Picture-in-Picture**: Aim-aligned & geometric TV prop finder, per-shader screen-glass selector (remembered per prop model), safehouse TV teleports (starting with Jason's House), Picture-in-Picture / Cinema Wall fallback, Fit/Fill/Stretch aspect modes, brightness control, optional retro CRT scanlines, clean vanilla TV restore on toggle/unload, and a custom VIper Launcher HTML settings UI (`viper_in_game_tv.ui.html`).
