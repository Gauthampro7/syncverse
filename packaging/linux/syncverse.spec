Name:           syncverse
Version:        0.8.0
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
* Tue Dec 22 2026 Gautham <gautham@syncverse.local> - 0.8.0-1
- Initial native Fedora RPM specification for Syncverse
