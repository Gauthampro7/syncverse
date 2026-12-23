# Security Policy

## Supported Versions

| Version | Supported |
| ------- | --------- |
| 0.9.x   | Yes       |
| < 0.9   | No        |

## Reporting a Vulnerability

If you discover a security vulnerability in Syncverse, **please do not open a public GitHub issue**.

Instead, report it privately via GitHub Security Advisories on this repository so it can be investigated and patched before public disclosure. Please include:

- A clear description of the vulnerability and its potential impact.
- Steps to reproduce or a minimal proof of concept.
- Affected Syncverse version, operating system, and build configuration.

## Security Architecture Overview

- **Watch-Party Transport Encryption**: Syncverse supports authenticated encryption for watch-party room traffic using **ChaCha20-Poly1305** to protect room state and chat messages in transit.
- **Native Sandboxed Decoding & Rendering**: Syncverse processes media directly inside its own Rust process using `ffmpeg-next` / `symphonia` with bounds-checked binary/bitstream readers (`ByteReader`, `BitReader`) and strictly avoids spawning external monolithic player binaries (`mpv`, `vlc`) or embedding external database engines (`sqlite`, `rocksdb`).
- **Crash-Resilient Local Storage**: Chat logs (`syncplay_chat.bin`) use `0xAA55` framing and IEEE 802.3 CRC32 checksums with forward-scanning false-sync recovery; configuration and resume files are written atomically.
- **Automated Auditing**: Every push and pull request runs `./scripts/audit_dependencies.sh` in CI to enforce dependency allowlist/blacklist invariants.
