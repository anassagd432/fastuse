//! Persistent per-user UI permission preferences (`Ask Each Session` / `Always Allow UI`),
//! instruction-scoped denial non-bypass guard, and Windows Credential Manager integration.
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::fsutil;
use crate::policy::RiskClass;

/// Persistent user-selected UI permission preference (survives restarts and updates).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiPermissionMode {
    /// First-run state before user completes onboarding.
    Unconfigured,
    /// Prompt once per interactive session for routine UI interactions.
    AskEachSession,
    /// Allow eligible routine UI actions (click, scroll, type non-secret, window/tab switch)
    /// while preserving strict approval gates on shell, overwrites, credentials, payments,
    /// external communications, publishing, and tainted untrusted pages.
    AlwaysAllowUi,
}

impl UiPermissionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            UiPermissionMode::Unconfigured => "unconfigured",
            UiPermissionMode::AskEachSession => "ask_each_session",
            UiPermissionMode::AlwaysAllowUi => "always_allow_ui",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "unconfigured" | "none" => Ok(UiPermissionMode::Unconfigured),
            "ask_each_session" | "ask" | "session" => Ok(UiPermissionMode::AskEachSession),
            "always_allow_ui" | "always" | "allow_ui" => Ok(UiPermissionMode::AlwaysAllowUi),
            other => Err(format!(
                "unknown permission mode '{other}' (expected ask_each_session | always_allow_ui | unconfigured)"
            )),
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            UiPermissionMode::Unconfigured => "Not Configured (Onboarding Pending)",
            UiPermissionMode::AskEachSession => "Ask Each Session",
            UiPermissionMode::AlwaysAllowUi if cfg!(windows) => "Always Allow UI",
            UiPermissionMode::AlwaysAllowUi => "Always Allow Routine UI",
        }
    }
}

#[derive(Clone, Debug)]
pub struct PermissionConfigFile {
    pub mode: UiPermissionMode,
    pub onboarding_completed: bool,
    pub updated_at_ms: u64,
    pub version: u32,
}

impl Default for PermissionConfigFile {
    fn default() -> Self {
        Self {
            mode: UiPermissionMode::Unconfigured,
            onboarding_completed: false,
            updated_at_ms: 0,
            version: 1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DeniedInstructionEntry {
    pub instruction_id: String,
    pub first_denied_tool: String,
    pub reason: String,
    pub denied_at_ms: u64,
    pub blocked_retry_attempts: usize,
}

/// Thread-safe persistent permission manager & instruction-scoped denial latch.
///
/// Security invariants:
/// 1. `AlwaysAllowUi` covers ONLY routine UI interactions (`DesktopWrite` / `BrowserWrite`) when:
///    - `is_overwrite == false`
///    - `tainted_hint == false`
///    - `sensitive_intent == false` (not payment, external message/publish, or destructive op)
/// 2. `ShellWrite`, `Network`, `FileWrite`, `Overwrite`, `CredentialAccess`, and `tainted_hint`
///    NEVER auto-approve via `AlwaysAllowUi`.
/// 3. Once an approval for `instruction_id` is denied or expires, ALL subsequent mutating tool
///    attempts for that `instruction_id` — across ANY tool — are rejected immediately until a
///    fresh user instruction arrives.
pub struct PermissionManager {
    path: PathBuf,
    state: Mutex<PermissionInner>,
}

struct PermissionInner {
    cfg: PermissionConfigFile,
    session_ui_granted: bool,
    denied_instructions: HashMap<String, DeniedInstructionEntry>,
}

impl PermissionManager {
    pub fn default_path() -> PathBuf {
        crate::browser::data_dir().join("permissions.json")
    }

    pub fn load_default() -> Self {
        Self::load_from(&Self::default_path())
    }

    /// Create an isolated in-memory permission manager (used by unit test servers so tests never
    /// read or mutate the host user's `permissions.json`).
    pub fn in_memory(mode: UiPermissionMode) -> Self {
        Self {
            path: PathBuf::new(),
            state: Mutex::new(PermissionInner {
                cfg: PermissionConfigFile {
                    mode,
                    onboarding_completed: mode != UiPermissionMode::Unconfigured,
                    updated_at_ms: 0,
                    version: 1,
                },
                session_ui_granted: false,
                denied_instructions: HashMap::new(),
            }),
        }
    }

    pub fn load_from(path: &Path) -> Self {
        let cfg = read_config_file(path).unwrap_or_default();
        Self {
            path: path.to_path_buf(),
            state: Mutex::new(PermissionInner {
                cfg,
                session_ui_granted: false,
                denied_instructions: HashMap::new(),
            }),
        }
    }

    pub fn mode(&self) -> UiPermissionMode {
        self.state
            .lock()
            .map(|g| g.cfg.mode)
            .unwrap_or(UiPermissionMode::Unconfigured)
    }

    pub fn onboarding_completed(&self) -> bool {
        self.state
            .lock()
            .map(|g| g.cfg.onboarding_completed)
            .unwrap_or(false)
    }

    pub fn session_ui_granted(&self) -> bool {
        self.state
            .lock()
            .map(|g| g.session_ui_granted)
            .unwrap_or(false)
    }

    /// Persist user's explicit choice (`AskEachSession` or `AlwaysAllowUi`) across restarts & updates.
    pub fn set_mode(&self, mode: UiPermissionMode) -> Result<(), String> {
        let next = {
            let mut g = self
                .state
                .lock()
                .map_err(|_| "permission mutex poisoned".to_string())?;
            g.cfg.mode = mode;
            g.cfg.onboarding_completed = mode != UiPermissionMode::Unconfigured;
            g.cfg.updated_at_ms = fsutil::now_ms().max(g.cfg.updated_at_ms.saturating_add(1));
            if cfg!(windows) || mode == UiPermissionMode::Unconfigured {
                g.session_ui_granted = false;
            }
            g.cfg.clone()
        };
        write_config_file(&self.path, &next)
    }

    /// Grant or revoke the current session's routine UI permission under `AskEachSession`.
    pub fn set_session_grant(&self, granted: bool) {
        if let Ok(mut g) = self.state.lock() {
            g.session_ui_granted = granted;
        }
    }

    /// Revoke all persistent and session UI grants immediately (used by Tray "Revoke Permissions").
    pub fn revoke_all(&self) -> Result<(), String> {
        {
            let mut g = self
                .state
                .lock()
                .map_err(|_| "permission mutex poisoned".to_string())?;
            g.session_ui_granted = false;
            g.cfg.mode = UiPermissionMode::AskEachSession;
            g.cfg.onboarding_completed = true;
            g.cfg.updated_at_ms = fsutil::now_ms().max(g.cfg.updated_at_ms.saturating_add(1));
            let snap = g.cfg.clone();
            drop(g);
            write_config_file(&self.path, &snap)?;
        }
        Ok(())
    }

    /// Reload disk preferences (e.g. if modified from Tray companion or CLI while server runs).
    pub fn reload_from_disk(&self) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        if let Some(disk_cfg) = read_config_file(&self.path) {
            if let Ok(mut g) = self.state.lock() {
                if cfg!(windows) && disk_cfg.updated_at_ms != g.cfg.updated_at_ms
                    || disk_cfg.mode != UiPermissionMode::AlwaysAllowUi
                        && g.cfg.mode == UiPermissionMode::AlwaysAllowUi
                {
                    g.session_ui_granted = false;
                }
                g.cfg = disk_cfg;
            }
        }
    }

    /// Check whether `instruction_id` already suffered a denied or expired approval.
    /// If so, increments `blocked_retry_attempts` and returns an error refusing alternate tool retries.
    pub fn check_instruction_not_denied(&self, instruction_id: Option<&str>) -> Result<(), String> {
        let Some(iid) = instruction_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let mut g = self
            .state
            .lock()
            .map_err(|_| "permission mutex poisoned".to_string())?;
        if let Some(entry) = g.denied_instructions.get_mut(iid) {
            entry.blocked_retry_attempts += 1;
            return Err(format!(
                "action blocked: approval for instruction '{}' was previously denied/expired on '{}' ({}); alternative tool retries are forbidden without a fresh user instruction",
                iid, entry.first_denied_tool, entry.reason
            ));
        }
        Ok(())
    }

    /// Latch a denied or expired approval for `instruction_id` so the agent cannot retry via another tool.
    pub fn record_instruction_denial(&self, instruction_id: &str, tool: &str, reason: &str) {
        let iid = instruction_id.trim();
        if iid.is_empty() {
            return;
        }
        if let Ok(mut g) = self.state.lock() {
            if g.denied_instructions.len() >= 512 {
                // Evict oldest entry to bound memory.
                if let Some(oldest_key) = g
                    .denied_instructions
                    .iter()
                    .min_by_key(|(_, v)| v.denied_at_ms)
                    .map(|(k, _)| k.clone())
                {
                    g.denied_instructions.remove(&oldest_key);
                }
            }
            g.denied_instructions
                .entry(iid.to_string())
                .or_insert_with(|| DeniedInstructionEntry {
                    instruction_id: iid.to_string(),
                    first_denied_tool: tool.to_string(),
                    reason: reason.to_string(),
                    denied_at_ms: fsutil::now_ms(),
                    blocked_retry_attempts: 0,
                });
        }
    }

    /// Clear denial latch only when an explicit fresh user instruction arrives.
    pub fn clear_instruction_denial(&self, instruction_id: &str) {
        if let Ok(mut g) = self.state.lock() {
            g.denied_instructions.remove(instruction_id.trim());
        }
    }

    /// Returns `true` ONLY if this action is an eligible routine UI interaction covered by
    /// `AlwaysAllowUi` or an active `AskEachSession` session grant.
    pub fn allows_routine_ui(
        &self,
        risk: RiskClass,
        tool: &str,
        args: &Value,
        is_overwrite: bool,
        tainted_hint: bool,
    ) -> bool {
        if is_overwrite || tainted_hint {
            return false;
        }
        if !matches!(risk, RiskClass::BrowserWrite | RiskClass::DesktopWrite) {
            return false;
        }
        if is_sensitive_ui_intent(tool, args) {
            return false;
        }
        let Ok(g) = self.state.lock() else {
            return false;
        };
        match g.cfg.mode {
            UiPermissionMode::AlwaysAllowUi => true,
            UiPermissionMode::AskEachSession => g.session_ui_granted,
            UiPermissionMode::Unconfigured => cfg!(windows) && g.session_ui_granted,
        }
    }

    pub fn status_json(&self) -> Value {
        let Ok(g) = self.state.lock() else {
            return json!({"error": "poisoned"});
        };
        json!({
            "mode": g.cfg.mode.as_str(),
            "label": g.cfg.mode.label(),
            "onboarding_completed": g.cfg.onboarding_completed,
            "session_ui_granted": g.session_ui_granted,
            "denied_instructions_latched": g.denied_instructions.len(),
            "path": self.path.display().to_string(),
            "updated_at_ms": g.cfg.updated_at_ms,
        })
    }
}

/// Detect payments, external communications (email/message sending), publishing, or destructive UI actions
/// so `AlwaysAllowUi` never auto-approves them!
pub fn is_sensitive_ui_intent(tool: &str, args: &Value) -> bool {
    if matches!(
        tool,
        "terminal" | "shell" | "exec" | "file_write" | "write_file" | "delete_workflow"
    ) {
        return true;
    }
    #[cfg(windows)]
    if args["tool"] == "close_tab"
        || args["steps"]
            .as_array()
            .is_some_and(|steps| steps.iter().any(|a| is_sensitive_ui_intent(tool, a)))
    {
        return true;
    }
    let serialized = args.to_string().to_ascii_lowercase();
    const SENSITIVE_PATTERNS: &[&str] = &[
        "submit_payment",
        "place order",
        "buy now",
        "pay now",
        "checkout",
        "confirm purchase",
        "wire transfer",
        "delete account",
        "permanently delete",
        "empty trash",
        "publish post",
        "publish release",
        "deploy to production",
        "send email",
        "send message",
    ];
    if SENSITIVE_PATTERNS.iter().any(|p| serialized.contains(p)) {
        return true;
    }
    // Check explicit sensitive flags on steps.
    if args
        .get("requires_approval")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || args
            .get("is_payment")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || args
            .get("is_external_comm")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || args
            .get("is_destructive")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return true;
    }
    false
}

fn read_config_file(path: &Path) -> Option<PermissionConfigFile> {
    let raw = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let mode = v
        .get("mode")
        .and_then(Value::as_str)
        .and_then(|s| UiPermissionMode::parse(s).ok())
        .unwrap_or(UiPermissionMode::Unconfigured);
    Some(PermissionConfigFile {
        mode,
        onboarding_completed: v
            .get("onboarding_completed")
            .and_then(Value::as_bool)
            .unwrap_or(mode != UiPermissionMode::Unconfigured),
        updated_at_ms: v.get("updated_at_ms").and_then(Value::as_u64).unwrap_or(0),
        version: v.get("version").and_then(Value::as_u64).unwrap_or(1) as u32,
    })
}

fn write_config_file(path: &Path, cfg: &PermissionConfigFile) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fsutil::private_dir(parent)?;
        }
    }
    let body = serde_json::to_string_pretty(&json!({
        "version": cfg.version,
        "mode": cfg.mode.as_str(),
        "onboarding_completed": cfg.onboarding_completed,
        "updated_at_ms": cfg.updated_at_ms,
    }))
    .map_err(|e| e.to_string())?;
    fsutil::atomic_write(path, body.as_bytes(), true)
}

// ---------------------------------------------------------------------------------------------
// Windows Credential Manager (`CredWriteW` / `CredReadW` / `CredDeleteW`)
// ---------------------------------------------------------------------------------------------

pub mod credentials {
    /// Store a per-user secret in Windows Credential Manager (never in plaintext files).
    #[cfg(windows)]
    pub fn store_secret(key_name: &str, secret: &str) -> Result<(), String> {
        let target = format!("FastUse/{}", sanitize_key(key_name)?);
        let target_w: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
        let blob = secret.as_bytes();
        if blob.is_empty() || blob.len() > 2560 {
            return Err("credential secret must be 1..=2560 bytes".into());
        }

        #[repr(C)]
        struct CredentialW {
            flags: u32,
            cred_type: u32,
            target_name: *const u16,
            comment: *const u16,
            last_written_low: u32,
            last_written_high: u32,
            credential_blob_size: u32,
            credential_blob: *const u8,
            persist: u32,
            attribute_count: u32,
            attributes: *mut std::ffi::c_void,
            target_alias: *const u16,
            user_name: *const u16,
        }
        #[link(name = "advapi32")]
        extern "system" {
            fn CredWriteW(credential: *const CredentialW, flags: u32) -> i32;
        }

        const CRED_TYPE_GENERIC: u32 = 1;
        const CRED_PERSIST_LOCAL_MACHINE: u32 = 2;

        let cred = CredentialW {
            flags: 0,
            cred_type: CRED_TYPE_GENERIC,
            target_name: target_w.as_ptr(),
            comment: std::ptr::null(),
            last_written_low: 0,
            last_written_high: 0,
            credential_blob_size: blob.len() as u32,
            credential_blob: blob.as_ptr(),
            persist: CRED_PERSIST_LOCAL_MACHINE,
            attribute_count: 0,
            attributes: std::ptr::null_mut(),
            target_alias: std::ptr::null(),
            user_name: target_w.as_ptr(),
        };
        let ok = unsafe { CredWriteW(&cred, 0) };
        if ok != 0 {
            Ok(())
        } else {
            Err(format!(
                "CredWriteW failed: {}",
                std::io::Error::last_os_error()
            ))
        }
    }

    #[cfg(windows)]
    pub fn read_secret(key_name: &str) -> Result<Option<String>, String> {
        let target = format!("FastUse/{}", sanitize_key(key_name)?);
        let target_w: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();

        #[repr(C)]
        struct CredentialW {
            flags: u32,
            cred_type: u32,
            target_name: *mut u16,
            comment: *mut u16,
            last_written_low: u32,
            last_written_high: u32,
            credential_blob_size: u32,
            credential_blob: *mut u8,
            persist: u32,
            attribute_count: u32,
            attributes: *mut std::ffi::c_void,
            target_alias: *mut u16,
            user_name: *mut u16,
        }
        #[link(name = "advapi32")]
        extern "system" {
            fn CredReadW(
                target_name: *const u16,
                cred_type: u32,
                flags: u32,
                credential: *mut *mut CredentialW,
            ) -> i32;
            fn CredFree(buffer: *mut std::ffi::c_void);
        }

        const CRED_TYPE_GENERIC: u32 = 1;
        const ERROR_NOT_FOUND: i32 = 1168;

        unsafe {
            let mut pcred: *mut CredentialW = std::ptr::null_mut();
            if CredReadW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0, &mut pcred) == 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_NOT_FOUND) {
                    return Ok(None);
                }
                return Err(format!("CredReadW failed: {err}"));
            }
            if pcred.is_null() {
                return Ok(None);
            }
            let len = (*pcred).credential_blob_size as usize;
            let ptr = (*pcred).credential_blob;
            let out = if len > 0 && !ptr.is_null() {
                let slice = std::slice::from_raw_parts(ptr, len);
                Some(String::from_utf8_lossy(slice).into_owned())
            } else {
                None
            };
            CredFree(pcred as *mut std::ffi::c_void);
            Ok(out)
        }
    }

    #[cfg(windows)]
    pub fn delete_secret(key_name: &str) -> Result<bool, String> {
        let target = format!("FastUse/{}", sanitize_key(key_name)?);
        let target_w: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();

        #[link(name = "advapi32")]
        extern "system" {
            fn CredDeleteW(target_name: *const u16, cred_type: u32, flags: u32) -> i32;
        }
        const CRED_TYPE_GENERIC: u32 = 1;
        const ERROR_NOT_FOUND: i32 = 1168;

        unsafe {
            if CredDeleteW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0) != 0 {
                Ok(true)
            } else {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_NOT_FOUND) {
                    Ok(false)
                } else {
                    Err(format!("CredDeleteW failed: {err}"))
                }
            }
        }
    }

    #[cfg(not(windows))]
    pub fn store_secret(_key_name: &str, _secret: &str) -> Result<(), String> {
        Err("OS credential manager wrapper is Windows-only on this build; use environment variables or Keychain".into())
    }

    #[cfg(not(windows))]
    pub fn read_secret(_key_name: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    #[cfg(not(windows))]
    pub fn delete_secret(_key_name: &str) -> Result<bool, String> {
        Ok(false)
    }

    fn sanitize_key(k: &str) -> Result<String, String> {
        let t = k.trim();
        if t.is_empty()
            || t.len() > 64
            || !t
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return Err("credential key must be 1..=64 alphanumeric/._- chars".into());
        }
        Ok(t.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn session_grant_is_local_revocable_and_never_covers_a_close() {
        let path = std::env::temp_dir().join(format!(
            "fastuse-session-{}.json",
            fsutil::random_hex(8).unwrap()
        ));
        let pm = PermissionManager::load_from(&path);
        pm.set_mode(UiPermissionMode::AskEachSession).unwrap();
        let other = PermissionManager::load_from(&path);
        pm.set_session_grant(true);
        assert!(pm.allows_routine_ui(RiskClass::DesktopWrite, "act", &json!({}), false, false));
        assert!(!other.session_ui_granted());
        assert!(!pm.allows_routine_ui(
            RiskClass::BrowserWrite,
            "browser_act",
            &json!({"tool":"close_tab"}),
            false,
            false
        ));
        other.revoke_all().unwrap();
        pm.reload_from_disk();
        assert!(!pm.session_ui_granted());
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn persistent_permissions_survive_reload_and_preserve_sensitive_gates() {
        let dir = std::env::temp_dir().join(format!(
            "fastuse-perm-test-{}-{}",
            std::process::id(),
            fsutil::random_hex(4).unwrap()
        ));
        fsutil::private_dir(&dir).unwrap();
        let file = dir.join("permissions.json");

        let pm = PermissionManager::load_from(&file);
        assert_eq!(pm.mode(), UiPermissionMode::Unconfigured);
        assert!(!pm.onboarding_completed());
        assert!(!pm.allows_routine_ui(
            RiskClass::DesktopWrite,
            "act",
            &json!({"steps": [{"tool": "click", "target": "OK"}]}),
            false,
            false
        ));

        // Select AlwaysAllowUi and verify it survives restart (re-instantiation from disk).
        pm.set_mode(UiPermissionMode::AlwaysAllowUi).unwrap();
        let pm_restarted = PermissionManager::load_from(&file);
        assert_eq!(pm_restarted.mode(), UiPermissionMode::AlwaysAllowUi);
        assert!(pm_restarted.onboarding_completed());

        // Routine click/scroll/type allowed.
        assert!(pm_restarted.allows_routine_ui(
            RiskClass::DesktopWrite,
            "act",
            &json!({"steps": [{"tool": "click", "target": "Go"}]}),
            false,
            false
        ));
        assert!(pm_restarted.allows_routine_ui(
            RiskClass::BrowserWrite,
            "browser_act",
            &json!({"steps": [{"tool": "scroll", "direction": "down"}]}),
            false,
            false
        ));

        // Sensitive gates MUST still require authorization even under AlwaysAllowUi!
        assert!(!pm_restarted.allows_routine_ui(
            RiskClass::ShellWrite,
            "terminal",
            &json!({"command": "whoami"}),
            false,
            false
        ));
        assert!(!pm_restarted.allows_routine_ui(
            RiskClass::Overwrite,
            "act",
            &json!({"overwrite": true}),
            true,
            false
        ));
        assert!(!pm_restarted.allows_routine_ui(
            RiskClass::BrowserWrite,
            "browser_act",
            &json!({"steps": [{"tool": "click", "target": "Go"}]}),
            false,
            true // tainted_hint!
        ));
        assert!(!pm_restarted.allows_routine_ui(
            RiskClass::BrowserWrite,
            "browser_act",
            &json!({"steps": [{"tool": "click", "target": "Place Order"}]}),
            false,
            false // payment!
        ));
        assert!(!pm_restarted.allows_routine_ui(
            RiskClass::BrowserWrite,
            "browser_act",
            &json!({"steps": [{"tool": "click", "target": "Send Email"}]}),
            false,
            false // external comm!
        ));

        // Revocation switches back to AskEachSession and clears session grant.
        pm_restarted.revoke_all().unwrap();
        assert_eq!(pm_restarted.mode(), UiPermissionMode::AskEachSession);
        assert!(!pm_restarted.allows_routine_ui(
            RiskClass::DesktopWrite,
            "act",
            &json!({"steps": [{"tool": "click", "target": "Go"}]}),
            false,
            false
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn denied_instruction_cannot_retry_via_alternative_tool_until_fresh_instruction() {
        let dir = std::env::temp_dir().join(format!(
            "fastuse-deny-latch-{}-{}",
            std::process::id(),
            fsutil::random_hex(4).unwrap()
        ));
        fsutil::private_dir(&dir).unwrap();
        let pm = PermissionManager::load_from(&dir.join("permissions.json"));

        assert!(pm.check_instruction_not_denied(Some("inst-42")).is_ok());
        pm.record_instruction_denial("inst-42", "browser_act", "user clicked Deny");

        // Retrying with `act`, `terminal`, or `coordinate` on same `inst-42` is hard-blocked!
        let err = pm
            .check_instruction_not_denied(Some("inst-42"))
            .unwrap_err();
        assert!(err.contains("alternative tool retries are forbidden"));
        assert!(pm.check_instruction_not_denied(Some("inst-42")).is_err());

        // Different fresh instruction succeeds.
        assert!(pm.check_instruction_not_denied(Some("inst-43")).is_ok());

        // Explicit fresh instruction reset clears inst-42.
        pm.clear_instruction_denial("inst-42");
        assert!(pm.check_instruction_not_denied(Some("inst-42")).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_credential_manager_roundtrip_and_cleanup() {
        let key = format!("test_key_{}", std::process::id());
        credentials::store_secret(&key, "ephemeral_test_value_123").unwrap();
        let got = credentials::read_secret(&key).unwrap();
        assert_eq!(got.as_deref(), Some("ephemeral_test_value_123"));
        assert!(credentials::delete_secret(&key).unwrap());
        assert_eq!(credentials::read_secret(&key).unwrap(), None);
    }
}
