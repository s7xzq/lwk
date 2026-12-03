# lowkey

A tiny background music player for gaming, written in Rust with a clickable UI. It streams audio only (never video) from YouTube and SoundCloud, saves MP3s for offline use, and keeps its CPU, GPU, memory and network footprint as close to zero as it can.

See `README.txt` for the user guide: setup, keys, hotkeys, settings and troubleshooting.

## How it works

lowkey is a thin desktop UI on top of tools that already do the heavy lifting well:

| Piece | Job |
|---|---|
| **lowkey** (this program) | window (Slint, software renderer), queue, library, global hotkeys, settings |
| **mpv** | audio playback, run hidden with `--no-video` and controlled over its JSON IPC (a named pipe on Windows) |
| **yt-dlp** (+ **Deno**) | search, stream resolution, MP3 downloads |
| **ffmpeg** | MP3 conversion for downloads |
| **curl** (built into Windows) | SoundCloud playlist/people search and bulk song details, via SoundCloud's API with the key yt-dlp caches |

Design choices that keep it light:

- The UI uses Slint's software renderer: no GPU, no OpenGL/Vulkan code in the binary. It reuses the previous frame and repaints only the changed rectangles, so the once-a-second clock update redraws just the clock and progress bar. Nothing is drawn while minimized.
- Everything runs on the UI thread in response to events. mpv's control pipe is owned by one small thread that never blocks the UI. The playback clock runs locally between occasional position checks with mpv, and its 1-second timer only runs while a song is playing.
- mpv runs with `--no-config`, a 12 MiB cap on stream buffers (1 MiB back-buffer), single-threaded audio decoding, a 250 ms audio buffer, and its built-in UI/video/subtitle/art features switched off. Its IPC thread uses Windows overlapped named-pipe I/O (`WaitForMultipleObjects`), sleeping with **0 wakeups/sec** until a command or mpv event arrives.
- lowkey is Windows-only: it enables Windows Efficiency Mode (EcoQoS / E-core steering), timer-resolution throttling, low memory priority, minimize-to-system-tray with working-set trimming (0 UI wakeups/sec while hidden), and 15 s delayed IDLE-priority prefetch.
- The next song's stream link is resolved in the background, so songs change over with no gap. Expired links fall back to normal resolution automatically.
- Songs you've saved are played from disk instead of streamed.
- Browsing (search, playlists, profiles, load more) runs on short-lived background threads; the UI thread never blocks. SoundCloud playlist songs arrive with full details in one bulk request per 50 songs rather than one yt-dlp run per song.

## Building

**Windows:** install Rust from https://rustup.rs (it walks you through the Visual C++ build tools), then run:

```
cargo build --release
```

The exe ends up in `target\release\lowkey.exe`.

## Layout

```
ui/app.slint     the UI (Slint markup) and icons
src/main.rs      startup
src/engine.rs    state, queue logic, mpv events, prefetch, UI updates
src/mpv.rs       mpv process + JSON IPC on its own thread
src/stats.rs     live memory/CPU readout for the Settings page
src/ytdlp.rs     search, playlist/profile listing, stream resolution, downloads
src/sc.rs        SoundCloud API lookups yt-dlp doesn't offer (playlist/people search, bulk track details)
src/library.rs   scanning saved music
src/hotkeys.rs   global hotkeys (RegisterHotKey)
src/tools.rs     finding/installing mpv, yt-dlp, Deno, ffmpeg
src/tray.rs      Windows system tray icon and popup menu
src/platform.rs  priority, EcoQoS, memory trim, job object, hidden windows
src/config.rs    lowkey.conf + remembered state
```
