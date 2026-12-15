# In-Game TV (GTA VI / VIper)

Stream **emulators** (play PCSX2 / *GTA Vice City Stories*, RetroArch, PPSSPP, Dolphin, RPCS3 on Jason's TV!), **desktop windows & web streams** (YouTube, Twitch, Plex, Jellyfin, VLC, mpv), **local media slideshows** (`mods/tv_media/`), **VSRF shared-memory video streams** (`tv_surface.shm`), or **built-in animated Leonida broadcast channels** directly onto Jason's safehouse TV and in-world TVs across Leonida.

## Features

- **Native RAGE9 Live GPU Texture Streaming**: Uses GTA VI's native double-buffered `SgaImage` allocation and `SGA_IMAGE_MAP` / `SGA_IMAGE_UNMAP` write-lock uploads — zero render-thread vtable hooks, zero conflict with phone surface mods, compatible across VIctory, Vodka/LARP, and all supported runtimes.
- **Live Emulator & Window Capture (15–60 FPS)**:
  - Runs off the main game thread so GTA VI stays smooth.
  - Auto-prioritizes **PCSX2**, **RetroArch**, **PPSSPP**, **Dolphin**, **RPCS3**, **DuckStation**, **Ryujinx**, **Cemu**, **Xemu**, **VLC**, **mpv**, and browsers (**Chrome / Edge / Firefox / Brave**).
  - Uses `PrintWindow(PW_RENDERFULLCONTENT)` with `BitBlt` fallback so hardware-accelerated emulators and browsers stay live even behind GTA VI.
- **Focus / Emulator Pass-Through Mode**:
  - Smoothly points a living-room camera at the locked TV and temporarily suppresses GTA VI controls so your controller drives your emulator directly while you watch it on Jason's TV.
- **Smart TV Targeting & Selective Screen-Shader Lock**:
  - **Lock TV I'm Looking At**, **Lock Nearest TV**, or **Cycle Nearby TV Candidates**.
  - On multi-material TVs (bezel + stand + screen glass), cycle **Screen Shader** to bind exclusively onto the glass screen; your choice is remembered per model.
  - Quick safehouse teleports: **Jason's House**, **Ch.4 Hotel Suite 701**, **Watson Bay Safehouse**, **Raul's Houseboat**, and **Big Day Motel**.
  - **Picture-in-Picture / Cinema Wall** fallback works anywhere (outdoors or inside vehicles) using the exact same live texture.
- **Local Media (`mods/tv_media/`) & VSRF (`tv_surface.shm`)**:
  - Drop `.png` / `.jpg` / `.jpeg` images in `<game>/mods/tv_media/` for a built-in slideshow.
  - Point external FFmpeg/mpv/CEF/Python producers at `<game>/tv_surface.shm` (`VSRF` v1 protocol) for zero-overhead 60 FPS video/web playback without touching `phone_surface.shm`.
- **Built-In Animated Broadcast Channels**:
  - *Vice City Retro Synthwave*
  - *SMPTE HD Signal Test Card*
  - *Leonida 24/7 Live News & Weather* (synced to in-game clock & weather)

## Controls

- **In-Game Menu**: Automatically assigned a free `F5`–`F12` key in the VIper Launcher's **Key Bindings** tab (or View + D-Pad Down on controller).
- **Quick Actions** (unbound by default; bind in **Key Bindings**): `toggle_tv`, `focus_tv`, `next_source`, `next_tv`, `teleport_jason_tv`.

## Playing PCSX2 / Emulators on Jason's TV

1. Open **PCSX2** (or RetroArch / PPSSPP / Dolphin / RPCS3) and load your game (e.g. *GTA: Vice City Stories*). Keep the emulator window open (unminimized; it can sit behind GTA VI).
2. In PCSX2/RetroArch settings, enable background controller input if you want to keep GTA VI focused while driving the emulator with your gamepad.
3. In GTA VI, open the **In-Game TV** menu → **TV Target → Teleport to Jason's House TV** (or walk up to any TV and pick **Lock TV I'm Looking At**).
4. Pick **Source → Window / Emulator Capture**, choose **PCSX2** from the **Select Window / Emulator** submenu, and optionally toggle **Focus / Pass-Through Mode** to sit back and play right on Jason's TV!

## Building

```sh
rustup target add x86_64-pc-windows-msvc
cargo test --lib
cargo build --release --locked
```
