# Ramflux Aura

<!-- Badges -->
[![CI](https://github.com/ramfluxhq/ramflux-aura/actions/workflows/ci.yml/badge.svg)](https://github.com/ramfluxhq/ramflux-aura/actions)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE)
[![Rust 1.100.1](https://img.shields.io/badge/rust-1.100.1-orange.svg)](https://www.rust-lang.org/)

An open-source, cross-platform, real-time ambient desktop interaction and voice AI companion for the Ramflux ecosystem.

> Built for low-latency, interruptible real-time voice, multilingual translation, and desktop-to-mobile live AI interaction.

## Core Concept

Ramflux Aura runs natively at the desktop layer with full-duplex, interruptible real-time audio, local and remote AI inference (including native `tv-tcp/v1` binary streaming for Tensvode), and real-time interaction bridging between mobile Ramflux clients, desktop workflows, and local agents.

## Quick Start

```bash
# Clone the repository
git clone https://github.com/ramfluxhq/ramflux-aura.git
cd ramflux-aura

# macOS: build and open the app bundle (debug, ad-hoc signed)
scripts/run-app.sh

# macOS: release bundle in dist/ ("Ramflux Aura.app")
scripts/package-macos.sh

# Other platforms: build and run the bare binary
cargo run -p rfa-desktop
```

On macOS use the bundle: microphone and call-audio permissions belong to the
application bundle, and a binary started from a terminal gets its permissions
attributed to the terminal (call-audio capture then delivers silence). See
[packaging/macos/README.md](packaging/macos/README.md).

See the [Installation Guide](docs/installation.md) for platform-specific prerequisites.

## Platform Matrix

| Platform | Tech Stack | Role |
|----------|-----------|------|
| Desktop | Rust + egui/eframe | Persistent ambient real-time companion & desktop relay |
| iOS | Swift/SwiftUI + Rust Core | Native mobile real-time entry |
| Android | Kotlin/Compose + Rust Core | Native mobile real-time entry |

## Project Structure

```
ramflux-aura/
├── apps/
│   ├── desktop/          # Rust + egui desktop application
│   ├── ios/              # Native iOS app
│   └── android/          # Native Android app
├── crates/
│   ├── core/             # App-level shared entry, lifecycle, engine
│   ├── session/          # Session + interpreting state machines, turns, driver
│   ├── audio/            # Audio I/O, per-app capture, resampling, VAD, buffers
│   ├── protocol/         # Command/event contracts, transport
│   ├── config/           # Configuration model, defaults, migration
│   ├── storage/          # Local SQLite storage
│   ├── observe/          # Tracing, metrics, diagnostics
│   ├── security/         # Token/secret management, sanitization
│   ├── ffi/              # C API bridge for iOS/Android
│   ├── desktop-ui/       # egui view layer
│   ├── i18n/             # Internationalization (EN, ZH-CN)
│   ├── adapters/         # MT/TTS adapters (translation, voice synthesis)
│   ├── voice-host/       # Headless full-duplex bidirectional voice daemon (rfa-voice-host)
│   ├── voice-host-client/# Async Unix socket client SDK for aura-voice-rpc/v1
│   └── testkit/          # Test utilities and mocks
├── docs/                 # Documentation
└── scripts/              # Build and CI scripts
```

## Documentation

| Document | Description |
|----------|-------------|
| [Installation Guide](docs/installation.md) | Build and install on all platforms |
| [User Guide](docs/user-guide.md) | Features, settings, keyboard shortcuts, troubleshooting |
| [Architecture Overview](docs/architecture.md) | System design, crate map, data flow, threading model |
| [Protocol Specification](docs/protocol.md) | Commands, events, error codes, transport details |
| [Companion Protocol](docs/companion-protocol.md) | `aura-companion/v1` mobile-to-desktop passthrough and safety gates |
| [Voice Host Protocol](docs/voice-host-protocol.md) | `aura-voice-rpc/v1` headless dual-track full-duplex voice daemon |
| [CHANGELOG](CHANGELOG.md) | Release history and changes |
| [CONTRIBUTING](CONTRIBUTING.md) | How to contribute |

## Build

```bash
# Build entire workspace
cargo build --workspace

# Check compilation
cargo check --workspace

# Run tests
cargo test --workspace

# Run desktop app (macOS: scripts/run-app.sh, inside a bundle)
cargo run -p rfa-desktop

# macOS application bundle (release): dist/Ramflux Aura.app
scripts/package-macos.sh

# Lint
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
```

## Engineering Standards

- Rust 2024 Edition (1.100.1)
- Zero `unwrap()` / `expect()` / `todo!()` / `unimplemented!()` in production code
- Explicit error handling with `thiserror`
- Audio thread and UI thread strictly isolated
- All state changes through the session state machine
- Structured tracing with sensitive data sanitization
- `parking_lot::Mutex` for synchronization (not `std::sync::Mutex`)

## License

[MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE). The bundled fonts (Hanken Grotesk, JetBrains Mono, Noto Sans SC) are licensed under the SIL Open Font License 1.1; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
