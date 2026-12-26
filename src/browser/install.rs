//! `fastuse browser-install`: puts a stable copy of this program where the browser can start it as
//! a native host and tells Chrome, Brave and Edge about it. `browser-uninstall` undoes that.
//! Only the extensions listed in `allowed_origins` can start the host (the browser enforces it).

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;

use super::data_dir;

pub const HOST_NAME: &str = "com.fastuse.browser";
const EXT_VERSION_FILE: &str = ".fastuse-ext-version";
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
/// The unpacked development extension (its ID is fixed by the `key` in extension/manifest.json).
/// Set FASTUSE_EXTENSION_ID to add another one, e.g. the Chrome Web Store ID later.
pub const EXTENSION_ID: &str = "andnpcpahlilpjlipaogpekbnljedfcb";
const EXTENSION_IDS: &[&str] = &[EXTENSION_ID];

const EXTENSION_FILES: &[(&str, &str)] = &[
    (
        "manifest.json",
        include_str!("../../extension/manifest.json"),
    ),
    (
        "background.js",
        include_str!("../../extension/background.js"),
    ),
    ("actions.js", include_str!("../../extension/actions.js")),
    ("reader.js", include_str!("../../extension/reader.js")),
    ("popup.html", include_str!("../../extension/popup.html")),
    ("popup.js", include_str!("../../extension/popup.js")),
];

fn atomic_write_bytes(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = dest
        .parent()
        .ok_or_else(|| format!("cannot determine parent directory for {}", dest.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("cannot create temp {}: {e}", tmp.display()))?;
    if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {e}", tmp.display()));
    }
    drop(f);
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot replace {}: {e}", dest.display()));
    }
    Ok(())
}

pub fn extension_dir() -> PathBuf {
    data_dir().join("extension")
}

fn unpack_extension_to(dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let mut keep = BTreeSet::new();
    for (name, content) in EXTENSION_FILES {
        atomic_write_bytes(&dir.join(name), content.as_bytes())?;
        keep.insert(*name);
    }
    atomic_write_bytes(
        &dir.join(EXT_VERSION_FILE),
        env!("CARGO_PKG_VERSION").as_bytes(),
    )?;
    keep.insert(EXT_VERSION_FILE);
    for entry in std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .flatten()
    {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !keep.contains(name) && !path.is_dir() {
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(dir.to_path_buf())
}

pub fn unpack_extension() -> Result<PathBuf, String> {
    unpack_extension_to(&extension_dir())
}

fn read_extension_version(dir: &Path) -> Option<String> {
    if let Ok(v) = std::fs::read_to_string(dir.join(EXT_VERSION_FILE)) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    std::fs::read_to_string(dir.join("manifest.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["version"].as_str().map(String::from))
}

fn manifest_path() -> PathBuf {
    data_dir().join(format!("{HOST_NAME}.json"))
}

fn origins() -> Vec<String> {
    let mut v: Vec<String> = EXTENSION_IDS
        .iter()
        .map(|i| format!("chrome-extension://{i}/"))
        .collect();
    if let Ok(extra) = std::env::var("FASTUSE_EXTENSION_ID") {
        let id = extra.trim();
        if id.len() == 32 && id.chars().all(|c| c.is_ascii_lowercase()) {
            v.push(format!("chrome-extension://{id}/"));
        }
    }
    v
}

/// FNV-1a over the file, so each build gets its own copy and a running host never blocks an update.
fn fingerprint(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", (h >> 32) as u32 ^ h as u32)
}

#[cfg(windows)]
const BROWSER_KEYS: &[(&str, &str)] = &[
    ("Chrome", r"Software\Google\Chrome\NativeMessagingHosts"),
    (
        "Brave",
        r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts",
    ),
    ("Edge", r"Software\Microsoft\Edge\NativeMessagingHosts"),
];

#[cfg(target_os = "macos")]
const BROWSER_DIRS: &[(&str, &str)] = &[
    (
        "Chrome",
        "Library/Application Support/Google/Chrome/NativeMessagingHosts",
    ),
    (
        "Brave",
        "Library/Application Support/BraveSoftware/Brave-Browser/NativeMessagingHosts",
    ),
    (
        "Edge",
        "Library/Application Support/Microsoft Edge/NativeMessagingHosts",
    ),
    (
        "Chromium",
        "Library/Application Support/Chromium/NativeMessagingHosts",
    ),
];

#[cfg(all(unix, not(target_os = "macos")))]
const BROWSER_DIRS: &[(&str, &str)] = &[
    ("Chrome", ".config/google-chrome/NativeMessagingHosts"),
    (
        "Brave",
        ".config/BraveSoftware/Brave-Browser/NativeMessagingHosts",
    ),
    ("Edge", ".config/microsoft-edge/NativeMessagingHosts"),
    ("Chromium", ".config/chromium/NativeMessagingHosts"),
];

pub fn install() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let bytes = std::fs::read(&exe).map_err(|e| format!("cannot read {}: {e}", exe.display()))?;
    let bin_dir = data_dir().join("bin");
    std::fs::create_dir_all(&bin_dir).map_err(|e| e.to_string())?;
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let dest = bin_dir.join(format!("fastuse-{}{ext}", fingerprint(&bytes)));
    if !dest.exists() {
        atomic_write_bytes(&dest, &bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755));
        }
    }
    // older copies can go; one that a browser still runs just stays until it exits
    for e in std::fs::read_dir(&bin_dir).into_iter().flatten().flatten() {
        if e.path() != dest {
            let _ = std::fs::remove_file(e.path());
        }
    }

    let manifest = json!({
        "name": HOST_NAME,
        "description": "fastuse: lets your AI agent use this browser on the sites you allow",
        "path": dest.display().to_string(),
        "type": "stdio",
        "allowed_origins": origins(),
    });
    let mp = manifest_path();
    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("cannot serialize native host manifest: {e}"))?;
    atomic_write_bytes(&mp, manifest_json.as_bytes())?;

    let ext_dir = unpack_extension()?;
    let mut report = format!(
        "host program: {}\nmanifest:     {}\nextension:    {}\n",
        dest.display(),
        mp.display(),
        ext_dir.display()
    );
    #[cfg(windows)]
    for (name, key) in BROWSER_KEYS {
        let full = format!(r"HKCU\{key}\{HOST_NAME}");
        let ok = std::process::Command::new("reg")
            .args([
                "add",
                &full,
                "/ve",
                "/t",
                "REG_SZ",
                "/d",
                &mp.display().to_string(),
                "/f",
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        report += &format!(
            "{name} host: {}\n",
            if ok {
                "registered"
            } else {
                "FAILED to register"
            }
        );
    }
    #[cfg(unix)]
    {
        let home = std::env::var("HOME").map_err(|_| "HOME is not set")?;
        for (name, rel) in BROWSER_DIRS {
            let dir = PathBuf::from(&home).join(rel);
            // only for browsers that exist, so we do not litter folders of browsers that are not installed
            let browser_root = dir.parent().map(|p| p.to_path_buf()).unwrap_or_default();
            if !browser_root.exists() {
                report += &format!("{name}: not installed, skipped\n");
                continue;
            }
            let ok = std::fs::create_dir_all(&dir).is_ok()
                && std::fs::copy(&mp, dir.join(format!("{HOST_NAME}.json"))).is_ok();
            report += &format!(
                "{name} host: {}\n",
                if ok {
                    "registered"
                } else {
                    "FAILED to register"
                }
            );
        }
    }
    let reload_note = if super::live_hosts().is_empty() {
        String::new()
    } else {
        match super::call("ext.reload", json!({}), std::time::Duration::from_secs(2)) {
            Ok(_) => " (live extension hot-reloaded)".to_string(),
            Err(e) => format!(" (ext.reload failed: {e})"),
        }
    };
    report += &format!(
        "\nExtension unpacked to: {}{}\nLoad it automatically via `fastuse browser-open`, or once via Developer Mode -> 'Load unpacked' at chrome://extensions / brave://extensions.",
        ext_dir.display(),
        reload_note
    );
    Ok(report)
}

struct BrowserBin {
    name: &'static str,
    path: String,
    proc_name: &'static str,
}

fn find_browser() -> Result<BrowserBin, String> {
    #[cfg(windows)]
    {
        let local_app = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let candidates = [
            (
                "Brave",
                r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe".to_string(),
                "brave.exe",
            ),
            (
                "Brave",
                format!(r"{local_app}\BraveSoftware\Brave-Browser\Application\brave.exe"),
                "brave.exe",
            ),
            (
                "Chrome",
                r"C:\Program Files\Google\Chrome\Application\chrome.exe".to_string(),
                "chrome.exe",
            ),
            (
                "Chrome",
                r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe".to_string(),
                "chrome.exe",
            ),
            (
                "Chrome",
                format!(r"{local_app}\Google\Chrome\Application\chrome.exe"),
                "chrome.exe",
            ),
            (
                "Edge",
                r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".to_string(),
                "msedge.exe",
            ),
            (
                "Edge",
                r"C:\Program Files\Microsoft\Edge\Application\msedge.exe".to_string(),
                "msedge.exe",
            ),
        ];
        for (name, path, proc_name) in candidates {
            if std::path::Path::new(&path).exists() {
                return Ok(BrowserBin {
                    name,
                    path,
                    proc_name,
                });
            }
        }
        Err("No Chromium browser (Brave, Chrome, Edge) found in standard locations".into())
    }

    #[cfg(target_os = "macos")]
    {
        let apps = [
            (
                "Brave",
                "Brave Browser.app/Contents/MacOS/Brave Browser",
                "Brave Browser",
            ),
            (
                "Chrome",
                "Google Chrome.app/Contents/MacOS/Google Chrome",
                "Google Chrome",
            ),
            (
                "Chromium",
                "Chromium.app/Contents/MacOS/Chromium",
                "Chromium",
            ),
            (
                "Edge",
                "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                "Microsoft Edge",
            ),
        ];
        let mut roots = vec![PathBuf::from("/Applications")];
        if let Ok(home) = std::env::var("HOME") {
            roots.push(PathBuf::from(home).join("Applications"));
        }
        for (name, rel, proc_name) in apps {
            for root in &roots {
                let path = root.join(rel);
                if path.exists() {
                    return Ok(BrowserBin {
                        name,
                        path: path.display().to_string(),
                        proc_name,
                    });
                }
            }
        }
        Err("No Chromium browser (Brave, Chrome, Chromium, Edge) found in /Applications or ~/Applications".into())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for (name, bin) in [
            ("Brave", "brave-browser"),
            ("Chrome", "google-chrome"),
            ("Chromium", "chromium"),
            ("Edge", "microsoft-edge"),
        ] {
            if std::process::Command::new("which")
                .arg(bin)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
            {
                return Ok(BrowserBin {
                    name,
                    path: bin.into(),
                    proc_name: bin,
                });
            }
        }
        Err("No Chromium browser command found on PATH".into())
    }
}

fn browser_running(proc_name: &str) -> bool {
    #[cfg(windows)]
    {
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("IMAGENAME eq {proc_name}"), "/NH"])
            .output()
            .map(|o| {
                let s = String::from_utf8_lossy(&o.stdout).to_ascii_lowercase();
                s.contains(&proc_name.to_ascii_lowercase())
            })
            .unwrap_or(false)
    }
    #[cfg(unix)]
    {
        std::process::Command::new("pgrep")
            .args(["-x", proc_name])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

fn stop_browser(proc_name: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/IM", proc_name, "/T"])
            .output();
        for _ in 0..10 {
            if !browser_running(proc_name) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/IM", proc_name, "/T"])
            .output();
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("osascript")
            .args(["-e", &format!("tell application \"{proc_name}\" to quit")])
            .output();
        for _ in 0..12 {
            if !browser_running(proc_name) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        let _ = std::process::Command::new("pkill")
            .args(["-x", proc_name])
            .output();
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("pkill")
            .args(["-x", proc_name])
            .output();
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

pub fn open_browser(url: Option<&str>, relaunch: bool, isolated: bool) -> Result<String, String> {
    let _ = install()?;
    let ext_dir = extension_dir();
    let bin = find_browser()?;
    let already_connected = !super::live_hosts().is_empty();

    if already_connected && !isolated && !relaunch {
        if let Some(u) = url {
            let mut cmd = std::process::Command::new(&bin.path);
            cmd.arg(u)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            cmd.spawn()
                .map_err(|e| format!("failed to open tab in {}: {e}", bin.name))?;
            return Ok(format!("{} is already connected; opened {u}.", bin.name));
        }
        return Ok(format!(
            "{} is already running and connected to fastuse.",
            bin.name
        ));
    }

    let running = browser_running(bin.proc_name);
    let mut use_isolated = isolated;
    let mut restore_session = false;

    if relaunch && running {
        stop_browser(bin.proc_name);
        restore_session = true;
    } else if running && !isolated {
        // Chromium ignores --load-extension when delegating to an existing browser process.
        use_isolated = true;
    }

    let mut cmd = std::process::Command::new(&bin.path);
    cmd.arg(format!("--load-extension={}", ext_dir.display()));
    if use_isolated {
        let profile = data_dir().join("browser-profile");
        let _ = std::fs::create_dir_all(&profile);
        #[cfg(unix)]
        {
            let nm = profile.join("NativeMessagingHosts");
            if std::fs::create_dir_all(&nm).is_ok() {
                let _ = std::fs::copy(manifest_path(), nm.join(format!("{HOST_NAME}.json")));
            }
        }
        cmd.arg(format!("--user-data-dir={}", profile.display()));
        cmd.arg("--no-first-run");
    } else if restore_session {
        cmd.arg("--restore-last-session");
    }
    if let Some(u) = url {
        cmd.arg(u);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()
        .map_err(|e| format!("failed to launch {}: {e}", bin.name))?;

    if use_isolated && running && !isolated {
        Ok(format!(
            "Launched {} in an isolated fastuse profile (your existing {} window was already open without the extension).\nTo load the extension in your main logged-in profile instead, run:\n  fastuse browser-open --relaunch",
            bin.name, bin.name
        ))
    } else if use_isolated {
        Ok(format!(
            "Launched {} (isolated profile) with fastuse extension from {}",
            bin.name,
            ext_dir.display()
        ))
    } else {
        Ok(format!(
            "Launched {} with fastuse extension from {}",
            bin.name,
            ext_dir.display()
        ))
    }
}

pub fn uninstall() -> Result<String, String> {
    let mut report = String::new();
    #[cfg(windows)]
    for (name, key) in BROWSER_KEYS {
        let full = format!(r"HKCU\{key}\{HOST_NAME}");
        let ok = std::process::Command::new("reg")
            .args(["delete", &full, "/f"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        report += &format!(
            "{name}: {}\n",
            if ok {
                "unregistered"
            } else {
                "was not registered"
            }
        );
    }
    #[cfg(unix)]
    if let Ok(home) = std::env::var("HOME") {
        for (name, rel) in BROWSER_DIRS {
            let f = PathBuf::from(&home)
                .join(rel)
                .join(format!("{HOST_NAME}.json"));
            report += &format!(
                "{name}: {}\n",
                if std::fs::remove_file(f).is_ok() {
                    "unregistered"
                } else {
                    "was not registered"
                }
            );
        }
    }
    let _ = std::fs::remove_file(manifest_path());
    let _ = std::fs::remove_dir_all(data_dir().join("bin"));
    Ok(report)
}

/// One line for `fastuse doctor`.
pub fn status() -> String {
    let mp = manifest_path();
    let ext_ver = read_extension_version(&extension_dir()).unwrap_or_else(|| "unknown".into());
    match std::fs::read_to_string(&mp) {
        Ok(s) => {
            let path = serde_json::from_str::<serde_json::Value>(&s)
                .ok()
                .and_then(|v| v["path"].as_str().map(String::from))
                .unwrap_or_default();
            if std::path::Path::new(&path).exists() {
                format!("installed ({}, ext v{ext_ver})", mp.display())
            } else {
                format!(
                    "manifest points to a missing program ({path}, ext v{ext_ver}); run `fastuse browser-install`"
                )
            }
        }
        Err(_) => "not installed; run `fastuse browser-install`".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_differs_per_content() {
        assert_ne!(fingerprint(b"a"), fingerprint(b"b"));
        assert_eq!(fingerprint(b"abc"), fingerprint(b"abc"));
    }

    #[test]
    fn origins_have_the_trailing_slash_chrome_requires() {
        assert!(origins()
            .iter()
            .all(|o| o.starts_with("chrome-extension://") && o.ends_with('/')));
    }

    #[test]
    fn all_extension_runtime_files_are_registered() {
        let ext_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("extension");
        let registered: BTreeSet<&str> = EXTENSION_FILES.iter().map(|(name, _)| *name).collect();
        let mut missing = Vec::new();
        for entry in std::fs::read_dir(&ext_dir).expect("read extension/") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let is_runtime = [".js", ".html", ".json", ".css"]
                .iter()
                .any(|ext| name.ends_with(ext));
            let is_test =
                name.contains(".test.") || name.contains("_test.") || name.starts_with("test_");
            if is_runtime && !is_test && !registered.contains(name) {
                missing.push(name.to_string());
            }
        }
        assert!(
            missing.is_empty(),
            "extension/ runtime files missing from EXTENSION_FILES: {missing:?}"
        );
    }

    #[test]
    fn unpack_extension_writes_version_and_prunes_stale_files() {
        let dir = std::env::temp_dir().join(format!(
            "fastuse-ext-unpack-test-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stale = dir.join("obsolete.js");
        std::fs::write(&stale, "old").unwrap();

        unpack_extension_to(&dir).unwrap();
        assert!(!stale.exists(), "stale file should be pruned");
        assert_eq!(
            std::fs::read_to_string(dir.join(EXT_VERSION_FILE)).unwrap(),
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(
            read_extension_version(&dir).as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_extension_version_falls_back_to_manifest() {
        let dir = std::env::temp_dir().join(format!(
            "fastuse-ext-ver-test-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("manifest.json"), r#"{"version":"9.8.7"}"#).unwrap();
        assert_eq!(read_extension_version(&dir).as_deref(), Some("9.8.7"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
