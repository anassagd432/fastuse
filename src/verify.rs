//! Self-Healing Verification Engine, Bounded Recovery Ladder, Visual Luma Diffing,
//! Duplicate-Irreversible-Action Guard, and Crash-Safe Resumable Checkpoints.
//!
//! Safety invariants:
//! - Every important action carries an objective expected outcome (`ExpectedOutcome`).
//! - Never blindly repeats an action that may have already succeeded.
//! - Never automatically replays ambiguous payments, messages, submissions, deletions, or overwrites.
//! - Durable SQLite checkpoints allow long-running workflows to resume cleanly after a process
//!   crash or restart without re-executing completed steps.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::fsutil;
use crate::imaging::Frame;
use crate::platform::diff_tree;

/// Operations that must NEVER be automatically replayed if their outcome is ambiguous.
pub fn is_irreversible_step(tool: &str, step: &Value) -> bool {
    if matches!(
        tool,
        "delete_workflow" | "terminal" | "shell" | "exec" | "file_write" | "write_file"
    ) {
        return true;
    }
    if step
        .get("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || step
            .get("irreversible")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return true;
    }
    let s = step.to_string().to_ascii_lowercase();
    const IRREVERSIBLE_KEYWORDS: &[&str] = &[
        "submit_payment",
        "place order",
        "pay now",
        "buy now",
        "send email",
        "send message",
        "publish",
        "delete ",
        "remove ",
        "confirm purchase",
    ];
    IRREVERSIBLE_KEYWORDS.iter().any(|k| s.contains(k))
}

#[derive(Clone, Debug)]
pub enum ExpectedOutcome {
    TreeChanged,
    TextAppeared(String),
    TextDisappeared(String),
    UrlContains(String),
    ScrollMoved,
    FileCompleted { path: PathBuf, min_bytes: u64 },
    VisualChanged { min_luma_mae: f32 },
}

#[derive(Clone)]
pub struct PrePostState<'a> {
    pub before_tree: &'a str,
    pub after_tree: &'a str,
    pub before_url: Option<&'a str>,
    pub after_url: Option<&'a str>,
    pub action_log: &'a str,
    pub before_frame: Option<&'a Frame>,
    pub after_frame: Option<&'a Frame>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerificationStatus {
    Verified(String),
    Unverified(String),
}

/// Compare before-and-after state across DOM/UIA trees, URLs, scroll telemetry, visual frames,
/// and filesystem artifacts.
pub fn verify_outcome(expect: &ExpectedOutcome, st: &PrePostState<'_>) -> VerificationStatus {
    match expect {
        ExpectedOutcome::TreeChanged => {
            let diff = diff_tree(st.before_tree, st.after_tree);
            if !diff.starts_with("(no UI change") {
                VerificationStatus::Verified("semantic UI/DOM state changed".into())
            } else {
                VerificationStatus::Unverified("UI/DOM tree did not change after action".into())
            }
        }
        ExpectedOutcome::TextAppeared(want) => {
            let wl = want.to_lowercase();
            if st.after_tree.to_lowercase().contains(&wl) {
                VerificationStatus::Verified(format!("verified text '{want}' present"))
            } else {
                VerificationStatus::Unverified(format!("expected text '{want}' did not appear"))
            }
        }
        ExpectedOutcome::TextDisappeared(gone) => {
            let gl = gone.to_lowercase();
            if !st.after_tree.to_lowercase().contains(&gl) {
                VerificationStatus::Verified(format!("verified text '{gone}' dismissed"))
            } else {
                VerificationStatus::Unverified(format!("text '{gone}' is still present"))
            }
        }
        ExpectedOutcome::UrlContains(sub) => {
            let sl = sub.to_lowercase();
            if st.after_url.is_some_and(|u| u.to_lowercase().contains(&sl)) {
                VerificationStatus::Verified(format!("verified URL contains '{sub}'"))
            } else {
                VerificationStatus::Unverified(format!(
                    "URL {:?} does not contain '{sub}'",
                    st.after_url
                ))
            }
        }
        ExpectedOutcome::ScrollMoved => {
            let log_lc = st.action_log.to_ascii_lowercase();
            if log_lc.contains("moved=true")
                || (log_lc.contains("scrolltop:") && !log_lc.contains("delta=0"))
                || !diff_tree(st.before_tree, st.after_tree).starts_with("(no UI change")
            {
                VerificationStatus::Verified("verified scroll container moved".into())
            } else {
                VerificationStatus::Unverified("scroll position did not move".into())
            }
        }
        ExpectedOutcome::FileCompleted { path, min_bytes } => match std::fs::metadata(path) {
            Ok(m) if m.is_file() && m.len() >= (*min_bytes).max(1) => VerificationStatus::Verified(
                format!("verified file {} ({} bytes)", path.display(), m.len()),
            ),
            _ => VerificationStatus::Unverified(format!(
                "file {} missing or incomplete",
                path.display()
            )),
        },
        ExpectedOutcome::VisualChanged { min_luma_mae } => {
            if let (Some(bf), Some(af)) = (st.before_frame, st.after_frame) {
                let mae = frame_luma_mae(bf, af);
                if mae >= *min_luma_mae {
                    VerificationStatus::Verified(format!("visual luma delta MAE={mae:.2}"))
                } else {
                    VerificationStatus::Unverified(format!(
                        "visual frame unchanged (MAE={mae:.2} < {min_luma_mae:.2})"
                    ))
                }
            } else {
                VerificationStatus::Unverified("missing before/after visual frames".into())
            }
        }
    }
}

/// Fast downsampled luma mean-absolute-error (`0.0..=255.0`) between two BGRA frames.
pub fn frame_luma_mae(a: &Frame, b: &Frame) -> f32 {
    if a.w == 0 || a.h == 0 || b.w == 0 || b.h == 0 {
        return 0.0;
    }
    let grid = 32usize;
    let mut sum = 0.0f32;
    let mut count = 0usize;
    for gy in 0..grid {
        for gx in 0..grid {
            let ax = (gx * a.w / grid).min(a.w - 1);
            let ay = (gy * a.h / grid).min(a.h - 1);
            let bx = (gx * b.w / grid).min(b.w - 1);
            let by = (gy * b.h / grid).min(b.h - 1);
            let ai = (ay * a.w + ax) * 4;
            let bi = (by * b.w + bx) * 4;
            if ai + 2 < a.bgra.len() && bi + 2 < b.bgra.len() {
                let la = 0.114 * a.bgra[ai] as f32
                    + 0.587 * a.bgra[ai + 1] as f32
                    + 0.299 * a.bgra[ai + 2] as f32;
                let lb = 0.114 * b.bgra[bi] as f32
                    + 0.587 * b.bgra[bi + 1] as f32
                    + 0.299 * b.bgra[bi + 2] as f32;
                sum += (la - lb).abs();
                count += 1;
            }
        }
    }
    if count == 0 {
        0.0
    } else {
        sum / count as f32
    }
}

/// Bounded Self-Healing Recovery Strategy selected when a non-irreversible step fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Unexpected modal / dialog / cookie / preview popup is covering the target -> dismiss it safely.
    DismissUnexpectedDialog { close_target: String },
    /// Stale token or DOM/UIA layout changed -> refresh tree & match via fallback semantic selectors.
    RefreshAndRelocateTarget,
    /// Target may be below fold / lazy-loaded -> scroll container and retry resolution.
    ScrollToReveal { direction: &'static str },
    /// Semantic pattern unsupported -> fall back to Layer-3 local WinRT OCR / spatial click.
    AlternateDeliveryMechanism,
    /// Irreversible / ambiguous or retry budget exhausted -> halt safely without duplicate side effects.
    StopSafely { reason: String },
}

/// Diagnose failure cause from error text & live UI/DOM tree and choose the safest bounded recovery.
pub fn select_recovery_action(
    tool: &str,
    step: &Value,
    error_msg: &str,
    live_tree: &str,
    attempt_1based: usize,
    max_attempts: usize,
    was_dispatched: bool,
) -> RecoveryAction {
    if is_irreversible_step(tool, step) && was_dispatched {
        return RecoveryAction::StopSafely {
            reason: "refusing automatic retry of dispatched irreversible operation".into(),
        };
    }
    let err_lc = error_msg.to_ascii_lowercase();
    if err_lc.contains("ambiguous") {
        return RecoveryAction::StopSafely {
            reason: "action outcome is ambiguous; halting to prevent duplicate side effects".into(),
        };
    }
    if attempt_1based > max_attempts {
        return RecoveryAction::StopSafely {
            reason: format!("bounded recovery limit ({max_attempts}) reached: {error_msg}"),
        };
    }

    // 1. Check if an unexpected modal/dialog appeared in the live tree (Acceptance Test #12).
    let tree_lc = live_tree.to_ascii_lowercase();
    let has_dialog = tree_lc.contains("dialog")
        || tree_lc.contains("modal")
        || tree_lc.contains("popup")
        || err_lc.contains("covers it")
        || err_lc.contains("obscured");
    if has_dialog && attempt_1based == 1 {
        for btn in ["Close", "Dismiss", "Got it", "Not now", "Cancel", "×"] {
            if tree_lc.contains(&btn.to_ascii_lowercase()) {
                return RecoveryAction::DismissUnexpectedDialog {
                    close_target: format!("Button:{btn}"),
                };
            }
        }
        return RecoveryAction::DismissUnexpectedDialog {
            close_target: "key:Escape".into(),
        };
    }

    // 2. Stale element reference or layout shift (Acceptance Test #13).
    if (err_lc.contains("stale")
        || err_lc.contains("navigated")
        || err_lc.contains("no element")
        || err_lc.contains("no visible element"))
        && attempt_1based == 1
    {
        return RecoveryAction::RefreshAndRelocateTarget;
    }

    // 3. Offscreen / lazy-loaded list element.
    if (err_lc.contains("no visible element")
        || err_lc.contains("no element")
        || err_lc.contains("offscreen"))
        && attempt_1based == 2
    {
        return RecoveryAction::ScrollToReveal { direction: "down" };
    }

    // 4. Final bounded attempt: alternate Layer-3 OCR / background message mechanism.
    if attempt_1based <= max_attempts {
        return RecoveryAction::AlternateDeliveryMechanism;
    }

    RecoveryAction::StopSafely {
        reason: error_msg.to_string(),
    }
}

// ---------------------------------------------------------------------------------------------
// Crash-Safe Resumable Workflow Checkpoints (Acceptance Test #14)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct WorkflowCheckpoint {
    pub workflow_id: String,
    pub goal: String,
    pub steps: Vec<Value>,
    pub next_step_index: usize,
    pub completed_outputs: Vec<Value>,
    pub status: String, // "running" | "interrupted" | "completed" | "failed"
    pub updated_at_ms: u64,
}

impl WorkflowCheckpoint {
    pub fn to_json(&self) -> Value {
        json!({
            "workflow_id": self.workflow_id,
            "goal": self.goal,
            "total_steps": self.steps.len(),
            "next_step_index": self.next_step_index,
            "completed_count": self.completed_outputs.len(),
            "status": self.status,
            "updated_at_ms": self.updated_at_ms,
        })
    }
}

pub struct CheckpointStore {
    conn: Mutex<Connection>,
}

impl CheckpointStore {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fsutil::private_dir(parent)?;
            }
        }
        let conn = Connection::open(path)
            .map_err(|e| format!("open checkpoint sqlite {}: {e}", path.display()))?;
        let _ = conn.busy_timeout(std::time::Duration::from_millis(2500));
        let s = Self {
            conn: Mutex::new(conn),
        };
        s.init()?;
        Ok(s)
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| e.to_string())?;
        let s = Self {
            conn: Mutex::new(conn),
        };
        s.init()?;
        Ok(s)
    }

    fn init(&self) -> Result<(), String> {
        let g = self
            .conn
            .lock()
            .map_err(|_| "checkpoint mutex poisoned".to_string())?;
        g.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS workflow_checkpoints (
                 workflow_id TEXT PRIMARY KEY,
                 goal TEXT NOT NULL,
                 steps_json TEXT NOT NULL,
                 next_step_index INTEGER NOT NULL,
                 completed_outputs_json TEXT NOT NULL,
                 status TEXT NOT NULL,
                 updated_at_ms INTEGER NOT NULL
             );",
        )
        .map_err(|e| format!("init checkpoint schema: {e}"))
    }

    pub fn create_or_update(&self, cp: &WorkflowCheckpoint) -> Result<(), String> {
        let g = self
            .conn
            .lock()
            .map_err(|_| "checkpoint mutex poisoned".to_string())?;
        let steps_s = serde_json::to_string(&cp.steps).map_err(|e| e.to_string())?;
        let outs_s = serde_json::to_string(&cp.completed_outputs).map_err(|e| e.to_string())?;
        g.execute(
            "INSERT INTO workflow_checkpoints
               (workflow_id, goal, steps_json, next_step_index, completed_outputs_json, status, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(workflow_id) DO UPDATE SET
               next_step_index = excluded.next_step_index,
               completed_outputs_json = excluded.completed_outputs_json,
               status = excluded.status,
               updated_at_ms = excluded.updated_at_ms",
            params![
                cp.workflow_id,
                cp.goal,
                steps_s,
                cp.next_step_index as i64,
                outs_s,
                cp.status,
                fsutil::now_ms() as i64
            ],
        )
        .map_err(|e| format!("save checkpoint: {e}"))?;
        Ok(())
    }

    pub fn load(&self, workflow_id: &str) -> Result<Option<WorkflowCheckpoint>, String> {
        let g = self
            .conn
            .lock()
            .map_err(|_| "checkpoint mutex poisoned".to_string())?;
        let mut stmt = g
            .prepare(
                "SELECT workflow_id, goal, steps_json, next_step_index, completed_outputs_json, status, updated_at_ms
                 FROM workflow_checkpoints WHERE workflow_id = ?1",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(params![workflow_id])
            .map_err(|e| e.to_string())?;
        let Some(row) = rows.next().map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let steps_s: String = row.get(2).map_err(|e| e.to_string())?;
        let outs_s: String = row.get(4).map_err(|e| e.to_string())?;
        Ok(Some(WorkflowCheckpoint {
            workflow_id: row.get(0).map_err(|e| e.to_string())?,
            goal: row.get(1).map_err(|e| e.to_string())?,
            steps: serde_json::from_str(&steps_s).unwrap_or_default(),
            next_step_index: row.get::<_, i64>(3).unwrap_or(0).max(0) as usize,
            completed_outputs: serde_json::from_str(&outs_s).unwrap_or_default(),
            status: row.get(5).map_err(|e| e.to_string())?,
            updated_at_ms: row.get::<_, i64>(6).unwrap_or(0).max(0) as u64,
        }))
    }

    /// Execute (or resume after restart!) a multi-step checkpointed workflow, persisting
    /// completion after each verified step so completed steps are NEVER re-executed on resume.
    pub fn run_or_resume<F>(
        &self,
        workflow_id: &str,
        goal: &str,
        initial_steps: &[Value],
        mut exec_step: F,
    ) -> Result<WorkflowCheckpoint, String>
    where
        F: FnMut(usize, &Value) -> Result<Value, String>,
    {
        let mut cp = match self.load(workflow_id)? {
            Some(existing) => existing,
            None => {
                let fresh = WorkflowCheckpoint {
                    workflow_id: workflow_id.to_string(),
                    goal: goal.to_string(),
                    steps: initial_steps.to_vec(),
                    next_step_index: 0,
                    completed_outputs: Vec::new(),
                    status: "running".into(),
                    updated_at_ms: fsutil::now_ms(),
                };
                self.create_or_update(&fresh)?;
                fresh
            }
        };

        if cp.status == "completed" {
            return Ok(cp);
        }
        cp.status = "running".into();
        self.create_or_update(&cp)?;

        while cp.next_step_index < cp.steps.len() {
            let idx = cp.next_step_index;
            let step = cp.steps[idx].clone();
            match exec_step(idx, &step) {
                Ok(out) => {
                    cp.completed_outputs.push(out);
                    cp.next_step_index = idx + 1;
                    cp.updated_at_ms = fsutil::now_ms();
                    self.create_or_update(&cp)?;
                }
                Err(e) => {
                    cp.status = "interrupted".into();
                    cp.updated_at_ms = fsutil::now_ms();
                    let _ = self.create_or_update(&cp);
                    return Err(e);
                }
            }
        }

        cp.status = "completed".into();
        cp.updated_at_ms = fsutil::now_ms();
        self.create_or_update(&cp)?;
        Ok(cp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_ladder_dismisses_dialogs_relocates_layout_changes_and_never_replays_irreversible() {
        // 1. Unexpected dialog blocking target -> DismissUnexpectedDialog (Acceptance #12)
        let tree_with_modal =
            "- Dialog \"Newsletter\"\n  - [0] Button \"Dismiss\"\n  - [1] Textbox \"Email\"";
        let r1 = select_recovery_action(
            "browser_act",
            &json!({"tool": "click", "target": "Download"}),
            "another element covers it",
            tree_with_modal,
            1,
            3,
            false,
        );
        assert_eq!(
            r1,
            RecoveryAction::DismissUnexpectedDialog {
                close_target: "Button:Dismiss".into()
            }
        );

        // 2. Webpage layout change / stale token -> RefreshAndRelocateTarget (Acceptance #13)
        let r2 = select_recovery_action(
            "browser_act",
            &json!({"tool": "click", "element_token": "s1:4"}),
            "stale element reference after DOM mutation",
            "- [0] Button \"Save\"",
            1,
            3,
            false,
        );
        assert_eq!(r2, RecoveryAction::RefreshAndRelocateTarget);

        // 3. Dispatched payment / irreversible step -> NEVER auto-replayed!
        let r_pay = select_recovery_action(
            "browser_act",
            &json!({"tool": "click", "target": "Place Order"}),
            "network timeout",
            "",
            1,
            3,
            true,
        );
        assert!(matches!(r_pay, RecoveryAction::StopSafely { .. }));
    }

    #[test]
    fn checkpoint_store_resumes_after_simulated_crash_without_repeating_completed_steps() {
        let dir = std::env::temp_dir().join(format!(
            "fastuse-cp-test-{}-{}",
            std::process::id(),
            fsutil::random_hex(4).unwrap()
        ));
        fsutil::private_dir(&dir).unwrap();
        let db = dir.join("checkpoints.db");

        let steps = vec![
            json!({"step": "prepare_dir"}),
            json!({"step": "download_part_1"}),
            json!({"step": "download_part_2"}),
            json!({"step": "verify_archive"}),
        ];

        // First process run: succeeds on steps 0 and 1, then "crashes/interrupts" on step 2!
        let mut executed_run1 = Vec::new();
        {
            let store1 = CheckpointStore::open(&db).unwrap();
            let res = store1.run_or_resume("wf-course-99", "Course sync", &steps, |idx, _s| {
                executed_run1.push(idx);
                if idx == 2 {
                    Err("simulated process crash mid-workflow".into())
                } else {
                    Ok(json!({"done": idx}))
                }
            });
            assert!(res.is_err());
        }
        assert_eq!(executed_run1, vec![0, 1, 2]);

        // Second process run (re-opened from disk after restart): MUST start at step 2, never re-running 0 or 1!
        let mut executed_run2 = Vec::new();
        {
            let store2 = CheckpointStore::open(&db).unwrap();
            let final_cp = store2
                .run_or_resume("wf-course-99", "Course sync", &steps, |idx, _s| {
                    executed_run2.push(idx);
                    Ok(json!({"done": idx}))
                })
                .unwrap();
            assert_eq!(final_cp.status, "completed");
            assert_eq!(final_cp.completed_outputs.len(), 4);
        }
        assert_eq!(
            executed_run2,
            vec![2, 3],
            "restarted workflow must resume strictly from step 2 without repeating 0 or 1"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
