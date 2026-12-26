//! Per-target LRU `state_id` freshness guard and persistent SHA-256 idempotency helpers.

use std::collections::VecDeque;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::fsutil;
use crate::store::{IdempotencyRow, IdempotencyState, TaskStore};

pub const DEFAULT_TARGET_LRU: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TargetKey {
    DesktopWindow(i64),
    BrowserTab(i64),
}

impl TargetKey {
    pub fn prefix(&self) -> String {
        match self {
            TargetKey::DesktopWindow(wid) => format!("d-w{wid}-s"),
            TargetKey::BrowserTab(tid) => format!("b-t{tid}-s"),
        }
    }

    pub fn format_state_id(&self, seq: u64) -> String {
        format!("{}{}", self.prefix(), seq)
    }

    pub fn parse_state_id(state_id: &str) -> Result<(TargetKey, u64), StateError> {
        if let Some(rest) = state_id.strip_prefix("d-w") {
            let (wid_s, seq_s) = rest
                .split_once("-s")
                .ok_or_else(|| StateError::Malformed(state_id.into()))?;
            let wid = wid_s
                .parse::<i64>()
                .map_err(|_| StateError::Malformed(state_id.into()))?;
            let seq = seq_s
                .parse::<u64>()
                .map_err(|_| StateError::Malformed(state_id.into()))?;
            Ok((TargetKey::DesktopWindow(wid), seq))
        } else if let Some(rest) = state_id.strip_prefix("b-t") {
            let (tid_s, seq_s) = rest
                .split_once("-s")
                .ok_or_else(|| StateError::Malformed(state_id.into()))?;
            let tid = tid_s
                .parse::<i64>()
                .map_err(|_| StateError::Malformed(state_id.into()))?;
            let seq = seq_s
                .parse::<u64>()
                .map_err(|_| StateError::Malformed(state_id.into()))?;
            Ok((TargetKey::BrowserTab(tid), seq))
        } else {
            Err(StateError::Malformed(state_id.into()))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StateError {
    Malformed(String),
    WrongTarget { expected: TargetKey, got: TargetKey },
    UnknownTarget(TargetKey),
    Stale { expected_seq: u64, got_seq: u64 },
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StateError::Malformed(s) => write!(f, "malformed state_id '{s}'"),
            StateError::WrongTarget { expected, got } => {
                write!(
                    f,
                    "state_id target mismatch: expected {expected:?}, got {got:?}"
                )
            }
            StateError::UnknownTarget(t) => {
                write!(f, "no snapshot recorded (or evicted) for {t:?}")
            }
            StateError::Stale {
                expected_seq,
                got_seq,
            } => write!(
                f,
                "stale state_id: expected seq {expected_seq}, got {got_seq}"
            ),
        }
    }
}

#[derive(Clone, Debug)]
struct Entry {
    key: TargetKey,
    seq: u64,
    fingerprint: Option<String>,
}

/// Per-target LRU snapshot tracker replacing the global `snap: u64` invalidator.
pub struct StateGuard {
    cap: usize,
    entries: VecDeque<Entry>,
}

impl Default for StateGuard {
    fn default() -> Self {
        Self::new(DEFAULT_TARGET_LRU)
    }
}

impl StateGuard {
    pub fn new(capacity: usize) -> Self {
        Self {
            cap: capacity.max(1),
            entries: VecDeque::new(),
        }
    }

    /// Mint the next monotonic `state_id` for `target`, touching LRU order.
    ///
    /// Reading window B never invalidates window A's `state_id`.
    pub fn issue(&mut self, target: TargetKey, fingerprint: Option<&str>) -> String {
        let next_seq = if let Some(pos) = self.entries.iter().position(|e| e.key == target) {
            let mut e = self.entries.remove(pos).unwrap();
            e.seq += 1;
            e.fingerprint = fingerprint.map(String::from);
            let seq = e.seq;
            self.entries.push_back(e);
            seq
        } else {
            if self.entries.len() >= self.cap {
                self.entries.pop_front();
            }
            self.entries.push_back(Entry {
                key: target,
                seq: 1,
                fingerprint: fingerprint.map(String::from),
            });
            1
        };
        target.format_state_id(next_seq)
    }

    /// Validate that `state_id` matches `target` and is still the latest snapshot.
    pub fn check_state_id(&self, target: TargetKey, state_id: &str) -> Result<(), StateError> {
        let (parsed_target, got_seq) = TargetKey::parse_state_id(state_id)?;
        if parsed_target != target {
            return Err(StateError::WrongTarget {
                expected: target,
                got: parsed_target,
            });
        }
        let Some(entry) = self.entries.iter().find(|e| e.key == target) else {
            return Err(StateError::UnknownTarget(target));
        };
        if entry.seq != got_seq {
            return Err(StateError::Stale {
                expected_seq: entry.seq,
                got_seq,
            });
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn current_fingerprint(&self, target: TargetKey) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.key == target)
            .and_then(|e| e.fingerprint.as_deref())
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Canonicalize JSON (recursively sorted object keys) so digest ignores map iteration order.
fn canonicalize_json(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::with_capacity(map.len());
            for k in keys {
                out.insert(k.clone(), canonicalize_json(&map[k]));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

/// Compute SHA-256 hex digest of `(tool, target, canonical_args)`.
pub fn request_sha256(tool: &str, target: Option<&str>, args: &Value) -> String {
    let canon = serde_json::json!({
        "tool": tool,
        "target": target,
        "args": canonicalize_json(args),
    });
    let bytes = serde_json::to_vec(&canon).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    fsutil::hex_encode(&digest)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdempotencyCheck {
    Acquired,
    Replay {
        response_json: Option<String>,
    },
    InFlight,
    Ambiguous,
    Conflict {
        existing_sha256: String,
        new_sha256: String,
    },
}

/// Atomically acquire an idempotency slot before dispatching a side-effecting step.
///
/// Refuses replay on `Ambiguous`, `InFlight`, or SHA-256 request `Conflict`.
pub fn begin_idempotent(
    store: &dyn TaskStore,
    idem_key: &str,
    task_id: Option<&str>,
    target_key: Option<&str>,
    tool: &str,
    req_sha256: &str,
    now_ms: u64,
) -> Result<IdempotencyCheck, String> {
    let row = IdempotencyRow {
        idem_key: idem_key.to_string(),
        task_id: task_id.map(String::from),
        target_key: target_key.map(String::from),
        tool: tool.to_string(),
        request_sha256: req_sha256.to_string(),
        state: IdempotencyState::InFlight,
        response_json: None,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
    };
    if store.insert_idempotency(&row)? {
        return Ok(IdempotencyCheck::Acquired);
    }
    let Some(existing) = store.get_idempotency(idem_key)? else {
        return Err(format!(
            "idempotency key '{idem_key}' vanished during check"
        ));
    };
    if existing.request_sha256 != req_sha256 {
        return Ok(IdempotencyCheck::Conflict {
            existing_sha256: existing.request_sha256,
            new_sha256: req_sha256.to_string(),
        });
    }
    match existing.state {
        IdempotencyState::Succeeded | IdempotencyState::Failed => Ok(IdempotencyCheck::Replay {
            response_json: existing.response_json,
        }),
        IdempotencyState::InFlight => Ok(IdempotencyCheck::InFlight),
        IdempotencyState::Ambiguous => Ok(IdempotencyCheck::Ambiguous),
    }
}

/// Transition an `in_flight` ledger row to `succeeded`, `failed`, or `ambiguous`.
pub fn finish_idempotent(
    store: &dyn TaskStore,
    idem_key: &str,
    state: IdempotencyState,
    response_json: Option<&str>,
    now_ms: u64,
) -> Result<(), String> {
    store.update_idempotency(idem_key, state, response_json, now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SqliteStore;
    use serde_json::json;

    #[test]
    fn per_target_lru_isolates_windows_and_evicts_oldest() {
        let mut guard = StateGuard::new(16);
        let w1 = TargetKey::DesktopWindow(101);
        let t1 = TargetKey::BrowserTab(5);

        let id_w1_a = guard.issue(w1, Some("fp1"));
        let id_t1_a = guard.issue(t1, Some("fp-tab"));
        assert_eq!(id_w1_a, "d-w101-s1");
        assert_eq!(id_t1_a, "b-t5-s1");

        // Reading tab 5 does NOT invalidate window 101.
        assert!(guard.check_state_id(w1, &id_w1_a).is_ok());
        assert!(guard.check_state_id(t1, &id_t1_a).is_ok());
        assert!(matches!(
            guard.check_state_id(w1, &id_t1_a),
            Err(StateError::WrongTarget { .. })
        ));

        let id_w1_b = guard.issue(w1, Some("fp2"));
        assert_eq!(id_w1_b, "d-w101-s2");
        assert!(matches!(
            guard.check_state_id(w1, &id_w1_a),
            Err(StateError::Stale {
                expected_seq: 2,
                got_seq: 1
            })
        ));

        // Insert 15 more distinct windows (total 17) -> oldest target (`t1`) evicted.
        for wid in 200..215 {
            guard.issue(TargetKey::DesktopWindow(wid), None);
        }
        assert_eq!(guard.len(), 16);
        assert!(matches!(
            guard.check_state_id(t1, &id_t1_a),
            Err(StateError::UnknownTarget(_))
        ));
        assert!(guard.check_state_id(w1, &id_w1_b).is_ok());
    }

    #[test]
    fn idempotency_ledger_conflict_and_ambiguous_never_replay() {
        let store = SqliteStore::open_in_memory().unwrap();
        let d1 = request_sha256("browser_act", Some("b-t1-s1"), &json!({"b": 2, "a": 1}));
        let d2 = request_sha256("browser_act", Some("b-t1-s1"), &json!({"a": 1, "b": 2}));
        assert_eq!(d1, d2);

        assert_eq!(
            begin_idempotent(
                &store,
                "ik-1",
                None,
                Some("b-t1-s1"),
                "browser_act",
                &d1,
                10
            )
            .unwrap(),
            IdempotencyCheck::Acquired
        );
        // Same key while in flight -> InFlight (do NOT replay).
        assert_eq!(
            begin_idempotent(
                &store,
                "ik-1",
                None,
                Some("b-t1-s1"),
                "browser_act",
                &d1,
                11
            )
            .unwrap(),
            IdempotencyCheck::InFlight
        );
        // Same key with different body -> Conflict.
        let d_other = request_sha256("browser_act", Some("b-t1-s1"), &json!({"a": 999}));
        assert!(matches!(
            begin_idempotent(
                &store,
                "ik-1",
                None,
                Some("b-t1-s1"),
                "browser_act",
                &d_other,
                12
            )
            .unwrap(),
            IdempotencyCheck::Conflict { .. }
        ));
        // Mark ambiguous -> Ambiguous (never auto-replayed).
        finish_idempotent(&store, "ik-1", IdempotencyState::Ambiguous, None, 13).unwrap();
        assert_eq!(
            begin_idempotent(
                &store,
                "ik-1",
                None,
                Some("b-t1-s1"),
                "browser_act",
                &d1,
                14
            )
            .unwrap(),
            IdempotencyCheck::Ambiguous
        );

        // Succeeded row replays stored response.
        begin_idempotent(
            &store,
            "ik-2",
            None,
            Some("b-t1-s1"),
            "browser_act",
            &d1,
            20,
        )
        .unwrap();
        finish_idempotent(
            &store,
            "ik-2",
            IdempotencyState::Succeeded,
            Some("{\"ok\":true}"),
            21,
        )
        .unwrap();
        assert_eq!(
            begin_idempotent(
                &store,
                "ik-2",
                None,
                Some("b-t1-s1"),
                "browser_act",
                &d1,
                22
            )
            .unwrap(),
            IdempotencyCheck::Replay {
                response_json: Some("{\"ok\":true}".into())
            }
        );
    }
}
