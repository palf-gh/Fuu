//! Windows: copy the llama.cpp / ggml DLLs (libraries and the run-time-loaded
//! backends) beside the executables of this build, so `cargo run`, tests and
//! examples find them, and into `<workspace>/target/llama-dlls/<profile>`, a
//! fixed place `cargo packager` bundles them from whatever `CARGO_TARGET_DIR`
//! is (the release job uses a short one to stay under Windows' path limit).

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Some(backends) = std::env::var_os("DEP_LLAMA_BACKENDS_DIR").map(PathBuf::from) else {
        println!("cargo:warning=llama.cpp backends directory unknown; DLLs not copied");
        return;
    };
    println!("cargo:rerun-if-env-changed=DEP_LLAMA_BACKENDS_DIR");
    let sources = [backends.clone(), backends.parent().map(|p| p.join("bin")).unwrap_or_default()];

    let mut destinations = Vec::new();
    // The profile directory is the parent of the `build` directory that holds
    // OUT_DIR (`<profile>/build/<pkg>-<hash>/out` or `<profile>/build/<pkg>/<hash>/out`).
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    if let Some(profile) = out.ancestors().find(|p| p.file_name().is_some_and(|n| n == "build")).and_then(Path::parent) {
        destinations.extend([profile.to_path_buf(), profile.join("examples"), profile.join("deps")]);
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    if let (Some(workspace), Ok(profile)) = (manifest.parent().and_then(Path::parent), std::env::var("PROFILE")) {
        let staging = workspace.join("target").join("llama-dlls").join(profile);
        if let Err(e) = std::fs::create_dir_all(&staging) {
            println!("cargo:warning=could not create {}: {e}", staging.display());
        }
        destinations.push(staging);
    }

    for dest in destinations {
        if !dest.is_dir() {
            continue;
        }
        for dir in &sources {
            copy_dlls(dir, &dest);
        }
    }
}

fn copy_dlls(from: &Path, to: &Path) {
    let Ok(entries) = std::fs::read_dir(from) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll")) {
            // Rerun when llama.cpp is rebuilt in place, so no stale DLL stays.
            println!("cargo:rerun-if-changed={}", path.display());
            let target = to.join(entry.file_name());
            let stamp = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.len(), m.modified().ok()));
            if stamp(&target) != stamp(&path) {
                if let Err(e) = std::fs::copy(&path, &target) {
                    println!("cargo:warning=could not copy {}: {e}", path.display());
                }
            }
        }
    }
}
