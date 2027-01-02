Name:           syncverse
Version:        2.1.1
Release:        1%{?dist}
Summary:        Standalone synchronized desktop media player and watch-party platform

License:        MIT
URL:            https://github.com/Gauthampro7/syncverse
Source0:        %{url}/archive/v%{version}/%{name}-%{version}.tar.gz

BuildRequires:  rust
BuildRequires:  cargo
BuildRequires:  clang-devel
BuildRequires:  ffmpeg-free-devel
BuildRequires:  alsa-lib-devel
BuildRequires:  desktop-file-utils
BuildRequires:  pkgconfig

Requires:       hicolor-icon-theme
# Note: Fedora's default ffmpeg-free package omits patent-encumbered codecs
# (e.g., H.264/HEVC). Users who need those codecs should install
# libavcodec-freeworld from RPM Fusion.

%description
Syncverse is an open-source, standalone desktop media player and long-distance
synchronized watch-party platform written in pure, idiomatic Rust. It features
a hardware-accelerated eframe/egui/wgpu desktop UI, universal container/codec
support, RFC 5905 NTP + discrete PI PLL synchronization, and a crash-resilient
dual-temporal binary chat log.

%prep
%autosetup

%build
cargo build --release --workspace --locked

%install
install -Dpm 0755 target/release/syncverse %{buildroot}%{_bindir}/syncverse
install -Dpm 0644 assets/syncverse.desktop %{buildroot}%{_datadir}/applications/syncverse.desktop
install -Dpm 0644 assets/syncverse.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/syncverse.svg
desktop-file-validate %{buildroot}%{_datadir}/applications/syncverse.desktop

%files
%license LICENSE
%doc README.md
%{_bindir}/syncverse
%{_datadir}/applications/syncverse.desktop
%{_datadir}/icons/hicolor/scalable/apps/syncverse.svg

%changelog
* Sat Jan 02 2027 Gautham - 2.1.1-1
- v2.1.1 patch release: clear AV_PKT_FLAG_DISCARD in zero-copy raw audio packet decoding to prevent FFmpeg 6.x AAC priming double-trimming

* Sat Jan 02 2027 Gautham - 2.1.0-1
- v2.1.0 release: direct HW-decode PlanarFramePool readback, zero-copy raw-packet demux/decode, gapless next-track pre-opening, paused GPU upload skip, BT.2100 HLG OOTF + ACES Filmic + Display-P3/BT.2020 gamut mapping, embedded MKV ASS styles & bounded multi-rect PGS bitmaps, WAN barrier race & SVREL2 relay cookie/MTU/0-alloc AEAD + ControlAck hardening, virtualized playlist & per-media profiles, Win11 dark titlebar/Discord RPC/IPC nonce, MPRIS2 live state, portable mode, and native shell completions

* Sat Jan 02 2027 Gautham - 2.0.1-1
- v2.0.1 patch release: true cross-platform dual-stack UDP sockets (IPV6_V6ONLY=false via socket2) fixing Windows IPv4 hosting/relay interoperability, dual-stack NatMux hole-punching & RelayClient IPv4-mapped addressing, and Windows Winsock SO_RCVTIMEO test hardening

* Wed Dec 30 2026 Gautham - 2.0.0-1
- v2.0.0 release: deep forensic edge-case hardening across audio/streaming reliability, SVREL2 watch-party relay security, GPU/P010LE/histogram/subtitle accuracy, UI/input/settings persistence, OS integration (syncverse:// & playlist associations), and Win32/Linux IPC hardening

* Sun Dec 27 2026 Gautham - 1.9.0-1
- v1.9.0 release: CLI media toolkit (probe/clip/contact-sheet), live video histogram (Shift+W), saved watch-party rooms, unified chapters/bookmarks drawer (Ctrl+Shift+B), and expanded DSP benchmarks & v1.8 fuzzing

* Sat Dec 26 2026 Gautham - 1.8.0-1
- v1.8.0 release: BS.1770 loudness AGC leveler, pure-Rust invite QR codes, Ctrl+Shift+F subtitle search/export, saved stream bookmarks, and CI port-flake elimination

* Sat Dec 26 2026 Gautham - 1.7.0-1
- v1.7.0 release: zero-allocation FFT audio spectrum visualizer, zero-config LAN watch-party discovery, Ctrl+K fuzzy command palette, PNG contact sheet exporter, and expanded fuzz hardening

* Sat Dec 26 2026 Gautham - 1.6.0-1
- v1.6.0 release: external audio track engine & auto-discovery, GPU 3D Cube LUT color grading, smart chapter skip & sleep timer, live watch-party sync telemetry graph, and expanded fuzz hardening

* Sat Dec 26 2026 Gautham - 1.5.0-1
- v1.5.0 release: GPU video transforms & deinterlacing, watch-party moderation & room lock, customizable keybindings & presets, chat transcript/bookmark export, and PLS/XSPF playlists

* Sat Dec 26 2026 Gautham - 1.4.0-1
- v1.4.0 release: GPU Catmull-Rom bicubic upscaling, Shift+I Stats for Nerds HUD, Win32 native global media keys, HWDec diagnostics (--diagnose), and fuzz/bench hardening

* Sat Dec 26 2026 Gautham - 1.3.0-1
- v1.3.0 release: dual subtitles with ASS typesetting, Hi-Res/surround audio DSP & LUFS metering, frame-accurate smart clip export, native taskbar/dock progress, SHA-256 verified updater, and Flatpak/AppStream/AppImage packaging

* Fri Dec 25 2026 Gautham - 1.2.0-1
- v1.2.0 release: self-hostable pure-Rust UDP relay, HTTP(S)/HLS/DASH network streaming, synchronized shared room playlist queue, dual-stack IPv6 & PCP (RFC 6887), and decoupled syncverse-sync-worker thread with async DNS

* Fri Dec 25 2026 Gautham - 1.1.0-1
- v1.1.0 release: GPU CAS/deband shader controls, HDR10 BT.2390 with native P010LE, Vulkan/CUDA hwdec, ASS V4+ styling & MKV fonts, DJ lock/polls/host handoff, language rules, auto-next-episode, MPRIS2, --diagnose CLI, and UX polish

* Thu Dec 24 2026 Gautham - 1.0.0-1
- Stable v1.0.0 release: standalone native media player & synchronized watch-party platform with Windows native hardening, gateway discovery, and full cross-platform CI parity

* Wed Dec 23 2026 Gautham - 0.10.0-1
- Planar GPU video & HDR10, bitmap subtitle overlays, D3D11VA support, WAN/STUN/CGNAT hardening, security & soundness fixes, and Windows CI parity

* Wed Dec 23 2026 Gautham - 0.9.0-1
- Event-driven performance improvements, CPAL hot-unplug auto-recovery, styled subtitles, cover art, mini-player/PiP, full host migration, and RPM Fusion libavcodec-freeworld packaging note

* Tue Dec 22 2026 Gautham - 0.8.0-1
- Initial native Fedora RPM specification for Syncverse
