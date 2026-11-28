//! Windows: copy the llama.cpp / ggml DLLs (libraries and the run-time-loaded
//! backends) beside the executables of this build, so `cargo run`, tests and
//! examples find them and `cargo packager` can bundle them from there.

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
    // OUT_DIR is <target>/<profile>/build/<pkg>-<hash>/out.
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let Some(profile) = out.ancestors().nth(3) else { return };
    let sources = [backends.clone(), backends.parent().map(|p| p.join("bin")).unwrap_or_default()];
    for dest in [profile.to_path_buf(), profile.join("examples"), profile.join("deps")] {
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
            let fresh = std::fs::metadata(&target).ok().and_then(|m| m.modified().ok())
                >= std::fs::metadata(&path).ok().and_then(|m| m.modified().ok());
            if !fresh {
                if let Err(e) = std::fs::copy(&path, &target) {
                    println!("cargo:warning=could not copy {}: {e}", path.display());
                }
            }
        }
    }
}
