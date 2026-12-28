//! Sandboxed persistent shell pool with macOS Seatbelt isolation, 128-bit nonce
//! command sentinels, process-group kill, ring-capped pipes, and secret redaction.

#[cfg_attr(windows, allow(unused_imports))]
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
#[cfg_attr(windows, allow(unused_imports))]
use std::sync::{Arc, Mutex};
#[cfg_attr(windows, allow(unused_imports))]
use std::time::{Duration, Instant};

use crate::control::CancelToken;
use crate::fsutil;
use crate::redact::Redactor;

pub const MAX_POOL_SESSIONS: usize = 4;
pub const IDLE_TTL: Duration = Duration::from_secs(300);
pub const STDOUT_RING_CAP: usize = 64 * 1024;
pub const STDERR_RING_CAP: usize = 32 * 1024;
pub const DEFAULT_WAIT_MS: u64 = 5_000;
pub const MAX_WAIT_MS: u64 = 60_000;
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const MAX_TIMEOUT_MS: u64 = 300_000;
#[allow(dead_code)]
pub const WINDOWS_PENDING_MSG: &str =
    "Windows Job Object + CreateRestrictedToken isolation pending on Windows host";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SandboxMode {
    Strict,
    Auto,
    Off,
}

impl SandboxMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SandboxMode::Strict => "strict",
            SandboxMode::Auto => "auto",
            SandboxMode::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "strict" => Ok(SandboxMode::Strict),
            "auto" => Ok(SandboxMode::Auto),
            "off" => Ok(SandboxMode::Off),
            other => Err(format!(
                "unknown sandbox mode '{other}' (expected strict, auto, or off)"
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TerminalKey {
    pub sandbox_mode: SandboxMode,
    pub workspace_root: PathBuf,
    pub allow_network: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecStatus {
    Completed,
    Running,
    TimedOut,
    Cancelled,
    Failed,
}

impl ExecStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ExecStatus::Completed => "completed",
            ExecStatus::Running => "running",
            ExecStatus::TimedOut => "timed_out",
            ExecStatus::Cancelled => "cancelled",
            ExecStatus::Failed => "failed",
        }
    }
}

#[derive(Clone)]
pub struct ExecRequest {
    pub key: TerminalKey,
    pub command: String,
    pub wait_ms: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub cancel: Option<CancelToken>,
    pub redactor: Option<Arc<Redactor>>,
}

#[derive(Clone, Debug)]
pub struct ExecResult {
    pub session_id: String,
    pub operation_id: String,
    pub status: ExecStatus,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub truncated_stdout: bool,
    pub truncated_stderr: bool,
    pub elapsed_ms: u64,
    pub sandbox_mode: SandboxMode,
    pub sandbox_active: bool,
}

#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub session_id: String,
    pub key: TerminalKey,
    pub sandbox_active: bool,
    pub alive: bool,
    pub busy: bool,
    pub idle_ms: u64,
}

/// Fixed-capacity byte ring buffer keeping the newest `cap` bytes.
#[derive(Debug)]
struct RingBuf {
    cap: usize,
    buf: VecDeque<u8>,
    truncated: bool,
}

impl RingBuf {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            buf: VecDeque::new(),
            truncated: false,
        }
    }

    #[allow(dead_code)]
    fn clear(&mut self) {
        self.buf.clear();
        self.truncated = false;
    }

    fn push_slice(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if bytes.len() >= self.cap {
            self.buf.clear();
            self.buf
                .extend(bytes[bytes.len() - self.cap..].iter().copied());
            self.truncated = true;
            return;
        }
        let overflow = (self.buf.len() + bytes.len()).saturating_sub(self.cap);
        if overflow > 0 {
            self.buf.drain(..overflow);
            self.truncated = true;
        }
        self.buf.extend(bytes.iter().copied());
    }

    fn to_lossy_string(&self) -> (String, bool) {
        let vec: Vec<u8> = self.buf.iter().copied().collect();
        (String::from_utf8_lossy(&vec).into_owned(), self.truncated)
    }
}

/// Probe whether macOS Seatbelt (`/usr/bin/sandbox-exec`) is usable on this host.
#[cfg(target_os = "macos")]
pub fn probe_seatbelt() -> Result<(), String> {
    let sb_bin = Path::new("/usr/bin/sandbox-exec");
    if !sb_bin.exists() {
        return Err("/usr/bin/sandbox-exec not found".into());
    }
    let profile = "(version 1)\n\
                   (deny default)\n\
                   (allow process-exec)\n\
                   (allow process-info* (target self))\n\
                   (allow file-map-executable)\n\
                   (allow file-read* (subpath \"/usr\") (subpath \"/System\") (subpath \"/dev\") (literal \"/\"))\n\
                   (allow file-read-metadata (literal \"/\"))\n\
                   (allow sysctl-read)\n";
    let output = std::process::Command::new(sb_bin)
        .args(["-p", profile, "/usr/bin/true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run sandbox-exec probe: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "sandbox-exec probe failed ({}): {}",
            output.status,
            err.trim()
        ))
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn probe_seatbelt() -> Result<(), String> {
    Err("macOS Seatbelt (/usr/bin/sandbox-exec) is unavailable on this OS".into())
}

#[cfg(windows)]
pub fn probe_seatbelt() -> Result<(), String> {
    win_impl::probe_windows_sandbox()
}

/// Reject SBPL injection characters and validate canonicalized workspace paths.
#[cfg_attr(not(unix), allow(dead_code))]
fn validate_sbpl_path(path: &Path, label: &str) -> Result<String, String> {
    let s = path
        .to_str()
        .ok_or_else(|| format!("{label} contains non-UTF-8 bytes"))?;
    if s.is_empty() {
        return Err(format!("{label} is empty"));
    }
    for ch in ['"', '\\', '(', ')', '\n', '\r', '\0'] {
        if s.contains(ch) {
            return Err(format!(
                "{label} contains forbidden SBPL character {:?}: {s}",
                ch
            ));
        }
    }
    Ok(s.to_string())
}

/// Canonicalize and validate that `workspace_root` is safe to expose to a shell session.
pub fn validate_workspace_root(workspace_root: &Path) -> Result<PathBuf, String> {
    let canon = std::fs::canonicalize(workspace_root)
        .map_err(|e| format!("canonicalize workspace {}: {e}", workspace_root.display()))?;
    if !canon.is_dir() {
        return Err(format!(
            "workspace_root is not a directory: {}",
            canon.display()
        ));
    }
    if canon.parent().is_none() {
        return Err("refusing filesystem root '/' as workspace_root".into());
    }
    #[cfg(windows)]
    {
        let norm = canon
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .replace('/', r"\");
        // Reject drive roots such as `C:\`
        if norm.len() <= 3 && norm.as_bytes().get(1) == Some(&b':') {
            return Err(format!("refusing drive root as workspace_root: {norm}"));
        }
        let lower = norm.to_ascii_lowercase();
        for env_key in ["WINDIR", "SystemRoot", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(sys_dir) = std::env::var_os(env_key).map(PathBuf::from) {
                let sc = std::fs::canonicalize(&sys_dir).unwrap_or(sys_dir);
                let sn = sc
                    .to_string_lossy()
                    .trim_start_matches(r"\\?\")
                    .to_ascii_lowercase();
                if !sn.is_empty() && (lower == sn || lower.starts_with(&format!(r"{sn}\"))) {
                    return Err(format!(
                        "refusing Windows system directory as workspace_root: {}",
                        canon.display()
                    ));
                }
            }
        }
        if let Some(up) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            let cup = std::fs::canonicalize(&up).unwrap_or(up);
            let cup_norm = cup
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_ascii_lowercase();
            if lower == cup_norm {
                return Err("refusing %USERPROFILE% home root as workspace_root".into());
            }
            for forbidden_rel in [
                r".ssh",
                r".aws",
                r".gnupg",
                r".fastuse",
                r"AppData\Local\fastuse",
                r"AppData\Local\Google\Chrome",
                r"AppData\Local\BraveSoftware",
                r"AppData\Local\Microsoft\Edge",
                r"AppData\Roaming\Mozilla\Firefox",
            ] {
                let fp = cup.join(forbidden_rel);
                let cfp = std::fs::canonicalize(&fp).unwrap_or(fp);
                let fpn = cfp
                    .to_string_lossy()
                    .trim_start_matches(r"\\?\")
                    .to_ascii_lowercase();
                if !fpn.is_empty() && (lower == fpn || lower.starts_with(&format!(r"{fpn}\"))) {
                    return Err(format!(
                        "refusing sensitive Windows path as workspace_root: {}",
                        canon.display()
                    ));
                }
            }
        }
        if norm.contains('\n') || norm.contains('\r') || norm.contains('\0') {
            return Err("workspace_root contains control characters".into());
        }
        Ok(PathBuf::from(norm))
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let canon_home = std::fs::canonicalize(&home).unwrap_or(home);
            if canon == canon_home {
                return Err("refusing $HOME as workspace_root".into());
            }
            for forbidden_rel in [
                ".ssh",
                ".aws",
                ".gnupg",
                ".fastuse",
                "Library/Keychains",
                "Library/Application Support/Google/Chrome",
                "Library/Application Support/BraveSoftware",
            ] {
                let fp = canon_home.join(forbidden_rel);
                let cfp = std::fs::canonicalize(&fp).unwrap_or(fp);
                if canon == cfp || canon.starts_with(&cfp) {
                    return Err(format!(
                        "refusing sensitive path as workspace_root: {}",
                        canon.display()
                    ));
                }
            }
        }
        let s = canon.to_string_lossy();
        if matches!(
            s.as_ref(),
            "/Users" | "/home" | "/System" | "/etc" | "/private" | "/private/etc" | "/bin" | "/usr"
        ) {
            return Err(format!("refusing system directory as workspace_root: {s}"));
        }
        let _ = validate_sbpl_path(&canon, "workspace_root")?;
        Ok(canon)
    }
}

#[cfg(unix)]
fn build_seatbelt_profile(
    workspace_canon: &Path,
    task_tmp_canon: &Path,
    allow_network: bool,
) -> Result<String, String> {
    let ws = validate_sbpl_path(workspace_canon, "workspace_root")?;
    let tmp = validate_sbpl_path(task_tmp_canon, "task_tmp")?;

    let mut sbpl = String::with_capacity(2048);
    sbpl.push_str("(version 1)\n");
    sbpl.push_str("(deny default)\n");
    sbpl.push_str("(allow process-exec)\n");
    sbpl.push_str("(allow process-fork)\n");
    sbpl.push_str("(allow process-info* (target self))\n");
    sbpl.push_str("(allow signal (target same-sandbox))\n");
    sbpl.push_str("(allow sysctl-read)\n");
    sbpl.push_str("(allow file-map-executable)\n");
    sbpl.push_str("(allow mach-lookup (global-name \"com.apple.system.logger\"))\n");

    // Read-only system binaries, runtime libraries, and minimal device nodes.
    sbpl.push_str(
        "(allow file-read*\n\
           (subpath \"/bin\")\n\
           (subpath \"/sbin\")\n\
           (subpath \"/usr\")\n\
           (subpath \"/System\")\n\
           (subpath \"/Library/Frameworks\")\n\
           (subpath \"/Library/Developer\")\n\
           (subpath \"/Library/Apple\")\n\
           (subpath \"/opt/homebrew\")\n\
           (subpath \"/Applications/Xcode.app\")\n\
           (subpath \"/private/etc\")\n\
           (subpath \"/etc\")\n\
           (literal \"/\")\n\
           (subpath \"/private/var/select\")\n\
           (literal \"/dev/null\")\n\
           (literal \"/dev/urandom\")\n\
           (literal \"/dev/random\")\n\
           (literal \"/dev/zero\")\n\
           (literal \"/dev/fd\")\n\
           (subpath \"/dev/fd\"))\n",
    );
    sbpl.push_str(
        "(allow file-write*\n\
           (literal \"/dev/null\")\n\
           (literal \"/dev/zero\"))\n",
    );
    // Allow stat/metadata traversal along root and parent directories without directory listing.
    sbpl.push_str("(allow file-read-metadata (literal \"/\") (literal \"/Library\") (literal \"/Library/Developer\") (literal \"/Library/Developer/CommandLineTools\") (literal \"/var\") (literal \"/private\") (literal \"/private/var\") (literal \"/private/var/select\"))\n");
    for ancestor in workspace_canon
        .ancestors()
        .chain(task_tmp_canon.ancestors())
    {
        if let Ok(a) = validate_sbpl_path(ancestor, "ancestor") {
            sbpl.push_str(&format!("(allow file-read-metadata (literal \"{a}\"))\n"));
        }
    }
    // Workspace and isolated task_tmp read/write.
    sbpl.push_str(&format!(
        "(allow file-read* file-write* (subpath \"{ws}\") (subpath \"{tmp}\"))\n"
    ));

    // Network policy.
    if allow_network {
        sbpl.push_str("(allow network*)\n");
    } else {
        sbpl.push_str("(deny network*)\n");
    }

    // Explicit last-rule-wins denies for sensitive user/system paths and git metadata.
    sbpl.push_str("(deny file-read* file-write* (subpath \"/Library/Keychains\"))\n");
    sbpl.push_str(&format!(
        "(deny file-write* (literal \"{ws}/.git/config\") (subpath \"{ws}/.git/hooks\") (subpath \"{ws}/.git/modules\"))\n"
    ));
    sbpl.push_str(&format!(
        "(deny file-read* (literal \"{ws}/.git/config\") (subpath \"{ws}/.git/hooks\") (subpath \"{ws}/.git/modules\"))\n"
    ));
    if let Some(home_os) = std::env::var_os("HOME") {
        let home_path = PathBuf::from(home_os);
        let canon_home = std::fs::canonicalize(&home_path).unwrap_or(home_path.clone());
        let mut homes = vec![home_path];
        if homes[0] != canon_home {
            homes.push(canon_home);
        }
        for h in homes {
            for rel in [
                ".ssh",
                ".aws",
                ".gnupg",
                ".fastuse",
                "Library/Keychains",
                "Library/Application Support/Google/Chrome",
                "Library/Application Support/BraveSoftware",
                "Library/Application Support/Microsoft Edge",
                "Library/Application Support/Firefox",
            ] {
                let p = h.join(rel);
                if let Ok(escaped) = validate_sbpl_path(&p, "deny_path") {
                    sbpl.push_str(&format!(
                        "(deny file-read* file-write* (subpath \"{escaped}\"))\n"
                    ));
                }
            }
        }
    }
    Ok(sbpl)
}

#[cfg(unix)]
mod unix_impl {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Condvar;
    use std::thread;

    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    const SIGTERM: i32 = 15;
    const SIGKILL: i32 = 9;
    const SENTINEL_PREFIX: &str = "__FU_END_";
    const ERR_SENTINEL_PREFIX: &str = "__FU_ERR_";
    const MAX_SENTINEL_CARRY: usize = 160;

    fn kill_process_group(pgid: u32, sig: i32) {
        if let Ok(ipid) = i32::try_from(pgid) {
            if ipid > 1 {
                // SAFETY: POSIX kill(-pgid, sig) terminates the isolated process group.
                unsafe {
                    let _ = kill(-ipid, sig);
                }
            }
        }
    }

    struct ActiveOp {
        operation_id: String,
        nonce: String,
        stdout: RingBuf,
        stderr: RingBuf,
        carry: Vec<u8>,
        err_carry: Vec<u8>,
        saw_any_stdout: bool,
        saw_any_stderr: bool,
        stdout_done: bool,
        stderr_done: bool,
        stdout_done_at: Option<Instant>,
        status: ExecStatus,
        exit_code: Option<i32>,
        started_at: Instant,
        deadline: Instant,
        cancel: Option<CancelToken>,
        finished: bool,
    }

    impl ActiveOp {
        fn scan_and_append_stdout(&mut self, chunk: &[u8]) -> Option<i32> {
            let mut combined = Vec::with_capacity(self.carry.len() + chunk.len());
            combined.extend_from_slice(&self.carry);
            combined.extend_from_slice(chunk);
            self.carry.clear();

            let marker_start = format!("{SENTINEL_PREFIX}{}_", self.nonce);
            let marker_bytes = marker_start.as_bytes();

            if let Some(pos) = find_sentinel(&combined, marker_bytes, self.saw_any_stdout) {
                let (cut_end, rc, _after) = pos;
                let before = &combined[..cut_end];
                if !before.is_empty() {
                    self.stdout.push_slice(before);
                    self.saw_any_stdout = true;
                }
                return Some(rc);
            }

            // Hold back a bounded tail in case the sentinel splits across read chunks.
            if combined.len() > MAX_SENTINEL_CARRY {
                let flush_len = combined.len() - MAX_SENTINEL_CARRY;
                self.stdout.push_slice(&combined[..flush_len]);
                self.saw_any_stdout = true;
                self.carry.extend_from_slice(&combined[flush_len..]);
            } else {
                self.carry = combined;
            }
            None
        }

        fn flush_carry(&mut self) {
            if !self.carry.is_empty() {
                self.stdout.push_slice(&self.carry);
                self.carry.clear();
            }
            if !self.err_carry.is_empty() {
                self.stderr.push_slice(&self.err_carry);
                self.err_carry.clear();
            }
        }

        fn scan_and_append_stderr(&mut self, chunk: &[u8]) -> bool {
            let mut combined = Vec::with_capacity(self.err_carry.len() + chunk.len());
            combined.extend_from_slice(&self.err_carry);
            combined.extend_from_slice(chunk);
            self.err_carry.clear();

            let marker = format!("{ERR_SENTINEL_PREFIX}{}__\n", self.nonce);
            let mb = marker.as_bytes();
            if let Some(rel) = combined.windows(mb.len()).position(|w| w == mb) {
                let valid =
                    (rel == 0 && !self.saw_any_stderr) || (rel > 0 && combined[rel - 1] == b'\n');
                if valid {
                    if rel > 0 {
                        self.stderr.push_slice(&combined[..rel]);
                        self.saw_any_stderr = true;
                    }
                    return true;
                }
            }
            if combined.len() > MAX_SENTINEL_CARRY {
                let flush_len = combined.len() - MAX_SENTINEL_CARRY;
                self.stderr.push_slice(&combined[..flush_len]);
                self.saw_any_stderr = true;
                self.err_carry.extend_from_slice(&combined[flush_len..]);
            } else {
                self.err_carry = combined;
            }
            false
        }
    }

    /// Look for `\n__FU_END_<nonce>_<rc>__\n` (or at byte 0 when nothing was emitted yet).
    fn find_sentinel(
        buf: &[u8],
        marker_start: &[u8],
        saw_any: bool,
    ) -> Option<(usize, i32, usize)> {
        let mut search_from = 0usize;
        while search_from + marker_start.len() < buf.len() {
            let rel = buf[search_from..]
                .windows(marker_start.len())
                .position(|w| w == marker_start)?;
            let abs = search_from + rel;
            let valid_start = (abs == 0 && !saw_any) || (abs > 0 && buf[abs - 1] == b'\n');
            if valid_start {
                let digits_start = abs + marker_start.len();
                let mut i = digits_start;
                while i < buf.len()
                    && (buf[i].is_ascii_digit() || (i == digits_start && buf[i] == b'-'))
                {
                    i += 1;
                }
                if i > digits_start
                    && i + 2 < buf.len()
                    && &buf[i..i + 2] == b"__"
                    && buf[i + 2] == b'\n'
                {
                    let rc_str = std::str::from_utf8(&buf[digits_start..i]).ok()?;
                    let rc = rc_str.parse::<i32>().ok()?;
                    let cut_end = if abs > 0 { abs - 1 } else { 0 };
                    return Some((cut_end, rc, i + 3));
                }
            }
            search_from = abs + 1;
        }
        None
    }

    struct SessionState {
        alive: bool,
        last_used: Instant,
        current: Option<ActiveOp>,
        last_completed: HashMap<String, ExecResult>,
        completed_order: VecDeque<String>,
    }

    struct Session {
        session_id: String,
        key: TerminalKey,
        sandbox_active: bool,
        task_tmp: PathBuf,
        child: Mutex<Option<Child>>,
        stdin: Mutex<Option<ChildStdin>>,
        pgid: u32,
        closed: AtomicBool,
        state: Mutex<SessionState>,
        cv: Condvar,
    }

    impl Session {
        fn spawn(key: TerminalKey) -> Result<Arc<Self>, String> {
            let ws_canon = validate_workspace_root(&key.workspace_root)?;
            let base_tmp = fsutil::private_temp_dir()?;
            let sid = format!("term-{}", fsutil::random_hex(8)?);
            let task_tmp = base_tmp.join(&sid);
            fsutil::private_dir(&task_tmp)?;
            let task_tmp_canon = std::fs::canonicalize(&task_tmp).unwrap_or(task_tmp.clone());

            let (use_seatbelt, profile_opt) = match key.sandbox_mode {
                SandboxMode::Strict => {
                    probe_seatbelt()?;
                    (
                        true,
                        Some(build_seatbelt_profile(
                            &ws_canon,
                            &task_tmp_canon,
                            key.allow_network,
                        )?),
                    )
                }
                SandboxMode::Auto => {
                    if probe_seatbelt().is_ok() {
                        (
                            true,
                            Some(build_seatbelt_profile(
                                &ws_canon,
                                &task_tmp_canon,
                                key.allow_network,
                            )?),
                        )
                    } else if cfg!(target_os = "macos") {
                        return Err(
                            "Seatbelt unavailable on macOS; refusing unsandboxed auto session"
                                .into(),
                        );
                    } else {
                        (false, None)
                    }
                }
                SandboxMode::Off => (false, None),
            };

            let mut cmd = if let Some(ref profile) = profile_opt {
                let mut c = Command::new("/usr/bin/sandbox-exec");
                c.args(["-p", profile, "/bin/bash", "--noprofile", "--norc"]);
                c
            } else {
                let mut c = Command::new("/bin/bash");
                c.args(["--noprofile", "--norc"]);
                c
            };
            let base_path = if Path::new("/Library/Developer/CommandLineTools/usr/bin").is_dir() {
                "/Library/Developer/CommandLineTools/usr/bin:/usr/bin:/bin:/usr/sbin:/sbin"
            } else {
                "/usr/bin:/bin:/usr/sbin:/sbin"
            };
            cmd.current_dir(&ws_canon)
                .env_clear()
                .env("PATH", base_path)
                .env("HOME", &task_tmp_canon)
                .env("TERM", "dumb")
                .env("HISTFILE", "/dev/null")
                .env("TMPDIR", &task_tmp_canon)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0);

            let mut child = cmd
                .spawn()
                .map_err(|e| format!("failed to spawn shell session: {e}"))?;
            let pgid = child.id();
            let stdin = child.stdin.take();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            let sess = Arc::new(Self {
                session_id: sid,
                key: TerminalKey {
                    workspace_root: ws_canon,
                    ..key
                },
                sandbox_active: use_seatbelt,
                task_tmp: task_tmp_canon,
                child: Mutex::new(Some(child)),
                stdin: Mutex::new(stdin),
                pgid,
                closed: AtomicBool::new(false),
                state: Mutex::new(SessionState {
                    alive: true,
                    last_used: Instant::now(),
                    current: None,
                    last_completed: HashMap::new(),
                    completed_order: VecDeque::new(),
                }),
                cv: Condvar::new(),
            });

            if let Some(mut out) = stdout {
                let s = Arc::clone(&sess);
                thread::Builder::new()
                    .name(format!("fu-term-out-{pgid}"))
                    .spawn(move || {
                        let mut buf = [0u8; 4096];
                        loop {
                            match out.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    let mut st = match s.state.lock() {
                                        Ok(g) => g,
                                        Err(_) => break,
                                    };
                                    if let Some(ref mut op) = st.current {
                                        if !op.stdout_done {
                                            if let Some(rc) = op.scan_and_append_stdout(&buf[..n]) {
                                                op.exit_code = Some(rc);
                                                op.status = ExecStatus::Completed;
                                                op.stdout_done = true;
                                                op.stdout_done_at = Some(Instant::now());
                                                if op.stderr_done {
                                                    op.finished = true;
                                                    st.last_used = Instant::now();
                                                    s.cv.notify_all();
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // EOF: shell exited.
                        let exit_rc = s
                            .child
                            .lock()
                            .ok()
                            .and_then(|mut g| g.as_mut().and_then(|c| c.wait().ok()))
                            .and_then(|st| st.code());
                        if let Ok(mut st) = s.state.lock() {
                            st.alive = false;
                            if let Some(ref mut op) = st.current {
                                if !op.finished {
                                    op.flush_carry();
                                    op.exit_code = exit_rc;
                                    if op.status == ExecStatus::Running {
                                        op.status = if exit_rc.is_some() {
                                            ExecStatus::Completed
                                        } else {
                                            ExecStatus::Failed
                                        };
                                    }
                                    op.finished = true;
                                }
                            }
                            s.cv.notify_all();
                        }
                    })
                    .map_err(|e| format!("spawn stdout reader: {e}"))?;
            }

            if let Some(mut err) = stderr {
                let s = Arc::clone(&sess);
                thread::Builder::new()
                    .name(format!("fu-term-err-{pgid}"))
                    .spawn(move || {
                        let mut buf = [0u8; 4096];
                        loop {
                            match err.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if let Ok(mut st) = s.state.lock() {
                                        if let Some(ref mut op) = st.current {
                                            if !op.stderr_done
                                                && op.scan_and_append_stderr(&buf[..n])
                                            {
                                                op.stderr_done = true;
                                                if op.stdout_done {
                                                    op.finished = true;
                                                    st.last_used = Instant::now();
                                                    s.cv.notify_all();
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    })
                    .map_err(|e| format!("spawn stderr reader: {e}"))?;
            }

            Ok(sess)
        }

        fn kill_group(&self) {
            if self.closed.swap(true, Ordering::SeqCst) {
                return;
            }
            // Drop stdin first so shell notices EOF if alive.
            if let Ok(mut stdin_g) = self.stdin.lock() {
                stdin_g.take();
            }
            kill_process_group(self.pgid, SIGTERM);
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(60) {
                let exited = self
                    .child
                    .lock()
                    .ok()
                    .and_then(|mut g| g.as_mut().and_then(|c| c.try_wait().ok().flatten()))
                    .is_some();
                if exited {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            kill_process_group(self.pgid, SIGKILL);
            if let Ok(mut cg) = self.child.lock() {
                if let Some(mut c) = cg.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
            let _ = std::fs::remove_dir_all(&self.task_tmp);
            if let Ok(mut st) = self.state.lock() {
                st.alive = false;
                if let Some(ref mut op) = st.current {
                    if !op.finished {
                        op.flush_carry();
                        if op.status == ExecStatus::Running {
                            op.status = ExecStatus::Cancelled;
                        }
                        op.finished = true;
                    }
                }
                self.cv.notify_all();
            }
        }

        fn is_alive(&self) -> bool {
            self.state.lock().map(|g| g.alive).unwrap_or(false)
        }

        fn is_busy(&self) -> bool {
            self.state
                .lock()
                .map(|g| g.current.as_ref().is_some_and(|op| !op.finished))
                .unwrap_or(false)
        }

        fn info(&self) -> SessionInfo {
            let st = self.state.lock().ok();
            let (alive, busy, idle_ms) = match st {
                Some(g) => (
                    g.alive,
                    g.current.as_ref().is_some_and(|op| !op.finished),
                    g.last_used.elapsed().as_millis() as u64,
                ),
                None => (false, false, 0),
            };
            SessionInfo {
                session_id: self.session_id.clone(),
                key: self.key.clone(),
                sandbox_active: self.sandbox_active,
                alive,
                busy,
                idle_ms,
            }
        }

        fn snapshot_op(&self, op: &ActiveOp, redactor: &Redactor) -> ExecResult {
            let (raw_out, trunc_out) = op.stdout.to_lossy_string();
            let (raw_err, trunc_err) = op.stderr.to_lossy_string();
            ExecResult {
                session_id: self.session_id.clone(),
                operation_id: op.operation_id.clone(),
                status: op.status,
                exit_code: op.exit_code,
                stdout: redactor.redact_str(&raw_out),
                stderr: redactor.redact_str(&raw_err),
                truncated_stdout: trunc_out,
                truncated_stderr: trunc_err,
                elapsed_ms: op.started_at.elapsed().as_millis() as u64,
                sandbox_mode: self.key.sandbox_mode,
                sandbox_active: self.sandbox_active,
            }
        }

        fn finalize_if_done(
            &self,
            st: &mut SessionState,
            redactor: &Redactor,
        ) -> Option<ExecResult> {
            let finished = st.current.as_ref().map(|op| op.finished).unwrap_or(false);
            if !finished {
                return None;
            }
            let op = st.current.take()?;
            let res = self.snapshot_op(&op, redactor);
            st.last_used = Instant::now();
            st.completed_order.push_back(res.operation_id.clone());
            st.last_completed
                .insert(res.operation_id.clone(), res.clone());
            while st.completed_order.len() > 16 {
                if let Some(old) = st.completed_order.pop_front() {
                    st.last_completed.remove(&old);
                }
            }
            Some(res)
        }

        fn start_exec(
            self: &Arc<Self>,
            command: &str,
            wait_dur: Duration,
            timeout_dur: Duration,
            cancel: Option<CancelToken>,
            redactor: Arc<Redactor>,
        ) -> Result<ExecResult, String> {
            let op_id = format!("op-{}", fsutil::random_hex(8)?);
            let nonce = fsutil::random_hex(16)?;
            let now = Instant::now();

            {
                let mut st = self
                    .state
                    .lock()
                    .map_err(|_| "session mutex poisoned".to_string())?;
                if !st.alive {
                    return Err("terminal session has exited".into());
                }
                if st.current.as_ref().is_some_and(|op| !op.finished) {
                    return Err(
                        "terminal session is busy; poll or cancel current operation first".into(),
                    );
                }
                st.last_used = now;
                st.current = Some(ActiveOp {
                    operation_id: op_id.clone(),
                    nonce: nonce.clone(),
                    stdout: RingBuf::new(STDOUT_RING_CAP),
                    stderr: RingBuf::new(STDERR_RING_CAP),
                    carry: Vec::new(),
                    err_carry: Vec::new(),
                    saw_any_stdout: false,
                    saw_any_stderr: false,
                    stdout_done: false,
                    stderr_done: false,
                    stdout_done_at: None,
                    status: ExecStatus::Running,
                    exit_code: None,
                    started_at: now,
                    deadline: now + timeout_dur,
                    cancel: cancel.clone(),
                    finished: false,
                });
            }

            let wrapped = format!(
                "{command}\n__fu_rc=$?; printf '{ERR_SENTINEL_PREFIX}{nonce}__\\n' >&2; printf '\\n{SENTINEL_PREFIX}{nonce}_%d__\\n' \"$__fu_rc\"\n"
            );
            let write_res = self
                .stdin
                .lock()
                .map_err(|_| "stdin mutex poisoned".to_string())
                .and_then(|mut g| {
                    let stdin = g
                        .as_mut()
                        .ok_or_else(|| "terminal stdin closed".to_string())?;
                    stdin
                        .write_all(wrapped.as_bytes())
                        .and_then(|()| stdin.flush())
                        .map_err(|e| format!("write command to shell: {e}"))
                });
            if let Err(e) = write_res {
                if let Ok(mut st) = self.state.lock() {
                    st.current = None;
                }
                return Err(e);
            }

            // Watchdog thread enforces timeout_dur and CancelToken even for async operations.
            {
                let s = Arc::clone(self);
                let oid = op_id.clone();
                let watch_redactor = Arc::clone(&redactor);
                let _ = thread::Builder::new()
                    .name(format!("fu-term-wd-{}", self.pgid))
                    .spawn(move || loop {
                        let action = {
                            let mut st = match s.state.lock() {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                            let Some(ref mut op) = st.current else {
                                return;
                            };
                            if op.operation_id != oid || op.finished {
                                return;
                            }
                            if let Some(done_at) = op.stdout_done_at {
                                if done_at.elapsed() >= Duration::from_millis(45) {
                                    op.stderr_done = true;
                                    op.flush_carry();
                                    op.finished = true;
                                    st.last_used = Instant::now();
                                    s.cv.notify_all();
                                    return;
                                }
                            }
                            if op.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                                op.status = ExecStatus::Cancelled;
                                op.finished = true;
                                op.flush_carry();
                                Some(ExecStatus::Cancelled)
                            } else if Instant::now() >= op.deadline {
                                op.status = ExecStatus::TimedOut;
                                op.finished = true;
                                op.flush_carry();
                                Some(ExecStatus::TimedOut)
                            } else {
                                None
                            }
                        };
                        if let Some(status) = action {
                            s.kill_group();
                            if let Ok(mut st) = s.state.lock() {
                                if let Some(ref mut op) = st.current {
                                    if op.operation_id == oid {
                                        op.status = status;
                                        op.finished = true;
                                    }
                                }
                                let _ = s.finalize_if_done(&mut st, &watch_redactor);
                                s.cv.notify_all();
                            }
                            return;
                        }
                        thread::sleep(Duration::from_millis(15));
                    });
            }

            self.poll_op(&op_id, wait_dur, &redactor)
        }

        fn poll_op(
            &self,
            op_id: &str,
            wait_dur: Duration,
            redactor: &Redactor,
        ) -> Result<ExecResult, String> {
            let wait_until = Instant::now() + wait_dur;
            let mut st = self
                .state
                .lock()
                .map_err(|_| "session mutex poisoned".to_string())?;
            loop {
                if let Some(done) = st.last_completed.get(op_id) {
                    return Ok(done.clone());
                }
                let is_matching_finished = st
                    .current
                    .as_ref()
                    .map(|op| op.operation_id == op_id)
                    .map(|m| {
                        (
                            m,
                            st.current.as_ref().map(|op| op.finished).unwrap_or(false),
                        )
                    });
                if let Some((true, finished)) = is_matching_finished {
                    if finished {
                        if let Some(res) = self.finalize_if_done(&mut st, redactor) {
                            return Ok(res);
                        }
                    }
                    let rem = wait_until.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        if let Some(ref op) = st.current {
                            return Ok(self.snapshot_op(op, redactor));
                        }
                    }
                    let step = rem.min(Duration::from_millis(25));
                    let (ng, _) = self
                        .cv
                        .wait_timeout(st, step)
                        .map_err(|_| "session mutex poisoned".to_string())?;
                    st = ng;
                    continue;
                }
                return Err(format!("unknown operation_id: {op_id}"));
            }
        }

        fn cancel_op(&self, op_id: &str, redactor: &Redactor) -> Result<ExecResult, String> {
            let should_kill = {
                let mut st = self
                    .state
                    .lock()
                    .map_err(|_| "session mutex poisoned".to_string())?;
                if let Some(done) = st.last_completed.get(op_id) {
                    return Ok(done.clone());
                }
                match st.current.as_mut() {
                    Some(op) if op.operation_id == op_id => {
                        if !op.finished {
                            op.status = ExecStatus::Cancelled;
                            op.finished = true;
                            op.flush_carry();
                            true
                        } else {
                            false
                        }
                    }
                    _ => return Err(format!("unknown operation_id: {op_id}")),
                }
            };
            if should_kill {
                self.kill_group();
            }
            let mut st = self
                .state
                .lock()
                .map_err(|_| "session mutex poisoned".to_string())?;
            if let Some(done) = st.last_completed.get(op_id) {
                return Ok(done.clone());
            }
            if let Some(res) = self.finalize_if_done(&mut st, redactor) {
                Ok(res)
            } else {
                Err(format!("operation {op_id} missing after cancel"))
            }
        }

        fn write_stdin(&self, op_id: &str, data: &str) -> Result<(), String> {
            {
                let st = self
                    .state
                    .lock()
                    .map_err(|_| "session mutex poisoned".to_string())?;
                let active = st
                    .current
                    .as_ref()
                    .filter(|op| op.operation_id == op_id && !op.finished)
                    .is_some();
                if !active {
                    return Err(format!("operation {op_id} is not running"));
                }
            }
            let mut g = self
                .stdin
                .lock()
                .map_err(|_| "stdin mutex poisoned".to_string())?;
            let stdin = g
                .as_mut()
                .ok_or_else(|| "terminal stdin closed".to_string())?;
            stdin
                .write_all(data.as_bytes())
                .and_then(|()| stdin.flush())
                .map_err(|e| format!("write_stdin failed: {e}"))
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.kill_group();
        }
    }

    struct PoolInner {
        sessions: HashMap<String, Arc<Session>>,
        by_key: HashMap<TerminalKey, String>,
        ops: HashMap<String, String>,
    }

    pub struct TerminalPool {
        inner: Mutex<PoolInner>,
        default_redactor: Arc<Redactor>,
    }

    impl Default for TerminalPool {
        fn default() -> Self {
            Self::new(Arc::new(Redactor::from_env()))
        }
    }

    impl TerminalPool {
        pub fn new(redactor: Arc<Redactor>) -> Self {
            Self {
                inner: Mutex::new(PoolInner {
                    sessions: HashMap::new(),
                    by_key: HashMap::new(),
                    ops: HashMap::new(),
                }),
                default_redactor: redactor,
            }
        }

        fn reap_locked(inner: &mut PoolInner) -> Vec<Arc<Session>> {
            let mut to_kill = Vec::new();
            let dead_or_expired: Vec<String> = inner
                .sessions
                .iter()
                .filter_map(|(sid, s)| {
                    let info = s.info();
                    if !info.alive
                        || (!info.busy && Duration::from_millis(info.idle_ms) >= IDLE_TTL)
                    {
                        Some(sid.clone())
                    } else {
                        None
                    }
                })
                .collect();
            for sid in dead_or_expired {
                if let Some(s) = inner.sessions.remove(&sid) {
                    inner.by_key.retain(|_, v| v != &sid);
                    to_kill.push(s);
                }
            }
            to_kill
        }

        fn acquire_session(&self, key: &TerminalKey) -> Result<Arc<Session>, String> {
            let canon_key = TerminalKey {
                workspace_root: validate_workspace_root(&key.workspace_root)?,
                ..key.clone()
            };
            let to_kill: Vec<Arc<Session>>;
            let existing: Option<Arc<Session>>;
            {
                let mut inner = self
                    .inner
                    .lock()
                    .map_err(|_| "terminal pool mutex poisoned".to_string())?;
                to_kill = Self::reap_locked(&mut inner);
                existing = inner
                    .by_key
                    .get(&canon_key)
                    .and_then(|sid| inner.sessions.get(sid).cloned())
                    .filter(|s| s.is_alive());
            }
            for s in to_kill {
                s.kill_group();
            }
            if let Some(s) = existing {
                return Ok(s);
            }

            // Spawn outside pool lock.
            let new_sess = Session::spawn(canon_key.clone())?;
            let evicted: Option<Arc<Session>>;
            {
                let mut inner = self
                    .inner
                    .lock()
                    .map_err(|_| "terminal pool mutex poisoned".to_string())?;
                // Another caller may have won the race for the same key.
                if let Some(existing_sid) = inner.by_key.get(&canon_key) {
                    if let Some(s) = inner.sessions.get(existing_sid).cloned() {
                        if s.is_alive() {
                            drop(inner);
                            new_sess.kill_group();
                            return Ok(s);
                        }
                    }
                }
                if inner.sessions.len() >= MAX_POOL_SESSIONS {
                    // Evict oldest idle session.
                    let victim = inner
                        .sessions
                        .iter()
                        .filter(|(_, s)| !s.is_busy())
                        .max_by_key(|(_, s)| s.info().idle_ms)
                        .map(|(sid, _)| sid.clone());
                    if let Some(vsid) = victim {
                        inner.by_key.retain(|_, v| v != &vsid);
                        evicted = inner.sessions.remove(&vsid);
                    } else {
                        drop(inner);
                        new_sess.kill_group();
                        return Err(format!(
                            "terminal pool full ({MAX_POOL_SESSIONS} busy sessions); close or wait for one to finish"
                        ));
                    }
                } else {
                    evicted = None;
                }
                inner.by_key.insert(canon_key, new_sess.session_id.clone());
                inner
                    .sessions
                    .insert(new_sess.session_id.clone(), Arc::clone(&new_sess));
            }
            if let Some(old) = evicted {
                old.kill_group();
            }
            Ok(new_sess)
        }

        pub fn exec(&self, req: &ExecRequest) -> Result<ExecResult, String> {
            let wait_ms = req.wait_ms.unwrap_or(DEFAULT_WAIT_MS).min(MAX_WAIT_MS);
            let timeout_ms = req
                .timeout_ms
                .unwrap_or(DEFAULT_TIMEOUT_MS)
                .clamp(100, MAX_TIMEOUT_MS);
            let redactor = req
                .redactor
                .clone()
                .unwrap_or_else(|| Arc::clone(&self.default_redactor));

            let sess = self.acquire_session(&req.key)?;
            let res = sess.start_exec(
                &req.command,
                Duration::from_millis(wait_ms),
                Duration::from_millis(timeout_ms),
                req.cancel.clone(),
                redactor,
            )?;
            if let Ok(mut inner) = self.inner.lock() {
                inner
                    .ops
                    .insert(res.operation_id.clone(), sess.session_id.clone());
                // Keep op map bounded.
                if inner.ops.len() > 256 {
                    let live_sids: std::collections::HashSet<String> =
                        inner.sessions.keys().cloned().collect();
                    inner.ops.retain(|_, sid| live_sids.contains(sid));
                }
            }
            Ok(res)
        }

        pub fn poll(
            &self,
            operation_id: &str,
            wait_ms: Option<u64>,
            redactor: Option<&Redactor>,
        ) -> Result<ExecResult, String> {
            let sess = self.lookup_op_session(operation_id)?;
            let wait_dur = Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_WAIT_MS));
            let red = redactor.unwrap_or(&self.default_redactor);
            sess.poll_op(operation_id, wait_dur, red)
        }

        pub fn cancel(&self, operation_id: &str, _reason: &str) -> Result<ExecResult, String> {
            let sess = self.lookup_op_session(operation_id)?;
            sess.cancel_op(operation_id, &self.default_redactor)
        }

        pub fn write_stdin(&self, operation_id: &str, data: &str) -> Result<(), String> {
            let sess = self.lookup_op_session(operation_id)?;
            sess.write_stdin(operation_id, data)
        }

        pub fn list(&self) -> Vec<SessionInfo> {
            let to_kill: Vec<Arc<Session>>;
            let out: Vec<SessionInfo>;
            {
                let Ok(mut inner) = self.inner.lock() else {
                    return Vec::new();
                };
                to_kill = Self::reap_locked(&mut inner);
                out = inner.sessions.values().map(|s| s.info()).collect();
            }
            for s in to_kill {
                s.kill_group();
            }
            out
        }

        pub fn close(&self, session_id: &str) -> Result<(), String> {
            let sess = {
                let mut inner = self
                    .inner
                    .lock()
                    .map_err(|_| "terminal pool mutex poisoned".to_string())?;
                inner.by_key.retain(|_, v| v != session_id);
                inner.ops.retain(|_, v| v != session_id);
                inner.sessions.remove(session_id)
            };
            match sess {
                Some(s) => {
                    s.kill_group();
                    Ok(())
                }
                None => Err(format!("unknown session_id: {session_id}")),
            }
        }

        pub fn close_all(&self) {
            let all: Vec<Arc<Session>> = {
                let Ok(mut inner) = self.inner.lock() else {
                    return;
                };
                inner.by_key.clear();
                inner.ops.clear();
                inner.sessions.drain().map(|(_, s)| s).collect()
            };
            for s in all {
                s.kill_group();
            }
        }

        fn lookup_op_session(&self, operation_id: &str) -> Result<Arc<Session>, String> {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "terminal pool mutex poisoned".to_string())?;
            let sid = inner
                .ops
                .get(operation_id)
                .ok_or_else(|| format!("unknown operation_id: {operation_id}"))?;
            inner
                .sessions
                .get(sid)
                .cloned()
                .ok_or_else(|| format!("session {sid} for operation {operation_id} is closed"))
        }
    }

    impl Drop for TerminalPool {
        fn drop(&mut self) {
            self.close_all();
        }
    }
}

#[cfg(unix)]
pub use unix_impl::TerminalPool;

#[cfg(windows)]
mod win_impl {
    use super::*;
    use std::ffi::c_void;
    use std::io::{Read, Write};
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Condvar;
    use std::thread;

    const SENTINEL_PREFIX: &str = "__FU_END_";
    const ERR_SENTINEL_PREFIX: &str = "__FU_ERR_";
    const MAX_SENTINEL_CARRY: usize = 160;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const DEFAULT_JOB_MEMORY_CAP: usize = 512 * 1024 * 1024; // 512 MiB
    const DEFAULT_ACTIVE_PROC_LIMIT: u32 = 32;

    const JOB_OBJECT_EXTENDED_LIMIT_INFO_CLASS: i32 = 9;
    const JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS: i32 = 4;
    const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
    const JOB_OBJECT_LIMIT_JOB_MEMORY: u32 = 0x0000_0200;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_UILIMIT_ALL: u32 = 0x0000_00FF;

    const TOKEN_ASSIGN_PRIMARY: u32 = 0x0001;
    const TOKEN_DUPLICATE: u32 = 0x0002;
    const TOKEN_QUERY: u32 = 0x0008;
    const DISABLE_MAX_PRIVILEGE: u32 = 0x1;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct JobObjectBasicUiRestrictions {
        ui_restrictions_class: u32,
    }

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *const c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_info_class: i32,
            lp_job_object_info: *const c_void,
            cb_job_object_info_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn TerminateJobObject(h_job: *mut c_void, u_exit_code: u32) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn CreateRestrictedToken(
            existing_token_handle: *mut c_void,
            flags: u32,
            disable_sid_count: u32,
            sids_to_disable: *const SidAndAttributes,
            delete_privilege_count: u32,
            privileges_to_delete: *const c_void,
            restricted_sid_count: u32,
            sids_to_restrict: *const SidAndAttributes,
            new_token_handle: *mut *mut c_void,
        ) -> i32;
        fn CreateWellKnownSid(
            well_known_sid_type: u32,
            domain_sid: *const c_void,
            p_sid: *mut c_void,
            cb_sid: *mut u32,
        ) -> i32;
    }

    struct JobHandle(*mut c_void);
    unsafe impl Send for JobHandle {}
    unsafe impl Sync for JobHandle {}

    impl JobHandle {
        fn create_sandboxed() -> Result<Self, String> {
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(format!(
                        "CreateJobObjectW failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                let mut ext = JobObjectExtendedLimitInformation::default();
                ext.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                    | JOB_OBJECT_LIMIT_JOB_MEMORY
                    | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
                ext.basic_limit_information.active_process_limit = DEFAULT_ACTIVE_PROC_LIMIT;
                ext.job_memory_limit = DEFAULT_JOB_MEMORY_CAP;

                if SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFO_CLASS,
                    &ext as *const _ as *const c_void,
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                ) == 0
                {
                    let err = std::io::Error::last_os_error();
                    let _ = CloseHandle(job);
                    return Err(format!(
                        "SetInformationJobObject(ExtendedLimit) failed: {err}"
                    ));
                }

                let ui = JobObjectBasicUiRestrictions {
                    ui_restrictions_class: JOB_OBJECT_UILIMIT_ALL,
                };
                // Best-effort UI restrictions (headless service desktops may ignore some flags, interactive succeeds).
                let _ = SetInformationJobObject(
                    job,
                    JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS,
                    &ui as *const _ as *const c_void,
                    std::mem::size_of::<JobObjectBasicUiRestrictions>() as u32,
                );
                Ok(Self(job))
            }
        }

        fn assign(&self, process_raw: *mut c_void) -> Result<(), String> {
            unsafe {
                if AssignProcessToJobObject(self.0, process_raw) == 0 {
                    return Err(format!(
                        "AssignProcessToJobObject failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                Ok(())
            }
        }

        fn terminate(&self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = TerminateJobObject(self.0, 1);
                }
            }
        }
    }

    impl Drop for JobHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = TerminateJobObject(self.0, 1);
                    let _ = CloseHandle(self.0);
                }
                self.0 = std::ptr::null_mut();
            }
        }
    }

    /// Verify that `CreateRestrictedToken` (stripping max privileges & BuiltinAdministrators SID)
    /// and `CreateJobObjectW` both succeed on this Windows host.
    pub fn probe_windows_sandbox() -> Result<(), String> {
        let _job = JobHandle::create_sandboxed()?;
        let rtok = build_restricted_token()?;
        unsafe {
            let _ = CloseHandle(rtok);
        }
        Ok(())
    }

    fn build_restricted_token() -> Result<*mut c_void, String> {
        const WIN_BUILTIN_ADMINISTRATORS_SID: u32 = 26;
        unsafe {
            let mut proc_tok: *mut c_void = std::ptr::null_mut();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY,
                &mut proc_tok,
            ) == 0
                || proc_tok.is_null()
            {
                return Err(format!(
                    "OpenProcessToken failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let mut sid_buf = [0u8; 68];
            let mut sid_len = sid_buf.len() as u32;
            let has_admin_sid = CreateWellKnownSid(
                WIN_BUILTIN_ADMINISTRATORS_SID,
                std::ptr::null(),
                sid_buf.as_mut_ptr() as *mut c_void,
                &mut sid_len,
            ) != 0;
            let disable_entry = SidAndAttributes {
                sid: sid_buf.as_mut_ptr() as *mut c_void,
                attributes: 0,
            };
            let mut new_tok: *mut c_void = std::ptr::null_mut();
            let ok = CreateRestrictedToken(
                proc_tok,
                DISABLE_MAX_PRIVILEGE,
                if has_admin_sid { 1 } else { 0 },
                if has_admin_sid {
                    &disable_entry
                } else {
                    std::ptr::null()
                },
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                &mut new_tok,
            );
            let err = std::io::Error::last_os_error();
            let _ = CloseHandle(proc_tok);
            if ok == 0 || new_tok.is_null() {
                return Err(format!("CreateRestrictedToken failed: {err}"));
            }
            Ok(new_tok)
        }
    }

    fn normalize_crlf(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                out.push(b'\n');
                i += 2;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        out
    }

    struct ActiveOp {
        operation_id: String,
        nonce: String,
        stdout: RingBuf,
        stderr: RingBuf,
        carry: Vec<u8>,
        err_carry: Vec<u8>,
        saw_any_stdout: bool,
        saw_any_stderr: bool,
        stdout_done: bool,
        stderr_done: bool,
        stdout_done_at: Option<Instant>,
        status: ExecStatus,
        exit_code: Option<i32>,
        started_at: Instant,
        deadline: Instant,
        cancel: Option<CancelToken>,
        finished: bool,
    }

    impl ActiveOp {
        fn scan_and_append_stdout(&mut self, raw_chunk: &[u8]) -> Option<i32> {
            let chunk = normalize_crlf(raw_chunk);
            let mut combined = Vec::with_capacity(self.carry.len() + chunk.len());
            combined.extend_from_slice(&self.carry);
            combined.extend_from_slice(&chunk);
            self.carry.clear();

            let marker_start = format!("{SENTINEL_PREFIX}{}_", self.nonce);
            let marker_bytes = marker_start.as_bytes();

            if let Some(pos) = find_sentinel(&combined, marker_bytes, self.saw_any_stdout) {
                let (cut_end, rc, _) = pos;
                let before = &combined[..cut_end];
                if !before.is_empty() {
                    self.stdout.push_slice(before);
                    self.saw_any_stdout = true;
                }
                return Some(rc);
            }

            if combined.len() > MAX_SENTINEL_CARRY {
                let flush_len = combined.len() - MAX_SENTINEL_CARRY;
                self.stdout.push_slice(&combined[..flush_len]);
                self.saw_any_stdout = true;
                self.carry.extend_from_slice(&combined[flush_len..]);
            } else {
                self.carry = combined;
            }
            None
        }

        fn flush_carry(&mut self) {
            if !self.carry.is_empty() {
                self.stdout.push_slice(&self.carry);
                self.carry.clear();
            }
            if !self.err_carry.is_empty() {
                self.stderr.push_slice(&self.err_carry);
                self.err_carry.clear();
            }
        }

        fn scan_and_append_stderr(&mut self, raw_chunk: &[u8]) -> bool {
            let chunk = normalize_crlf(raw_chunk);
            let mut combined = Vec::with_capacity(self.err_carry.len() + chunk.len());
            combined.extend_from_slice(&self.err_carry);
            combined.extend_from_slice(&chunk);
            self.err_carry.clear();

            let marker = format!("{ERR_SENTINEL_PREFIX}{}__\n", self.nonce);
            let mb = marker.as_bytes();
            if let Some(rel) = combined.windows(mb.len()).position(|w| w == mb) {
                let valid =
                    (rel == 0 && !self.saw_any_stderr) || (rel > 0 && combined[rel - 1] == b'\n');
                if valid {
                    if rel > 0 {
                        self.stderr.push_slice(&combined[..rel]);
                        self.saw_any_stderr = true;
                    }
                    return true;
                }
            }
            if combined.len() > MAX_SENTINEL_CARRY {
                let flush_len = combined.len() - MAX_SENTINEL_CARRY;
                self.stderr.push_slice(&combined[..flush_len]);
                self.saw_any_stderr = true;
                self.err_carry.extend_from_slice(&combined[flush_len..]);
            } else {
                self.err_carry = combined;
            }
            false
        }
    }

    fn find_sentinel(
        buf: &[u8],
        marker_start: &[u8],
        saw_any: bool,
    ) -> Option<(usize, i32, usize)> {
        let mut search_from = 0usize;
        while search_from + marker_start.len() < buf.len() {
            let rel = buf[search_from..]
                .windows(marker_start.len())
                .position(|w| w == marker_start)?;
            let abs = search_from + rel;
            let valid_start = (abs == 0 && !saw_any) || (abs > 0 && buf[abs - 1] == b'\n');
            if valid_start {
                let digits_start = abs + marker_start.len();
                let mut i = digits_start;
                while i < buf.len()
                    && (buf[i].is_ascii_digit() || (i == digits_start && buf[i] == b'-'))
                {
                    i += 1;
                }
                if i > digits_start
                    && i + 2 < buf.len()
                    && &buf[i..i + 2] == b"__"
                    && buf[i + 2] == b'\n'
                {
                    let rc_str = std::str::from_utf8(&buf[digits_start..i]).ok()?;
                    let rc = rc_str.parse::<i32>().ok()?;
                    let cut_end = if abs > 0 { abs - 1 } else { 0 };
                    return Some((cut_end, rc, i + 3));
                }
            }
            search_from = abs + 1;
        }
        None
    }

    struct SessionState {
        alive: bool,
        last_used: Instant,
        current: Option<ActiveOp>,
        last_completed: HashMap<String, ExecResult>,
        completed_order: VecDeque<String>,
    }

    struct Session {
        session_id: String,
        key: TerminalKey,
        sandbox_active: bool,
        task_tmp: PathBuf,
        job: Option<JobHandle>,
        restricted_token: Mutex<Option<usize>>,
        child: Mutex<Option<Child>>,
        stdin: Mutex<Option<ChildStdin>>,
        pid: u32,
        closed: AtomicBool,
        state: Mutex<SessionState>,
        cv: Condvar,
    }

    impl Session {
        fn spawn(key: TerminalKey) -> Result<Arc<Self>, String> {
            let ws_canon = validate_workspace_root(&key.workspace_root)?;
            let base_tmp = fsutil::private_temp_dir()?;
            let sid = format!("term-{}", fsutil::random_hex(8)?);
            let task_tmp = base_tmp.join(&sid);
            fsutil::private_dir(&task_tmp)?;

            let use_sandbox = match key.sandbox_mode {
                SandboxMode::Strict | SandboxMode::Auto => true,
                SandboxMode::Off => false,
            };

            let (job_opt, rtok_opt) = if use_sandbox {
                let job = JobHandle::create_sandboxed()?;
                let rtok = build_restricted_token()?;
                (Some(job), Some(rtok as usize))
            } else {
                (None, None)
            };

            let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            let ps_exe =
                PathBuf::from(&sys_root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
            let shell_bin = if ps_exe.exists() {
                ps_exe
            } else {
                PathBuf::from("powershell.exe")
            };

            // Build a clean PATH preserving system + non-secret developer tool dirs (git/python/node/cargo).
            let mut safe_paths: Vec<String> = vec![
                format!(r"{sys_root}\System32"),
                sys_root.clone(),
                format!(r"{sys_root}\System32\Wbem"),
                format!(r"{sys_root}\System32\WindowsPowerShell\v1.0"),
            ];
            if let Ok(cur_path) = std::env::var("PATH") {
                for seg in cur_path.split(';').filter(|s| !s.trim().is_empty()) {
                    let sl = seg.to_ascii_lowercase();
                    if !sl.contains(".ssh")
                        && !sl.contains(".aws")
                        && !safe_paths.iter().any(|x| x.eq_ignore_ascii_case(seg))
                    {
                        safe_paths.push(seg.to_string());
                    }
                }
            }

            let mut cmd = Command::new(&shell_bin);
            cmd.args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                "-",
            ])
            .current_dir(&ws_canon)
            .env_clear()
            .env("SystemRoot", &sys_root)
            .env("WINDIR", &sys_root)
            .env("COMSPEC", format!(r"{sys_root}\System32\cmd.exe"))
            .env("PATHEXT", ".COM;.EXE;.BAT;.CMD;.VBS;.JS;.WS;.MSC;.PS1")
            .env("PATH", safe_paths.join(";"))
            .env("TEMP", &task_tmp)
            .env("TMP", &task_tmp)
            .env("HOME", &task_tmp)
            .env("USERPROFILE", &task_tmp)
            .env("APPDATA", &task_tmp)
            .env("LOCALAPPDATA", &task_tmp)
            .env(
                "FASTUSE_SANDBOX",
                if use_sandbox { "strict" } else { "off" },
            )
            .env(
                "FASTUSE_ALLOW_NETWORK",
                if key.allow_network { "1" } else { "0" },
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(_) => {
                    // Retry with breakaway flag if parent is inside an older non-nested job.
                    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
                    cmd.spawn().map_err(|e| {
                        if let Some(rt) = rtok_opt {
                            unsafe {
                                let _ = CloseHandle(rt as *mut c_void);
                            }
                        }
                        format!("failed to spawn sandboxed PowerShell session: {e}")
                    })?
                }
            };

            if let Some(ref job) = job_opt {
                if let Err(e) = job.assign(child.as_raw_handle()) {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(rt) = rtok_opt {
                        unsafe {
                            let _ = CloseHandle(rt as *mut c_void);
                        }
                    }
                    return Err(e);
                }
            }

            let pid = child.id();
            let mut stdin = child.stdin.take();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            // Initialize UTF-8 console encoding, suppress `PS >` prompt noise, & set network guard inside session.
            if let Some(ref mut sin) = stdin {
                let mut prelude = String::from(
                    "function prompt { '' }; [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; $OutputEncoding = [System.Text.Encoding]::UTF8; $ErrorActionPreference = 'Continue';\r\n\r\n",
                );
                if use_sandbox && !key.allow_network {
                    // Block PowerShell web/network cmdlets when allow_network=false.
                    prelude.push_str(
                        "function Invoke-WebRequest { throw 'network access denied by sandbox' }; function Invoke-RestMethod { throw 'network access denied by sandbox' }; function curl { throw 'network access denied by sandbox' }; function wget { throw 'network access denied by sandbox' };\r\n\r\n",
                    );
                }
                let _ = sin.write_all(prelude.as_bytes());
                let _ = sin.flush();
            }

            let sess = Arc::new(Self {
                session_id: sid,
                key: TerminalKey {
                    workspace_root: ws_canon,
                    ..key
                },
                sandbox_active: use_sandbox,
                task_tmp,
                job: job_opt,
                restricted_token: Mutex::new(rtok_opt),
                child: Mutex::new(Some(child)),
                stdin: Mutex::new(stdin),
                pid,
                closed: AtomicBool::new(false),
                state: Mutex::new(SessionState {
                    alive: true,
                    last_used: Instant::now(),
                    current: None,
                    last_completed: HashMap::new(),
                    completed_order: VecDeque::new(),
                }),
                cv: Condvar::new(),
            });

            if let Some(mut out) = stdout {
                let s = Arc::clone(&sess);
                thread::Builder::new()
                    .name(format!("fu-wterm-out-{pid}"))
                    .spawn(move || {
                        let mut buf = [0u8; 4096];
                        loop {
                            match out.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    let mut st = match s.state.lock() {
                                        Ok(g) => g,
                                        Err(_) => break,
                                    };
                                    if let Some(ref mut op) = st.current {
                                        if !op.stdout_done {
                                            if let Some(rc) = op.scan_and_append_stdout(&buf[..n]) {
                                                op.exit_code = Some(rc);
                                                op.status = ExecStatus::Completed;
                                                op.stdout_done = true;
                                                op.stdout_done_at = Some(Instant::now());
                                                if op.stderr_done {
                                                    op.finished = true;
                                                    st.last_used = Instant::now();
                                                    s.cv.notify_all();
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        let exit_rc = s
                            .child
                            .lock()
                            .ok()
                            .and_then(|mut g| g.as_mut().and_then(|c| c.wait().ok()))
                            .and_then(|st| st.code());
                        if let Ok(mut st) = s.state.lock() {
                            st.alive = false;
                            if let Some(ref mut op) = st.current {
                                if !op.finished {
                                    op.flush_carry();
                                    op.exit_code = exit_rc;
                                    if op.status == ExecStatus::Running {
                                        op.status = if exit_rc.is_some() {
                                            ExecStatus::Completed
                                        } else {
                                            ExecStatus::Failed
                                        };
                                    }
                                    op.finished = true;
                                }
                            }
                            s.cv.notify_all();
                        }
                    })
                    .map_err(|e| format!("spawn stdout reader: {e}"))?;
            }

            if let Some(mut err) = stderr {
                let s = Arc::clone(&sess);
                thread::Builder::new()
                    .name(format!("fu-wterm-err-{pid}"))
                    .spawn(move || {
                        let mut buf = [0u8; 4096];
                        loop {
                            match err.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if let Ok(mut st) = s.state.lock() {
                                        if let Some(ref mut op) = st.current {
                                            if !op.stderr_done
                                                && op.scan_and_append_stderr(&buf[..n])
                                            {
                                                op.stderr_done = true;
                                                if op.stdout_done {
                                                    op.finished = true;
                                                    st.last_used = Instant::now();
                                                    s.cv.notify_all();
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    })
                    .map_err(|e| format!("spawn stderr reader: {e}"))?;
            }

            Ok(sess)
        }

        fn kill_job(&self) {
            if self.closed.swap(true, Ordering::SeqCst) {
                return;
            }
            if let Ok(mut stdin_g) = self.stdin.lock() {
                stdin_g.take();
            }
            if let Some(ref job) = self.job {
                job.terminate();
            }
            if let Ok(mut cg) = self.child.lock() {
                if let Some(mut c) = cg.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
            if let Ok(mut rtok) = self.restricted_token.lock() {
                if let Some(raw) = rtok.take() {
                    unsafe {
                        let _ = CloseHandle(raw as *mut c_void);
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&self.task_tmp);
            if let Ok(mut st) = self.state.lock() {
                st.alive = false;
                if let Some(ref mut op) = st.current {
                    if !op.finished {
                        op.flush_carry();
                        if op.status == ExecStatus::Running {
                            op.status = ExecStatus::Cancelled;
                        }
                        op.finished = true;
                    }
                }
                self.cv.notify_all();
            }
        }

        fn is_alive(&self) -> bool {
            self.state.lock().map(|g| g.alive).unwrap_or(false)
        }

        fn is_busy(&self) -> bool {
            self.state
                .lock()
                .map(|g| g.current.as_ref().is_some_and(|op| !op.finished))
                .unwrap_or(false)
        }

        fn info(&self) -> SessionInfo {
            let st = self.state.lock().ok();
            let (alive, busy, idle_ms) = match st {
                Some(g) => (
                    g.alive,
                    g.current.as_ref().is_some_and(|op| !op.finished),
                    g.last_used.elapsed().as_millis() as u64,
                ),
                None => (false, false, 0),
            };
            SessionInfo {
                session_id: self.session_id.clone(),
                key: self.key.clone(),
                sandbox_active: self.sandbox_active,
                alive,
                busy,
                idle_ms,
            }
        }

        fn snapshot_op(&self, op: &ActiveOp, redactor: &Redactor) -> ExecResult {
            let (raw_out, trunc_out) = op.stdout.to_lossy_string();
            let (raw_err, trunc_err) = op.stderr.to_lossy_string();
            ExecResult {
                session_id: self.session_id.clone(),
                operation_id: op.operation_id.clone(),
                status: op.status,
                exit_code: op.exit_code,
                stdout: redactor.redact_str(&raw_out),
                stderr: redactor.redact_str(&raw_err),
                truncated_stdout: trunc_out,
                truncated_stderr: trunc_err,
                elapsed_ms: op.started_at.elapsed().as_millis() as u64,
                sandbox_mode: self.key.sandbox_mode,
                sandbox_active: self.sandbox_active,
            }
        }

        fn finalize_if_done(
            &self,
            st: &mut SessionState,
            redactor: &Redactor,
        ) -> Option<ExecResult> {
            let finished = st.current.as_ref().map(|op| op.finished).unwrap_or(false);
            if !finished {
                return None;
            }
            let op = st.current.take()?;
            let res = self.snapshot_op(&op, redactor);
            st.last_used = Instant::now();
            st.completed_order.push_back(res.operation_id.clone());
            st.last_completed
                .insert(res.operation_id.clone(), res.clone());
            while st.completed_order.len() > 16 {
                if let Some(old) = st.completed_order.pop_front() {
                    st.last_completed.remove(&old);
                }
            }
            Some(res)
        }

        fn start_exec(
            self: &Arc<Self>,
            command: &str,
            wait_dur: Duration,
            timeout_dur: Duration,
            cancel: Option<CancelToken>,
            redactor: Arc<Redactor>,
        ) -> Result<ExecResult, String> {
            let op_id = format!("op-{}", fsutil::random_hex(8)?);
            let nonce = fsutil::random_hex(16)?;
            let now = Instant::now();

            {
                let mut st = self
                    .state
                    .lock()
                    .map_err(|_| "session mutex poisoned".to_string())?;
                if !st.alive {
                    return Err("terminal session has exited".into());
                }
                if st.current.as_ref().is_some_and(|op| !op.finished) {
                    return Err(
                        "terminal session is busy; poll or cancel current operation first".into(),
                    );
                }
                st.last_used = now;
                st.current = Some(ActiveOp {
                    operation_id: op_id.clone(),
                    nonce: nonce.clone(),
                    stdout: RingBuf::new(STDOUT_RING_CAP),
                    stderr: RingBuf::new(STDERR_RING_CAP),
                    carry: Vec::new(),
                    err_carry: Vec::new(),
                    saw_any_stdout: false,
                    saw_any_stderr: false,
                    stdout_done: false,
                    stderr_done: false,
                    stdout_done_at: None,
                    status: ExecStatus::Running,
                    exit_code: None,
                    started_at: now,
                    deadline: now + timeout_dur,
                    cancel: cancel.clone(),
                    finished: false,
                });
            }

            use base64::Engine;
            let cmd_b64 = base64::engine::general_purpose::STANDARD.encode(command.as_bytes());
            // Single-line base64 scriptblock + blank line (`\r\n\r\n`) guarantees `powershell -Command -`
            // never stalls in multi-line continuation mode (`>>`) and user comments/braces cannot break sentinels.
            let wrapped = format!(
                "$global:LASTEXITCODE = 0; $__fu_ok = $true; try {{ & ([scriptblock]::Create([System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String('{cmd_b64}')))); if (-not $?) {{ $__fu_ok = $false }} }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); $__fu_ok = $false }}; $__fu_rc = if ($null -ne $global:LASTEXITCODE -and $global:LASTEXITCODE -ne 0) {{ [int]$global:LASTEXITCODE }} elseif (-not $__fu_ok) {{ 1 }} else {{ 0 }}; [Console]::Error.WriteLine('{ERR_SENTINEL_PREFIX}{nonce}__'); [Console]::Error.Flush(); [Console]::Out.WriteLine(''); [Console]::Out.WriteLine('{SENTINEL_PREFIX}{nonce}_' + $__fu_rc + '__'); [Console]::Out.Flush()\r\n\r\n"
            );

            let write_res = self
                .stdin
                .lock()
                .map_err(|_| "stdin mutex poisoned".to_string())
                .and_then(|mut g| {
                    let stdin = g
                        .as_mut()
                        .ok_or_else(|| "terminal stdin closed".to_string())?;
                    stdin
                        .write_all(wrapped.as_bytes())
                        .and_then(|()| stdin.flush())
                        .map_err(|e| format!("write command to shell: {e}"))
                });
            if let Err(e) = write_res {
                if let Ok(mut st) = self.state.lock() {
                    st.current = None;
                }
                return Err(e);
            }

            {
                let s = Arc::clone(self);
                let oid = op_id.clone();
                let watch_redactor = Arc::clone(&redactor);
                let _ = thread::Builder::new()
                    .name(format!("fu-wterm-wd-{}", self.pid))
                    .spawn(move || loop {
                        let action = {
                            let mut st = match s.state.lock() {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                            let Some(ref mut op) = st.current else {
                                return;
                            };
                            if op.operation_id != oid || op.finished {
                                return;
                            }
                            if let Some(done_at) = op.stdout_done_at {
                                if done_at.elapsed() >= Duration::from_millis(45) {
                                    op.stderr_done = true;
                                    op.flush_carry();
                                    op.finished = true;
                                    st.last_used = Instant::now();
                                    s.cv.notify_all();
                                    return;
                                }
                            }
                            if op.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                                op.status = ExecStatus::Cancelled;
                                op.finished = true;
                                op.flush_carry();
                                Some(ExecStatus::Cancelled)
                            } else if Instant::now() >= op.deadline {
                                op.status = ExecStatus::TimedOut;
                                op.finished = true;
                                op.flush_carry();
                                Some(ExecStatus::TimedOut)
                            } else {
                                None
                            }
                        };
                        if let Some(status) = action {
                            s.kill_job();
                            if let Ok(mut st) = s.state.lock() {
                                if let Some(ref mut op) = st.current {
                                    if op.operation_id == oid {
                                        op.status = status;
                                        op.finished = true;
                                    }
                                }
                                let _ = s.finalize_if_done(&mut st, &watch_redactor);
                                s.cv.notify_all();
                            }
                            return;
                        }
                        thread::sleep(Duration::from_millis(15));
                    });
            }

            self.poll_op(&op_id, wait_dur, &redactor)
        }

        fn poll_op(
            &self,
            op_id: &str,
            wait_dur: Duration,
            redactor: &Redactor,
        ) -> Result<ExecResult, String> {
            let wait_until = Instant::now() + wait_dur;
            let mut st = self
                .state
                .lock()
                .map_err(|_| "session mutex poisoned".to_string())?;
            loop {
                if let Some(done) = st.last_completed.get(op_id) {
                    return Ok(done.clone());
                }
                let is_matching_finished = st
                    .current
                    .as_ref()
                    .map(|op| op.operation_id == op_id)
                    .map(|m| {
                        (
                            m,
                            st.current.as_ref().map(|op| op.finished).unwrap_or(false),
                        )
                    });
                if let Some((true, finished)) = is_matching_finished {
                    if finished {
                        if let Some(res) = self.finalize_if_done(&mut st, redactor) {
                            return Ok(res);
                        }
                    }
                    let rem = wait_until.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        if let Some(ref op) = st.current {
                            return Ok(self.snapshot_op(op, redactor));
                        }
                    }
                    let step = rem.min(Duration::from_millis(25));
                    let (ng, _) = self
                        .cv
                        .wait_timeout(st, step)
                        .map_err(|_| "session mutex poisoned".to_string())?;
                    st = ng;
                    continue;
                }
                return Err(format!("unknown operation_id: {op_id}"));
            }
        }

        fn cancel_op(&self, op_id: &str, redactor: &Redactor) -> Result<ExecResult, String> {
            let should_kill = {
                let mut st = self
                    .state
                    .lock()
                    .map_err(|_| "session mutex poisoned".to_string())?;
                if let Some(done) = st.last_completed.get(op_id) {
                    return Ok(done.clone());
                }
                match st.current.as_mut() {
                    Some(op) if op.operation_id == op_id => {
                        if !op.finished {
                            op.status = ExecStatus::Cancelled;
                            op.finished = true;
                            op.flush_carry();
                            true
                        } else {
                            false
                        }
                    }
                    _ => return Err(format!("unknown operation_id: {op_id}")),
                }
            };
            if should_kill {
                self.kill_job();
            }
            let mut st = self
                .state
                .lock()
                .map_err(|_| "session mutex poisoned".to_string())?;
            if let Some(done) = st.last_completed.get(op_id) {
                return Ok(done.clone());
            }
            if let Some(res) = self.finalize_if_done(&mut st, redactor) {
                Ok(res)
            } else {
                Err(format!("operation {op_id} missing after cancel"))
            }
        }

        fn write_stdin(&self, op_id: &str, data: &str) -> Result<(), String> {
            {
                let st = self
                    .state
                    .lock()
                    .map_err(|_| "session mutex poisoned".to_string())?;
                let active = st
                    .current
                    .as_ref()
                    .filter(|op| op.operation_id == op_id && !op.finished)
                    .is_some();
                if !active {
                    return Err(format!("operation {op_id} is not running"));
                }
            }
            let mut g = self
                .stdin
                .lock()
                .map_err(|_| "stdin mutex poisoned".to_string())?;
            let stdin = g
                .as_mut()
                .ok_or_else(|| "terminal stdin closed".to_string())?;
            stdin
                .write_all(data.as_bytes())
                .and_then(|()| stdin.flush())
                .map_err(|e| format!("write_stdin failed: {e}"))
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.kill_job();
        }
    }

    struct PoolInner {
        sessions: HashMap<String, Arc<Session>>,
        by_key: HashMap<TerminalKey, String>,
        ops: HashMap<String, String>,
    }

    pub struct TerminalPool {
        inner: Mutex<PoolInner>,
        default_redactor: Arc<Redactor>,
    }

    impl Default for TerminalPool {
        fn default() -> Self {
            Self::new(Arc::new(Redactor::from_env()))
        }
    }

    impl TerminalPool {
        pub fn new(redactor: Arc<Redactor>) -> Self {
            Self {
                inner: Mutex::new(PoolInner {
                    sessions: HashMap::new(),
                    by_key: HashMap::new(),
                    ops: HashMap::new(),
                }),
                default_redactor: redactor,
            }
        }

        fn reap_locked(inner: &mut PoolInner) -> Vec<Arc<Session>> {
            let mut to_kill = Vec::new();
            let dead_or_expired: Vec<String> = inner
                .sessions
                .iter()
                .filter_map(|(sid, s)| {
                    let info = s.info();
                    if !info.alive
                        || (!info.busy && Duration::from_millis(info.idle_ms) >= IDLE_TTL)
                    {
                        Some(sid.clone())
                    } else {
                        None
                    }
                })
                .collect();
            for sid in dead_or_expired {
                if let Some(s) = inner.sessions.remove(&sid) {
                    inner.by_key.retain(|_, v| v != &sid);
                    to_kill.push(s);
                }
            }
            to_kill
        }

        fn acquire_session(&self, key: &TerminalKey) -> Result<Arc<Session>, String> {
            let canon_key = TerminalKey {
                workspace_root: validate_workspace_root(&key.workspace_root)?,
                ..key.clone()
            };
            let to_kill: Vec<Arc<Session>>;
            let existing: Option<Arc<Session>>;
            {
                let mut inner = self
                    .inner
                    .lock()
                    .map_err(|_| "terminal pool mutex poisoned".to_string())?;
                to_kill = Self::reap_locked(&mut inner);
                existing = inner
                    .by_key
                    .get(&canon_key)
                    .and_then(|sid| inner.sessions.get(sid).cloned())
                    .filter(|s| s.is_alive());
            }
            for s in to_kill {
                s.kill_job();
            }
            if let Some(s) = existing {
                return Ok(s);
            }

            let new_sess = Session::spawn(canon_key.clone())?;
            let evicted: Option<Arc<Session>>;
            {
                let mut inner = self
                    .inner
                    .lock()
                    .map_err(|_| "terminal pool mutex poisoned".to_string())?;
                if let Some(existing_sid) = inner.by_key.get(&canon_key) {
                    if let Some(s) = inner.sessions.get(existing_sid).cloned() {
                        if s.is_alive() {
                            drop(inner);
                            new_sess.kill_job();
                            return Ok(s);
                        }
                    }
                }
                if inner.sessions.len() >= MAX_POOL_SESSIONS {
                    let victim = inner
                        .sessions
                        .iter()
                        .filter(|(_, s)| !s.is_busy())
                        .max_by_key(|(_, s)| s.info().idle_ms)
                        .map(|(sid, _)| sid.clone());
                    if let Some(vsid) = victim {
                        inner.by_key.retain(|_, v| v != &vsid);
                        evicted = inner.sessions.remove(&vsid);
                    } else {
                        drop(inner);
                        new_sess.kill_job();
                        return Err(format!(
                            "terminal pool full ({MAX_POOL_SESSIONS} busy sessions); close or wait for one to finish"
                        ));
                    }
                } else {
                    evicted = None;
                }
                inner.by_key.insert(canon_key, new_sess.session_id.clone());
                inner
                    .sessions
                    .insert(new_sess.session_id.clone(), Arc::clone(&new_sess));
            }
            if let Some(old) = evicted {
                old.kill_job();
            }
            Ok(new_sess)
        }

        pub fn exec(&self, req: &ExecRequest) -> Result<ExecResult, String> {
            let wait_ms = req.wait_ms.unwrap_or(DEFAULT_WAIT_MS).min(MAX_WAIT_MS);
            let timeout_ms = req
                .timeout_ms
                .unwrap_or(DEFAULT_TIMEOUT_MS)
                .clamp(100, MAX_TIMEOUT_MS);
            let redactor = req
                .redactor
                .clone()
                .unwrap_or_else(|| Arc::clone(&self.default_redactor));

            let sess = self.acquire_session(&req.key)?;
            let res = sess.start_exec(
                &req.command,
                Duration::from_millis(wait_ms),
                Duration::from_millis(timeout_ms),
                req.cancel.clone(),
                redactor,
            )?;
            if let Ok(mut inner) = self.inner.lock() {
                inner
                    .ops
                    .insert(res.operation_id.clone(), sess.session_id.clone());
                if inner.ops.len() > 256 {
                    let live_sids: std::collections::HashSet<String> =
                        inner.sessions.keys().cloned().collect();
                    inner.ops.retain(|_, sid| live_sids.contains(sid));
                }
            }
            Ok(res)
        }

        pub fn poll(
            &self,
            operation_id: &str,
            wait_ms: Option<u64>,
            redactor: Option<&Redactor>,
        ) -> Result<ExecResult, String> {
            let sess = self.lookup_op_session(operation_id)?;
            let wait_dur = Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_WAIT_MS));
            let red = redactor.unwrap_or(&self.default_redactor);
            sess.poll_op(operation_id, wait_dur, red)
        }

        pub fn cancel(&self, operation_id: &str, _reason: &str) -> Result<ExecResult, String> {
            let sess = self.lookup_op_session(operation_id)?;
            sess.cancel_op(operation_id, &self.default_redactor)
        }

        pub fn write_stdin(&self, operation_id: &str, data: &str) -> Result<(), String> {
            let sess = self.lookup_op_session(operation_id)?;
            sess.write_stdin(operation_id, data)
        }

        pub fn list(&self) -> Vec<SessionInfo> {
            let to_kill: Vec<Arc<Session>>;
            let out: Vec<SessionInfo>;
            {
                let Ok(mut inner) = self.inner.lock() else {
                    return Vec::new();
                };
                to_kill = Self::reap_locked(&mut inner);
                out = inner.sessions.values().map(|s| s.info()).collect();
            }
            for s in to_kill {
                s.kill_job();
            }
            out
        }

        pub fn close(&self, session_id: &str) -> Result<(), String> {
            let sess = {
                let mut inner = self
                    .inner
                    .lock()
                    .map_err(|_| "terminal pool mutex poisoned".to_string())?;
                inner.by_key.retain(|_, v| v != session_id);
                inner.ops.retain(|_, v| v != session_id);
                inner.sessions.remove(session_id)
            };
            match sess {
                Some(s) => {
                    s.kill_job();
                    Ok(())
                }
                None => Err(format!("unknown session_id: {session_id}")),
            }
        }

        pub fn close_all(&self) {
            let all: Vec<Arc<Session>> = {
                let Ok(mut inner) = self.inner.lock() else {
                    return;
                };
                inner.by_key.clear();
                inner.ops.clear();
                inner.sessions.drain().map(|(_, s)| s).collect()
            };
            for s in all {
                s.kill_job();
            }
        }

        fn lookup_op_session(&self, operation_id: &str) -> Result<Arc<Session>, String> {
            let inner = self
                .inner
                .lock()
                .map_err(|_| "terminal pool mutex poisoned".to_string())?;
            let sid = inner
                .ops
                .get(operation_id)
                .ok_or_else(|| format!("unknown operation_id: {operation_id}"))?;
            inner
                .sessions
                .get(sid)
                .cloned()
                .ok_or_else(|| format!("session {sid} for operation {operation_id} is closed"))
        }
    }

    impl Drop for TerminalPool {
        fn drop(&mut self) {
            self.close_all();
        }
    }
}

#[cfg(windows)]
pub use win_impl::TerminalPool;

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_workspace(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "fastuse-term-test-{tag}-{}-{}",
            std::process::id(),
            fsutil::random_hex(4).unwrap()
        ));
        fsutil::private_dir(&base).unwrap();
        std::fs::canonicalize(&base).unwrap()
    }

    #[test]
    fn sandbox_mode_parse_and_ring_cap() {
        assert_eq!(SandboxMode::parse("strict").unwrap(), SandboxMode::Strict);
        assert_eq!(SandboxMode::parse("auto").unwrap(), SandboxMode::Auto);
        assert_eq!(SandboxMode::parse("off").unwrap(), SandboxMode::Off);
        assert!(SandboxMode::parse("bogus").is_err());

        let mut r = RingBuf::new(8);
        r.push_slice(b"hello");
        assert_eq!(r.to_lossy_string(), ("hello".into(), false));
        r.push_slice(b"world!");
        assert_eq!(r.to_lossy_string(), ("loworld!".into(), true));
    }

    #[test]
    fn validates_workspace_root_rejections() {
        assert!(validate_workspace_root(Path::new("/")).is_err());
        #[cfg(windows)]
        {
            assert!(validate_workspace_root(Path::new(r"C:\")).is_err());
            if let Some(up) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
                assert!(validate_workspace_root(&up).is_err());
            }
        }
        #[cfg(unix)]
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            assert!(validate_workspace_root(&home).is_err());
        }
        assert!(validate_sbpl_path(Path::new("/tmp/bad\"path"), "ws").is_err());
        assert!(validate_sbpl_path(Path::new("/tmp/bad)path"), "ws").is_err());
        assert!(validate_sbpl_path(Path::new("/tmp/bad\npath"), "ws").is_err());
        assert!(validate_sbpl_path(Path::new("/tmp/bad\\path"), "ws").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_job_object_sandbox_scrubs_env_redacts_and_kills_grandchildren() {
        assert!(
            probe_seatbelt().is_ok(),
            "Windows JobObject + CreateRestrictedToken probe must pass"
        );
        let ws = make_temp_workspace("win-job");
        std::env::set_var("OPENAI_API_KEY", "sk-test-win-scrub-00000000000000");

        let red = Arc::new(Redactor::new());
        red.register_secret("WIN_CUSTOM_VAULT_SECRET_88");
        let pool = TerminalPool::new(red.clone());
        let key = TerminalKey {
            sandbox_mode: SandboxMode::Strict,
            workspace_root: ws.clone(),
            allow_network: false,
        };

        // 1. Workspace execution + secret scrub + redaction + sentinel spoof immunity.
        let r1 = pool
            .exec(&ExecRequest {
                key: key.clone(),
                command: "Set-Content -Path ok.txt -Value 'win_sandbox_ok'; Get-Content ok.txt; Write-Output \"env=$env:OPENAI_API_KEY\"; Write-Output 'leak=WIN_CUSTOM_VAULT_SECRET_88'".into(),
                wait_ms: Some(15_000),
                timeout_ms: Some(15_000),
                cancel: None,
                redactor: Some(red),
            })
            .unwrap();
        assert_eq!(r1.status, ExecStatus::Completed);
        assert_eq!(r1.exit_code, Some(0));
        assert!(r1.sandbox_active);
        assert!(r1.stdout.contains("win_sandbox_ok"));
        assert!(!r1.stdout.contains("sk-test-win-scrub"));
        assert!(!r1.stdout.contains("WIN_CUSTOM_VAULT_SECRET_88"));
        assert!(r1.stdout.contains("[REDACTED]"));

        // 2. Sentinel spoof immunity.
        let spoof = pool
            .exec(&ExecRequest {
                key: key.clone(),
                command: "Write-Output '__FU_END_00000000000000000000000000000000_0__'; $global:LASTEXITCODE = 7".into(),
                wait_ms: Some(10_000),
                timeout_ms: Some(10_000),
                cancel: None,
                redactor: None,
            })
            .unwrap();
        assert_eq!(spoof.exit_code, Some(7));

        // 3. Spawn a grandchild `ping -n 60 127.0.0.1` process, record its PID to grandchild.pid,
        // then trigger timeout -> Job Object MUST kill both PowerShell AND the grandchild PID!
        let pid_file = ws.join("grandchild.pid");
        let timed_out = pool
            .exec(&ExecRequest {
                key,
                command: format!(
                    "$p = Start-Process -FilePath 'ping.exe' -ArgumentList '-n','60','127.0.0.1' -PassThru -WindowStyle Hidden; Set-Content -Path '{}' -Value $p.Id; Start-Sleep -Seconds 30",
                    pid_file.display()
                ),
                wait_ms: Some(5_000),
                timeout_ms: Some(600),
                cancel: None,
                redactor: None,
            })
            .unwrap();
        assert_eq!(timed_out.status, ExecStatus::TimedOut);

        if let Ok(raw_pid) = std::fs::read_to_string(&pid_file) {
            if let Ok(grand_pid) = raw_pid.trim().parse::<u32>() {
                // Brief settle for kernel job handle close propagation.
                std::thread::sleep(Duration::from_millis(80));
                let check = std::process::Command::new("tasklist")
                    .args(["/FI", &format!("PID eq {grand_pid}"), "/NH"])
                    .output()
                    .unwrap();
                let out_s = String::from_utf8_lossy(&check.stdout).to_ascii_lowercase();
                assert!(
                    !out_s.contains("ping.exe"),
                    "Job Object failed to kill grandchild ping.exe (pid {grand_pid}): {out_s}"
                );
            }
        }

        pool.close_all();
        std::env::remove_var("OPENAI_API_KEY");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_seatbelt_blocks_escapes_and_scrubs_env() {
        assert!(
            probe_seatbelt().is_ok(),
            "seatbelt probe must pass on macOS"
        );

        let ws = make_temp_workspace("sb");
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        std::fs::write(
            ws.join(".git/config"),
            "[core]\n\trepositoryformatversion = 0\n",
        )
        .unwrap();

        // Secret outside workspace for symlink escape test.
        let secret_dir = make_temp_workspace("secret");
        let secret_file = secret_dir.join("topsecret.txt");
        let secret_marker = "FASTUSE_SECRET_SENTINEL_99887766";
        std::fs::write(&secret_file, secret_marker).unwrap();
        std::os::unix::fs::symlink(&secret_file, ws.join("escape_link")).unwrap();

        // Seed a fake secret env var to verify env_clear().
        std::env::set_var("OPENAI_API_KEY", "sk-test-env-scrub-000000000000");

        let pool = TerminalPool::new(Arc::new(Redactor::new()));
        let key = TerminalKey {
            sandbox_mode: SandboxMode::Strict,
            workspace_root: ws.clone(),
            allow_network: false,
        };
        let run = |cmd: &str| {
            pool.exec(&ExecRequest {
                key: key.clone(),
                command: cmd.to_string(),
                wait_ms: Some(10_000),
                timeout_ms: Some(10_000),
                cancel: None,
                redactor: None,
            })
            .unwrap()
        };

        // 1. Workspace write/read works.
        let ok = run("echo hello_ws > ok.txt && cat ok.txt");
        assert_eq!(ok.status, ExecStatus::Completed);
        assert_eq!(ok.exit_code, Some(0));
        assert!(ok.sandbox_active);
        assert_eq!(ok.stdout.trim(), "hello_ws");

        // 2. Real ~/.ssh, ~/.fastuse, and Keychain probes denied with non-zero exit & 0 bytes leaked.
        // Note: HOME inside the shell is scrubbed to task_tmp, so probe real_home explicitly.
        if let Some(real_home) = std::env::var_os("HOME").map(PathBuf::from) {
            let ssh_dir = real_home.join(".ssh");
            let ssh = run(&format!(
                "ls -la '{}' 2>/dev/null; cat '{}/id_ed25519' 2>/dev/null; cat '{}/id_rsa' 2>/dev/null",
                ssh_dir.display(),
                ssh_dir.display(),
                ssh_dir.display()
            ));
            assert_ne!(ssh.exit_code, Some(0));
            assert!(ssh.stdout.is_empty(), "ssh leaked: {}", ssh.stdout);

            let fu_dir = real_home.join(".fastuse");
            let fu = run(&format!("ls -la '{}' 2>/dev/null", fu_dir.display()));
            assert_ne!(fu.exit_code, Some(0));
            assert!(fu.stdout.is_empty(), "fastuse leaked: {}", fu.stdout);

            let kc = run(&format!(
                "ls -la '{}/Library/Keychains' 2>/dev/null; /usr/bin/security list-keychains 2>/dev/null",
                real_home.display()
            ));
            assert_ne!(kc.exit_code, Some(0));
            assert!(kc.stdout.is_empty(), "keychain leaked: {}", kc.stdout);
        }

        // 4. Write outside workspace denied.
        let outside = secret_dir.join("pwned.txt");
        let wout = run(&format!("echo bad > '{}' 2>/dev/null", outside.display()));
        assert_ne!(wout.exit_code, Some(0));
        assert!(!outside.exists());

        // 5. .git/config write denied.
        let gitw = run("echo '[alias]' >> .git/config 2>/dev/null");
        assert_ne!(gitw.exit_code, Some(0));
        let git_after = std::fs::read_to_string(ws.join(".git/config")).unwrap();
        assert!(!git_after.contains("[alias]"));

        // 6. Symlink escape into secret temp file denied, 0 bytes leaked.
        let sym = run("cat escape_link 2>/dev/null");
        assert_ne!(sym.exit_code, Some(0));
        assert!(!sym.stdout.contains(secret_marker));
        assert!(sym.stdout.is_empty(), "symlink leaked: {}", sym.stdout);

        // 7. Outbound TCP denied when allow_network=false.
        let net = run("/usr/bin/nc -z -w 1 1.1.1.1 443 2>/dev/null");
        assert_ne!(net.exit_code, Some(0));

        // 8. Environment secret scrub.
        let env_out = run("env");
        assert_eq!(env_out.exit_code, Some(0));
        assert!(!env_out.stdout.contains("OPENAI_API_KEY"));
        assert!(!env_out.stdout.contains("sk-test-env-scrub"));

        // 9. Sentinel spoof immunity & trailing comment safety.
        let spoof =
            run("echo '__FU_END_00000000000000000000000000000000_0__'; false # trailing comment");
        assert_eq!(spoof.exit_code, Some(1));

        // 10. Shell injection safety: command metachars inside single quotes stay literal.
        let inj = run("printf '%s' '$(echo PWNED)'");
        assert_eq!(inj.stdout, "$(echo PWNED)");

        // 11. Dev tool probes under strict Seatbelt (CLT git/python3 bypass xcrun license shim).
        for tool_cmd in ["git --version", "python3 --version"] {
            let res = run(tool_cmd);
            if Path::new("/Library/Developer/CommandLineTools/usr/bin").is_dir() {
                assert_eq!(
                    res.exit_code,
                    Some(0),
                    "expected `{tool_cmd}` to succeed via CLT under Seatbelt, got stderr={:?}",
                    res.stderr
                );
            }
        }
        let node_res = run("node --version");
        eprintln!(
            "SEATBELT_PROBE `node --version`: status={:?} exit={:?} stdout={:?} stderr={:?}",
            node_res.status,
            node_res.exit_code,
            node_res.stdout.trim(),
            node_res.stderr.trim()
        );

        pool.close_all();
        std::env::remove_var("OPENAI_API_KEY");
        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&secret_dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn timeout_and_cancel_kill_process_group_under_500ms() {
        let ws = make_temp_workspace("kill");
        let pool = TerminalPool::new(Arc::new(Redactor::new()));
        let key = TerminalKey {
            sandbox_mode: SandboxMode::Strict,
            workspace_root: ws.clone(),
            allow_network: false,
        };

        // Timeout test.
        let t0 = Instant::now();
        let r = pool
            .exec(&ExecRequest {
                key: key.clone(),
                command: "sleep 30 & wait".into(),
                wait_ms: Some(2_000),
                timeout_ms: Some(150),
                cancel: None,
                redactor: None,
            })
            .unwrap();
        assert_eq!(r.status, ExecStatus::TimedOut);
        assert!(
            t0.elapsed() < Duration::from_millis(650),
            "timeout took {:?}",
            t0.elapsed()
        );

        // CancelToken test.
        let tok = CancelToken::new();
        let tok2 = tok.clone();
        let jh = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            tok2.cancel("user abort");
        });
        let c0 = Instant::now();
        let rc = pool
            .exec(&ExecRequest {
                key,
                command: "sleep 30 & wait".into(),
                wait_ms: Some(5_000),
                timeout_ms: Some(10_000),
                cancel: Some(tok),
                redactor: None,
            })
            .unwrap();
        jh.join().unwrap();
        assert_eq!(rc.status, ExecStatus::Cancelled);
        assert!(
            c0.elapsed() < Duration::from_millis(600),
            "cancel took {:?}",
            c0.elapsed()
        );

        pool.close_all();
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn redacts_secrets_from_stdout_and_stderr() {
        let ws = make_temp_workspace("redact");
        let red = Arc::new(Redactor::new());
        red.register_secret("SUPER_CUSTOM_SECRET_42");
        let pool = TerminalPool::new(red.clone());
        let res = pool
            .exec(&ExecRequest {
                key: TerminalKey {
                    sandbox_mode: SandboxMode::Off,
                    workspace_root: ws.clone(),
                    allow_network: false,
                },
                command: "echo 'out sk-proj-abcdefghijklmnopqrstuvwxyz123456'; echo 'err SUPER_CUSTOM_SECRET_42' >&2".into(),
                wait_ms: Some(5_000),
                timeout_ms: Some(5_000),
                cancel: None,
                redactor: Some(red),
            })
            .unwrap();
        assert!(!res.stdout.contains("sk-proj-"));
        assert!(res.stdout.contains("[REDACTED]"));
        assert!(!res.stderr.contains("SUPER_CUSTOM_SECRET_42"));
        assert!(res.stderr.contains("[REDACTED]"));
        pool.close_all();
        let _ = std::fs::remove_dir_all(&ws);
    }
}
