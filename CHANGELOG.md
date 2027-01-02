# Changelog

All notable changes to Syncverse are documented in this file.

## [Unreleased]

## [2.1.1] - 2027-01-02

### Fixed
- **Zero-Copy Raw Audio Decoding on FFmpeg 6.x**: Cleared `AV_PKT_FLAG_DISCARD` in `UniversalAudioDecoder::decode_raw_packet_us_with_gapless`'s shallow `AVPacket` view so MP4/AAC edit-list priming packets are trimmed exactly once by Syncverse's gapless trimmer rather than double-trimmed by FFmpeg 6.x `libavcodec`, guaranteeing bit-exact audio parity across FFmpeg 6.x, 7.x, and 8.x.

## [2.1.0] - 2027-01-02

### Added
- **Direct HW-Decode Readback & Zero-Copy Raw-Packet Demux→Decode**: Eliminates per-frame `av_hwframe_transfer_data` `mmap`/`munmap` churn and redundant full-frame copies via RAII direct readback into `PlanarFramePool` (with persistent reusable staging fallback), and eliminates per-packet Rust `Vec<u8>` allocations via `UniversalDemuxer::read_raw_packet_into`, a bounded 64-packet pool, `try_send_raw_packet`, and persistent audio `AudioFrame` decoding.
- **Sample-Accurate Gapless Playlist Pre-Opening**: Pre-opens the next solo playlist track in the background during the final 5 seconds (`PlayerCommand::PreloadNextTrack`) and swaps sessions in-place at EOF without flushing the CPAL audio ring when audio formats match (`0.0 ms` silence gap).
- **Zero-Allocation AEAD + `0x0E` `ControlAck` Retransmit + ICE-Lite Path Racer + Auto-Compacting Chat Log**: Reusable transport scratch buffers (`encrypt_into`/`decrypt_into`), 16-slot bounded retransmit ring for critical control packets (`ChatMessage`, `PollState`, `PlaylistState`, `ModerationNotice`), `DirectRelayRacer` direct/relay racing & automatic `HostMigrationPlan` on `HostLost`, and bookmark-preserving `CompactionPolicy` with `<= 4 Hz` coalesced `sync_data()` and `MAX_RECORD_LEN = 65536` enforcement.
- **HDR Tone-Mapping Selector, Primaries-Aware Gamut Mapping & Subtitle `Galley` Cache**: Wired selectable `BT.2390` / `ACES Filmic` / `Hable` / `Reinhard` / `Clip` tone-mapping and `Target SDR White (80–400 nits)` into `EffectsDialog` & `Settings`; added `VideoColorPrimaries::DisplayP3` + hue-preserving soft desaturation for BT.2020 SDR and Display-P3; added 8-entry static subtitle `Galley` cache and ASS `\bord`, `\shad`, `\3c`, `\s` strikeout support.
- **Per-Media Playback Profile Memory**: Atomic TSV `MediaProfileStore` remembering audio track, subtitle track, audio/subtitle delays, playback speed, and aspect mode per file alongside resume position without mutating global defaults.
- **Cross-Platform OS Parity**: Windows 10/11 native dark titlebar (`DWMWA_USE_IMMERSIVE_DARK_MODE`) & `AppUserModelID`, Windows named-pipe Discord Rich Presence (`\\.\pipe\discord-ipc-{0..=9}`), Linux MPRIS2 live `Rate`/`LoopStatus`/`Shuffle` properties & setters, `--portable` / `SYNCVERSE_CONFIG_DIR` self-contained mode, and zero-dependency `syncverse completions <bash|zsh|fish|powershell>`.

### Fixed
- **Media Engine & Safety**: Guarded `AVCodecParameters::format` bounds (`0..AV_PIX_FMT_NB`) prior to `transmute` (UB fix); replaced unscaled `-500..+80ms` audio worker deadband with true DAC playout error fixing negative `SetAudioDelay`, lip-sync lock, and 3×–4× speed starvation; eliminated 0.5–1.5 s embedded audio blackout after forward frame-stepping; eliminated ~47–50 allocs/sec during watch-party PLL slowdown (`< 1.0×`); guarded EBML/Xiph lacing VINT arithmetic against integer overflow panics; documented 100% (`139/139`) of `unsafe` sites enforced by `scripts/audit_safety_comments.sh`.
- **Watch-Party & Relay Security**: Fixed WAN barrier unpause self-cancellation race (`ROOM_STATE_FLAG_BARRIER_PREPARING` + ambient broadcast suppression); hardened `RelayServer` with canonical `IpAddr` buckets, stateless 32-bit `SVREL2` `Register` cookie echo (`--require-cookie` default on `syncverse relay`), `1400 B` MTU cap, and secret-bound relay tokens; preserved original `(seq, wall_ms)` on chat replay to stop reconnect duplicates; stamped authoritative sender identity on relayed `Reaction`/`ChatMessage`; stripped virtual `fd00:5356:5245:4c32::/64` relay IPs from welcome/status broadcasts; enforced `1280 B` MTU-safe caps on `PlaylistState` & `PollState`; fixed stream URL `MediaFingerprint::compare()`.
- **GPU, HDR & Subtitles**: Skipped redundant `queue.write_texture` uploads on unchanged `frame_seq` (0 B/s GPU DMA while paused/hovering); fixed plain SRT/VTT & secondary dual-subtitle dark outlines via `galley_with_override_text_color`; capped PGS/VobSub/DVB bitmap memory at 32 MiB/track with 4-slot texture ring rendering all simultaneous multi-rect bitmaps; added ITU-R BT.2100 HLG OOTF system gamma; resolved embedded MKV ASS `[V4+ Styles]` from stream extradata.
- **UI, Updater, IPC & CI**: Bounded seek/barrier pulse repaints to 33 ms and idle minimized wakeups to 2 s; virtualized playlist queue via `ScrollArea::show_rows` and windowed chat render feed; synced `video_dialog.speed` with speed hotkeys and added 2-click armed `Clear` + inline micro-feedback; fixed Updater SHA-256 verification across Windows & Linux CI checksum formats; wired `syncverse probe --timeout`; added per-session auth nonce to Windows `127.0.0.1` single-instance IPC; added `Swatinem/rust-cache@v2` and `cargo bench --no-run` to CI while restricting release workflows to `v*` tags.

## [2.0.1] - 2027-01-02

### Fixed
- **Cross-Platform True Dual-Stack UDP (`bind_dual_stack_udp`)**: Explicitly clear `IPV6_V6ONLY = false` prior to `bind("[::]:port")` via `socket2` (falling back to `0.0.0.0:port` on IPv4-only hosts), fixing Windows watch-party hosting and `syncverse relay` interoperability with IPv4 peers (where Winsock2 defaults `IPV6_V6ONLY = true`) as well as Linux hosts configured with `net.ipv6.bindv6only = 1`.
- **Dual-Stack NAT Hole-Punching & Relay Client Mapping**: Normalized IPv4-mapped IPv6 peer addresses (`[::ffff:a.b.c.d]`) in `NatMux::{allow_peer, forget_peer, handle_punch, punch_with_diagnostics}` and mapped `RelayClient` sends via `map_target_for_local` so IPv4 peers and relays work seamlessly over dual-stack room sockets.
- **Windows CI Loopback UDP Determinism**: Replaced short blocking `SO_RCVTIMEO` (`10–25ms`) loops in loopback UDP test servers with non-blocking drain loops + `std::sync::Barrier` startup synchronization, eliminating Windows Winsock2 (`afd.sys`) `CancelIo` datagram drop flakes, and documented the invariant in `AGENTS.md` §4.7.

## [2.0.0] - 2026-12-30

### Fixed
- **Audio & Streaming Engine Reliability**: Fixed audio-only MP3/FLAC/Opus/WAV demux throttle, live Hi-Res/Surround format switch flush & livelock, CPAL reconfigure silence deadlock, Hi-Res 7.1 ring capacity (`131,072` samples) & 3–5ch ITU downmix, 1–8ch & dynamic sample-rate DSP (`EQ`/`Compressor`/`NightMode`), instant stream cancellation on Stop/shutdown, HTTP/HLS `reconnect_on_network_error` & live-drop backoff recovery, live-stream seek/A–B/contact-sheet guards, and external audio delay/ReplayGain parity.
- **Watch-Party Protocol & Relay Security**: Upgraded `SVREL1` relay with per-peer routing IDs (`sender_id`/`dest_id`) eliminating multi-peer collisions, relay-IP self-ban, and peer-to-Host spoofing; closed implicit-join room-lock/ban bypass, DJ username-overwrite hijack, bare-username ghost-kick, unauthenticated `HelloAck` reject DoS, stale post-seek/pause barriers, and Host Migration governance/relay loss; capped UPnP HTTP reads & LAN room maps and fixed dual-stack keepalives & `?pass=`/`#fragment` invite links.
- **GPU, Histogram & Subtitles Accuracy**: Fixed Limited-range Luma expansion & BT.601/709/2020 matrices in `VideoHistogram`, 10-bit `P010LE` limited-range shader constants, `capture_frame` transform/LUT parity, dual-subtitle `\an7/\an8/\an9` & multi-cue collision avoidance, on-demand embedded subtitle indexing for `Ctrl+Shift+F` & export, delay-aware search jump, and stale secondary-sub cleanup.
- **UI, Input, Persistence & OS Integration**: Fixed multi-modal double-Escape, `Ctrl+Q` during shortcut capture, Shift/equals hotkey double-firing, Sleep Timer mute/slider edge cases, full v1.1–v1.9 settings persistence + Mute-on-Minimize, dynamic Command Palette shortcut chips, `syncverse://` & `https://` single-instance IPC forwarding, CLI `clip` same-file/hardlink protection & `probe --timeout`, Win32 idle media-key release & `IsWindow`/`GW_OWNER` taskbar validation, Linux `inhibit.rs` D-Bus cookie race, `updater.rs` single-flight guard, bounded file readers, and Discord IPC multi-socket/Flatpak discovery.

### Added
- **Cross-Platform Playlist & `syncverse://` OS Associations**: Registered `.pls`, `.xspf`, and `x-scheme-handler/syncverse` MIME types in `assets/syncverse.desktop`, aligned Flatpak icon rewriting (`Icon=com.syncverse.Syncverse`) and AppStream `<launchable>` desktop-id, and added `.pls`, `.xspf`, `.mka`, `.m3u`, `.m3u8`, and `syncverse://` URL protocol handler registration to `packaging/windows/installer.iss`.

### Changed
- Updated `README.md` with `v2.0.0` production hardening highlights and `syncverse://` OS protocol handler notes.

## [1.9.0] - 2026-12-27

### Added
- **Developer CLI Media Toolkit (`probe`, `clip`, `contact-sheet`)**: Built-in headless CLI subcommands turning `syncverse` into a standalone media utility — `syncverse probe <file|url> [--json]` (pure-Rust stream/codec/chapter inspection), `syncverse clip <file> --start ... --end ... -o <out> [--accurate]`, and `syncverse contact-sheet <file> -o <out.png> [--cols 4 --rows 4]`.
- **Zero-Allocation Real-Time Video Luma/RGB Histogram (`Shift+W`)**: Stride-subsampled 64-bin Luma and RGB Parade waveform overlay (< 0.1 ms even at 4K, 0 heap allocations) with black-crush and highlight-clipping indicators for LUT/HDR tuning.
- **Saved Watch-Party Rooms & Favorite Servers**: Atomic TSV-persisted `RecentRoomStore` inside the Join Watch Party dialog (pin/unpin, rename, relay-aware 1-click reconnect, zero passcodes stored on disk).
- **Persistent Media Bookmarks & Unified Chapters/Bookmarks Drawer (`Ctrl+Shift+B`)**: Per-media atomic `MediaBookmarkStore` with 1-click bookmarking (`B`), unified chronological Chapters + Bookmarks jump drawer, and Markdown chapter-list export.
- **Expanded DSP Benchmarks & v1.8 Adversarial Fuzzing**: Added 512-pt FFT & BS.1770 AGC micro-benchmarks plus 17,000+ deterministic fuzz iterations hardening QR encoding, stream bookmarks, subtitle search/export, and the loudness leveler.

### Changed
- Updated `README.md` with `v1.9.0` feature highlights, CLI media toolkit commands (`probe`, `clip`, `contact-sheet`), and `Shift+W` / `Ctrl+Shift+B` shortcuts.

## [1.8.0] - 2026-12-26

### Added
- **Zero-Allocation Real-Time Dynamic Loudness Leveler (ITU-R BS.1770 AGC)**: Automatically normalizes untagged movies, streams, and podcasts to selectable targets (`Web -14 LUFS`, `Cinema -16 LUFS`, `Broadcast -23 LUFS`) with a `-55 LUFS` anti-pumping noise gate, smooth attack/release gain riding, brickwall true-peak limiter, and live gain HUD in the Effects dialog (`0` heap allocations on the audio hot path).
- **Pure-Rust Scannable Invite QR Codes**: Zero-dependency ISO/IEC 18004 Byte-mode QR code generator (Versions 1–10 with GF(256) Reed-Solomon ECC and optimal 8-mask penalty scoring) rendered pixel-snapped inside the Host Watch Party dialog for instant mobile/laptop invite sharing.
- **Subtitle Dialogue Search (`Ctrl+Shift+F`) & SRT/VTT/Transcript Export**: Instant case-insensitive multi-token & CJK subtitle search modal clicking straight to any line's timestamp, plus 1-click export of loaded subtitles to `.srt`, `.vtt`, or plain-text `.txt` transcript.
- **Saved Stream Bookmarks & Recent URL History (`Ctrl+U`)**: Atomic TSV-persisted pinned and recent HTTP(S)/HLS/DASH/RTSP stream bookmarks integrated directly inside the Open Network URL dialog with pin/unpin, search, and 1-click playback.

### Changed
- Updated `README.md` with `v1.8.0` feature highlights and the `Ctrl+Shift+F` Subtitle Dialogue Search shortcut.

### Fixed
- **CI Port-Flake Elimination & v1.7 Adversarial Fuzz Hardening**: Replaced hardcoded test UDP ports with OS-assigned ephemeral `:0` bindings and added 15,000+ deterministic fuzz iterations hardening `fuzzy_score`, Contact Sheet rendering, and the 512-pt FFT spectrum analyzer.

## [1.7.0] - 2026-12-26

### Added
- **Zero-Allocation FFT Audio Spectrum Visualizer**: Pure-Rust 512-point radix-2 Cooley-Tukey in-place FFT analyzer generating 32 log-spaced smoothed frequency bars with peak-hold caps and zero heap allocations on the audio hot path; renders live reactive bars behind album art on audio-only files & radio streams (0% CPU when playing video).
- **Zero-Config LAN Watch-Party Auto-Discovery (`SVLAN1`)**: Local network UDP multicast/broadcast room beacon (`239.255.18.243:18244`) & live scanner surfacing **"🏠 Local Rooms on LAN"** directly inside the Join Watch Party dialog for 1-click local room joining without typing IP addresses.
- **Fuzzy Command Palette (`Ctrl+K`)**: Instant VS Code / mpv-style keyboard command launcher searching 35+ Syncverse actions across Playback, Video/LUT/Transforms, Audio/DSP, Subtitles, Watch Party, and Tools with live fuzzy scoring and shortcut chips.
- **Video Contact Sheet / Storyboard PNG Exporter**: Pure-Rust multi-frame PNG contact sheet generator (`4×4` grid with evenly spaced interior frames, dark metadata header, and stamped timestamps) with cooperative cancellation and live progress.
- **Expanded Adversarial Fuzz Hardening**: 18,000+ deterministic fuzz iterations hardening `.cube` 3D LUT parsing/trilinear sampling, watch-party sync graph metrics, multi-language chapter classification, and sleep timer math.

### Changed
- Updated `README.md` with `v1.7.0` feature highlights and the `Ctrl+K` Command Palette shortcut.

## [1.6.0] - 2026-12-26

### Added
- **External Audio Track Engine & Auto-Discovery**: Load separate `.mka`, `.flac`, `.aac`, `.mp3`, `.opus`, and `.wav` dubbed or commentary audio tracks synchronized to the main video clock with seek/delay/output-mode parity, plus automatic sibling audio track discovery alongside opened media.
- **3D Cube LUT (`.cube`) Color Grading & GPU Lookup**: Pure-Rust Adobe/DaVinci `.cube` 3D LUT parser (`LUT_3D_SIZE` up to 65), built-in cinematic presets (`Warm Cinema 2383`, `Teal & Orange`, `Anime Vivid`, `Monochrome Noir`), adjustable LUT intensity (`0%–100%`), and single-pass GPU trilinear LUT atlas sampling inside `GPU_VIDEO_WGSL` (zero cost when disabled).
- **Smart Chapter Skip & Sleep Timer**: Multi-language chapter classifier (`Intro`/`OP`, `Recap`, `Outro`/`ED`/`Credits`, `Preview`) with a non-intrusive floating **"⏭ Skip Intro"** pill (plus solo auto-skip option that safely yields to manual prompt in watch parties), and a built-in **Sleep Timer** (`15m`/`30m`/`45m`/`60m`/`End of File`) with smooth 5-second audio fade-out before pausing.
- **Live Watch-Party Network & Sync Telemetry Graph**: Zero-allocation 60-sample RTT & Drift dual-sparkline graph with `±15 ms` deadband shading, p95 RTT/jitter stats, stability score, and PLL zone/transport indicators inside the Watch-Party sidebar.
- **Expanded Adversarial Fuzz Hardening**: 15,000+ deterministic fuzz iterations hardening PLS/XSPF/M3U playlists, chat/JSONL export, slash commands, keybinding/settings parsers, and ASS motion/karaoke math.

### Changed
- Updated `README.md` with `v1.6.0` feature highlights.

### Fixed
- **Playlist UTF-8 Slicing Hardening**: Fixed a multi-byte UTF-8 character boundary slicing panic in `playlist.rs` uncovered by the `v1.6.0` adversarial fuzz harness.

## [1.5.0] - 2026-12-26

### Added
- **GPU Video Transforms & Single-Pass Deinterlacing**: Live `0°/90°/180°/270°` user video rotation (additive to container display matrix), zero-cost Horizontal/Vertical mirror flip, and single-pass GPU spatial bob/weave anti-combing deinterlacing (`VideoDeinterlaceMode::BobSpatial`) inside `GPU_VIDEO_WGSL` with zero overhead when off.
- **Watch-Party Moderation & Room Lock**: Host `/kick <user> [reason]`, `/ban <user> [reason]`, `/unban <user>`, and `/lock` / `/unlock` room controls backed by `PacketType::ModerationNotice (0x14)`, `HelloStatus::{Banned, RoomLocked}`, and `ByeReason::{Kicked, Banned}` with peer-IP and username banlist enforcement.
- **Customizable Keyboard Shortcuts & Presets**: Zero-allocation `KeyBindings` registry with built-in **Syncverse Default**, **mpv**, **VLC**, and **YouTube** presets, live conflict detection/displacement, and atomic persistence in `settings.cfg`.
- **Chat Transcript & Bookmarks Export**: Pure-Rust zero-dependency `/export-chat [md|txt|jsonl|bookmarks]` exporter generating Markdown timelines, plain text, RFC 8259 JSON Lines, and chronological bookmark jump sheets.
- **PLS & XSPF Playlist Support**: Pure-Rust `.pls` (Shoutcast/Icecast) and `.xspf` (VLC XML) playlist parsers/exporters with automatic drag-and-drop format detection.

### Changed
- Updated `README.md` with `v1.5.0` feature highlights and new watch-party moderation/export slash commands.

## [1.4.0] - 2026-12-26

### Added
- **Single-Pass GPU Catmull-Rom Bicubic Upscaling**: Optional 5-tap bilinear-fetched Catmull-Rom bicubic luma upscaler integrated directly inside the single-pass `wgpu` fragment shader (`VideoScalingFilter::{Bilinear, BicubicCatmullRom}`) with overshoot clamping, zero extra render passes, and zero overhead when Bilinear is active.
- **mpv-Style "Stats for Nerds" Telemetry HUD (`Shift+I`)**: Zero-allocation real-time pipeline overlay displaying video codec/resolution/pixel format/HWDec backend/HDR transfer/scaling filter, live 64-frame frame-time sparkline (FPS, avg/p95, jitter, dropped frames, HW transfer µs), audio format/LUFS/peak/A-V sync offset, and watch-party RTT/PLL/drift/transport telemetry.
- **Windows Native Global Media Keys Bridge**: Zero-dependency Win32 `HWND_MESSAGE` background listener (`WM_HOTKEY` / `WM_APPCOMMAND`) bringing global hardware Play/Pause, Stop, Next, and Previous media-key control on Windows alongside Linux MPRIS2.
- **Hardware Decode Capability Probe & Enhanced `syncverse --diagnose`**: Structured VA-API / Vulkan Video / CUDA / D3D11VA capability probing, Linux `/dev/dri/renderD*` discovery, zero-copy readiness diagnostics, and rolling HW→SW transfer telemetry (`HwTransferStats`).
- **Pure-Rust Micro-Benchmarks & Adversarial Fuzz Hardening**: Zero-dependency `cargo bench` suites across `syncverse-codecs` (BT.709 color, 10-band EQ, Night Mode, Spatializer, LUFS) and `syncverse-sync` (wire/AEAD/SVREL1/NTP/PLL), plus 10,000+ iteration deterministic adversarial fuzzing of binary demuxers, subtitle parsers, and network wire decoders proving zero panics or overflows.

### Changed
- Updated `README.md` with `v1.4.0` feature highlights, `Shift+I` Stats for Nerds shortcut, and `cargo bench` / `--diagnose` developer commands.

### Fixed
- **ISOBMFF `stts`/`ctts`/`stss` OOM/DoS Hardening**: Bounded sample-table allocation sizes against malformed MP4/ISOBMFF boxes discovered during adversarial fuzzing so crafted atom counts cannot trigger unbounded allocations or panics.

## [1.3.0] - 2026-12-26

### Added
- **Dual Subtitles & Advanced ASS Typesetting**: Added simultaneous primary + secondary subtitle tracks with smart top/bottom non-overlapping layout for language learning and dual-sub anime, plus pure-Rust ASS `\move(x1,y1,x2,y2[,t1,t2])` motion interpolation, `\fs` relative font scaling, `\alpha`/`\1a` per-span transparency, `\k`/`\kf`/`\ko` karaoke timing sweep highlights, and `\clip` rectangular clipping.
- **Studio-Grade Audio & Hi-Res/Surround Output**: Added native Hi-Res sample-rate preservation (`44.1` / `48` / `88.2` / `96` / `192 kHz` FLAC/PCM without lossy resampling), selectable Audio Output Modes (`Stereo`, `Dialogue Boost`, `5.1/7.1 Surround Passthrough`, `Mono`), zero-allocation Mid/Side Stereo Spatializer (`0%–200%` width), and zero-allocation ITU-R BS.1770 K-weighted Momentary Loudness (`LUFS`) & peak metering.
- **Frame-Accurate Smart Clip Export & A–B Loop Export**: Added exact `[start, end]` frame-accurate clip export mode alongside instant zero-reencode lossless keyframe mode, live export progress & cancellation, `/clip --accurate`, and 1-click A–B loop clip export from the controls bar.
- **Native Taskbar / Dock Progress**: Added zero-dependency Win32 COM `ITaskbarList3` taskbar progress on Windows and `com.canonical.Unity.LauncherEntry` D-Bus dock progress on Linux (GNOME Dash-to-Dock / KDE Plasma).
- **SHA-256 Verified Updater & Linux Packaging Ecosystem**: Added pure-Rust FIPS 180-4 SHA-256 `SHA256SUMS.txt` verification in the release updater, plus Flatpak manifest (`com.syncverse.Syncverse.yml`), FreeDesktop AppStream metadata (`com.syncverse.Syncverse.metainfo.xml`), and AppImage builder (`build_appimage.sh`).

### Changed
- Updated `README.md` with `v1.3.0` feature highlights and expanded Linux packaging documentation (Flatpak, AppImage, RPM, Tarball).

## [1.2.0] - 2026-12-25

### Added
- **Self-Hostable Pure-Rust UDP Relay**: Added `syncverse relay --bind [::]:18243` and `?relay=` invite link support for 100% connectivity across mobile hotspots and dual-CGNAT ISPs, forwarding opaque ChaCha20-Poly1305 E2EE packets without inspecting room traffic.
- **Network Streaming (`Ctrl+U`)**: Added HTTP(S), HLS (`.m3u8`), and DASH streaming support with automatic reconnect and instant cancellation.
- **Synchronized Shared Playlist Queue**: Added host-authoritative room queue synchronization with `media_hash` matching across watch-party peers.
- **Dual-Stack IPv6 & PCP (RFC 6887)**: Added cross-platform dual-stack IPv6 sockets and Port Control Protocol firewall pinholes alongside UPnP/NAT-PMP.
- **Decoupled Sync Worker**: Moved NTP/PLL synchronization to a dedicated `syncverse-sync-worker` thread with non-blocking DNS resolution for jitter-free clock alignment.

### Changed
- Updated `README.md` with `v1.2.0` feature highlights, `Ctrl+U` shortcut, `syncverse relay` CLI usage, and revised dual-CGNAT/Symmetric NAT troubleshooting guidance.

## [1.1.0] - 2026-12-25

### Added
- **GPU Video Polish & HDR10**: Added CAS sharpening & debanding shader controls in the video settings UI, HDR10 BT.2390 tone-mapping with native P010LE planar upload, and Vulkan/CUDA hardware decode probing alongside VA-API/D3D11VA.
- **Subtitles & MKV Fonts**: Extended ASS V4+ subtitle styling (`\pos`, `\fad`) and wired embedded MKV font attachment loading.
- **Watch-Party Controls**: Added DJ lock, interactive `PollState` tallies, `HostHandoff` controls, and media-hash persistent bookmarks.
- **Runtime & Desktop Integration**: Added audio/subtitle language preference rules, auto-next-episode queueing, continue watching persistence, async chat I/O, MPRIS2 desktop media controls, and `--diagnose` CLI diagnostics.
- **UI & UX Polish**: Added theme presets, video zoom/pan controls, tap-to-sync shortcut, and draggable A-B repeat loop handles.

## [1.0.0] - 2026-12-24

### Added
- **Windows Bare-Metal Parity**: Embedded `.rc`/`.manifest` application metadata and icon resources, console-free GUI subsystem with seamless parent-console attachment for CLI invocations, Windows atomic file writes (`ReplaceFileW` / safe rename), native default gateway discovery for UPnP/NAT-PMP, and optional Inno Setup Windows Defender Firewall rule for Watch Party UDP traffic.
- **Linux & Windows GitHub Release Artifacts**: Automated production release builds publishing `syncverse-v1.0.0-linux-x86_64.tar.gz` and `Syncverse-Setup-v1.0.0-x64.exe` directly to GitHub Releases.
- **Planar GPU & HDR10 Pipeline**: Direct planar YUV420p/YUV422p/P010 GPU texture uploads with `wgpu` shaders, HDR10 tone-mapping, bitmap subtitle overlays, and multi-node hardware decode fallback (VA-API on Linux, D3D11VA on Windows).
- **WAN & Security Lockdown**: Automatic `100.64.0.0/10` CGNAT detection, hardened STUN/hole-punching diagnostics, PLL anti-windup, loss-tolerant unpause barriers, `fsync` durability for chat/state logs, and strict CI/dependency verification.

### Changed
- Polished `README.md` for `v1.0.0` launch with CI/Release/License/Rust badges, `syncverse chat export` CLI documentation, prebuilt Linux/Windows artifact install instructions, and a Troubleshooting & FAQ section.

## [0.10.0] - 2026-12-23

### Added
- Planar GPU video rendering, HDR10 tone-mapping support, bitmap subtitle overlays, audio device picker, ReplayGain, and gapless decode integration.
- Windows pure-Rust CI job (`windows-latest`) in `.github/workflows/ci.yml` verifying `syncverse-common`, `syncverse-sync`, and `syncverse-chat` on every push and pull request.
- Open-source repository hygiene: `CONTRIBUTING.md`, `SECURITY.md`, GitHub issue templates (bug report and feature request), enriched `Cargo.toml` workspace metadata, and RPM Fusion `libavcodec-freeworld` documentation in `packaging/linux/syncverse.spec`.

### Fixed
- Hardened WAN STUN/CGNAT handling, PLL anti-windup, loss-tolerant barriers, security boundaries, and `fsync` durability.
- Fixed pre-host STUN reader, runtime state-machine/memory bugs, migration port reuse, and CLI ergonomics.

## [0.9.0] - 2026-12-23

### Added
- **Event-Driven Runtime & Audio Recovery**: Event-driven waits across core loops, automatic CPAL hot-unplug recovery, ReplayGain support, and subtitle discard/backtrack handling.
- **Media & GPU Pipeline**: `PlanarFramePool` buffer reuse, multi-node VA-API fallback, styled subtitles, unity-gain audio bypass, and thumbnail/clip export hardening.
- **UI & Watch-Party UX**: Fullscreen auto-hide fix, styled subtitle rendering, cover art display, resume bars, chapters navigation, mini-player / PiP mode, and chat export (`/export`).
- **Sync & Chat**: Host migration wire endpoints, 32-message welcome chat replay on join, NAT punch diagnostics, and Windows/Linux packaging polish.

## [0.8.0] - 2026-12-22

### Added
- **Watch-Party & Sync Hardening**: No-media barrier guard, clock-jump recovery, out-of-order packet fencing, and ghost-peer eviction.
- **UI Guards**: Late-joiner host prompt, media mismatch banner, audio now-playing card, and focus/input guards.
- **Media & Clock Resilience**: Cover-art handling, mid-stream switches, NOPTS/0-byte resilience, zero-alloc DSP, CPAL hot-unplug health/reopen, and `MasterClock` NaN/Inf/rapid-transition hardening.

## [0.7.0] - 2026-12-20

### Added
- **Planar GPU, Thumbnails & Clips**: Planar YUV/HDR viewport upload, SAR and rotation transforms, seekbar thumbnail previews, lossless clip export, MKV font attachments, and styled subtitle spans.
- **Watch-Party & Chat**: Buffering telemetry, barrier countdown, host migration foundations, chat deduplication, persistent bookmarks, and poll tally bars.
- **System Integration**: Multi-node VA-API/hardware backend probing, Night Mode DSP preset, and single-instance Unix IPC.

## [0.6.0] - 2026-12-10

### Added
- **Micro-Feedback UX & GPU Shaders**: Responsive layout, `wgpu` planar YUV/HDR shader, and `syncverse://` invite links.
- **Pipeline Hardening**: Shrunk video ring buffer to 8, wired WSOLA pitch-preserving tempo, async resume I/O, fast frame-stepping, and interruptible seeking.

## [0.5.0] - 2026-11-18

### Added
- **VA-API Hardware Decoding (Linux, Opt-in)**: Added `--hwdec=off|auto|vaapi`, `SYNCVERSE_HWDEC` / `SYNCVERSE_HWDEC_DEVICE` environment variables, and Preferences selection. Uses hardware decode with CPU readback and falls back cleanly to software decoding with an OSD notice if initialisation or profile support fails.
- **NAT Traversal for Watch Parties**:
  - Opt-in RFC 8489 STUN discovery ("Detect public address" button in Host/Connect dialogs) using `stun.l.google.com:19302` and `stun.cloudflare.com:3478` to report public `ip:port` and NAT type (`Open`, `EndpointIndependent`, `Symmetric`).
  - UDP hole punching over the shared room socket via `NatMux` and `DatagramInterceptor`.
  - NAT-PMP support alongside hardened UPnP IGD port mapping.
- **Room Resilience**: Added `Hello` / `HelloAck` handshake, periodic heartbeats, host-loss detection, automatic reconnect, clean `Bye` on exit, and a live connection state badge in the sidebar (`Connecting`, `Connected`, `Reconnecting`, `Failed`, `Closed`).
- **Persistence & Resume**:
  - Settings stored atomically at `$XDG_CONFIG_HOME/syncverse/settings.conf` (volume, mute, username, last host, sidebar state, hwdec mode, resume policy, per-file memory toggle, subtitle style, equalizer).
  - Resume-last-position (`Ask` / `Always` / `Never` with an 8-second resume banner, suppressed in watch-party rooms) and per-file track, delay, and aspect-ratio memory at `$XDG_STATE_HOME/syncverse/resume.tsv`.
- **Queue & Frame-Stepping Improvements**:
  - Automatic playlist queue persistence at `$XDG_STATE_HOME/syncverse/queue.m3u` with drag-reorder in the queue dialog, multi-file drop queuing, and **Add to queue** / **Play next** actions.
  - True frame-stepping (`.` / `,`) using presented-PTS history and exact-target paused seeks (solo and host only; disabled for watch-party clients).
  - A-B repeat loop gated to solo and host only.
- **Footprint & Documentation**: Added `scripts/bench_footprint.sh`, `scripts/footprint_baseline_v0.4.0.txt`, `tests/e2e_phase5/README.md`, and updated `README.md` and `PROJECT.md`.

### Fixed
- Corrected `README.md` audio backend description (`cpal` primary with subprocess/null fallback), verification script reference (`verify_phase1.sh`), and full keyboard/mouse shortcut table.
- Undecodable UDP datagrams in watch-party transport are now skipped and counted instead of aborting `poll_and_process`.
