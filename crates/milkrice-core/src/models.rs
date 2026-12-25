//! Downloading, verifying and deleting local model files.
use crate::catalog::{self, ModelSpec};
use crate::paths;
use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize)]
pub struct ModelStatus {
    #[serde(flatten)]
    pub spec: ModelSpec,
    pub downloaded: bool,
    pub language_label: String,
}

pub fn local_path(spec: &ModelSpec) -> PathBuf {
    paths::models_dir().join(spec.local_name)
}

pub fn is_downloaded(spec: &ModelSpec) -> bool {
    let p = local_path(spec);
    // Every pinned file present with the right size (hashes were checked at download).
    if spec.is_dir() {
        p.is_dir() && spec.files.iter().all(|f| fs::metadata(p.join(f.name)).map(|m| m.len() == f.size).unwrap_or(false))
    } else {
        fs::metadata(&p).map(|m| m.len() == spec.files[0].size).unwrap_or(false)
    }
}

pub fn statuses() -> Vec<ModelStatus> {
    catalog::MODELS
        .iter()
        .map(|m| ModelStatus {
            spec: m.clone(),
            downloaded: is_downloaded(m),
            language_label: m.language_label(),
        })
        .collect()
}

/// How long the server may stay silent: before it answers, and between chunks of a file.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

fn download_client() -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        // The blocking client applies this to each wait (the response, then every read of the
        // body), not to the transfer as a whole, so a large model can still take as long as it
        // needs while a stalled connection can't hang the download or swallow Cancel.
        .timeout(STALL_TIMEOUT)
        // Model hosts redirect to CDNs; refuse any hop that isn't HTTPS.
        .https_only(true)
        .user_agent("Milkrice/0.1 (local meeting notes)")
        .build()?)
}

fn is_timeout(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::TimedOut
        || e.get_ref().and_then(|inner| inner.downcast_ref::<reqwest::Error>()).is_some_and(|r| r.is_timeout())
}

/// Download one pinned file, hashing as it streams; the file is only kept if size and SHA-256
/// match. `progress(done)` reports bytes of this file.
fn download_verified(
    client: &reqwest::blocking::Client,
    f: &crate::catalog::ModelFile,
    dest: &Path,
    cancel: &AtomicBool,
    progress: impl FnMut(u64),
) -> Result<()> {
    let resp = client.get(f.url).send().with_context(|| format!("connecting for {}", f.name))?;
    if !resp.status().is_success() {
        bail!("{}: HTTP {}", f.name, resp.status());
    }
    save_verified(resp, f, dest, cancel, progress)
}

fn save_verified(
    mut resp: impl Read,
    f: &catalog::ModelFile,
    dest: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<()> {
    use sha2::{Digest, Sha256};
    let parent = dest.parent().context("missing model directory")?;
    fs::create_dir_all(parent)?;
    let mut part = tempfile::NamedTempFile::new_in(parent)?;
    let mut out = std::io::BufWriter::with_capacity(1 << 20, &mut part);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    let mut last = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let n = match resp.read(&mut buf) {
            Ok(n) => n,
            // Cancelled while the read was waiting: report that, not the read error.
            Err(_) if cancel.load(Ordering::Relaxed) => continue,
            Err(e) if is_timeout(&e) => bail!("{}: the download stalled (no data for {} s)", f.name, STALL_TIMEOUT.as_secs()),
            Err(e) => return Err(e).context("reading download"),
        };
        if n == 0 {
            break;
        }
        if n as u64 > f.size - done {
            bail!("{} exceeds its expected size", f.name);
        }
        out.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        done += n as u64;
        if last.elapsed() > Duration::from_millis(100) {
            progress(done);
            last = Instant::now();
        }
    }
    out.flush()?;
    drop(out);
    let digest = format!("{:x}", hasher.finalize());
    if done != f.size || digest != f.sha256 {
        bail!("{} failed verification (got {done} bytes, sha256 {}…); the source may have changed", f.name, &digest[..12]);
    }
    progress(done);
    part.persist(dest)?;
    Ok(())
}

fn verified_on_disk(path: &Path, f: &catalog::ModelFile) -> Result<bool> {
    use sha2::{Digest, Sha256};
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() || meta.len() != f.size => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    let mut hash = Sha256::new();
    std::io::copy(&mut fs::File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()) == f.sha256)
}

/// Download every pinned file of a model into a staging folder, then move it into place.
fn download_files(spec: &ModelSpec, cancel: &AtomicBool, mut progress: impl FnMut(u64, u64)) -> Result<()> {
    let total: u64 = spec.files.iter().map(|f| f.size).sum();
    let client = download_client()?;
    let mut base = 0u64;
    if !spec.is_dir() {
        let f = &spec.files[0];
        download_verified(&client, f, &local_path(spec), cancel, |d| progress(d, total))?;
        return Ok(());
    }
    let models = paths::models_dir();
    let staging = models.join(format!(".{}.download", spec.local_name));
    anyhow::ensure!(!staging.is_symlink(), "model staging folder is a symbolic link");
    fs::create_dir_all(&staging)?;
    for f in spec.files {
        let dest = staging.join(f.name);
        if !verified_on_disk(&dest, f)? {
            let b = base;
            download_verified(&client, f, &dest, cancel, |d| progress(b + d, total))?;
        }
        base += f.size;
        progress(base, total);
    }
    let dest = local_path(spec);
    if dest.try_exists()? {
        fs::remove_dir_all(&dest)?;
    }
    fs::rename(&staging, &dest)?;
    Ok(())
}

/// Download and install a catalog model.
pub fn download(spec: &ModelSpec, cancel: &AtomicBool, progress: impl FnMut(u64, u64)) -> Result<()> {
    if is_downloaded(spec) {
        return Ok(());
    }
    download_files(spec, cancel, progress)
}

pub fn delete(spec: &ModelSpec) -> Result<()> {
    let p = local_path(spec);
    if p.is_dir() {
        fs::remove_dir_all(&p)?;
    } else if p.exists() {
        fs::remove_file(&p)?;
    }
    Ok(())
}

/// Path of the speaker-embedding model, downloading it on first use.
pub fn ensure_speaker_model(cancel: &AtomicBool, progress: impl FnMut(u64, u64)) -> Result<PathBuf> {
    let f = crate::diarize::EMBED_MODEL;
    let p = paths::models_dir().join(f.name);
    if !p.is_file() {
        let mut progress = progress;
        download_verified(&download_client()?, &f, &p, cancel, |d| progress(d, f.size)).map_err(|e| anyhow!("speaker model: {e}"))?;
    }
    Ok(p)
}

pub fn speaker_model_present() -> bool {
    paths::models_dir().join(crate::diarize::EMBED_MODEL_FILE).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_oversized_and_corrupt_downloads_without_replacing_a_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model");
        let file = catalog::ModelFile {
            name: "model", url: "", size: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        let save = |data: &[u8]| save_verified(data, &file, &path, &AtomicBool::new(false), |_| {});
        save(b"abc").unwrap();
        assert!(verified_on_disk(&path, &file).unwrap());
        assert!(save(b"abcd").unwrap_err().to_string().contains("exceeds"));
        assert!(save(b"bad").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"abc");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        std::fs::write(&path, b"bad").unwrap();
        assert!(!verified_on_disk(&path, &file).unwrap());
    }

    #[test]
    #[ignore = "needs the network; run before a release (docs/RELEASING.md)"]
    fn every_pinned_file_is_still_served_at_its_pinned_size() {
        let client = download_client().unwrap();
        let files = catalog::MODELS.iter().flat_map(|m| m.files).chain([&crate::diarize::EMBED_MODEL]);
        let broken: Vec<String> = files
            .filter_map(|f| match client.get(f.url).send() {
                Ok(r) if r.status().is_success() && r.content_length() == Some(f.size) => None,
                Ok(r) => Some(format!("{}: HTTP {}, {:?} bytes, expected {}", f.url, r.status(), r.content_length(), f.size)),
                Err(e) => Some(format!("{}: {e}", f.url)),
            })
            .collect();
        assert!(broken.is_empty(), "{}", broken.join("\n"));
    }

    #[test]
    fn read_timeouts_are_recognised_as_a_stall() {
        assert!(is_timeout(&std::io::Error::from(std::io::ErrorKind::TimedOut)));
        assert!(!is_timeout(&std::io::Error::from(std::io::ErrorKind::ConnectionReset)));
        assert!(!is_timeout(&std::io::Error::other("boom")));
    }
}
