//! Atomic file I/O, private directories/temp files, CSPRNG hex, and safe HTML/JSON escaping.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Current wall-clock timestamp in Unix epoch milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Generate `nbytes` of random bytes encoded as lowercase hex.
///
/// Uses `/dev/urandom` on Unix and `getrandom` on Windows when the `realtime`
/// feature is enabled; non-`realtime` Windows builds fall back to std
/// `RandomState` mixed with SHA-256 until `BCryptGenRandom` is wired.
pub fn random_hex(nbytes: usize) -> Result<String, String> {
    if nbytes == 0 {
        return Ok(String::new());
    }
    let mut buf = vec![0u8; nbytes];
    fill_random(&mut buf)?;
    Ok(hex_encode(&buf))
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(unix)]
fn fill_random(buf: &mut [u8]) -> Result<(), String> {
    use std::io::Read;
    let mut f = File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    f.read_exact(buf)
        .map_err(|e| format!("read /dev/urandom: {e}"))
}

#[cfg(all(windows, feature = "realtime"))]
fn fill_random(buf: &mut [u8]) -> Result<(), String> {
    getrandom::getrandom(buf).map_err(|e| format!("getrandom: {e}"))
}

#[cfg(all(windows, not(feature = "realtime")))]
fn fill_random(buf: &mut [u8]) -> Result<(), String> {
    // Windows handoff: replace with BCryptGenRandom so non-realtime builds avoid RandomState mixing.
    use sha2::{Digest, Sha256};
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let mut offset = 0usize;
    let mut counter = 0u64;
    while offset < buf.len() {
        let mut h = Sha256::new();
        for _ in 0..2 {
            let rs = RandomState::new();
            let mut hasher = rs.build_hasher();
            hasher.write_u64(counter);
            hasher.write_u64(TEMP_SEQ.fetch_add(1, Ordering::Relaxed));
            h.update(hasher.finish().to_le_bytes());
            counter += 1;
        }
        h.update(std::process::id().to_le_bytes());
        h.update(now_ms().to_le_bytes());
        let digest = h.finalize();
        let take = (buf.len() - offset).min(digest.len());
        buf[offset..offset + take].copy_from_slice(&digest[..take]);
        offset += take;
    }
    Ok(())
}

/// Ensure `path` exists as a real directory (not a symlink) with `0o700` permissions on Unix.
pub fn private_dir(path: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing symlink directory: {}", path.display()));
        }
        if !meta.is_dir() {
            return Err(format!(
                "path exists and is not a directory: {}",
                path.display()
            ));
        }
    } else {
        fs::create_dir_all(path).map_err(|e| format!("create_dir_all {}: {e}", path.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod 0700 {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Return a per-user `0o700` temporary directory under `std::env::temp_dir()`.
pub fn private_temp_dir() -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    #[cfg(unix)]
    let name = {
        extern "C" {
            fn getuid() -> u32;
        }
        let uid = unsafe { getuid() };
        format!("fastuse-{uid}")
    };
    #[cfg(not(unix))]
    let name = "fastuse-tmp".to_string();

    let dir = base.join(name);
    private_dir(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        extern "C" {
            fn getuid() -> u32;
        }
        let meta =
            fs::symlink_metadata(&dir).map_err(|e| format!("stat {}: {e}", dir.display()))?;
        if meta.file_type().is_symlink() || meta.uid() != unsafe { getuid() } {
            return Err(format!("unsafe temp dir ownership: {}", dir.display()));
        }
    }
    Ok(dir)
}

/// RAII guard that removes a temp file on drop unless disarmed via `keep()`.
pub struct TempFileGuard {
    path: PathBuf,
    active: bool,
}

impl TempFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn disarm(&mut self) {
        self.active = false;
    }

    #[allow(dead_code)]
    pub fn keep(mut self) -> PathBuf {
        self.active = false;
        self.path.clone()
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn open_new_exclusive(path: &Path, private: bool) -> Result<File, std::io::Error> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(if private { 0o600 } else { 0o644 });
    }
    #[cfg(not(unix))]
    let _ = private;
    opts.open(path)
}

/// Create a unique `O_EXCL` (`create_new(true)`) `0o600` temp file inside `dir`.
#[cfg_attr(not(any(feature = "runner", feature = "realtime")), allow(dead_code))]
pub fn create_private_temp(
    dir: &Path,
    prefix: &str,
    suffix: &str,
) -> Result<(File, TempFileGuard), String> {
    private_dir(dir)?;
    let safe_prefix: String = prefix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let safe_suffix: String = suffix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '_')
        .collect();

    for _ in 0..32 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let rand = random_hex(8).unwrap_or_else(|_| format!("{:016x}", now_ms() ^ seq));
        let name = format!(
            "{}{}-{}-{}{}",
            safe_prefix,
            std::process::id(),
            seq,
            rand,
            safe_suffix
        );
        let candidate = dir.join(name);
        match open_new_exclusive(&candidate, true) {
            Ok(f) => return Ok((f, TempFileGuard::new(candidate))),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp {}: {e}", candidate.display())),
        }
    }
    Err(format!(
        "exhausted retries creating unique temp file in {}",
        dir.display()
    ))
}

/// Atomically write `bytes` to `path` via a same-directory `O_EXCL` temp file,
/// `sync_all`, rename (with short retry on Windows), and Unix parent-dir fsync.
pub fn atomic_write(path: &Path, bytes: &[u8], private: bool) -> Result<(), String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if !parent.exists() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all {}: {e}", parent.display()))?;
    }
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());

    let mut tmp_file = None;
    let mut tmp_guard = None;
    for _ in 0..32 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let rand = random_hex(6).unwrap_or_else(|_| format!("{:012x}", now_ms() ^ seq));
        let tmp_path = parent.join(format!(
            ".{fname}.tmp.{}.{}.{}",
            std::process::id(),
            seq,
            rand
        ));
        match open_new_exclusive(&tmp_path, private) {
            Ok(f) => {
                tmp_file = Some(f);
                tmp_guard = Some(TempFileGuard::new(tmp_path));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp {}: {e}", tmp_path.display())),
        }
    }
    let (mut file, mut guard) = match (tmp_file, tmp_guard) {
        (Some(f), Some(g)) => (f, g),
        _ => {
            return Err(format!(
                "failed to allocate temp file near {}",
                path.display()
            ))
        }
    };

    if let Err(e) = file.write_all(bytes) {
        return Err(format!("write {}: {e}", guard.path().display()));
    }
    if let Err(e) = file.sync_all() {
        return Err(format!("sync_all {}: {e}", guard.path().display()));
    }
    drop(file);

    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(guard.path(), fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod 0600 {}: {e}", guard.path().display()))?;
    }

    rename_with_retry(guard.path(), path)?;
    guard.disarm();

    #[cfg(unix)]
    if let Ok(dir_f) = File::open(parent) {
        let _ = dir_f.sync_all();
    }
    Ok(())
}

#[cfg(unix)]
fn rename_with_retry(from: &Path, to: &Path) -> Result<(), String> {
    fs::rename(from, to).map_err(|e| format!("rename {} -> {}: {e}", from.display(), to.display()))
}

#[cfg(windows)]
fn rename_with_retry(from: &Path, to: &Path) -> Result<(), String> {
    let mut last_err = None;
    for attempt in 0..8u32 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(5u64 << attempt.min(5)));
            }
        }
    }
    Err(format!(
        "rename {} -> {}: {}",
        from.display(),
        to.display(),
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// Escape text strictly for HTML body and quoted attribute contexts.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            '`' => out.push_str("&#x60;"),
            _ => out.push(c),
        }
    }
    out
}

/// Escape a JSON string so it cannot break out of `<script>` tags or JS line terminators.
#[allow(dead_code)]
pub fn json_script_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '/' => out.push_str("\\/"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(c),
        }
    }
    out
}

/// Escape Unicode bidirectional formatting/override characters to prevent visual spoofing.
pub fn sanitize_bidi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}' => {
                out.push_str(&format!("\\u{{{:X}}}", c as u32));
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "fastuse-fsutil-test-{}-{}-{}",
            tag,
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        private_dir(&base).unwrap();
        base
    }

    #[test]
    fn atomic_write_private_and_overwrite() {
        let dir = test_dir("atomic");
        let target = dir.join("secret.txt");
        atomic_write(&target, b"first", true).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        atomic_write(&target, b"second", true).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
        // No leftover temp files.
        let entries: Vec<_> = fs::read_dir(&dir).unwrap().collect();
        assert_eq!(entries.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_private_temp_unique_and_cleans_up() {
        let dir = test_dir("tmp");
        let (f1, g1) = create_private_temp(&dir, "cap-", ".bmp").unwrap();
        let (f2, g2) = create_private_temp(&dir, "cap-", ".bmp").unwrap();
        assert_ne!(g1.path(), g2.path());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(f1.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(f2.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        let p1 = g1.path().to_path_buf();
        let p2 = g2.path().to_path_buf();
        drop(f1);
        drop(f2);
        drop(g1);
        drop(g2);
        assert!(!p1.exists());
        assert!(!p2.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn random_hex_length_and_uniqueness() {
        let a = random_hex(16).unwrap();
        let b = random_hex(16).unwrap();
        assert_eq!(a.len(), 32);
        assert_eq!(b.len(), 32);
        assert_ne!(a, b);
        assert!(a
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_rejects_symlink() {
        let dir = test_dir("sym");
        let real = dir.join("real");
        let link = dir.join("link");
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(private_dir(&link).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn escapes_html_and_json_script_breakouts() {
        let xss = "<script>alert('x' & \"y\")</script>`<!--\u{2028}\u{2029}";
        let h = html_escape(xss);
        assert!(!h.contains('<') && !h.contains('>') && !h.contains('`'));
        assert!(h.contains("&lt;script&gt;") && h.contains("&#x27;") && h.contains("&quot;"));
        let j = json_script_escape(xss);
        assert!(!j.contains("</script>") && !j.contains("<!--"));
        assert!(j.contains("\\u003c\\/script\\u003e"));
        assert!(j.contains("\\u2028") && j.contains("\\u2029"));
        let b = sanitize_bidi("ok\u{202E}evil\u{2066}end");
        assert!(!b.contains('\u{202E}') && !b.contains('\u{2066}'));
        assert!(b.contains("\\u{202E}") && b.contains("\\u{2066}"));
    }
}
