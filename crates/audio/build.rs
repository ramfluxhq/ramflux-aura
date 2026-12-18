// Build script: compile the Core Audio process-tap and device-enumeration Objective-C shims on macOS.
//
// On other platforms this is a no-op, so the crate stays cross-platform. The
// shim requires the macOS 14.4+ SDK (CATapDescription / AudioHardwareCreateProcessTap).

fn main() {
    export_driver_version();

    // CARGO_CFG_TARGET_OS reflects the *target* (correct under cross-compilation),
    // unlike cfg!(target_os = ...) which reflects the build host.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    build_macos_shims();
}

/// Compile and link the Objective-C shims. `cc` is a build dependency of macOS
/// hosts only, so the function does not exist elsewhere.
#[cfg(not(target_os = "macos"))]
fn build_macos_shims() {}

/// Compile and link the Objective-C shims.
#[cfg(target_os = "macos")]
fn build_macos_shims() {
    println!("cargo:rerun-if-changed=native/rfa_tap.m");
    println!("cargo:rerun-if-changed=native/rfa_tap.h");
    println!("cargo:rerun-if-changed=native/rfa_procs.m");
    println!("cargo:rerun-if-changed=native/rfa_procs.h");
    println!("cargo:rerun-if-changed=native/rfa_devices.m");
    println!("cargo:rerun-if-changed=native/rfa_devices.h");
    println!("cargo:rerun-if-changed=native/rfa_defaults.m");
    println!("cargo:rerun-if-changed=native/rfa_defaults.h");
    println!("cargo:rerun-if-changed=native/rfa_power.m");
    println!("cargo:rerun-if-changed=native/rfa_power.h");
    println!("cargo:rerun-if-changed=native/rfa_output.m");
    println!("cargo:rerun-if-changed=native/rfa_output.h");
    println!("cargo:rerun-if-changed=native/rfa_mic.m");
    println!("cargo:rerun-if-changed=native/rfa_mic.h");

    cc::Build::new()
        .file("native/rfa_tap.m")
        .file("native/rfa_procs.m")
        .file("native/rfa_devices.m")
        .file("native/rfa_defaults.m")
        .file("native/rfa_power.m")
        .file("native/rfa_output.m")
        .file("native/rfa_mic.m")
        .flag("-fobjc-arc")
        .flag("-fmodules")
        .warnings(false)
        .compile("rfa_tap");

    println!("cargo:rustc-link-lib=framework=CoreAudio");
    println!("cargo:rustc-link-lib=framework=AudioToolbox");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=AVFoundation");
    println!("cargo:rustc-link-lib=framework=IOKit");

    // Objective-C `@available(...)` lowers to `___isPlatformVersionAtLeast` in
    // `libclang_rt.osx.a`, which rustc omits when linking with `-nodefaultlibs`.
    if let Ok(output) = std::process::Command::new("clang")
        .arg("--print-runtime-dir")
        .output()
        && output.status.success()
    {
        let dir = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !dir.is_empty() {
            println!("cargo:rustc-link-search=native={dir}");
            println!("cargo:rustc-link-lib=static=clang_rt.osx");
        }
    }
}

/// Export the driver's version, whose single source is `driver/macos/VERSION`, as
/// `RFA_DRIVER_VERSION` for `driver_status::EXPECTED_DRIVER_VERSION`.
fn export_driver_version() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../driver/macos/VERSION");
    println!("cargo:rerun-if-changed={}", path.display());
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "cannot read the driver version file {}: {e}",
            path.display()
        )
    });
    let version = text.trim();
    let parts: Vec<&str> = version.split('.').collect();
    assert!(
        parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
        "{} must hold X.Y.Z, found {version:?}",
        path.display()
    );
    println!("cargo:rustc-env=RFA_DRIVER_VERSION={version}");
}
