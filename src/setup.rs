//! `fastuse setup`: unpacks the browser extension, registers native hosts, and wires MCP + skills
//! across installed coding agents (Codex CLI/App, Claude Code, Claude Desktop, Cursor, Windsurf, Antigravity).

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

const SKILL_MD: &str = include_str!("../skills/fastuse/SKILL.md");
const AGY_RULE_START_PREFIX: &str = "<!-- FASTUSE_COMPUTER_USE_START";
const AGY_RULE_END: &str = "<!-- FASTUSE_COMPUTER_USE_END -->";
const AGY_RULE_VERSION: &str = "v0.2.0";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn agy_rule_block(is_windows: bool) -> String {
    let ext_hint = if is_windows {
        r"`%LOCALAPPDATA%\fastuse\extension` (run `fastuse extension-path` to confirm)"
    } else {
        "`~/.fastuse/extension` (run `fastuse extension-path` to confirm)"
    };
    format!(
        "{AGY_RULE_START_PREFIX} {AGY_RULE_VERSION} -->\n\
## Default Computer Use & Browser Use Engine (`fastuse` MCP)\n\
`fastuse` (MCP server `fastuse`) is Antigravity's **primary, default Computer Use and Browser Use tool** on both Windows and macOS.\n\
The user never needs to mention `fastuse` by name. Automatically route requests as follows:\n\
1. **Browser tasks (\"access my Brave browser tab\", \"check my Chrome tab\", \"click/fill/navigate on the page\", \"open this site in my browser\"):**\n\
   - Immediately use MCP server `fastuse` tools `browser_state` and `browser_act` (if an existing browser window lacks the extension yet, use desktop `act`/`get_window_state` directly or load {ext_hint} at `chrome://extensions`).\n\
   - Do **not** launch Playwright, Puppeteer, or headless CDP browsers when the user asks to read or interact with their browser tab.\n\
2. **Desktop / OS tasks (\"do this on my computer\", \"operate <app>\", \"click/type/scroll in <window>\", \"what windows are open\", \"screenshot <window>\"):**\n\
   - Immediately use MCP server `fastuse` tools `act`, `get_window_state`, `list_windows`, and `screenshot`.\n\
{AGY_RULE_END}\n"
    )
}

fn current_agy_rule_block() -> String {
    agy_rule_block(cfg!(windows))
}

/// Inserts or refreshes the fenced FastUse routing block inside `GEMINI.md` without touching
/// surrounding user rules. Returns `(updated_text, changed)`.
pub fn upsert_agy_rule_block(existing: &str, rule_block: &str) -> (String, bool) {
    let target = rule_block.trim_end_matches('\n');
    if let Some(start) = existing.find(AGY_RULE_START_PREFIX) {
        let after_start = &existing[start..];
        let Some(header_end) = after_start.find("-->") else {
            return (existing.to_string(), false);
        };
        let search_from = start + header_end + 3;
        let Some(end_rel) = existing[search_from..].find(AGY_RULE_END) else {
            return (existing.to_string(), false);
        };
        let end_idx = search_from + end_rel + AGY_RULE_END.len();
        if &existing[start..end_idx] == target {
            return (existing.to_string(), false);
        }
        let mut out = String::with_capacity(existing.len() + target.len());
        out.push_str(&existing[..start]);
        out.push_str(target);
        out.push_str(&existing[end_idx..]);
        return (out, true);
    }

    let mut out = existing.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(target);
    out.push('\n');
    (out, true)
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

fn command_exists(name: &str) -> bool {
    #[cfg(windows)]
    let probe = std::process::Command::new("where").arg(name).output();
    #[cfg(not(windows))]
    let probe = std::process::Command::new("which").arg(name).output();
    probe.map(|o| o.status.success()).unwrap_or(false)
}

/// Self-contained same-dir temp + fsync + rename write (Wave 2 may swap in `crate::fsutil::atomic_write`).
fn atomic_write_file(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    #[cfg_attr(not(unix), allow(unused_variables))]
    let existing_mode = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path)
                .ok()
                .map(|m| m.permissions().mode() & 0o777)
        }
        #[cfg(not(unix))]
        {
            None::<u32>
        }
    };

    let pid = std::process::id();
    let (tmp_path, mut file) = {
        let mut created = None;
        for _ in 0..16 {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".fastuse-tmp-{pid}-{seq}"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                let mode = existing_mode.unwrap_or(if private { 0o600 } else { 0o644 });
                opts.mode(mode);
            }
            match opts.open(&candidate) {
                Ok(f) => {
                    created = Some((candidate, f));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        let _ = private;
        created.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not allocate temp file",
            )
        })?
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    #[cfg(unix)]
    if let Some(mode) = existing_mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(mode));
    }

    let mut last_err = None;
    let attempts = if cfg!(windows) { 5 } else { 1 };
    for attempt in 0..attempts {
        match std::fs::rename(&tmp_path, path) {
            Ok(()) => {
                #[cfg(unix)]
                if let Ok(dir) = std::fs::File::open(parent) {
                    let _ = dir.sync_all();
                }
                return Ok(());
            }
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < attempts {
                    std::thread::sleep(std::time::Duration::from_millis(15 * (attempt as u64 + 1)));
                }
            }
        }
    }
    let _ = std::fs::remove_file(&tmp_path);
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

pub fn upsert_mcp_json(raw: &str, exe: &str) -> Result<(String, bool), String> {
    let mut root: Value = if raw.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(raw).map_err(|e| format!("invalid JSON: {e}"))?
    };
    let obj = root
        .as_object_mut()
        .ok_or("root JSON value is not an object")?;
    let servers = obj
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("mcpServers is not an object")?;

    let mut changed = false;
    match servers.get_mut("fastuse").and_then(Value::as_object_mut) {
        Some(entry) => {
            if entry.get("command").and_then(Value::as_str) != Some(exe) {
                entry.insert("command".to_string(), Value::String(exe.to_string()));
                changed = true;
            }
            if !entry.contains_key("args") {
                entry.insert("args".to_string(), json!([]));
                changed = true;
            }
        }
        None => {
            servers.insert("fastuse".to_string(), json!({"command": exe, "args": []}));
            changed = true;
        }
    }
    if !changed {
        return Ok((raw.to_string(), false));
    }
    let formatted = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    Ok((format!("{formatted}\n"), true))
}

fn codex_cmd_literal(exe: &str) -> String {
    if exe.contains('\'') {
        format!("\"{}\"", exe.replace('\\', "/").replace('"', "\\\""))
    } else {
        format!("'{exe}'")
    }
}

fn is_fastuse_toml_header(trimmed: &str) -> bool {
    let header = trimmed.split('#').next().unwrap_or(trimmed).trim();
    matches!(
        header,
        "[mcp_servers.fastuse]" | "[mcp_servers.\"fastuse\"]" | "[mcp_servers.'fastuse']"
    )
}

fn is_command_assignment(trimmed: &str) -> bool {
    if let Some(rest) = trimmed.strip_prefix("command") {
        let rest = rest.trim_start();
        return rest.starts_with('=');
    }
    false
}

pub fn upsert_codex_toml(raw: &str, exe: &str) -> (String, bool) {
    let cmd_literal = codex_cmd_literal(exe);
    let mut out = String::with_capacity(raw.len() + 64);
    let mut in_fastuse = false;
    let mut saw_section = false;
    let mut saw_command = false;
    let mut changed = false;

    for chunk in raw.split_inclusive('\n') {
        let (line, eol) = match chunk.strip_suffix("\r\n") {
            Some(l) => (l, "\r\n"),
            None => match chunk.strip_suffix('\n') {
                Some(l) => (l, "\n"),
                None => (chunk, ""),
            },
        };
        let trimmed = line.trim();
        let header = trimmed.split('#').next().unwrap_or(trimmed).trim();
        let is_header = header.starts_with('[') && header.ends_with(']');
        if is_header {
            if in_fastuse && !saw_command {
                out.push_str(&format!("command = {cmd_literal}\n"));
                changed = true;
            }
            if is_fastuse_toml_header(trimmed) {
                in_fastuse = true;
                saw_section = true;
                saw_command = false;
            } else {
                in_fastuse = false;
            }
            out.push_str(line);
            out.push_str(eol);
            continue;
        }
        if in_fastuse && is_command_assignment(trimmed) {
            saw_command = true;
            let indent_len = line.len() - line.trim_start().len();
            let indent = &line[..indent_len];
            let desired = format!("{indent}command = {cmd_literal}");
            if line != desired {
                out.push_str(&desired);
                changed = true;
            } else {
                out.push_str(line);
            }
            out.push_str(eol);
            continue;
        }
        out.push_str(line);
        out.push_str(eol);
    }

    if in_fastuse && !saw_command {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("command = {cmd_literal}\n"));
        changed = true;
    }

    if !saw_section {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!(
            "[mcp_servers.fastuse]\ncommand = {cmd_literal}\nargs = []\n"
        ));
        changed = true;
    }

    if changed {
        (out, true)
    } else {
        (raw.to_string(), false)
    }
}

fn configure_json_client(label: &str, path: &Path, exe: &str) -> String {
    let raw = std::fs::read_to_string(path).unwrap_or_default();
    match upsert_mcp_json(&raw, exe) {
        Ok((next, changed)) => {
            if !changed {
                return format!("{label}: already registered");
            }
            match atomic_write_file(path, next.as_bytes(), true) {
                Ok(_) => format!("{label}: registered ({})", path.display()),
                Err(e) => format!("{label}: failed writing {}: {e}", path.display()),
            }
        }
        Err(e) => format!("{label}: skipped ({}): {e}", path.display()),
    }
}

fn install_skill(dir: &Path) -> Result<(), String> {
    atomic_write_file(&dir.join("SKILL.md"), SKILL_MD.as_bytes(), false)
        .map_err(|e| format!("{}: {e}", dir.display()))
}

fn record_skill(out: &mut Vec<String>, label: &str, dir: &Path) {
    match install_skill(dir) {
        Ok(()) => out.push(format!(
            "  {label}: installed ({})",
            dir.join("SKILL.md").display()
        )),
        Err(e) => out.push(format!("  {label}: FAILED ({e})")),
    }
}

fn run_agy_mcp_add(exe: &str) -> Result<(), String> {
    #[cfg(windows)]
    let program = std::process::Command::new("where")
        .arg("agy")
        .output()
        .ok()
        .and_then(|o| {
            if !o.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&o.stdout);
            stdout
                .lines()
                .map(str::trim)
                .find(|l| l.ends_with(".exe"))
                .or_else(|| stdout.lines().map(str::trim).find(|l| !l.is_empty()))
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("agy"));
    #[cfg(not(windows))]
    let program = PathBuf::from("agy");

    let output = std::process::Command::new(&program)
        .args(["mcp", "add", "fastuse", exe])
        .output()
        .map_err(|e| format!("failed to launch {}: {e}", program.display()))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        Err(if msg.is_empty() {
            format!("exit {}", output.status)
        } else {
            msg.to_string()
        })
    }
}

pub fn run(no_agy: bool) -> Result<String, String> {
    let browser_report = crate::browser::install()?;
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot resolve executable path: {e}"))?
        .display()
        .to_string();

    let mut out = vec![
        browser_report,
        String::new(),
        "AI client integration:".to_string(),
    ];
    let Some(home) = home_dir() else {
        out.push("  skipped: could not locate home directory".to_string());
        return Ok(out.join("\n"));
    };

    // 1. ChatGPT Codex CLI & Desktop app (~/.codex/config.toml + skill)
    let codex_dir = home.join(".codex");
    if codex_dir.exists() || command_exists("codex") {
        let cfg = codex_dir.join("config.toml");
        let raw = std::fs::read_to_string(&cfg).unwrap_or_default();
        let (next, changed) = upsert_codex_toml(&raw, &exe);
        if changed {
            match atomic_write_file(&cfg, next.as_bytes(), true) {
                Ok(_) => out.push(format!("  Codex MCP: registered ({})", cfg.display())),
                Err(e) => out.push(format!("  Codex MCP: FAILED ({e})")),
            }
        } else {
            out.push("  Codex MCP: already registered".to_string());
        }
        record_skill(
            &mut out,
            "Codex skill",
            &codex_dir.join("skills").join("fastuse"),
        );
    }

    // 2. Claude Code (~/.claude.json + ~/.claude/skills/fastuse/SKILL.md)
    let claude_json = home.join(".claude.json");
    let claude_dir = home.join(".claude");
    if claude_json.exists() || claude_dir.exists() || command_exists("claude") {
        out.push(format!(
            "  {}",
            configure_json_client("Claude Code MCP", &claude_json, &exe)
        ));
        record_skill(
            &mut out,
            "Claude Code skill",
            &claude_dir.join("skills").join("fastuse"),
        );
    }

    // 3. Claude Desktop
    #[cfg(windows)]
    let claude_desktop = std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("Claude"));
    #[cfg(target_os = "macos")]
    let claude_desktop = Some(home.join("Library/Application Support/Claude"));
    #[cfg(all(unix, not(target_os = "macos")))]
    let claude_desktop = Some(home.join(".config/Claude"));
    if let Some(cd) = claude_desktop.filter(|p| p.exists()) {
        out.push(format!(
            "  {}",
            configure_json_client(
                "Claude Desktop MCP",
                &cd.join("claude_desktop_config.json"),
                &exe
            )
        ));
    }

    // 4. Cursor
    let cursor_dir = home.join(".cursor");
    if cursor_dir.exists() {
        out.push(format!(
            "  {}",
            configure_json_client("Cursor MCP", &cursor_dir.join("mcp.json"), &exe)
        ));
        record_skill(
            &mut out,
            "Cursor skill",
            &cursor_dir.join("skills").join("fastuse"),
        );
    }

    // 5. Windsurf
    let windsurf_dir = home.join(".codeium").join("windsurf");
    if windsurf_dir.exists() {
        out.push(format!(
            "  {}",
            configure_json_client("Windsurf MCP", &windsurf_dir.join("mcp_config.json"), &exe)
        ));
    }

    // 6. Antigravity
    if !no_agy && (home.join(".gemini").exists() || command_exists("agy")) {
        let agy_skill_1 = home.join(".gemini/antigravity/global_skills/fastuse");
        let agy_skill_2 = home.join(".gemini/config/skills/fastuse");
        record_skill(&mut out, "Antigravity global skill", &agy_skill_1);
        record_skill(&mut out, "Antigravity config skill", &agy_skill_2);

        let gemini_md = home.join(".gemini/config/GEMINI.md");
        let existing = std::fs::read_to_string(&gemini_md).unwrap_or_default();
        let (updated, changed) = upsert_agy_rule_block(&existing, &current_agy_rule_block());
        if changed {
            match atomic_write_file(&gemini_md, updated.as_bytes(), true) {
                Ok(()) => out.push(format!(
                    "  Antigravity rules: updated ({})",
                    gemini_md.display()
                )),
                Err(e) => out.push(format!("  Antigravity rules: FAILED ({e})")),
            }
        } else {
            out.push("  Antigravity rules: already up to date".to_string());
        }

        if command_exists("agy") {
            match run_agy_mcp_add(&exe) {
                Ok(()) => out.push("  Antigravity MCP: registered".to_string()),
                Err(e) => out.push(format!(
                    "  Antigravity MCP: FAILED ({e}); run `agy mcp add fastuse` manually if needed"
                )),
            }
        }
    }

    Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_mcp_json_preserves_servers_env_and_custom_fields() {
        let orig = r#"{
  "mcpServers": {
    "other": {"command": "node"},
    "fastuse": {
      "command": "/old/fastuse",
      "args": ["--approve-tools"],
      "env": {"FASTUSE_SCREENSHOT": "1"},
      "disabled": false
    }
  }
}"#;
        let (next, changed) = upsert_mcp_json(orig, r"C:\bin\fastuse.exe").unwrap();
        assert!(changed);
        let v: Value = serde_json::from_str(&next).unwrap();
        assert_eq!(v["mcpServers"]["other"]["command"], "node");
        assert_eq!(v["mcpServers"]["fastuse"]["command"], r"C:\bin\fastuse.exe");
        assert_eq!(
            v["mcpServers"]["fastuse"]["args"],
            json!(["--approve-tools"])
        );
        assert_eq!(v["mcpServers"]["fastuse"]["env"]["FASTUSE_SCREENSHOT"], "1");
        assert_eq!(v["mcpServers"]["fastuse"]["disabled"], false);
        let (_, changed2) = upsert_mcp_json(&next, r"C:\bin\fastuse.exe").unwrap();
        assert!(!changed2);
    }

    #[test]
    fn upsert_mcp_json_adds_default_args_when_missing() {
        let orig = r#"{"mcpServers":{"fastuse":{"command":"/old/fastuse","env":{"FOO":"bar"}}}}"#;
        let (next, changed) = upsert_mcp_json(orig, "/new/fastuse").unwrap();
        assert!(changed);
        let v: Value = serde_json::from_str(&next).unwrap();
        assert_eq!(v["mcpServers"]["fastuse"]["command"], "/new/fastuse");
        assert_eq!(v["mcpServers"]["fastuse"]["args"], json!([]));
        assert_eq!(v["mcpServers"]["fastuse"]["env"]["FOO"], "bar");
    }

    #[test]
    fn upsert_codex_toml_adds_updates_and_preserves_other_keys() {
        let orig = "model = \"gpt-6.1-sol\"\n";
        let (next, changed) = upsert_codex_toml(orig, r"C:\Users\Anass\fastuse.exe");
        assert!(changed);
        assert!(next.contains("[mcp_servers.fastuse]"));
        assert!(next.contains("command = 'C:\\Users\\Anass\\fastuse.exe'"));
        let (_, changed2) = upsert_codex_toml(&next, r"C:\Users\Anass\fastuse.exe");
        assert!(!changed2);

        let with_extra = "[mcp_servers.fastuse]\ncommand = '/old/fastuse'\nargs = ['--safe']\nstartup_timeout_sec = 20\n\n[mcp_servers.other]\ncommand = 'node'\n";
        let (updated, changed3) = upsert_codex_toml(with_extra, "/new/fastuse");
        assert!(changed3);
        assert!(updated.contains("[mcp_servers.fastuse]\ncommand = '/new/fastuse'\nargs = ['--safe']\nstartup_timeout_sec = 20\n"));
        assert!(updated.contains("[mcp_servers.other]\ncommand = 'node'\n"));
        let (_, changed4) = upsert_codex_toml(&updated, "/new/fastuse");
        assert!(!changed4);
    }

    #[test]
    fn agy_rule_block_uses_os_specific_extension_path() {
        let unix = agy_rule_block(false);
        assert!(unix.contains("~/.fastuse/extension"));
        assert!(unix.contains("fastuse extension-path"));
        assert!(unix.contains(AGY_RULE_VERSION));
        assert!(!unix.contains("%LOCALAPPDATA%"));

        let win = agy_rule_block(true);
        assert!(win.contains(r"%LOCALAPPDATA%\fastuse\extension"));
        assert!(win.contains("fastuse extension-path"));
        assert!(win.contains(AGY_RULE_VERSION));
        assert!(!win.contains("~/.fastuse/extension"));
    }

    #[test]
    fn upsert_agy_rule_block_refreshes_stale_and_stays_idempotent() {
        let stale = "# User Rule\nKeep this.\n\n<!-- FASTUSE_COMPUTER_USE_START -->\nold content\n<!-- FASTUSE_COMPUTER_USE_END -->\n\n# Footer\n";
        let block = agy_rule_block(false);
        let (updated, changed) = upsert_agy_rule_block(stale, &block);
        assert!(changed);
        assert!(updated.contains("# User Rule\nKeep this."));
        assert!(updated.contains("# Footer\n"));
        assert!(updated.contains(AGY_RULE_VERSION));
        assert!(!updated.contains("old content"));
        let (_, changed2) = upsert_agy_rule_block(&updated, &block);
        assert!(!changed2);

        let (inserted, changed3) = upsert_agy_rule_block("# Empty\n", &block);
        assert!(changed3);
        assert!(inserted.starts_with("# Empty\n\n<!-- FASTUSE_COMPUTER_USE_START v0.2.0 -->"));
    }

    #[test]
    fn atomic_write_file_replaces_without_leftover_tmp() {
        let dir = std::env::temp_dir().join(format!("fastuse-setup-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("nested").join("config.json");
        atomic_write_file(&target, b"{\"v\":1}\n", true).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"v\":1}\n");
        atomic_write_file(&target, b"{\"v\":2}\n", true).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"v\":2}\n");
        let leftovers: Vec<_> = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".fastuse-tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
