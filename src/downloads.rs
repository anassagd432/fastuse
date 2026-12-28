//! Filesystem-verified download monitor, deduplicator, and organizer.
//!
//! Never claims a download succeeded merely because a button or link was clicked:
//! tracks baseline directory contents, waits for partial temporary files (`.crdownload`,
//! `.part`, `.tmp`, `.opdownload`) to finalize, verifies non-zero stable byte size and
//! SHA-256 digest, detects already-downloaded duplicates, and optionally organizes
//! verified files into a target destination folder.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::control::CancelToken;
use crate::fsutil;

const IN_PROGRESS_SUFFIXES: &[&str] = &[
    ".crdownload",
    ".part",
    ".tmp",
    ".opdownload",
    ".download",
    ".partial",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedDownload {
    pub file_name: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
    pub elapsed_ms: u64,
}

impl VerifiedDownload {
    pub fn to_json(&self) -> Value {
        json!({
            "file_name": self.file_name,
            "path": self.path.display().to_string(),
            "bytes": self.bytes,
            "sha256": self.sha256,
            "elapsed_ms": self.elapsed_ms,
        })
    }
}

/// Snapshot of existing completed files in a download directory before initiating new downloads.
#[derive(Clone, Debug, Default)]
pub struct DownloadBaseline {
    dir: PathBuf,
    existing_files: HashMap<String, (u64, Option<String>)>, // lowercase filename -> (bytes, sha256)
}

impl DownloadBaseline {
    pub fn capture(dir: &Path) -> Result<Self, String> {
        if !dir.exists() {
            fs::create_dir_all(dir)
                .map_err(|e| format!("create download dir {}: {e}", dir.display()))?;
        }
        let mut existing_files = HashMap::new();
        let entries =
            fs::read_dir(dir).map_err(|e| format!("read download dir {}: {e}", dir.display()))?;
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if is_temp_download_name(name) {
                continue;
            }
            let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let hash = if len > 0 && len <= 64 * 1024 * 1024 {
                sha256_file(&p).ok()
            } else {
                None
            };
            existing_files.insert(normalize_download_stem(name), (len, hash));
            existing_files.insert(
                name.to_ascii_lowercase(),
                (len, hash_clone_ref(&existing_files, name)),
            );
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            existing_files,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Check whether a candidate resource filename is already downloaded and non-empty.
    pub fn already_downloaded(&self, candidate_name: &str) -> bool {
        let lower = candidate_name.trim().to_ascii_lowercase();
        let stem = normalize_download_stem(&lower);
        self.existing_files
            .get(&lower)
            .or_else(|| self.existing_files.get(&stem))
            .is_some_and(|(bytes, _)| *bytes > 0)
    }

    /// Filter an ordered list of candidate resource names/URLs and return the last `count`
    /// eligible items that have NOT been downloaded yet (without duplicates).
    pub fn select_last_missing<T, F>(
        &self,
        resources: &[T],
        count: usize,
        extract_filename: F,
    ) -> Vec<T>
    where
        T: Clone,
        F: Fn(&T) -> String,
    {
        if count == 0 {
            return Vec::new();
        }
        let mut seen_keys = HashSet::new();
        let mut eligible: Vec<T> = Vec::new();
        for item in resources {
            let fname = extract_filename(item);
            let key = normalize_download_stem(&fname);
            if key.is_empty() || self.already_downloaded(&fname) || !seen_keys.insert(key) {
                continue;
            }
            eligible.push(item.clone());
        }
        if eligible.len() <= count {
            eligible
        } else {
            eligible.split_off(eligible.len() - count)
        }
    }
}

fn hash_clone_ref(map: &HashMap<String, (u64, Option<String>)>, name: &str) -> Option<String> {
    map.get(&normalize_download_stem(name))
        .and_then(|(_, h)| h.clone())
}

/// Returns `true` if `name` is an unfinalized browser temporary download artifact.
pub fn is_temp_download_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.starts_with('.') {
        return true;
    }
    IN_PROGRESS_SUFFIXES.iter().any(|sfx| lower.ends_with(sfx))
}

/// Strip Chromium duplicate suffixes such as `"lecture_notes (1).pdf"` -> `"lecture_notes.pdf"`
/// so duplicate detection accurately matches existing files.
pub fn normalize_download_stem(name: &str) -> String {
    let trimmed = name.trim();
    let base = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .split(['?', '#'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    let (stem, ext) = match base.rsplit_once('.') {
        Some((s, e)) => (s, Some(e)),
        None => (base.as_str(), None),
    };
    let clean_stem = if let Some(open) = stem.rfind(" (") {
        if stem.ends_with(')')
            && stem[open + 2..stem.len() - 1]
                .chars()
                .all(|c| c.is_ascii_digit())
        {
            &stem[..open]
        } else {
            stem
        }
    } else {
        stem
    };
    match ext {
        Some(e) => format!("{clean_stem}.{e}"),
        None => clean_stem.to_string(),
    }
}

/// Poll `baseline.dir()` until at least `expected_new_count` new completed files appear,
/// stabilize in byte size across two checks, have zero matching `.crdownload`/`.part` locks,
/// and have valid non-zero byte counts + SHA-256 digests.
pub fn wait_for_completed_downloads(
    baseline: &DownloadBaseline,
    expected_new_count: usize,
    timeout: Duration,
    cancel: Option<&CancelToken>,
) -> Result<Vec<VerifiedDownload>, String> {
    if expected_new_count == 0 {
        return Ok(Vec::new());
    }
    let started = Instant::now();
    let deadline = started + timeout;
    let mut observed_sizes: HashMap<PathBuf, (u64, usize)> = HashMap::new(); // path -> (last_size, stable_ticks)

    loop {
        if let Some(c) = cancel {
            c.check()?;
        }
        let mut temp_active = false;
        let mut ready: Vec<PathBuf> = Vec::new();

        let entries = fs::read_dir(&baseline.dir)
            .map_err(|e| format!("read download dir {}: {e}", baseline.dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if is_temp_download_name(fname) {
                temp_active = true;
                continue;
            }
            let lower = fname.to_ascii_lowercase();
            if baseline.existing_files.contains_key(&lower) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let len = meta.len();
            if len == 0 {
                // 0-byte placeholder before browser flushes payload.
                temp_active = true;
                continue;
            }
            let slot = observed_sizes.entry(path.clone()).or_insert((len, 0));
            if slot.0 == len {
                slot.1 += 1;
            } else {
                *slot = (len, 0);
            }
            if slot.1 >= 1 {
                ready.push(path);
            }
        }

        if !temp_active && ready.len() >= expected_new_count {
            ready.sort();
            let mut verified = Vec::with_capacity(ready.len());
            for p in &ready {
                // Verify file can be opened for reading (not exclusively locked by browser writer)
                // and compute SHA-256.
                match sha256_and_size(p) {
                    Ok((bytes, sha256)) if bytes > 0 => {
                        let file_name = p
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        verified.push(VerifiedDownload {
                            file_name,
                            path: p.clone(),
                            bytes,
                            sha256,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        });
                    }
                    _ => {
                        // Still locked by OS writer; continue polling.
                        verified.clear();
                        break;
                    }
                }
            }
            if verified.len() >= expected_new_count {
                return Ok(verified);
            }
        }

        if Instant::now() >= deadline {
            return Err(format!(
                "download verification timed out after {} ms in {} (verified {}/{}, partial_in_progress={})",
                timeout.as_millis(),
                baseline.dir.display(),
                ready.len(),
                expected_new_count,
                temp_active
            ));
        }

        let step = Duration::from_millis(40);
        if let Some(c) = cancel {
            c.sleep_or_cancel(step)?;
        } else {
            std::thread::sleep(step);
        }
    }
}

/// Organize verified downloads into `dest_dir` without overwriting existing unrelated files
/// (deduplicates identical SHA-256 files cleanly).
pub fn organize_verified_downloads(
    downloads: &[VerifiedDownload],
    dest_dir: &Path,
) -> Result<Vec<VerifiedDownload>, String> {
    if !dest_dir.exists() {
        fs::create_dir_all(dest_dir)
            .map_err(|e| format!("create destination folder {}: {e}", dest_dir.display()))?;
    }
    let mut organized = Vec::with_capacity(downloads.len());
    for dl in downloads {
        let target = dest_dir.join(&dl.file_name);
        if target == dl.path {
            organized.push(dl.clone());
            continue;
        }
        if target.exists() {
            if let Ok((_, existing_sha)) = sha256_and_size(&target) {
                if existing_sha == dl.sha256 {
                    let _ = fs::remove_file(&dl.path);
                    organized.push(VerifiedDownload {
                        path: target,
                        ..dl.clone()
                    });
                    continue;
                }
            }
            return Err(format!(
                "refusing automatic overwrite of existing different file at {}",
                target.display()
            ));
        }
        if fs::rename(&dl.path, &target).is_err() {
            fs::copy(&dl.path, &target)
                .map_err(|e| format!("copy {} -> {}: {e}", dl.path.display(), target.display()))?;
            let _ = fs::remove_file(&dl.path);
        }
        let (bytes, sha256) = sha256_and_size(&target)?;
        if sha256 != dl.sha256 {
            return Err(format!(
                "integrity mismatch moving {} -> {}",
                dl.path.display(),
                target.display()
            ));
        }
        organized.push(VerifiedDownload {
            file_name: dl.file_name.clone(),
            path: target,
            bytes,
            sha256,
            elapsed_ms: dl.elapsed_ms,
        });
    }
    Ok(organized)
}

pub fn default_user_downloads_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(up) = std::env::var("USERPROFILE") {
            return PathBuf::from(up).join("Downloads");
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(h) = std::env::var("HOME") {
            return PathBuf::from(h).join("Downloads");
        }
    }
    std::env::temp_dir()
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    sha256_and_size(path).map(|(_, h)| h)
}

pub fn sha256_and_size(path: &Path) -> Result<(u64, String), String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let len = bytes.len() as u64;
    let digest = Sha256::digest(&bytes);
    Ok((len, fsutil::hex_encode(&digest)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_last_two_missing_and_waits_for_crdownload_finalization() {
        let root = std::env::temp_dir().join(format!(
            "fastuse-dl-test-{}-{}",
            std::process::id(),
            fsutil::random_hex(4).unwrap()
        ));
        let incoming = root.join("incoming");
        let organized_dir = root.join("organized");
        fs::create_dir_all(&incoming).unwrap();

        // Seed already-downloaded skill-1 and skill-4.
        fs::write(incoming.join("skill-01-intro.zip"), b"already here 1").unwrap();
        fs::write(incoming.join("skill-04-final.zip"), b"already here 4").unwrap();

        let baseline = DownloadBaseline::capture(&incoming).unwrap();
        let all_course_resources = vec![
            "skill-01-intro.zip".to_string(),
            "skill-02-routing.zip".to_string(),
            "skill-03-parallel.zip".to_string(),
            "skill-03-parallel (1).zip".to_string(), // duplicate stem!
            "skill-04-final.zip".to_string(),
        ];

        // "Download the last two skills I haven't downloaded yet" -> must pick skill-02 & skill-03!
        let picked = baseline.select_last_missing(&all_course_resources, 2, |s| s.clone());
        assert_eq!(
            picked,
            vec![
                "skill-02-routing.zip".to_string(),
                "skill-03-parallel.zip".to_string()
            ]
        );

        // Simulate asynchronous browser downloading via `.crdownload` temp files first.
        let inc_clone = incoming.clone();
        let writer = std::thread::spawn(move || {
            let tmp2 = inc_clone.join("skill-02-routing.zip.crdownload");
            let tmp3 = inc_clone.join("skill-03-parallel.zip.part");
            fs::write(&tmp2, b"partial-2").unwrap();
            fs::write(&tmp3, b"partial-3").unwrap();
            std::thread::sleep(Duration::from_millis(90));
            fs::write(&tmp2, b"complete-payload-skill-2").unwrap();
            fs::rename(&tmp2, inc_clone.join("skill-02-routing.zip")).unwrap();
            std::thread::sleep(Duration::from_millis(60));
            fs::write(&tmp3, b"complete-payload-skill-3").unwrap();
            fs::rename(&tmp3, inc_clone.join("skill-03-parallel.zip")).unwrap();
        });

        let verified =
            wait_for_completed_downloads(&baseline, 2, Duration::from_secs(3), None).unwrap();
        writer.join().unwrap();

        assert_eq!(verified.len(), 2);
        assert_eq!(verified[0].file_name, "skill-02-routing.zip");
        assert_eq!(verified[1].file_name, "skill-03-parallel.zip");
        assert!(verified
            .iter()
            .all(|v| v.bytes > 10 && v.sha256.len() == 64));

        // Organize into destination folder and verify SHA-256 integrity.
        let moved = organize_verified_downloads(&verified, &organized_dir).unwrap();
        assert_eq!(moved.len(), 2);
        assert!(organized_dir.join("skill-02-routing.zip").exists());
        assert!(organized_dir.join("skill-03-parallel.zip").exists());

        let _ = fs::remove_dir_all(&root);
    }
}
