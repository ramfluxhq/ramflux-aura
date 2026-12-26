//! Build script of `rfa-voice-host`: wires run-time search paths (`@rpath`) for the in-process
//! native runtime dynamic libraries (`librfa_qwentts.dylib`, `librfa_transcribe.dylib`,
//! `librfa_apple_translation.dylib`).
//!
//! Each `-sys` crate emits its `@rpath/lib<name>.dylib` into `target/<profile>/native-libs/`.
//! Because link arguments of library crates do not propagate to binary targets, `rfa-voice-host`
//! adds the profile `native-libs/` directory plus relative `@executable_path` fallbacks whenever
//! any native runtime feature is enabled.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let native = [
        "CARGO_FEATURE_QWENTTS",
        "CARGO_FEATURE_TRANSCRIBE",
        "CARGO_FEATURE_APPLE_TRANSLATION",
    ];
    if native.iter().all(|f| std::env::var_os(f).is_none()) {
        return;
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let profile_dir = out
        .ancestors()
        .nth(3)
        .expect("OUT_DIR lies below the profile directory");
    println!(
        "cargo:rustc-link-arg-bins=-Wl,-rpath,{}",
        profile_dir.join("native-libs").display()
    );
    println!("cargo:rustc-link-arg-bins=-Wl,-rpath,@executable_path/native-libs");
    println!("cargo:rustc-link-arg-bins=-Wl,-rpath,@executable_path/../Frameworks");
}
