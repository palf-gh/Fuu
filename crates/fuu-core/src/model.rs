//! Downloading the local translation model (PLaMo 3 Translate) on first use.
//!
//! The file is fixed at build time: a pinned Hugging Face revision, its size
//! and SHA-256. It is written to `<name>.part` (resumed with a Range request
//! after an interruption) and renamed into place only once the size and hash
//! match, so a partial or altered file is never loaded. Only HTTPS to
//! huggingface.co and its CDN (`*.hf.co`) is followed; no cookies are kept.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use fuu_i18n::tr;
use tokio::io::AsyncWriteExt;

/// A model file Fuu can download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelFile {
    /// Stable id saved in the preferences (`0.8b`, `2b`, `8b`).
    pub id: &'static str,
    /// Size of the model, for the settings list (`0.8B`).
    pub label: &'static str,
    pub file_name: &'static str,
    pub url: &'static str,
    pub size: u64,
    /// Lower-case hexadecimal SHA-256 of the whole file.
    pub sha256: &'static str,
}

/// Licence of the PLaMo models (shown before downloading).
pub const PLAMO_LICENCE_URL: &str = "https://plamo.preferredai.jp/info/plamo-community-license-en";

/// PLaMo 3 Translate in the sizes Fuu offers, smallest first, each the
/// Q4_K_M file pfnet recommends starting with, pinned to a revision.
pub const TRANSLATION_MODELS: [ModelFile; 3] = [
    ModelFile {
        id: "0.8b",
        label: "0.8B",
        file_name: "plamo-3-translate-0.8b-Q4_K_M.gguf",
        url: "https://huggingface.co/pfnet/plamo-3-translate-0.8b-GGUF/resolve/7de4409f84a9d70e3a5e87b81e84883d49f77b58/plamo-3-translate-0.8b-Q4_K_M.gguf",
        size: 573_126_848,
        sha256: "70891ec70dc7ab4205745a38307867c2881b99239f20327927633abfe4bc9ec6",
    },
    ModelFile {
        id: "2b",
        label: "2B",
        file_name: "plamo-3-translate-2b-Q4_K_M.gguf",
        url: "https://huggingface.co/pfnet/plamo-3-translate-2b-GGUF/resolve/caf0267797e8a4ae418e7d8c480746be2ea6040c/plamo-3-translate-2b-Q4_K_M.gguf",
        size: 1_807_203_040,
        sha256: "1ffd9073afcc70e35ccc942428aa2b73d7aa2b9ea779bf504b775369e0276c13",
    },
    ModelFile {
        id: "8b",
        label: "8B",
        file_name: "plamo-3-translate-8b-Q4_K_M.gguf",
        url: "https://huggingface.co/pfnet/plamo-3-translate-8b-GGUF/resolve/724c63780fbdbd821c86d7b3378a630b10176246/plamo-3-translate-8b-Q4_K_M.gguf",
        size: 5_280_445_728,
        sha256: "94e5d3f91b421f7c8900ddaac27b11a19f7441426c954bbb25a2fd60a1640187",
    },
];

/// The model used when none is chosen: the smallest, quick to download.
pub const DEFAULT_TRANSLATION_MODEL: &str = "0.8b";

/// The model with this id, or the default one for an unknown id.
pub fn translation_model(id: &str) -> &'static ModelFile {
    TRANSLATION_MODELS
        .iter()
        .find(|m| m.id == id)
        .or_else(|| TRANSLATION_MODELS.iter().find(|m| m.id == DEFAULT_TRANSLATION_MODEL))
        .unwrap_or(&TRANSLATION_MODELS[0])
}

/// Where downloaded models live (`<local data>/Fuu/models`).
pub fn models_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("Fuu").join("models"))
}

/// The installed, verified model file, if present.
pub fn installed(model: &ModelFile) -> Option<PathBuf> {
    let path = models_dir()?.join(model.file_name);
    // The hash was checked before the rename; the size guards against a file
    // truncated or replaced since.
    (std::fs::metadata(&path).ok()?.len() == model.size).then_some(path)
}

#[derive(Debug)]
pub enum DownloadError {
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DownloadError::Cancelled => f.write_str(tr!("Cancelled")),
            DownloadError::Failed(message) => f.write_str(message),
        }
    }
}

fn failed(e: impl std::fmt::Display) -> DownloadError {
    DownloadError::Failed(e.to_string())
}

/// Hosts the download may reach: Hugging Face and its CDN.
pub fn host_allowed(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else { return false };
    url.scheme() == "https"
        && (host == "huggingface.co" || host.ends_with(".huggingface.co") || host == "hf.co" || host.ends_with(".hf.co"))
}

fn client() -> Result<&'static reqwest::Client, DownloadError> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let tls = crate::tls::client_config().ok()?;
            reqwest::Client::builder()
                .use_preconfigured_tls((*tls).clone())
                .user_agent("Fuu")
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() >= 5 || !host_allowed(attempt.url()) {
                        attempt.stop()
                    } else {
                        attempt.follow()
                    }
                }))
                .connect_timeout(Duration::from_secs(15))
                // No overall timeout: the file is large. Stalls are caught per read.
                .read_timeout(Duration::from_secs(60))
                .build()
                .ok()
        })
        .as_ref()
        .ok_or_else(|| failed(tr!("Could not set up a secure connection")))
}

/// Download and verify `model` into `dir`, calling `progress(done, total)` as
/// bytes arrive. Returns the final path. `cancel` stops it (the partial file is
/// kept so the next attempt resumes).
pub async fn download(
    model: &ModelFile, dir: &Path, cancel: &AtomicBool, mut progress: impl FnMut(u64, u64),
) -> Result<PathBuf, DownloadError> {
    let target = dir.join(model.file_name);
    if std::fs::metadata(&target).is_ok_and(|m| m.len() == model.size) {
        return Ok(target);
    }
    tokio::fs::create_dir_all(dir).await.map_err(failed)?;
    let part = dir.join(format!("{}.part", model.file_name));

    // Resume: hash what is already there.
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut done = 0u64;
    if let Ok(mut existing) = tokio::fs::File::open(&part).await {
        use tokio::io::AsyncReadExt;
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            let n = existing.read(&mut buffer).await.map_err(failed)?;
            if n == 0 { break; }
            hasher.update(&buffer[..n]);
            done += n as u64;
        }
        if done > model.size {
            hasher = ring::digest::Context::new(&ring::digest::SHA256);
            done = 0;
        }
    }
    if done == 0 {
        let _ = tokio::fs::remove_file(&part).await;
    }
    progress(done, model.size);
    if done == model.size {
        // Complete but never renamed (stopped just before): verify only.
        return finish(model, hasher, done, &part, &target).await;
    }

    let url = reqwest::Url::parse(model.url).map_err(failed)?;
    if !host_allowed(&url) {
        return Err(failed("model URL not allowed"));
    }
    let mut request = client()?.get(url);
    if done > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={done}-"));
    }
    let mut response = request.send().await.map_err(failed)?;
    let status = response.status();
    if done > 0 && status == reqwest::StatusCode::OK {
        // The server ignored the range: start again.
        hasher = ring::digest::Context::new(&ring::digest::SHA256);
        done = 0;
        let _ = tokio::fs::remove_file(&part).await;
    } else if !(status.is_success()) {
        return Err(failed(tr!("Download failed (HTTP {0})", status.as_u16())));
    }

    let mut file = tokio::fs::OpenOptions::new().create(true).append(true).open(&part).await.map_err(failed)?;
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        if cancel.load(Ordering::Relaxed) {
            let _ = file.flush().await;
            return Err(DownloadError::Cancelled);
        }
        done += chunk.len() as u64;
        if done > model.size {
            drop(file);
            let _ = tokio::fs::remove_file(&part).await;
            return Err(failed(tr!("The downloaded model is larger than expected")));
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(failed)?;
        progress(done, model.size);
    }
    file.flush().await.map_err(failed)?;
    drop(file);
    finish(model, hasher, done, &part, &target).await
}

/// Check size and hash of the finished `.part` and move it into place, or
/// delete it.
async fn finish(
    model: &ModelFile, hasher: ring::digest::Context, done: u64, part: &Path, target: &Path,
) -> Result<PathBuf, DownloadError> {
    let digest = hex(hasher.finish().as_ref());
    if done != model.size || digest != model.sha256 {
        let _ = tokio::fs::remove_file(part).await;
        return Err(failed(tr!("The downloaded model failed verification; please try again")));
    }
    tokio::fs::rename(part, target).await.map_err(failed)?;
    Ok(target.to_path_buf())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_hugging_face_over_https() {
        let ok = |u: &str| host_allowed(&reqwest::Url::parse(u).unwrap());
        assert!(ok(TRANSLATION_MODELS[1].url));
        assert!(ok("https://us.aws.cdn.hf.co/xet-bridge-us/abc"));
        assert!(ok("https://cdn-lfs.huggingface.co/x"));
        assert!(!ok("http://huggingface.co/x"));
        assert!(!ok("https://huggingface.co.evil.example/x"));
        assert!(!ok("https://evilhf.co/x"));
        assert!(!ok("https://127.0.0.1/x"));
    }

    #[test]
    fn hex_is_lower_case() {
        assert_eq!(hex(&[0x0f, 0xa0]), "0fa0");
    }

    #[test]
    fn pinned_models_are_well_formed() {
        for model in &TRANSLATION_MODELS {
            assert_eq!(model.sha256.len(), 64, "{}", model.id);
            assert!(model.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
            assert!(model.url.ends_with(model.file_name), "{}", model.id);
            // A revision hash, never a moving branch name.
            let revision = model.url.split("/resolve/").nth(1).and_then(|r| r.split('/').next()).unwrap_or_default();
            assert_eq!(revision.len(), 40, "{}", model.id);
            assert!(host_allowed(&reqwest::Url::parse(model.url).unwrap()));
        }
    }

    #[test]
    fn unknown_model_ids_fall_back_to_the_default() {
        assert_eq!(translation_model("2b").id, "2b");
        assert_eq!(translation_model("nonsense").id, DEFAULT_TRANSLATION_MODEL);
        assert_eq!(translation_model("").id, DEFAULT_TRANSLATION_MODEL);
    }
}
