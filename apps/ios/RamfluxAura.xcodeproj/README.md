# Xcode Project

This directory will contain the Xcode project file.

To set up:
1. Open Xcode -> Create new project -> iOS App -> SwiftUI
2. Set product name to "RamfluxAura"
3. Set bundle identifier to "org.ramflux.aura"
4. Copy Swift source files from this directory
5. Add bridging header: RamfluxAura-Bridging-Header.h
6. Link librfa_ffi.a (built via build-rust.sh)
7. Add Library Search Paths to the Rust target directory

See the project README for detailed setup instructions.
