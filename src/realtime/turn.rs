//! Turn epoch tracking, `<150 ms` barge-in coordinator, AMBIGUOUS tool guard,
//! ConfirmCard preservation, and strict voice approval code verification.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::control::{CancelToken, RequestRegistry, TaskControl};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolDispatchState {
    Dispatched,
    Ambiguous,
    Completed,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct DispatchedTool {
    pub call_id: String,
    pub epoch: u64,
    pub tool: String,
    pub mutating: bool,
    pub state: ToolDispatchState,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct BargeInReport {
    pub new_epoch: u64,
    pub audio_stop_ms: f64,
    pub guide_clear_ms: f64,
    pub provider_cancel_ms: f64,
    pub total_ms: f64,
    pub marked_ambiguous: Vec<String>,
    pub preserved_confirm_card: bool,
}

pub struct BargeInHooks<'a> {
    pub stop_audio: &'a mut dyn FnMut() -> u64, // returns played_ms
    pub clear_guide: &'a mut dyn FnMut(),
    pub cancel_provider: &'a mut dyn FnMut(Option<&str>, u64),
}

pub struct TurnEpoch {
    epoch: AtomicU64,
    task_ctrl: Arc<TaskControl>,
    req_reg: Arc<RequestRegistry>,
    active_turn_token: Mutex<CancelToken>,
    active_item_id: Mutex<Option<String>>,
    active_req_keys: Mutex<Vec<(u64, String)>>,
    dispatched: Mutex<HashMap<String, DispatchedTool>>,
    pending_confirm_card: Mutex<Option<String>>,
}

impl TurnEpoch {
    pub fn new(task_ctrl: Arc<TaskControl>, req_reg: Arc<RequestRegistry>) -> Self {
        let initial_tok = task_ctrl.child_token();
        Self {
            epoch: AtomicU64::new(1),
            task_ctrl,
            req_reg,
            active_turn_token: Mutex::new(initial_tok),
            active_item_id: Mutex::new(None),
            active_req_keys: Mutex::new(Vec::new()),
            dispatched: Mutex::new(HashMap::new()),
            pending_confirm_card: Mutex::new(None),
        }
    }

    pub fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub fn current_token(&self) -> CancelToken {
        self.active_turn_token
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| self.task_ctrl.child_token())
    }

    /// Mint a fresh child `CancelToken` linked to `TaskControl` for a new turn.
    #[allow(dead_code)]
    pub fn begin_turn(&self) -> (u64, CancelToken) {
        let next = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let tok = self.task_ctrl.child_token();
        if let Ok(mut g) = self.active_turn_token.lock() {
            *g = tok.clone();
        }
        if let Ok(mut item) = self.active_item_id.lock() {
            *item = None;
        }
        (next, tok)
    }

    pub fn set_active_item_id(&self, item_id: Option<String>) {
        if let Ok(mut g) = self.active_item_id.lock() {
            *g = item_id;
        }
    }

    #[allow(dead_code)]
    pub fn active_item_id(&self) -> Option<String> {
        self.active_item_id.lock().ok().and_then(|g| g.clone())
    }

    pub fn register_tool_request(
        &self,
        epoch: u64,
        req_id: String,
        token: CancelToken,
        on_cancel: Option<crate::control::CancelHook>,
    ) -> bool {
        if epoch != self.current_epoch() {
            token.cancel("stale turn epoch");
            return false;
        }
        self.req_reg.register(req_id.clone(), token, on_cancel);
        if let Ok(mut g) = self.active_req_keys.lock() {
            g.push((epoch, req_id));
        }
        true
    }

    pub fn unregister_tool_request(&self, req_id: &str) {
        self.req_reg.unregister(req_id);
        if let Ok(mut g) = self.active_req_keys.lock() {
            g.retain(|(_, id)| id != req_id);
        }
    }

    /// Returns `true` only if `tool_epoch` matches the active epoch and turn token is live.
    pub fn should_dispatch_tool(&self, tool_epoch: u64) -> bool {
        tool_epoch == self.current_epoch() && !self.current_token().is_cancelled()
    }

    pub fn mark_dispatched(&self, call_id: &str, epoch: u64, tool: &str, mutating: bool) {
        if let Ok(mut g) = self.dispatched.lock() {
            g.insert(
                call_id.to_string(),
                DispatchedTool {
                    call_id: call_id.to_string(),
                    epoch,
                    tool: tool.to_string(),
                    mutating,
                    state: ToolDispatchState::Dispatched,
                },
            );
        }
    }

    pub fn mark_completed(&self, call_id: &str) {
        if let Ok(mut g) = self.dispatched.lock() {
            if let Some(entry) = g.get_mut(call_id) {
                if entry.state == ToolDispatchState::Dispatched {
                    entry.state = ToolDispatchState::Completed;
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn tool_state(&self, call_id: &str) -> Option<ToolDispatchState> {
        self.dispatched
            .lock()
            .ok()
            .and_then(|g| g.get(call_id).map(|t| t.state.clone()))
    }

    /// Already-dispatched mutating tools must NEVER be replayed after interruption.
    pub fn mark_ambiguous_if_dispatched(&self, call_id: &str) -> bool {
        if let Ok(mut g) = self.dispatched.lock() {
            if let Some(entry) = g.get_mut(call_id) {
                if entry.mutating && entry.state == ToolDispatchState::Dispatched {
                    entry.state = ToolDispatchState::Ambiguous;
                    return true;
                }
            }
        }
        false
    }

    pub fn set_pending_confirm_card(&self, card_id: Option<String>) {
        if let Ok(mut g) = self.pending_confirm_card.lock() {
            *g = card_id;
        }
    }

    pub fn pending_confirm_card(&self) -> Option<String> {
        self.pending_confirm_card
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }

    /// Execute strict barge-in sequence targeting `<150 ms` total:
    /// 1. `audio_stop` (`<15 ms`)
    /// 2. Advance epoch, cancel child token + epoch requests, mark in-flight mutating tools `AMBIGUOUS`
    /// 3. `guide_clear` (`<30 ms`) — preserves any pending `ConfirmCard`!
    /// 4. `provider_cancel` (`<50 ms`)
    pub fn barge_in(&self, reason: &str, hooks: &mut BargeInHooks<'_>) -> BargeInReport {
        let t_total = Instant::now();

        // 1. Immediate audio flush.
        let t_audio = Instant::now();
        let played_ms = (hooks.stop_audio)();
        let audio_stop_ms = t_audio.elapsed().as_secs_f64() * 1000.0;

        // 2. Advance epoch & cancel old turn child token (NEVER cancels parent TaskControl!).
        let prev_epoch = self.epoch.fetch_add(1, Ordering::AcqRel);
        let new_epoch = prev_epoch + 1;
        let old_tok = self.active_turn_token.lock().ok().map(|mut g| {
            let next_tok = self.task_ctrl.child_token();
            std::mem::replace(&mut *g, next_tok)
        });
        if let Some(tok) = old_tok {
            tok.cancel(reason);
        }

        let keys_to_cancel: Vec<String> = self
            .active_req_keys
            .lock()
            .ok()
            .map(|mut g| {
                let mut out = Vec::new();
                g.retain(|(ep, id)| {
                    if *ep <= prev_epoch {
                        out.push(id.clone());
                        false
                    } else {
                        true
                    }
                });
                out
            })
            .unwrap_or_default();
        for k in keys_to_cancel {
            self.req_reg.cancel_by_id(&k, reason);
        }

        let mut marked_ambiguous = Vec::new();
        if let Ok(mut g) = self.dispatched.lock() {
            for entry in g.values_mut() {
                if entry.epoch <= prev_epoch
                    && entry.mutating
                    && entry.state == ToolDispatchState::Dispatched
                {
                    entry.state = ToolDispatchState::Ambiguous;
                    marked_ambiguous.push(entry.call_id.clone());
                }
            }
        }

        let old_item = self.active_item_id.lock().ok().and_then(|mut g| g.take());

        // 3. Clear Guide Mode cues (NEVER dismisses pending ConfirmCard!).
        let t_guide = Instant::now();
        (hooks.clear_guide)();
        let guide_clear_ms = t_guide.elapsed().as_secs_f64() * 1000.0;
        let preserved_confirm_card = self.pending_confirm_card().is_some();

        // 4. Cancel remote provider response + truncate at played_ms.
        let t_prov = Instant::now();
        (hooks.cancel_provider)(old_item.as_deref(), played_ms);
        let provider_cancel_ms = t_prov.elapsed().as_secs_f64() * 1000.0;

        let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        BargeInReport {
            new_epoch,
            audio_stop_ms,
            guide_clear_ms,
            provider_cancel_ms,
            total_ms,
            marked_ambiguous,
            preserved_confirm_card,
        }
    }
}

/// Short spoken approval code challenge for non-overwrite voice approvals.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct ApprovalChallenge {
    pub approval_id: String,
    pub code: String,
    pub is_overwrite: bool,
    pub expires_at_ms: u64,
}

#[allow(dead_code)]
impl ApprovalChallenge {
    pub fn generate(
        approval_id: impl Into<String>,
        is_overwrite: bool,
        expires_at_ms: u64,
    ) -> Self {
        let hex = crate::fsutil::random_hex(3).unwrap_or_else(|_| "a7c9e1".into());
        Self {
            approval_id: approval_id.into(),
            code: hex[..4].to_ascii_uppercase(),
            is_overwrite,
            expires_at_ms,
        }
    }
}

/// Strictly validates voice-based approval.
///
/// Security invariants:
/// - `is_overwrite == true` is **card-click-only** — voice NEVER approves overwrites.
/// - Requires active PTT/mic session (never ambient speakers).
/// - Loose `"yes"` / `"approve"` / `"ok"` NEVER approves without the matching challenge code.
#[allow(dead_code)]
pub fn evaluate_voice_approval(
    challenge: &ApprovalChallenge,
    transcript: &str,
    ptt_active: bool,
    now_ms: u64,
) -> Result<bool, &'static str> {
    if challenge.is_overwrite {
        return Err("overwrite requires explicit card-click approval; voice approval forbidden");
    }
    if now_ms > challenge.expires_at_ms {
        return Err("approval challenge expired");
    }
    if !ptt_active {
        return Err("voice approval requires active PTT/mic session");
    }
    let want = challenge.code.trim().to_ascii_uppercase();
    if want.len() < 4 {
        return Err("approval challenge code too short");
    }
    let tokens: Vec<String> = transcript
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_ascii_uppercase())
        .collect();
    if tokens.iter().any(|t| t == &want) {
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn barge_in_meets_latency_budget_preserves_card_and_marks_ambiguous() {
        let ctrl = TaskControl::new("live-task-1");
        let reg = Arc::new(RequestRegistry::default());
        let turn = TurnEpoch::new(ctrl.clone(), reg.clone());
        let (ep1, tok1) = turn.begin_turn();
        turn.set_active_item_id(Some("item-42".into()));
        turn.set_pending_confirm_card(Some("card-overwrite-9".into()));

        let req_cancelled = Arc::new(AtomicBool::new(false));
        let rc2 = req_cancelled.clone();
        assert!(turn.register_tool_request(
            ep1,
            "call-mut".into(),
            tok1.clone(),
            Some(Box::new(move |_| rc2.store(true, Ordering::SeqCst))),
        ));
        turn.mark_dispatched("call-mut", ep1, "browser_act", true);

        let mut stopped_audio = false;
        let mut cleared_guide = false;
        let mut cancelled_item: Option<String> = None;
        let mut cancelled_ms = 0u64;

        let mut hooks = BargeInHooks {
            stop_audio: &mut || {
                stopped_audio = true;
                320
            },
            clear_guide: &mut || {
                cleared_guide = true;
            },
            cancel_provider: &mut |item, ms| {
                cancelled_item = item.map(String::from);
                cancelled_ms = ms;
            },
        };

        let report = turn.barge_in("user spoke", &mut hooks);
        assert!(stopped_audio && cleared_guide);
        assert_eq!(cancelled_item.as_deref(), Some("item-42"));
        assert_eq!(cancelled_ms, 320);
        assert!(
            report.audio_stop_ms < 15.0,
            "audio_stop_ms={}",
            report.audio_stop_ms
        );
        assert!(
            report.guide_clear_ms < 30.0,
            "guide_clear_ms={}",
            report.guide_clear_ms
        );
        assert!(
            report.provider_cancel_ms < 50.0,
            "provider_cancel_ms={}",
            report.provider_cancel_ms
        );
        assert!(report.total_ms < 150.0, "total_ms={}", report.total_ms);

        // Stale epoch tool dropped, dispatched mutating tool marked AMBIGUOUS (never replayed!).
        assert!(!turn.should_dispatch_tool(ep1));
        assert!(turn.should_dispatch_tool(report.new_epoch));
        assert_eq!(
            turn.tool_state("call-mut"),
            Some(ToolDispatchState::Ambiguous)
        );
        assert_eq!(report.marked_ambiguous, vec!["call-mut"]);
        assert!(tok1.is_cancelled());
        assert!(req_cancelled.load(Ordering::SeqCst));

        // ConfirmCard preserved across passive barge-in; parent TaskControl NOT cancelled!
        assert!(report.preserved_confirm_card);
        assert_eq!(
            turn.pending_confirm_card().as_deref(),
            Some("card-overwrite-9")
        );
        assert!(!ctrl.token().is_cancelled());

        // Parent TaskControl stop DOES cancel active child turn token.
        let active_child = turn.current_token();
        ctrl.request_stop("user stopped session");
        assert!(active_child.is_cancelled());
    }

    #[test]
    fn voice_approval_blocks_overwrite_ambient_and_bare_yes() {
        let now = 10_000;
        let ow = ApprovalChallenge {
            approval_id: "a1".into(),
            code: "4F9A".into(),
            is_overwrite: true,
            expires_at_ms: now + 30_000,
        };
        assert!(evaluate_voice_approval(&ow, "approve 4F9A", true, now).is_err());

        let normal = ApprovalChallenge {
            approval_id: "a2".into(),
            code: "7B2C".into(),
            is_overwrite: false,
            expires_at_ms: now + 30_000,
        };
        assert!(evaluate_voice_approval(&normal, "approve 7B2C", false, now).is_err());
        assert!(!evaluate_voice_approval(&normal, "yes", true, now).unwrap());
        assert!(!evaluate_voice_approval(&normal, "approve", true, now).unwrap());
        assert!(evaluate_voice_approval(&normal, "approve 7B2C", true, now + 31_000).is_err());
        assert!(evaluate_voice_approval(&normal, "approve 7b2c", true, now).unwrap());
    }
}
