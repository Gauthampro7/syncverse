# Syncverse

[![CI & Quality Gate](https://github.com/Gauthampro7/syncverse/actions/workflows/ci.yml/badge.svg)](https://github.com/Gauthampro7/syncverse/actions/workflows/ci.yml)
[![Windows Release](https://github.com/Gauthampro7/syncverse/actions/workflows/release-windows.yml/badge.svg)](https://github.com/Gauthampro7/syncverse/actions/workflows/release-windows.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust 2021](https://img.shields.io/badge/Rust-2021%20Edition-orange.svg)](https://www.rust-lang.org/)

> **Ultra-Efficient Standalone Desktop Media Player & Long-Distance Synchronized Watch-Party Platform**  
> *Written in pure, idiomatic Rust • Hardware-accelerated desktop GUI (`eframe`/`egui`/`wgpu`) • Universal container & codec compatibility • Mathematical WAN clock synchronization*

---

## 🌟 Highlights

Syncverse is a standalone desktop media player and synchronized watch-party platform built from the ground up to eliminate the clunkiness, IPC wrappers, and jitter of traditional solutions. Born out of the frustration of watching legacy sync tools choke on transcontinental latency while trying to share an unforgettable film across opposite ends of the earth, Syncverse ensures two screens half a world away stay locked to the exact same frame in time.

- **Desktop Graphical Player UI**: A modern, hardware-accelerated desktop window natively supporting **Linux (Wayland & X11)** and **Windows**. Features a GPU video viewport with aspect ratio preservation (letterboxing / pillarboxing), dark theme, and fluid vsync frame pacing.
- **VLC-Grade Format Compatibility**: Universal container demuxing (**MKV, MP4, WebM, AVI, MOV, MPEG-TS, FLV, OGG**) and video/audio bitstream decoding (**H.264, H.265 / HEVC 10-bit, VP8, VP9, AV1, MPEG-2/4, VC-1**; **AAC, MP3, Opus, Vorbis, FLAC, AC3, DTS / DTS-HD MA, PCM**).
- **Sub-Microsecond Lock-Free Threading**: UI, video decoding, audio pacing, and network synchronization run on completely isolated threads communicating via 128-byte cache-line aligned SPSC ring buffers and triple-buffered atomic snapshots (`PlayerUiSnapshot`).
- **Deterministic Long-Distance Sync**: Perfect synchronization over high-RTT WAN links (250–400ms RTT, $\pm 30\text{ms}$ jitter) using RFC 5905 NTP 4-timestamp exchange, sliding-window minimum RTT filtering, discrete Proportional-Integral (PI) Phase-Locked Loop (PLL) micro-speed steering ($r \in [0.96, 1.04]$), and barrier-synchronized two-phase commit unpausing ($< 10\text{ms}$ peer alignment).
- **Locally Persisted Dual-Temporal Smart Chat**: Crash-resilient append-only binary log storage (`syncplay_chat.bin`) with `0xAA55` framing, dual timestamps ($t_{\text{wall}}, t_{\text{media}}$), click-to-seek timestamp links, full-text search, and slash commands.
- **v0.8 / v0.9 Desktop & Watch-Party Polish**: Late-joiner sync prompt, file-mismatch warning banner, Audio Now-Playing view with embedded cover art, styled subtitle rendering, Mini-Player PiP mode, Night Mode (dynamic audio compression / loudness balancing), lossless `/clip` export, and seekbar thumbnail previews.
- **v1.1.0 Rendering, HW Decode & Watch-Party Upgrades**:
  - **Video Quality & HDR**: GPU FidelityFX CAS sharpening & stochastic debanding, and adaptive HDR10 BT.2390 tone-mapping.
  - **Hardware Video Decoding**: Expanded Vulkan Video and CUDA/NVDEC backends alongside VA-API / D3D11VA (`--hwdec=auto`).
  - **Subtitles & Language Automation**: MKV embedded font extraction & full ASS styling, 2-tap subtitle sync, preferred audio/subtitle language rules, and auto-next-episode.
  - **Watch-Party Governance**: Host DJ lock (`/dj`), authoritative polls (`/poll close`), and voluntary `/transfer-host`.
  - **Desktop UX & Diagnostics**: Themes & UI zoom, draggable A–B repeat handles, `syncverse --diagnose` system check, and a Windows WinGet manifest.
- **v1.2.0 Relay, Streaming & Sync Resilience Upgrades**:
  - **Self-Hostable Pure-Rust UDP Relay**: Run `syncverse relay --bind [::]:18243` and share `?relay=` invite links for 100% connectivity across mobile hotspots and dual-CGNAT ISPs, forwarding opaque **ChaCha20-Poly1305** E2EE packets without inspecting room traffic.
  - **HTTP(S) / HLS (`.m3u8`) / DASH Network Streaming**: Open network streams directly via <kbd>Ctrl</kbd> + <kbd>U</kbd> with automatic reconnect and instant cancellation.
  - **Synchronized Shared Playlist Queue**: Host-authoritative room queue with `media_hash` matching so peers stay aligned across multi-file watch parties.
  - **Dual-Stack IPv6 & PCP (RFC 6887)**: Cross-platform dual-stack IPv6 sockets and Port Control Protocol firewall pinholes alongside UPnP/NAT-PMP.
  - **Decoupled Sync Worker**: Dedicated `syncverse-sync-worker` thread and non-blocking DNS resolution for jitter-free NTP/PLL synchronization.
- **v1.3.0 Dual Subtitles, Studio Audio, Clips & Packaging Upgrades**:
  - **Dual Subtitles & ASS Typesetting**: Simultaneous primary + secondary subtitle tracks (smart top/bottom non-overlapping layout), plus pure-Rust ASS `\move`, `\fs`, `\alpha`/`\1a`, `\k`/`\kf`/`\ko` karaoke sweeps, and `\clip` rectangular clipping.
  - **Studio-Grade Audio & Hi-Res/Surround Output**: Native Hi-Res sample-rate preservation (`44.1`–`192 kHz` FLAC/PCM), Audio Output Modes (`Stereo`, `Dialogue Boost`, `5.1/7.1 Surround Passthrough`, `Mono`), Mid/Side Stereo Spatializer (`0%–200%`), and ITU-R BS.1770 K-weighted Momentary Loudness (`LUFS`) & peak metering.
  - **Frame-Accurate Clip Export & A–B Loop Export**: Exact `[start, end]` frame-accurate export alongside lossless keyframe mode, live progress & cancellation, `/clip --accurate`, and 1-click A–B loop export.
  - **Native Taskbar / Dock Progress**: Zero-dependency Win32 `ITaskbarList3` progress on Windows and D-Bus `Unity.LauncherEntry` dock progress on Linux.
  - **SHA-256 Verified Updater & Packaging**: Pure-Rust FIPS 180-4 SHA-256 `SHA256SUMS.txt` release verification, plus Flatpak, AppImage, and FreeDesktop AppStream metadata.
- **v1.4.0 GPU Upscaling, Telemetry HUD, Win32 Media Keys & Benchmarks**:
  - **Single-Pass GPU Catmull-Rom Bicubic Upscaling**: Optional 5-tap bilinear-fetched Catmull-Rom luma upscaler in the `wgpu` fragment shader (`VideoScalingFilter::{Bilinear, BicubicCatmullRom}`) with overshoot clamping and zero extra passes.
  - **Stats for Nerds HUD (`Shift+I`)**: Zero-allocation real-time overlay with a 64-frame sparkline, codec/HWDec/HDR/scaling info, LUFS/A-V sync, and watch-party RTT/PLL/drift telemetry.
  - **Windows Global Media Keys**: Zero-dependency Win32 `HWND_MESSAGE` listener (`WM_HOTKEY` / `WM_APPCOMMAND`) alongside Linux MPRIS2.
  - **HW Decode Probe & Diagnostics**: Enhanced `syncverse --diagnose` with VA-API / Vulkan Video / CUDA / D3D11VA probing, `/dev/dri/renderD*` discovery, and rolling HW→SW transfer telemetry (`HwTransferStats`).
  - **Micro-Benchmarks & Adversarial Fuzzing**: Zero-dependency `cargo bench` suites (`syncverse-codecs`, `syncverse-sync`) and 10,000+ iteration deterministic fuzzing of demuxers, subtitles, and wire decoders.
- **v1.5.0 GPU Transforms, Moderation, Keybindings & Exports**:
  - **GPU Video Transforms & Deinterlacing**: Live `0°/90°/180°/270°` rotation (additive to container display matrix), zero-cost H/V mirror flip, and single-pass GPU spatial bob/weave deinterlacing (`VideoDeinterlaceMode::BobSpatial`) inside `GPU_VIDEO_WGSL`.
  - **Watch-Party Moderation & Room Lock**: Host `/kick`, `/ban`, `/unban`, and `/lock` / `/unlock` controls with peer-IP and username banlist enforcement.
  - **Customizable Keybindings & Presets**: Zero-allocation `KeyBindings` registry with **Syncverse Default**, **mpv**, **VLC**, and **YouTube** presets, live conflict detection, and atomic `settings.cfg` persistence.
  - **Chat Transcript & Playlist Support**: Pure-Rust `/export-chat [md|txt|jsonl|bookmarks]` exporter and `.pls` / `.xspf` playlist parsers/exporters with automatic drag-and-drop detection.
- **v1.6.0 External Audio, 3D LUT Grading, Smart Skip, Sleep Timer & Telemetry**:
  - **External Audio Tracks & Auto-Discovery**: Load separate `.mka`/`.flac`/`.aac`/`.mp3`/`.opus`/`.wav` dubbed or commentary tracks synchronized to the main video clock with seek/delay/output-mode parity and automatic sibling discovery.
  - **3D Cube LUT (`.cube`) Color Grading**: Pure-Rust Adobe/DaVinci `.cube` parser (`LUT_3D_SIZE` up to 65), built-in cinematic presets (`Warm Cinema 2383`, `Teal & Orange`, `Anime Vivid`, `Monochrome Noir`), intensity slider (`0%–100%`), and single-pass GPU trilinear sampling in `GPU_VIDEO_WGSL`.
  - **Smart Chapter Skip & Sleep Timer**: Multi-language chapter classifier (`Intro`/`OP`, `Recap`, `Outro`/`ED`/`Credits`, `Preview`) with a floating **"⏭ Skip Intro"** pill (solo auto-skip yields to manual prompt in watch parties), plus a **Sleep Timer** (`15m`/`30m`/`45m`/`60m`/`End of File`) with 5-second audio fade-out.
  - **Live Watch-Party Telemetry Graph**: Zero-allocation 60-sample RTT & Drift dual-sparkline graph with `±15 ms` deadband shading, p95 RTT/jitter stats, stability score, and PLL zone/transport indicators.
  - **Expanded Fuzz Hardening**: 15,000+ deterministic adversarial fuzz iterations covering playlists, chat/JSONL export, slash commands, keybinding/settings parsers, and ASS motion/karaoke math.
- **v1.7.0 Audio Visualizer, LAN Discovery, Command Palette & Storyboards**:
  - **Zero-Allocation FFT Audio Spectrum Visualizer**: Pure-Rust 512-point radix-2 Cooley-Tukey in-place FFT generating 32 log-spaced smoothed bars with peak-hold caps behind album art on audio-only files & radio streams (0% CPU during video playback).
  - **Zero-Config LAN Watch-Party Auto-Discovery (`SVLAN1`)**: UDP multicast/broadcast beacon (`239.255.18.243:18244`) and live scanner surfacing **"🏠 Local Rooms on LAN"** inside the Join Watch Party dialog for 1-click joining.
  - **Fuzzy Command Palette (`Ctrl+K`)**: Instant keyboard launcher searching 35+ actions across Playback, Video/LUT/Transforms, Audio/DSP, Subtitles, Watch Party, and Tools with live fuzzy scoring and shortcut chips.
  - **Video Contact Sheet / Storyboard PNG Exporter**: Pure-Rust `4×4` multi-frame PNG storyboard generator with dark metadata header, stamped timestamps, cooperative cancellation, and live progress.
  - **Expanded Fuzz Hardening**: 18,000+ deterministic fuzz iterations hardening `.cube` 3D LUT parsing/trilinear sampling, watch-party sync graph metrics, multi-language chapter classification, and sleep timer math.
- **v1.8.0 Loudness Leveler, Invite QR Codes, Subtitle Search & Stream Bookmarks**:
  - **Real-Time Dynamic Loudness Leveler (ITU-R BS.1770 AGC)**: Zero-allocation loudness normalization (`Web -14 LUFS`, `Cinema -16 LUFS`, `Broadcast -23 LUFS`) with a `-55 LUFS` noise gate, smooth gain riding, brickwall true-peak limiter, and live gain HUD in the Effects dialog.
  - **Pure-Rust Scannable Invite QR Codes**: Zero-dependency ISO/IEC 18004 QR generator (Versions 1–10, GF(256) Reed-Solomon ECC) rendered pixel-snapped inside the Host Watch Party dialog for instant sharing.
  - **Subtitle Dialogue Search (`Ctrl+Shift+F`) & Export**: Instant multi-token & CJK subtitle search modal with click-to-seek, plus 1-click export to `.srt`, `.vtt`, or `.txt` transcript.
  - **Saved Stream Bookmarks & Recent URL History (`Ctrl+U`)**: Pinned and recent HTTP(S)/HLS/DASH/RTSP stream bookmarks persisted atomically in the Open Network URL dialog.
  - **CI Resilience & Fuzz Hardening**: OS-assigned ephemeral `:0` UDP test bindings and 15,000+ deterministic fuzz iterations hardening `fuzzy_score`, Contact Sheet rendering, and the 512-pt FFT spectrum analyzer.
- **v1.9.0 Developer CLI Toolkit, Video Histogram, Saved Rooms & Bookmarks Drawer**:
  - **Developer CLI Media Toolkit**: Built-in headless `probe <file|url> [--json]`, `clip <file> --start ... --end ... -o <out> [--accurate]`, and `contact-sheet <file> -o <out.png> [--cols 4 --rows 4]` subcommands.
  - **Video Luma/RGB Histogram (`Shift+W`)**: Zero-allocation stride-subsampled 64-bin Luma & RGB Parade overlay (< 0.1 ms at 4K) with black-crush and highlight-clipping indicators.
  - **Saved Watch-Party Rooms**: Atomic TSV-persisted `RecentRoomStore` inside Join Watch Party with pin/unpin, rename, relay-aware 1-click reconnect, and zero passcodes on disk.
  - **Persistent Media Bookmarks & Drawer (`Ctrl+Shift+B`)**: Per-media `MediaBookmarkStore` with 1-click bookmarking (`B`), unified Chapters + Bookmarks jump drawer, and Markdown chapter export.
  - **DSP Benchmarks & Fuzz Hardening**: 512-pt FFT & BS.1770 AGC micro-benchmarks plus 17,000+ deterministic fuzz iterations covering QR encoding, stream bookmarks, subtitle search/export, and the loudness leveler.
- **v2.0.0 Deep Adversarial Audit & Production Hardening**:
  - **Audio & Streaming Reliability**: Fixed audio-only demux throttle, live Hi-Res/Surround switch flush, CPAL reconfigure deadlock, 7.1 ring capacity (`131,072` samples) & 1–8ch dynamic-rate DSP, instant stream cancellation, HTTP/HLS reconnect recovery, and external audio delay/ReplayGain parity.
  - **Watch-Party & Relay Security**: Upgraded `SVREL1` relay with per-peer routing IDs (`sender_id`/`dest_id`), closed implicit-join room-lock/ban bypass, DJ hijack, ghost-kick, unauthenticated `HelloAck` reject DoS, and stale post-seek barriers; fixed dual-stack keepalives and `?pass=`/`#fragment` invite links.
  - **GPU, Subtitles & OS Integration**: Fixed Limited-range Luma/BT.601/709/2020 `VideoHistogram`, 10-bit `P010LE` shader constants, `capture_frame` transform/LUT parity, dual-subtitle `\an7/\an8/\an9` collision avoidance, full v1.1–v1.9 settings persistence, single-instance `syncverse://` & `https://` IPC forwarding, and Linux/Windows `.pls`/`.xspf`/`.mka`/`syncverse://` OS associations.
- **v2.1.0 Bare-Metal Performance, HDR/ASS Precision & Cross-Platform Parity**:
  - **Zero-Overhead Media Pipeline**: Direct HW-decode readback into `PlanarFramePool` (eliminating per-frame 4K `mmap`/`munmap`), zero-copy raw-packet demux→decode, `0.0 ms` gapless background next-track pre-opening, true DAC playout audio delay math, forward-step audio resync, and `0`-alloc watch-party PLL slowdown.
  - **GPU Bandwidth, HDR Color Science & Subtitles**: Skips redundant GPU texture uploads on unchanged `frame_seq` (`0 B/s` while paused), ITU-R BT.2100 HLG OOTF, selectable `BT.2390`/`ACES Filmic`/`Hable`/`Reinhard` HDR tone-mapping + Display-P3/BT.2020 gamut mapping, crisp dark subtitle outlines, 32 MiB-capped multi-rect PGS bitmaps, embedded MKV ASS `[V4+ Styles]`, and 8-entry subtitle `Galley` caching.
  - **Watch-Party & OS Parity**: Fixed WAN barrier self-cancellation, hardened `SVREL2` relay cookies/IP buckets/`1400 B` MTU caps, `0`-alloc AEAD + `0x0E` `ControlAck` retransmit, ICE-lite path racing + automatic host migration, auto-compacting chat log, virtualized playlist & per-media playback profiles, Windows 11 native dark titlebar & Discord RPC, Linux MPRIS2 full property sync, authenticated Windows IPC, `--portable` mode, and `syncverse completions <bash|zsh|fish|powershell>`.
- **Terminal / Headless Fallback**: Full TUI presentation mode (`--terminal`) and headless simulation mode (`--headless`) for SSH sessions, CI pipelines, and automated test harnesses.

---

## 📥 Installation

### Linux (Prebuilt Tarball, Flatpak, AppImage, RPM & Native Build)
Download `syncverse-v1.0.0-linux-x86_64.tar.gz` from the [GitHub Releases](https://github.com/Gauthampro7/syncverse/releases) page, extract it, and run `./syncverse`.

To build from source on Fedora Linux, install dependencies and run the local installer script:
```bash
sudo dnf install rust cargo clang-devel ffmpeg-free-devel alsa-lib-devel desktop-file-utils
./scripts/install_linux.sh
```
This builds the optimized release binary, installs `~/.local/bin/syncverse`, validates and installs the `.desktop` entry and scalable SVG icon, and refreshes desktop caches. Additional Linux packaging assets are provided under `packaging/linux/`:
- **Flatpak**: `com.syncverse.Syncverse.yml` (with FreeDesktop AppStream metadata `com.syncverse.Syncverse.metainfo.xml`)
- **AppImage**: `build_appimage.sh`
- **RPM**: [`packaging/linux/syncverse.spec`](packaging/linux/syncverse.spec)

### Windows (Inno Setup Installer)
Download `Syncverse-Setup-v1.0.0-x64.exe` from the [GitHub Releases](https://github.com/Gauthampro7/syncverse/releases) page (built automatically via `.github/workflows/release-windows.yml`) and run it. The installer bundles the required runtime DLLs, configures Windows App Paths, optionally adds a Windows Defender Firewall rule for Watch Party UDP traffic, registers media file associations, and refreshes Explorer associations via `SHChangeNotify`.

---

## 🚀 Quick Start

### 1. Launching from the Desktop (GNOME / Fedora)
Press <kbd>Super</kbd> (Windows key), type **Syncverse**, and press <kbd>Enter</kbd>.

### 2. Launching from the Terminal
```bash
# Open the graphical desktop player (with file picker & drag-and-drop):
syncverse

# Open the graphical player directly with a video file:
syncverse play ~/Videos/movie.mkv
# Supports .mkv, .mp4, .webm, .avi, .mov, .ts, etc.

# Enable VA-API hardware video decoding on Linux (opt-in; default is off):
syncverse play ~/Videos/movie.mkv --hwdec=auto
# Or force VA-API / disable explicitly: --hwdec=vaapi | --hwdec=off
# Environment overrides: SYNCVERSE_HWDEC=auto|vaapi|off and SYNCVERSE_HWDEC_DEVICE=/dev/dri/renderD128

# Open in terminal presentation mode (TUI):
syncverse play ~/Videos/movie.mkv --terminal
```

---

## 🎮 Keyboard & Mouse Controls

| Action | Mouse | Keyboard Shortcut |
| :--- | :--- | :--- |
| **Play / Pause** | Click viewport or bottom play button | <kbd>Space</kbd> |
| **Stop** | Stop button | <kbd>S</kbd> |
| **Seek** | Drag or click seekbar | <kbd>←</kbd> / <kbd>→</kbd> (5 s); <kbd>Shift</kbd> (30 s); <kbd>Ctrl</kbd> (60 s); <kbd>Alt</kbd> (5 min) |
| **Jump to start / end** | — | <kbd>Home</kbd> / <kbd>End</kbd> (End goes to 1 s before the end) |
| **Jump to a given time** | — | <kbd>Ctrl</kbd> + <kbd>T</kbd> |
| **Step one frame forward / back** | — | <kbd>.</kbd> / <kbd>,</kbd> (pauses playback; solo and host only, disabled for watch-party clients) |
| **Previous / next chapter** | — | <kbd>PgUp</kbd> / <kbd>PgDn</kbd> |
| **Previous / next file in queue or folder** | — | <kbd>P</kbd> / <kbd>N</kbd> |
| **Volume** | Drag volume slider or scroll wheel over the video (5% per step) | <kbd>↑</kbd> / <kbd>↓</kbd> (5%); <kbd>Ctrl</kbd> + <kbd>↑</kbd> / <kbd>↓</kbd> (1%). Maximum is 200% |
| **Mute / Unmute** | Click speaker icon or middle-click the video | <kbd>M</kbd> |
| **Playback speed** | Speed dropdown | <kbd>[</kbd> or <kbd>-</kbd> slower, <kbd>]</kbd> or <kbd>+</kbd> faster (0.1× steps, range 0.25× to 4.0×); <kbd>=</kbd> or <kbd>Backspace</kbd> resets to 1.0× |
| **Cycle audio track** | Audio menu | <kbd>B</kbd> |
| **Cycle subtitle track** | Subtitle menu | <kbd>V</kbd> or <kbd>C</kbd> |
| **Audio delay** | Audio dialog | <kbd>J</kbd> (−50 ms) / <kbd>K</kbd> (+50 ms); <kbd>Shift</kbd> + <kbd>J</kbd> resets to 0 |
| **Subtitle delay** | Subtitle dialog | <kbd>G</kbd> (−50 ms) / <kbd>H</kbd> (+50 ms); <kbd>Shift</kbd> + <kbd>G</kbd> resets to 0 |
| **Cycle aspect ratio** | Video dialog | <kbd>A</kbd> |
| **Cycle zoom mode / reset to Fit** | Video dialog | <kbd>Z</kbd> / <kbd>Shift</kbd> + <kbd>Z</kbd> |
| **A-B repeat** | A-B button | <kbd>R</kbd> or <kbd>Shift</kbd> + <kbd>L</kbd> cycles (set A, set B, off); <kbd>Shift</kbd> + <kbd>R</kbd> clears; <kbd>Alt</kbd> + <kbd>[</kbd> / <kbd>]</kbd> nudge point A by 100 ms; <kbd>Alt</kbd> + <kbd>Shift</kbd> + <kbd>[</kbd> / <kbd>]</kbd> nudge point B (solo and host only) |
| **Loop current file** | — | <kbd>L</kbd> |
| **Fullscreen Toggle** | Double-click viewport | <kbd>F</kbd>, <kbd>F11</kbd> or <kbd>Alt</kbd> + <kbd>Enter</kbd>; <kbd>Esc</kbd> leaves fullscreen |
| **Open File Dialog** | `File -> Open File` | <kbd>Ctrl</kbd> + <kbd>O</kbd> |
| **Open Network Stream (HTTP/HLS/DASH)** | `File -> Open Stream URL...` | <kbd>Ctrl</kbd> + <kbd>U</kbd> |
| **Add files to queue** | `File -> Add Files to Playlist` | <kbd>Ctrl</kbd> + <kbd>Shift</kbd> + <kbd>O</kbd> |
| **Open path from clipboard** | `File -> Open Path from Clipboard` | <kbd>Ctrl</kbd> + <kbd>V</kbd> |
| **Queue dialog** | — | <kbd>Ctrl</kbd> + <kbd>L</kbd> |
| **Media info and codec statistics** | — | <kbd>Ctrl</kbd> + <kbd>I</kbd> or <kbd>Ctrl</kbd> + <kbd>J</kbd> |
| **Stats for Nerds telemetry HUD** | — | <kbd>Shift</kbd> + <kbd>I</kbd> |
| **Video Luma/RGB Histogram overlay** | — | <kbd>Shift</kbd> + <kbd>W</kbd> |
| **Chapters & Bookmarks drawer** | — | <kbd>Ctrl</kbd> + <kbd>Shift</kbd> + <kbd>B</kbd> |
| **Command Palette (fuzzy action launcher)** | — | <kbd>Ctrl</kbd> + <kbd>K</kbd> |
| **Subtitle Dialogue Search** | — | <kbd>Ctrl</kbd> + <kbd>Shift</kbd> + <kbd>F</kbd> |
| **Effects (equalizer, video adjustments)** | — | <kbd>Ctrl</kbd> + <kbd>E</kbd> |
| **Screenshot** | — | <kbd>F8</kbd> or <kbd>Ctrl</kbd> + <kbd>S</kbd> |
| **Toggle Watch-Party Sidebar** | Chat icon or `View -> Sidebar` | <kbd>Tab</kbd> |
| **Send emoji reaction** | — | <kbd>1</kbd> to <kbd>6</kbd> (❤️ 😂 🔥 👏 🍿 🎉) |
| **Shortcuts help** | `Help -> Keyboard Shortcuts & Controls` | <kbd>F1</kbd> |
| **Quit Application** | Window close button | <kbd>Ctrl</kbd> + <kbd>Q</kbd> |

Single-letter keys are ignored while a text box has focus or a dialog is open. This table was written from the key handling in `crates/syncverse-ui/src/gui/app.rs`.

---

## 👥 Long-Distance Watch Parties

Syncverse enables low-latency, stutter-free watch parties over international distances without external database daemons or player scripting bridges.

### 1. From the Desktop Graphical UI (Recommended)
- **Host Room**: Click `Watch Party -> Host Watch Party Room...` (or click `🌐 Host Room` at the top of the sidebar). It automatically displays your detected local LAN and loopback IP addresses (`192.168.x.x:18242`) with a single-click `📋 Copy` button to share with peers.
- **Join Room**: Click `Watch Party -> Connect to Watch Party...` (or click `🔗 Join Room` in the sidebar). Enter your friend's IP:port and connect.
- **Controls & Help**: Press <kbd>F1</kbd> or click `Help -> Keyboard Shortcuts & Controls` anytime inside the player.

### 2. From the Terminal
```bash
# Host a Watch-Party Room
syncverse party host --port 18242 --file /path/to/movie.mkv

# Connect to a Watch-Party Room
syncverse party connect 192.168.1.14:18242 --file /path/to/movie.mkv
```
- The client exchanges NTP probes, filters transit jitter, and locks its playback clock to the reference timeline using the discrete PI PLL micro-speed controller.

### Sync Health Indicator Badges
In the sidebar and OSD status bar, a real-time badge reports sync health:
- 🟢 **`● SYNCED`** (Green): Phase error $< 15\text{ms}$. Playback is in the deadband; speed multiplier is exactly $1.000\times$.
- 🟡 **`● DRIFT`** (Amber): Phase error between $15\text{ms}$ and $1500\text{ms}$. PI PLL micro-speed steering is actively nudging playback speed ($0.96\times \dots 1.04\times$) smoothly without pitch changes or stutter.
- 🔴 **`● SEEK`** (Red): Phase error $> 1500\text{ms}$. Automatic hard seek triggered to re-align immediately with the room reference timeline.

### NAT Traversal, UDP Relay & Room Resilience
Syncverse runs watch parties directly peer-to-peer over dual-stack IPv4/IPv6 UDP when possible, with an optional self-hostable relay for strict NAT environments:
1. **UPnP / NAT-PMP / PCP (RFC 6887) Port Mapping**: When hosting a room, Syncverse can ask your router via UPnP IGD, NAT-PMP, or PCP (including IPv6 firewall pinholes) to forward the room UDP port automatically. If your router does not support automatic mapping, forward the UDP port manually.
2. **STUN Public Address Discovery (Opt-in)**: In the Host/Connect dialogs, click **Detect public address** to query STUN (`stun.l.google.com:19302` and `stun.cloudflare.com:3478`). No third-party STUN server is contacted unless you click that button. It reports your public `ip:port` and NAT type (`Open`, `EndpointIndependent`, or `Symmetric`).
3. **UDP Hole Punching**: When both peers share their public `ip:port`, either side can trigger a punch packet on the same room UDP socket to open the NAT mapping so normal watch-party traffic flows through.
4. **Self-Hostable Pure-Rust UDP Relay (Dual-CGNAT & Mobile Hotspots)**: If **both** the host and the client sit behind Symmetric NAT, mobile hotspots, or carrier-grade NAT, run `syncverse relay --bind [::]:18243` on any reachable host and share a `?relay=` invite link. The relay forwards opaque **ChaCha20-Poly1305** end-to-end encrypted datagrams without decrypting room traffic, guaranteeing 100% connectivity without third-party SaaS relays or VPN setup.
5. **Room Resilience & Decoupled Sync**: Connections use an explicit `Hello` / `HelloAck` handshake, periodic heartbeats, host-loss detection, automatic reconnect with backoff, and clean `Bye` on exit. NTP/PLL sync runs on a dedicated `syncverse-sync-worker` thread with non-blocking DNS resolution. The sidebar shows live connection status (`Connecting`, `Connected`, `Reconnecting`, `Failed`, `Closed`).

---

## ⚙️ Hardware Decoding, Resume & Config Paths

### VA-API Hardware Video Decoding (Linux, Opt-in)
- Pass `--hwdec=auto` or `--hwdec=vaapi` (or set `SYNCVERSE_HWDEC`, or change it in Preferences). Default is `off` (software decode).
- If VA-API initialisation fails or the codec/profile is unsupported, Syncverse falls back to software decoding and shows an OSD notice.
- **Architecture note**: This is **hardware decode with CPU readback** (frames are downloaded from the VA surface and converted to RGBA on the CPU), not GPU zero-copy rendering.
- **Fedora Linux note**: VA-API requires a working driver for your GPU (for example, `intel-media-driver` on newer Intel GPUs; AMD and Intel H.264/HEVC VA-API support on Fedora may require RPM Fusion `*-freeworld` Mesa/VA packages).

### Resume, Per-File Memory & Queue Persistence
- **Resume Last Position**: Controlled by `resume_policy` (`ask`, `always`, `never` — default `ask`). When reopening a file past the start and before the end, an 8-second banner lets you resume or start from 0. In a watch-party room, local resume is suppressed so the room timeline stays in control.
- **Per-File Track & Delay Memory**: When enabled (`remember_per_file`), Syncverse remembers your chosen audio track, subtitle track, audio/subtitle delays, and aspect ratio per file.
- **Queue Autosave**: Your playlist queue is saved automatically on changes and on exit, and restored on startup (without auto-playing). You can drag-reorder items in the queue dialog and use **Add to queue** or **Play next** without interrupting the current video.

### Config & State File Locations
- **Settings**: `$XDG_CONFIG_HOME/syncverse/settings.conf` (fallback `~/.config/syncverse/settings.conf`; `%APPDATA%\syncverse\settings.conf` on Windows)
- **Resume & Per-File State**: `$XDG_STATE_HOME/syncverse/resume.tsv` (fallback `~/.local/state/syncverse/resume.tsv`)
- **Saved Queue**: `$XDG_STATE_HOME/syncverse/queue.m3u` (fallback `~/.local/state/syncverse/queue.m3u`)

---

## 💬 Smart In-Player Chat & Slash Commands

Messages are timestamped both with the wall-clock time and the media playback PTS ($t_{\text{media}}$), and stored locally in the crash-resilient `syncplay_chat.bin` log.

### Interactive Slash Commands
Type these commands into the chat bar during playback:
- `/seek <time>`: Seeks room playback to a specific timestamp (e.g. `/seek 14:30`, `/seek 1h20m`, `/seek 450s`).
- `/bookmark <label>`: Anchors a permanent bookmark at the current playback position.
- `/clip <start> <end> <title>`: Marks an in-player highlight clip (e.g. `/clip 10:00 10:45 Epic Intro`).
- `/poll <question> | <opt1> | <opt2>`: Broadcasts an in-player voting poll card to all room participants.
- `/sync-status`: Displays detailed network telemetry (RTT, phase drift, PLL multiplier, dispersion).
- `/export-chat [md|txt|jsonl|bookmarks]`: Exports the chat transcript or a chronological bookmark jump sheet.
- `/kick <user> [reason]` / `/ban <user> [reason]` / `/unban <user>`: Host moderation controls with peer-IP and username banlist enforcement.
- `/lock` / `/unlock`: Host toggle to prevent or allow new peers joining the room.

---

## 📦 Container & Codec Support Matrix

| Container / Codec | Formats Supported |
| :--- | :--- |
| **Containers** | Matroska (`.mkv`, `.webm`), ISOBMFF (`.mp4`, `.mov`, `.m4v`), AVI (`.avi`), MPEG-TS (`.ts`), Flash Video (`.flv`), OGG (`.ogg`, `.ogv`) |
| **Video Codecs** | H.264 (AVC Baseline/Main/High), H.265 (HEVC 8-bit & 10-bit), VP8, VP9 (Profile 0/2), AV1, MPEG-2, MPEG-4 Part 2, VC-1 |
| **Audio Codecs** | AAC (LC/HE), MP3, Opus, Vorbis, FLAC (16/24-bit), AC3, E-AC3, DTS / DTS-HD Master Audio, uncompressed PCM (8/16/24/32-bit integer & float) |
| **Audio Output** | In-process output through `cpal` (48 kHz stereo float, resampled to the device rate if needed). If `cpal` cannot open a device, it falls back to a PipeWire or ALSA command-line player run as a subprocess, and then to a silent null sink. Headless mode always uses the null sink |

---

## 🛠️ CLI Utilities & Inspection

```bash
# Inspect container headers, timescale, and audio/video tracks:
syncverse inspect /path/to/media.mkv

# Headless media toolkit: probe (JSON/human), clip export, and contact sheet PNG:
syncverse probe /path/to/media.mkv --json
syncverse clip /path/to/media.mkv --start 00:01:00 --end 00:01:30 -o clip.mp4 --accurate
syncverse contact-sheet /path/to/media.mkv -o sheet.png --cols 4 --rows 4

# Run 5-tick non-interactive playback simulation:
syncverse play /path/to/media.mkv --ticks 5

# Search local binary chat log via inverted index:
syncverse chat query "awesome solo"

# Export local binary chat log to Markdown, JSON, or plain text:
syncverse chat export --format md --output chat_history.md

# Run the self-hostable dual-stack UDP relay for dual-CGNAT / mobile hotspot peers:
syncverse relay --bind [::]:18243

# Probe hardware decode backends (VA-API, Vulkan Video, CUDA, D3D11VA) and system readiness:
syncverse --diagnose

# Run pure-Rust micro-benchmarks (color conversion, DSP, LUFS, wire/AEAD/NTP/PLL):
cargo bench -p syncverse-codecs -p syncverse-sync

# Verify all architectural invariants and Intent Contracts:
syncverse verify
```

---

## ❓ Troubleshooting & FAQ

- **Windows Defender Firewall (Watch Party UDP)**  
  Watch Party rooms communicate directly over UDP (default port `18242`). The Inno Setup installer (`Syncverse-Setup-v1.0.0-x64.exe`) includes an optional task to add the inbound firewall rule automatically. If you skipped it or need to add it manually, run from an elevated PowerShell prompt:
  ```powershell
  New-NetFirewallRule -DisplayName "Syncverse Watch Party (UDP)" -Direction Inbound -Protocol UDP -LocalPort 18242 -Action Allow
  ```
- **CGNAT / Dual-Symmetric NAT**  
  Direct UDP hole-punching requires at least one peer behind a cone NAT or a router with UPnP/NAT-PMP/PCP (RFC 6887) port forwarding. Syncverse automatically detects carrier-grade NAT (`100.64.0.0/10`) and reports it in the Watch Party dialog. If *both* peers are behind Symmetric NAT, mobile hotspots, or dual-CGNAT ISPs, run the built-in pure-Rust relay (`syncverse relay --bind [::]:18243`) on a reachable server/VPS and share a `?relay=` invite link. All room traffic stays end-to-end encrypted with **ChaCha20-Poly1305**, so the relay only forwards opaque packets.
- **Fedora Linux Codecs & VA-API Hardware Decoding**  
  For patented codec decoding (H.264/HEVC) and GPU hardware acceleration on Fedora, install RPM Fusion's `libavcodec-freeworld` along with `mesa-va-drivers-freeworld` (AMD) or `intel-media-driver` (Intel). Enable hardware decoding with `--hwdec=auto` (uses VA-API on Linux and D3D11VA on Windows), or disable it with `--hwdec=off`.
- **macOS Support Status**  
  For `v1.0.0`, **Linux (Wayland/X11)** and **Windows (x64)** are Tier-1 supported platforms. macOS support is planned post-1.0.

---

## 🏗️ Architecture

```
crates/
├── syncverse-common/     # MediaTime, WallTime, CRC32, zero-copy ByteReader / BitReader
├── syncverse-demux/      # Universal container demuxer (MKV, MP4, AVI, TS, FLV, OGG)
├── syncverse-codecs/     # Universal video/audio decoders, planar YUV420p, RGBA, PCM
├── syncverse-clock/      # Master monotonic clock, rate re-anchoring, 128B SPSC ring buffers
├── syncverse-sync/       # RFC 5905 NTP filter, discrete PI PLL micro-speed controller
├── syncverse-chat/       # syncplay_chat.bin log, false-sync recovery, inverted index FTS
├── syncverse-ui/         # eframe/egui desktop player window, GPU video viewport, sidebar
└── syncverse-core/       # Application coordinator, background playback runtime, audio sink
```

---

## 📜 Invariant Guarantees & Verification

Syncverse enforces strict engineering standards:
1. **Zero Warnings Policy**: All crates compile with `#![deny(warnings)]` and `#![deny(missing_docs)]`.
2. **Zero Monolithic Player Wrappers**: Strictly independent of external player processes (`mpv`, `vlc`).
3. **Zero External Database Daemons**: Chat persistence and search are implemented entirely in-tree via `syncplay_chat.bin` and inverted indexing.

Verify the workspace locally:
```bash
./scripts/audit_dependencies.sh       # Audit manifests for forbidden crates
cargo check --workspace --all-targets # Zero compiler warnings
cargo test --workspace                # Full unit & integration test suite
python3 scripts/intent_harness.py     # 100% Intent Compliance Harness
./scripts/verify_phase1.sh            # Complete 8-stage automated verification
```

---

## 📄 License

This project is licensed under the [MIT License](LICENSE) — see the LICENSE file for details.  
Copyright (c) 2026 Gautham.
