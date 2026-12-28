//! Layer 1 Deterministic Multilingual Intent Router (`< 30 ms` target; `< 1 ms` typical).
//!
//! Recognizes high-frequency local desktop, browser, task-steering, media, and memory commands
//! without invoking an LLM, across:
//! - English
//! - French
//! - Arabic (Modern Standard & Moroccan Darija script)
//! - Moroccan Darija (Latin / Arabizi)
//! - Code-switched mixed utterances (e.g. `"7ell Brave, va au premier onglet, w scroll ltaht on the left"`)
//!
//! Strict contextual validation ensures ambiguous, multi-step conditional, or sensitive commands
//! fall back cleanly to Layer 2/4 reasoning (`IntentResolution::FallbackToReasoning`).
#![allow(dead_code)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Instant;

use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabSelector {
    First,
    Last,
    Index1Based(usize),
    Next,
    Previous,
}

impl TabSelector {
    pub fn as_str(&self) -> String {
        match self {
            TabSelector::First => "first".into(),
            TabSelector::Last => "last".into(),
            TabSelector::Index1Based(i) => format!("index:{i}"),
            TabSelector::Next => "next".into(),
            TabSelector::Previous => "previous".into(),
        }
    }

    /// Zero-based index for extension `switch_tab` (`0` = first, `-1` = last).
    pub fn to_tab_index(self) -> Option<i32> {
        match self {
            TabSelector::First => Some(0),
            TabSelector::Last => Some(-1),
            TabSelector::Index1Based(n) if n >= 1 => Some((n as i32) - 1),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelRegion {
    Left,
    Right,
    Sidebar,
    Main,
    Active,
}

impl PanelRegion {
    pub fn as_str(&self) -> &'static str {
        match self {
            PanelRegion::Left => "left",
            PanelRegion::Right => "right",
            PanelRegion::Sidebar => "sidebar",
            PanelRegion::Main => "main",
            PanelRegion::Active => "active",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollDir {
    Up,
    Down,
    Left,
    Right,
}

impl ScrollDir {
    pub fn as_str(&self) -> &'static str {
        match self {
            ScrollDir::Up => "up",
            ScrollDir::Down => "down",
            ScrollDir::Left => "left",
            ScrollDir::Right => "right",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryOp {
    Back,
    Forward,
    Reload,
}

impl HistoryOp {
    pub fn as_str(&self) -> &'static str {
        match self {
            HistoryOp::Back => "back",
            HistoryOp::Forward => "forward",
            HistoryOp::Reload => "reload",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaOp {
    PlayPause,
    MuteToggle,
    NextTrack,
    PrevTrack,
}

impl MediaOp {
    pub fn as_str(&self) -> &'static str {
        match self {
            MediaOp::PlayPause => "play_pause",
            MediaOp::MuteToggle => "mute_toggle",
            MediaOp::NextTrack => "next_track",
            MediaOp::PrevTrack => "prev_track",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskSteerOp {
    StopAll,
    PauseAll,
    ResumeAll,
    StopWorkerOrdinal(usize), // 1-based ordinal ("stop only the second task")
    PauseWorkerOrdinal(usize), // 1-based ordinal
    ResumeWorkerOrdinal(usize), // 1-based ordinal
    PauseRole(String),        // e.g. "download"
    ResumeRole(String),       // e.g. "research"
    StopRole(String),
    AdjustTargetCount(usize), // "actually download the last three"
    AbortPendingSend,         // "wait, don't send it"
    ContinueInBackground,     // "keep doing that while I work"
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryIntentOp {
    RememberLastHow,
    RepeatYesterdayOrLast { hint: Option<String> },
    AlwaysSaveInFolder { folder: Option<String> },
    ForgetLastWorkflow { name: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalIntent {
    OpenApp {
        app_query: String,
        canonical_exe: Option<&'static str>,
    },
    SwitchWindow {
        query: Option<String>,
        other_window: bool,
    },
    SelectBrowserTab {
        selector: TabSelector,
        browser_hint: Option<String>,
    },
    ScrollPanel {
        direction: ScrollDir,
        region: PanelRegion,
        amount: i32,
    },
    NavigateHistory {
        op: HistoryOp,
    },
    MediaControl {
        op: MediaOp,
    },
    FocusSearchField,
    SafeShortcut {
        keys: String,
    },
    SteerTasks {
        ops: Vec<TaskSteerOp>,
    },
    Memory(MemoryIntentOp),
    Compound(Vec<LocalIntent>),
}

impl LocalIntent {
    pub fn to_json(&self) -> Value {
        match self {
            LocalIntent::OpenApp {
                app_query,
                canonical_exe,
            } => json!({
                "kind": "open_app",
                "app_query": app_query,
                "canonical_exe": canonical_exe,
            }),
            LocalIntent::SwitchWindow {
                query,
                other_window,
            } => json!({
                "kind": "switch_window",
                "query": query,
                "other_window": other_window,
            }),
            LocalIntent::SelectBrowserTab {
                selector,
                browser_hint,
            } => json!({
                "kind": "select_browser_tab",
                "selector": selector.as_str(),
                "tab_index": selector.to_tab_index(),
                "browser_hint": browser_hint,
            }),
            LocalIntent::ScrollPanel {
                direction,
                region,
                amount,
            } => json!({
                "kind": "scroll_panel",
                "direction": direction.as_str(),
                "region": region.as_str(),
                "amount": amount,
            }),
            LocalIntent::NavigateHistory { op } => json!({
                "kind": "navigate_history",
                "op": op.as_str(),
            }),
            LocalIntent::MediaControl { op } => json!({
                "kind": "media_control",
                "op": op.as_str(),
            }),
            LocalIntent::FocusSearchField => json!({"kind": "focus_search"}),
            LocalIntent::SafeShortcut { keys } => json!({
                "kind": "safe_shortcut",
                "keys": keys,
            }),
            LocalIntent::SteerTasks { ops } => json!({
                "kind": "steer_tasks",
                "ops": ops.iter().map(|o| format!("{o:?}")).collect::<Vec<_>>(),
            }),
            LocalIntent::Memory(m) => json!({
                "kind": "memory",
                "op": format!("{m:?}"),
            }),
            LocalIntent::Compound(items) => json!({
                "kind": "compound",
                "steps": items.iter().map(LocalIntent::to_json).collect::<Vec<_>>(),
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntentResolution {
    Matched {
        intent: LocalIntent,
        parse_us: u64,
        detected_languages: Vec<&'static str>,
    },
    FallbackToReasoning {
        reason: String,
        parse_us: u64,
    },
}

/// Conversational & window-disambiguation context retained across fast turns
/// (enables `"No, the other window"` and `"Actually download the last three"` without restarting).
pub struct IntentContext {
    recent_window_candidates: Mutex<VecDeque<i64>>,
    last_selected_window: Mutex<Option<i64>>,
    last_download_count: Mutex<usize>,
}

impl Default for IntentContext {
    fn default() -> Self {
        Self {
            recent_window_candidates: Mutex::new(VecDeque::with_capacity(8)),
            last_selected_window: Mutex::new(None),
            last_download_count: Mutex::new(2),
        }
    }
}

impl IntentContext {
    pub fn record_window_candidates(&self, selected: i64, alternates: &[i64]) {
        if let Ok(mut last) = self.last_selected_window.lock() {
            *last = Some(selected);
        }
        if let Ok(mut q) = self.recent_window_candidates.lock() {
            q.clear();
            for &id in alternates {
                if id != selected && !q.contains(&id) {
                    q.push_back(id);
                }
            }
            q.push_back(selected);
        }
    }

    /// Pick the next alternate window when the user says `"No, the other window"`.
    pub fn cycle_other_window(&self, current_visible: &[i64]) -> Option<i64> {
        let cur = self.last_selected_window.lock().ok().and_then(|g| *g);
        if let Ok(mut q) = self.recent_window_candidates.lock() {
            while let Some(candidate) = q.pop_front() {
                if Some(candidate) != cur && current_visible.contains(&candidate) {
                    q.push_back(candidate);
                    if let Ok(mut last) = self.last_selected_window.lock() {
                        *last = Some(candidate);
                    }
                    return Some(candidate);
                }
            }
        }
        current_visible
            .iter()
            .copied()
            .find(|&id| Some(id) != cur)
            .inspect(|&picked| {
                if let Ok(mut last) = self.last_selected_window.lock() {
                    *last = Some(picked);
                }
            })
    }

    pub fn update_download_count(&self, count: usize) {
        if let Ok(mut g) = self.last_download_count.lock() {
            *g = count;
        }
    }

    pub fn last_download_count(&self) -> usize {
        self.last_download_count.lock().map(|g| *g).unwrap_or(2)
    }
}

/// Normalize French accents, Arabic Alef/Ya/Taa-Marbuta/diacritics, and punctuation into clean
/// lowercase tokens for sub-millisecond multilingual matching.
pub fn normalize_multilingual(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let mapped = match ch {
            'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => {
                Some('a')
            }
            'Ç' | 'ç' => Some('c'),
            'È' | 'É' | 'Ê' | 'Ë' | 'è' | 'é' | 'ê' | 'ë' => Some('e'),
            'Ì' | 'Í' | 'Î' | 'Ï' | 'ì' | 'í' | 'î' | 'ï' => Some('i'),
            'Ñ' | 'ñ' => Some('n'),
            'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'ò' | 'ó' | 'ô' | 'õ' | 'ö' => Some('o'),
            'Ù' | 'Ú' | 'Û' | 'Ü' | 'ù' | 'ú' | 'û' | 'ü' => Some('u'),
            // Arabic normalization
            'أ' | 'إ' | 'آ' => Some('ا'),
            'ة' => Some('ه'),
            'ى' => Some('ي'),
            '\u{0640}' | '\u{064B}'..='\u{065F}' => None, // tatweel & harakat
            ',' | ';' | '.' | '!' | '?' | '،' | '؛' | '؟' | '"' | '\'' | '’' | '(' | ')' => {
                Some(' ')
            }
            other => {
                for lc in other.to_lowercase() {
                    out.push(lc);
                }
                continue;
            }
        };
        if let Some(c) = mapped {
            out.push(c);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn detect_languages(norm: &str) -> Vec<&'static str> {
    let mut langs = Vec::new();
    if norm.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c)) {
        langs.push("ar");
    }
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.iter().any(|w| {
        matches!(
            *w,
            "7ell"
                | "fta7"
                | "rj3"
                | "rje3"
                | "loor"
                | "lor"
                | "lwl"
                | "lewel"
                | "lkher"
                | "lakhor"
                | "ltaht"
                | "lt7t"
                | "lfo9"
                | "7bes"
                | "hbes"
                | "kmel"
                | "kemmel"
                | "ghir"
                | "39el"
                | "3qel"
                | "nsa"
                | "blati"
                | "matssifetch"
                | "b7al"
                | "lbar7"
                | "tani"
                | "talt"
                | "sir"
                | "f"
                | "w"
        )
    }) {
        langs.push("ary-darija");
    }
    if words.iter().any(|w| {
        matches!(
            *w,
            "ouvre"
                | "ouvrir"
                | "va"
                | "aller"
                | "premier"
                | "dernier"
                | "onglet"
                | "fenetre"
                | "autre"
                | "gauche"
                | "droite"
                | "haut"
                | "bas"
                | "defiler"
                | "arrete"
                | "seulement"
                | "deuxieme"
                | "tache"
                | "reprends"
                | "attends"
                | "retiens"
                | "oublie"
                | "hier"
        )
    }) {
        langs.push("fr");
    }
    if words.iter().any(|w| {
        matches!(
            *w,
            "open"
                | "switch"
                | "go"
                | "first"
                | "last"
                | "tab"
                | "window"
                | "other"
                | "scroll"
                | "left"
                | "right"
                | "down"
                | "up"
                | "back"
                | "forward"
                | "stop"
                | "pause"
                | "continue"
                | "remember"
                | "forget"
                | "actually"
                | "wait"
        )
    }) {
        langs.push("en");
    }
    if langs.is_empty() {
        langs.push("und");
    }
    langs
}

/// Classify a user utterance into a deterministic Layer-1 `LocalIntent` or fall back to reasoning.
pub fn classify_intent(raw: &str) -> IntentResolution {
    let t0 = Instant::now();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return IntentResolution::FallbackToReasoning {
            reason: "empty command".into(),
            parse_us: t0.elapsed().as_micros() as u64,
        };
    }
    if trimmed.chars().count() > 220 {
        return IntentResolution::FallbackToReasoning {
            reason: "long multi-sentence specification requires planner".into(),
            parse_us: t0.elapsed().as_micros() as u64,
        };
    }

    let norm = normalize_multilingual(trimmed);
    let langs = detect_languages(&norm);

    // Priority 1: Immediate abort / safety steering ("Wait, don't send it", "blati matssifetch")
    if is_abort_send(&norm) {
        return IntentResolution::Matched {
            intent: LocalIntent::SteerTasks {
                ops: vec![TaskSteerOp::AbortPendingSend],
            },
            parse_us: t0.elapsed().as_micros() as u64,
            detected_languages: langs,
        };
    }

    // Hard exclusion: sensitive / destructive / complex research / shell goals MUST go to full policy+planner
    for sensitive in [
        "delete ",
        "remove ",
        "format ",
        "purchase",
        "buy ",
        "pay ",
        "checkout",
        "password",
        "credential",
        "powershell -",
        "cmd /c",
        "rm -rf",
        "research the best way",
        "summarize",
        "explain why",
        "compare ",
    ] {
        if norm.contains(sensitive) {
            return IntentResolution::FallbackToReasoning {
                reason: format!("complex or sensitive phrase '{sensitive}' routed to planner"),
                parse_us: t0.elapsed().as_micros() as u64,
            };
        }
    }

    // Priority 2: Task steering & mid-flight corrections (before splitting on conjunctions like `but` / `mais`)
    if let Some(ops) = try_parse_task_steering(&norm) {
        return IntentResolution::Matched {
            intent: LocalIntent::SteerTasks { ops },
            parse_us: t0.elapsed().as_micros() as u64,
            detected_languages: langs,
        };
    }

    // Priority 3: Memory & workflow learning commands
    if let Some(mem) = try_parse_memory_command(trimmed, &norm) {
        return IntentResolution::Matched {
            intent: LocalIntent::Memory(mem),
            parse_us: t0.elapsed().as_micros() as u64,
            detected_languages: langs,
        };
    }

    // Priority 4: Split compound deterministic clauses ("Open Brave, go to the first tab, and scroll down on the left")
    let clauses = split_compound_clauses(trimmed);
    if clauses.len() > 1 && clauses.len() <= 4 {
        let mut parsed = Vec::with_capacity(clauses.len());
        let mut all_ok = true;
        let mut last_opened_browser: Option<String> = None;
        for c in &clauses {
            let cn = normalize_multilingual(c);
            if cn.is_empty() {
                continue;
            }
            if let Some(mut sub) = parse_single_clause(&cn) {
                if let LocalIntent::OpenApp {
                    ref app_query,
                    canonical_exe,
                } = sub
                {
                    if matches!(
                        canonical_exe,
                        Some("brave.exe" | "chrome.exe" | "msedge.exe")
                    ) {
                        last_opened_browser = Some(app_query.clone());
                    }
                }
                if let LocalIntent::SelectBrowserTab {
                    ref mut browser_hint,
                    ..
                } = sub
                {
                    if browser_hint.is_none() {
                        *browser_hint = last_opened_browser.clone();
                    }
                }
                parsed.push(sub);
            } else {
                all_ok = false;
                break;
            }
        }
        if all_ok && !parsed.is_empty() {
            let intent = if parsed.len() == 1 {
                parsed.into_iter().next().unwrap()
            } else {
                LocalIntent::Compound(parsed)
            };
            return IntentResolution::Matched {
                intent,
                parse_us: t0.elapsed().as_micros() as u64,
                detected_languages: langs,
            };
        }
    }

    // Priority 5: Single atomic clause
    if let Some(intent) = parse_single_clause(&norm) {
        return IntentResolution::Matched {
            intent,
            parse_us: t0.elapsed().as_micros() as u64,
            detected_languages: langs,
        };
    }

    IntentResolution::FallbackToReasoning {
        reason: "unrecognized or ambiguous phrasing; falling back to semantic/model planner".into(),
        parse_us: t0.elapsed().as_micros() as u64,
    }
}

fn is_abort_send(norm: &str) -> bool {
    let has_wait_or_no = norm.contains("wait")
        || norm.contains("attends")
        || norm.contains("blati")
        || norm.contains("stop")
        || norm.contains("انتظر")
        || norm.contains("بلاتي");
    let dont_send = norm.contains("dont send")
        || norm.contains("don t send")
        || norm.contains("do not send")
        || norm.contains("nenvoie pas")
        || norm.contains("n envoie pas")
        || norm.contains("ne lenvoie pas")
        || norm.contains("matssifetch")
        || norm.contains("matsifetch")
        || norm.contains("لا ترسل")
        || norm.contains("ماتصيفطش");
    (has_wait_or_no && dont_send) || dont_send
}

fn parse_ordinal_or_count(words: &[&str]) -> Option<usize> {
    for &w in words {
        match w {
            "1" | "one" | "first" | "1st" | "un" | "premier" | "premiere" | "1er" | "lwl"
            | "lewel" | "lawel" | "واحد" | "الاول" => return Some(1),
            "2" | "two" | "second" | "2nd" | "deux" | "deuxieme" | "2e" | "tani" | "jouj"
            | "joj" | "اثنان" | "الثاني" | "جوج" => return Some(2),
            "3" | "three" | "third" | "3rd" | "trois" | "troisieme" | "3e" | "talt" | "tlata"
            | "ثلاثه" | "الثالث" | "ثلاث" => return Some(3),
            "4" | "four" | "fourth" | "4th" | "quatre" | "quatrieme" | "rabe3" | "rb3a"
            | "اربعه" | "الرابع" => return Some(4),
            "5" | "five" | "fifth" | "5th" | "cinq" | "cinquieme" | "khmsa" | "خمسه" => {
                return Some(5)
            }
            _ => {
                if let Ok(n) = w.parse::<usize>() {
                    if (1..=32).contains(&n) {
                        return Some(n);
                    }
                }
            }
        }
    }
    None
}

fn try_parse_task_steering(norm: &str) -> Option<Vec<TaskSteerOp>> {
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.is_empty() {
        return None;
    }

    // "Keep doing that while I work" / "Continue pendant que je travaille" / "kmel hadchi"
    if (norm.contains("keep doing that")
        || norm.contains("continue while i work")
        || norm.contains("pendant que je travaille")
        || norm.contains("kmel hadchi"))
        && !norm.contains("pause")
        && !norm.contains("stop")
    {
        return Some(vec![TaskSteerOp::ContinueInBackground]);
    }

    // "Actually download the last three" / "Finalement télécharge les trois derniers" / "telechargi lkhrin tlata"
    let has_correction_prefix = words.first().is_some_and(|w| {
        matches!(
            *w,
            "actually" | "instead" | "finalement" | "plutot" | "blati" | "non"
        )
    });
    let has_dl = words.iter().any(|w| {
        matches!(
            *w,
            "download" | "downloads" | "telecharge" | "telecharger" | "telechargi" | "حمل" | "نزل"
        )
    });
    if has_correction_prefix
        && has_dl
        && (norm.contains("last")
            || norm.contains("dernier")
            || norm.contains("lkher")
            || norm.contains("lkhrin"))
    {
        if let Some(n) = parse_ordinal_or_count(&words) {
            return Some(vec![TaskSteerOp::AdjustTargetCount(n)]);
        }
    }

    // Multi-role steering: "Continue the research but pause the downloads"
    if norm.contains(" but ")
        || norm.contains(" mais ")
        || norm.contains(" walakin ")
        || norm.contains(" ولكن ")
    {
        let sep = if norm.contains(" but ") {
            " but "
        } else if norm.contains(" mais ") {
            " mais "
        } else if norm.contains(" walakin ") {
            " walakin "
        } else {
            " ولكن "
        };
        let parts: Vec<&str> = norm.split(sep).collect();
        let mut ops = Vec::new();
        for p in parts {
            if let Some(mut sub) = parse_single_steer_segment(p.trim()) {
                ops.append(&mut sub);
            }
        }
        if ops.len() >= 2 {
            return Some(ops);
        }
    }

    parse_single_steer_segment(norm)
}

fn extract_role_keyword(seg: &str) -> Option<&'static str> {
    if seg.contains("research")
        || seg.contains("recherche")
        || seg.contains("ba7t")
        || seg.contains("بحث")
    {
        Some("research")
    } else if seg.contains("download") || seg.contains("telecharg") || seg.contains("تحميل") {
        Some("download")
    } else if seg.contains("monitor") || seg.contains("video") {
        Some("monitor")
    } else if seg.contains("browser") || seg.contains("navigateur") {
        Some("browser")
    } else {
        None
    }
}

fn parse_single_steer_segment(seg: &str) -> Option<Vec<TaskSteerOp>> {
    let words: Vec<&str> = seg.split_whitespace().collect();
    if words.is_empty() {
        return None;
    }
    let is_stop = words.iter().any(|w| {
        matches!(
            *w,
            "stop" | "cancel" | "arrete" | "annule" | "7bes" | "hbes" | "وقف" | "حبس"
        )
    });
    let is_pause = words
        .iter()
        .any(|w| matches!(*w, "pause" | "suspend" | "wa9ef" | "waqef"));
    let is_resume = words.iter().any(|w| {
        matches!(
            *w,
            "continue" | "resume" | "reprends" | "continuer" | "kmel" | "kemmel" | "كمل"
        )
    });
    if !is_stop && !is_pause && !is_resume {
        return None;
    }

    let mentions_all = words.iter().any(|w| {
        matches!(
            *w,
            "all" | "everything" | "tout" | "toutes" | "kolchi" | "كل"
        )
    });
    let mentions_task_or_worker = words.iter().any(|w| {
        matches!(
            *w,
            "task" | "tasks" | "worker" | "workers" | "tache" | "taches" | "خدمه" | "مهمه"
        )
    });

    if mentions_all && (mentions_task_or_worker || words.len() <= 3) {
        if is_stop {
            return Some(vec![TaskSteerOp::StopAll]);
        }
        if is_pause {
            return Some(vec![TaskSteerOp::PauseAll]);
        }
        if is_resume {
            return Some(vec![TaskSteerOp::ResumeAll]);
        }
    }

    if mentions_task_or_worker {
        if let Some(ord) = parse_ordinal_or_count(&words) {
            if is_stop {
                return Some(vec![TaskSteerOp::StopWorkerOrdinal(ord)]);
            }
            if is_pause {
                return Some(vec![TaskSteerOp::PauseWorkerOrdinal(ord)]);
            }
            if is_resume {
                return Some(vec![TaskSteerOp::ResumeWorkerOrdinal(ord)]);
            }
        }
    }

    if let Some(role) = extract_role_keyword(seg) {
        if is_pause {
            return Some(vec![TaskSteerOp::PauseRole(role.into())]);
        }
        if is_resume {
            return Some(vec![TaskSteerOp::ResumeRole(role.into())]);
        }
        if is_stop {
            return Some(vec![TaskSteerOp::StopRole(role.into())]);
        }
    }

    if words.len() <= 2 && is_stop && seg == "stop" {
        return Some(vec![TaskSteerOp::StopAll]);
    }
    None
}

fn try_parse_memory_command(raw: &str, norm: &str) -> Option<MemoryIntentOp> {
    if norm.contains("remember how you did")
        || norm.contains("remember that workflow")
        || norm.contains("retiens comment tu as fait")
        || norm.contains("souviens toi comment")
        || norm.contains("39el kifach")
        || norm.contains("3qel kifach")
        || norm.contains("تذكر كيف")
    {
        return Some(MemoryIntentOp::RememberLastHow);
    }
    if norm.contains("same thing as yesterday")
        || norm.contains("do what you did yesterday")
        || norm.contains("meme chose qu hier")
        || norm.contains("comme hier")
        || norm.contains("b7al lbar7")
        || norm.contains("نفس الشيء مثل امس")
    {
        return Some(MemoryIntentOp::RepeatYesterdayOrLast { hint: None });
    }
    if norm.contains("always save these files in")
        || norm.contains("always save files in")
        || norm.contains("toujours enregistrer ces fichiers dans")
        || norm.contains("dima سجلو")
        || norm.contains("dima khzen")
    {
        // Extract explicit path if present in raw text (e.g. C:\... or /...)
        let folder = raw
            .split_whitespace()
            .find(|tok| tok.contains(":\\") || tok.contains(":/") || tok.starts_with("~/"))
            .map(|s| s.trim_matches(['"', '\'', '.', ',']).to_string());
        return Some(MemoryIntentOp::AlwaysSaveInFolder { folder });
    }
    if norm.contains("forget that workflow")
        || norm.contains("forget the workflow")
        || norm.contains("oublie ce workflow")
        || norm.contains("nsa had workflow")
        || norm.contains("انس هذا")
    {
        return Some(MemoryIntentOp::ForgetLastWorkflow { name: None });
    }
    None
}

fn split_compound_clauses(raw: &str) -> Vec<String> {
    // Split on explicit clause separators: `,`, `;`, ` and then `, ` then `, ` puis `, ` et `, ` w `, ` ثم `
    let mut normalized = raw.replace(';', ",");
    for sep in [
        " and then ",
        " then ",
        " and ",
        " puis ",
        " et ",
        " w ",
        " و ",
        " ثم ",
    ] {
        normalized = normalized.replace(sep, ",");
    }
    normalized
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn known_app_mapping(token: &str) -> Option<(&'static str, &'static str)> {
    match token {
        "brave" | "بريف" => Some(("Brave", "brave.exe")),
        "chrome" | "google chrome" | "كروم" => Some(("Chrome", "chrome.exe")),
        "edge" | "microsoft edge" => Some(("Edge", "msedge.exe")),
        "notepad" | "bloc notes" | "bloc-notes" => Some(("Notepad", "notepad.exe")),
        "calculator" | "calc" | "calculatrice" => Some(("Calculator", "calc.exe")),
        "explorer" | "file explorer" | "explorateur" => Some(("Explorer", "explorer.exe")),
        "paint" | "mspaint" => Some(("Paint", "mspaint.exe")),
        "vscode" | "vs code" | "visual studio code" => Some(("VS Code", "code.exe")),
        "terminal" | "windows terminal" => Some(("Windows Terminal", "wt.exe")),
        _ => None,
    }
}

fn parse_single_clause(norm: &str) -> Option<LocalIntent> {
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.is_empty() {
        return None;
    }

    // 1. "No, the other window" / "Non, l'autre fenêtre" / "la window lakhor"
    if (norm.contains("other window")
        || norm.contains("autre fenetre")
        || norm.contains("window lakhor")
        || norm.contains("lfenetre lokhra")
        || norm.contains("النافذه الاخري"))
        && words.len() <= 7
    {
        return Some(LocalIntent::SwitchWindow {
            query: None,
            other_window: true,
        });
    }

    // 2. Browser tab selection: "go to the first tab", "select last tab", "va au premier onglet", "sir l tab lwl"
    let mentions_tab = words
        .iter()
        .any(|w| matches!(*w, "tab" | "onglet" | "تبويب"));
    if mentions_tab {
        let browser_hint = ["brave", "chrome", "edge"]
            .into_iter()
            .find(|b| words.contains(b))
            .map(String::from);
        if words.iter().any(|w| {
            matches!(
                *w,
                "last" | "dernier" | "derniere" | "lkher" | "lakher" | "akher" | "الاخير"
            )
        }) {
            return Some(LocalIntent::SelectBrowserTab {
                selector: TabSelector::Last,
                browser_hint,
            });
        }
        if words
            .iter()
            .any(|w| matches!(*w, "next" | "suivant" | "jay" | "التالي"))
        {
            return Some(LocalIntent::SelectBrowserTab {
                selector: TabSelector::Next,
                browser_hint,
            });
        }
        if words
            .iter()
            .any(|w| matches!(*w, "previous" | "prev" | "precedent" | "السابق"))
        {
            return Some(LocalIntent::SelectBrowserTab {
                selector: TabSelector::Previous,
                browser_hint,
            });
        }
        if let Some(idx) = parse_ordinal_or_count(&words) {
            let sel = if idx == 1 {
                TabSelector::First
            } else {
                TabSelector::Index1Based(idx)
            };
            return Some(LocalIntent::SelectBrowserTab {
                selector: sel,
                browser_hint,
            });
        }
    }

    // 3. Spatial / panel scrolling: "scroll down the list on the left", "scroll the left side", "fais defiler a gauche"
    let mentions_scroll = words
        .iter()
        .any(|w| matches!(*w, "scroll" | "defiler" | "سكرول" | "مرر"));
    if mentions_scroll {
        let dir = if words
            .iter()
            .any(|w| matches!(*w, "up" | "haut" | "lfo9" | "lfouq" | "فوق" | "اعلي"))
        {
            ScrollDir::Up
        } else if words.iter().any(|w| matches!(*w, "right" | "droite"))
            && !norm.contains("on the right")
            && !norm.contains("right side")
            && !norm.contains("right panel")
            && !norm.contains("a droite")
        {
            ScrollDir::Right
        } else {
            ScrollDir::Down
        };

        let region = if norm.contains("sidebar")
            || norm.contains("side bar")
            || norm.contains("barre laterale")
        {
            PanelRegion::Sidebar
        } else if words
            .iter()
            .any(|w| matches!(*w, "left" | "gauche" | "lisr" | "lyser" | "يسار" | "اليسار"))
        {
            PanelRegion::Left
        } else if words.iter().any(|w| {
            matches!(
                *w,
                "right" | "droite" | "limen" | "lymen" | "يمين" | "اليمين"
            )
        }) {
            PanelRegion::Right
        } else if words.iter().any(|w| matches!(*w, "main" | "principal")) {
            PanelRegion::Main
        } else {
            PanelRegion::Active
        };
        let amount = parse_ordinal_or_count(&words)
            .map(|n| (n as i32).clamp(1, 15))
            .unwrap_or(5);
        return Some(LocalIntent::ScrollPanel {
            direction: dir,
            region,
            amount,
        });
    }

    // 4. History navigation: "go back", "rj3 loor", "reviens en arriere", "go forward", "reload"
    if matches!(
        norm,
        "go back"
            | "back"
            | "navigate back"
            | "reviens"
            | "reviens en arriere"
            | "retour"
            | "rj3"
            | "rj3 loor"
            | "rj3 lor"
            | "rje3 loor"
            | "ارجع"
            | "ارجع للوراء"
    ) {
        return Some(LocalIntent::NavigateHistory {
            op: HistoryOp::Back,
        });
    }
    if matches!(
        norm,
        "go forward" | "forward" | "navigate forward" | "avance" | "page suivante" | "zid l9ddam"
    ) {
        return Some(LocalIntent::NavigateHistory {
            op: HistoryOp::Forward,
        });
    }
    if matches!(
        norm,
        "reload" | "refresh" | "refresh page" | "actualise" | "recharge la page"
    ) {
        return Some(LocalIntent::NavigateHistory {
            op: HistoryOp::Reload,
        });
    }

    // 5. Media controls: "pause media", "resume media", "play pause", "mute audio"
    if matches!(
        norm,
        "pause media"
            | "resume media"
            | "play media"
            | "pause music"
            | "resume music"
            | "pause video"
            | "resume video"
            | "7bes l video"
            | "7bes l musica"
    ) {
        return Some(LocalIntent::MediaControl {
            op: MediaOp::PlayPause,
        });
    }
    if matches!(norm, "mute media" | "unmute media" | "mute audio") {
        return Some(LocalIntent::MediaControl {
            op: MediaOp::MuteToggle,
        });
    }

    // 6. Focus search field
    if matches!(
        norm,
        "focus search"
            | "focus the search field"
            | "focus search bar"
            | "search on page"
            | "chercher sur la page"
            | "focus recherche"
    ) {
        return Some(LocalIntent::FocusSearchField);
    }

    // 7. Known safe keyboard shortcuts
    if let Some(rest) = norm
        .strip_prefix("press ")
        .or_else(|| norm.strip_prefix("shortcut "))
        .or_else(|| norm.strip_prefix("appuie sur "))
    {
        let combo = rest.trim().replace(' ', "");
        if matches!(
            combo.as_str(),
            "ctrl+f"
                | "ctrl+l"
                | "ctrl+t"
                | "ctrl+tab"
                | "ctrl+shift+tab"
                | "alt+left"
                | "alt+right"
                | "escape"
                | "esc"
        ) {
            return Some(LocalIntent::SafeShortcut { keys: combo });
        }
    }

    // 8. Switch window / focus existing app: "switch to Brave", "focus Notepad", "basculer vers Chrome"
    for prefix in [
        "switch to ",
        "focus window ",
        "focus app ",
        "activate ",
        "basculer vers ",
        "passe sur ",
    ] {
        if let Some(target) = norm.strip_prefix(prefix) {
            let t = target.trim().trim_end_matches(" window");
            if !t.is_empty() && t.split_whitespace().count() <= 4 {
                return Some(LocalIntent::SwitchWindow {
                    query: Some(t.to_string()),
                    other_window: false,
                });
            }
        }
    }

    // 9. Open application: "Open Brave", "Launch Notepad", "Ouvre Chrome", "7ell Brave", "fta7 Notepad", "افتح بريف"
    for prefix in [
        "open ",
        "launch ",
        "start ",
        "ouvre ",
        "ouvrir ",
        "lance ",
        "7ell ",
        "hell ",
        "fta7 ",
        "ftah ",
        "افتح ",
        "حل ",
    ] {
        if let Some(rest) = norm.strip_prefix(prefix) {
            let app = rest
                .trim()
                .trim_start_matches("the ")
                .trim_start_matches("application ")
                .trim_start_matches("app ")
                .trim();
            // Reject URLs, file sentences, or multi-clause descriptions
            if app.is_empty()
                || app.contains("http")
                || app.contains(".com")
                || app.contains(".org")
                || app.contains("tab")
                || app.contains("onglet")
                || app.contains("file")
                || app.contains("folder")
                || app.split_whitespace().count() > 3
            {
                return None;
            }
            if let Some((display, exe)) = known_app_mapping(app) {
                return Some(LocalIntent::OpenApp {
                    app_query: display.to_string(),
                    canonical_exe: Some(exe),
                });
            }
            // Only match single clean alphanumeric app names in Layer 1; otherwise fall back.
            if app
                .chars()
                .all(|c| c.is_alphanumeric() || c == ' ' || c == '-')
            {
                return Some(LocalIntent::OpenApp {
                    app_query: app.to_string(),
                    canonical_exe: None,
                });
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------------------------
// Safe Windows Application Discovery & Fixed-Argv Launcher (Zero Shell Interpolation)
// ---------------------------------------------------------------------------------------------

pub fn resolve_windows_app_executable(query: &str, canonical_exe: Option<&str>) -> Option<PathBuf> {
    let exe_candidates: Vec<String> = if let Some(c) = canonical_exe {
        vec![c.to_string()]
    } else {
        let clean = query.trim().to_ascii_lowercase().replace(' ', "");
        if clean.is_empty() {
            return None;
        }
        if clean.ends_with(".exe") {
            vec![clean]
        } else {
            vec![format!("{clean}.exe")]
        }
    };

    #[cfg(windows)]
    {
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
        let pfx86 =
            std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());
        let local = std::env::var("LOCALAPPDATA").unwrap_or_default();

        for exe in &exe_candidates {
            // 1. Standard system & browser install locations (sub-millisecond stat).
            let known_paths = [
                PathBuf::from(&sys_root).join("System32").join(exe),
                PathBuf::from(&sys_root).join(exe),
                PathBuf::from(&pf)
                    .join(r"BraveSoftware\Brave-Browser\Application")
                    .join(exe),
                PathBuf::from(&local)
                    .join(r"BraveSoftware\Brave-Browser\Application")
                    .join(exe),
                PathBuf::from(&pf)
                    .join(r"Google\Chrome\Application")
                    .join(exe),
                PathBuf::from(&local)
                    .join(r"Google\Chrome\Application")
                    .join(exe),
                PathBuf::from(&pfx86)
                    .join(r"Microsoft\Edge\Application")
                    .join(exe),
                PathBuf::from(&pf)
                    .join(r"Microsoft\Edge\Application")
                    .join(exe),
                PathBuf::from(&local)
                    .join(r"Programs\Microsoft VS Code")
                    .join(exe),
                PathBuf::from(&local)
                    .join(r"Microsoft\WindowsApps")
                    .join(exe),
            ];
            for kp in known_paths {
                if kp.is_file() {
                    return Some(kp);
                }
            }

            // 2. PATH directories.
            if let Ok(path_var) = std::env::var("PATH") {
                for dir in path_var.split(';').filter(|d| !d.trim().is_empty()) {
                    let candidate = Path::new(dir).join(exe);
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }

        // 3. Start Menu `.lnk` shortcut matching `query`.
        let q_lower = query.trim().to_ascii_lowercase();
        let mut start_dirs = Vec::new();
        if let Ok(appdata) = std::env::var("APPDATA") {
            start_dirs.push(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"));
        }
        if let Ok(progdata) = std::env::var("ProgramData") {
            start_dirs.push(PathBuf::from(progdata).join(r"Microsoft\Windows\Start Menu\Programs"));
        }
        for sdir in start_dirs {
            if let Some(lnk) = find_shortcut_recursive(&sdir, &q_lower, 0) {
                return Some(lnk);
            }
        }
    }

    #[cfg(not(windows))]
    {
        let _ = exe_candidates;
    }

    None
}

#[cfg(windows)]
fn find_shortcut_recursive(dir: &Path, needle_lower: &str, depth: usize) -> Option<PathBuf> {
    if depth > 3 || !dir.is_dir() {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(hit) = find_shortcut_recursive(&p, needle_lower, depth + 1) {
                return Some(hit);
            }
        } else if p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                let sl = stem.to_ascii_lowercase();
                if sl == needle_lower || sl.contains(needle_lower) {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Launch a resolved Windows executable or Start Menu `.lnk` without invoking `cmd /c` or PowerShell.
pub fn launch_resolved_app(path: &Path) -> Result<String, String> {
    #[cfg(windows)]
    {
        let is_lnk = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"));
        if is_lnk {
            #[link(name = "shell32")]
            extern "system" {
                fn ShellExecuteW(
                    hwnd: *mut std::ffi::c_void,
                    op: *const u16,
                    file: *const u16,
                    params: *const u16,
                    dir: *const u16,
                    show_cmd: i32,
                ) -> isize;
            }
            let op_w: Vec<u16> = "open\0".encode_utf16().collect();
            let file_w: Vec<u16> = path
                .to_string_lossy()
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let rc = unsafe {
                ShellExecuteW(
                    std::ptr::null_mut(),
                    op_w.as_ptr(),
                    file_w.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    1, // SW_SHOWNORMAL
                )
            };
            if rc > 32 {
                return Ok(format!("launched shortcut {}", path.display()));
            }
            return Err(format!(
                "ShellExecuteW failed ({rc}) for {}",
                path.display()
            ));
        }

        Command::new(path)
            .spawn()
            .map(|child| format!("launched {} (pid {})", path.display(), child.id()))
            .map_err(|e| format!("failed to launch {}: {e}", path.display()))
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("-a")
            .arg(path)
            .spawn()
            .map(|_| format!("launched {}", path.display()))
            .map_err(|e| format!("open -a failed: {e}"))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Command::new(path)
            .spawn()
            .map(|_| format!("launched {}", path.display()))
            .map_err(|e| format!("launch failed: {e}"))
    }
}

/// Dispatch a global Windows media key (`VK_MEDIA_PLAY_PAUSE`, `VK_VOLUME_MUTE`, etc.) in `< 1 ms`.
pub fn dispatch_media_key(op: MediaOp) -> Result<String, String> {
    #[cfg(windows)]
    {
        use std::mem::size_of;
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
            KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE,
            VK_MEDIA_PREV_TRACK, VK_VOLUME_MUTE,
        };
        let vk = match op {
            MediaOp::PlayPause => VK_MEDIA_PLAY_PAUSE,
            MediaOp::MuteToggle => VK_VOLUME_MUTE,
            MediaOp::NextTrack => VK_MEDIA_NEXT_TRACK,
            MediaOp::PrevTrack => VK_MEDIA_PREV_TRACK,
        };
        let mk = |flags: KEYBD_EVENT_FLAGS| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk.0),
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let inputs = [mk(KEYBD_EVENT_FLAGS(0)), mk(KEYEVENTF_KEYUP)];
        unsafe {
            SendInput(&inputs, size_of::<INPUT>() as i32);
        }
        Ok(format!("dispatched media key {}", op.as_str()))
    }
    #[cfg(not(windows))]
    {
        Err(format!(
            "native media key '{}' not supported on this platform",
            op.as_str()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer1_english_french_arabic_darija_and_mixed_under_30ms() {
        let t0 = Instant::now();

        // 1. Open Brave
        match classify_intent("Open Brave.") {
            IntentResolution::Matched {
                intent, parse_us, ..
            } => {
                assert!(parse_us < 30_000, "parse took {parse_us} us");
                assert_eq!(
                    intent,
                    LocalIntent::OpenApp {
                        app_query: "Brave".into(),
                        canonical_exe: Some("brave.exe"),
                    }
                );
            }
            other => panic!("expected OpenApp, got {other:?}"),
        }

        // 2. "No, the other window." (EN / FR / Darija)
        for phrase in [
            "No, the other window.",
            "Non, l'autre fenêtre.",
            "La, window lakhor",
        ] {
            match classify_intent(phrase) {
                IntentResolution::Matched { intent, .. } => {
                    assert_eq!(
                        intent,
                        LocalIntent::SwitchWindow {
                            query: None,
                            other_window: true,
                        },
                        "failed on {phrase}"
                    );
                }
                other => panic!("failed on {phrase}: {other:?}"),
            }
        }

        // 3. "Go to the first tab." & "Scroll down the list on the left."
        match classify_intent("Go to the first tab.") {
            IntentResolution::Matched { intent, .. } => {
                assert_eq!(
                    intent,
                    LocalIntent::SelectBrowserTab {
                        selector: TabSelector::First,
                        browser_hint: None,
                    }
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
        match classify_intent("Scroll down the list on the left.") {
            IntentResolution::Matched { intent, .. } => {
                assert_eq!(
                    intent,
                    LocalIntent::ScrollPanel {
                        direction: ScrollDir::Down,
                        region: PanelRegion::Left,
                        amount: 5,
                    }
                );
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 4. Acceptance Test #18: Mixed English + French + Moroccan Darija code-switched command!
        let mixed = "7ell Brave, va au premier onglet, w scroll down the list on the left";
        match classify_intent(mixed) {
            IntentResolution::Matched {
                intent,
                parse_us,
                detected_languages,
            } => {
                assert!(parse_us < 30_000);
                assert!(detected_languages.contains(&"ary-darija"));
                assert!(detected_languages.contains(&"fr"));
                assert!(detected_languages.contains(&"en"));
                assert_eq!(
                    intent,
                    LocalIntent::Compound(vec![
                        LocalIntent::OpenApp {
                            app_query: "Brave".into(),
                            canonical_exe: Some("brave.exe"),
                        },
                        LocalIntent::SelectBrowserTab {
                            selector: TabSelector::First,
                            browser_hint: Some("Brave".into()),
                        },
                        LocalIntent::ScrollPanel {
                            direction: ScrollDir::Down,
                            region: PanelRegion::Left,
                            amount: 5,
                        },
                    ])
                );
            }
            other => panic!("mixed EN+FR+Darija failed: {other:?}"),
        }

        // 5. Mid-flight task steering & natural corrections
        match classify_intent("Stop only the second task.") {
            IntentResolution::Matched { intent, .. } => {
                assert_eq!(
                    intent,
                    LocalIntent::SteerTasks {
                        ops: vec![TaskSteerOp::StopWorkerOrdinal(2)],
                    }
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
        match classify_intent("Continue the research but pause the downloads.") {
            IntentResolution::Matched { intent, .. } => {
                assert_eq!(
                    intent,
                    LocalIntent::SteerTasks {
                        ops: vec![
                            TaskSteerOp::ResumeRole("research".into()),
                            TaskSteerOp::PauseRole("download".into()),
                        ],
                    }
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
        match classify_intent("Actually download the last three.") {
            IntentResolution::Matched { intent, .. } => {
                assert_eq!(
                    intent,
                    LocalIntent::SteerTasks {
                        ops: vec![TaskSteerOp::AdjustTargetCount(3)],
                    }
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
        match classify_intent("Wait, don't send it.") {
            IntentResolution::Matched { intent, .. } => {
                assert_eq!(
                    intent,
                    LocalIntent::SteerTasks {
                        ops: vec![TaskSteerOp::AbortPendingSend],
                    }
                );
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 6. Memory commands
        match classify_intent("Remember how you did that.") {
            IntentResolution::Matched { intent, .. } => {
                assert_eq!(intent, LocalIntent::Memory(MemoryIntentOp::RememberLastHow));
            }
            other => panic!("unexpected: {other:?}"),
        }
        match classify_intent("Forget that workflow.") {
            IntentResolution::Matched { intent, .. } => {
                assert_eq!(
                    intent,
                    LocalIntent::Memory(MemoryIntentOp::ForgetLastWorkflow { name: None })
                );
            }
            other => panic!("unexpected: {other:?}"),
        }

        // 7. Ambiguous / complex / sensitive asks MUST fall back to reasoning!
        for complex in [
            "Research the best way to optimize Rust async runtimes and summarize it",
            "Purchase the pro subscription on this website",
            "Delete all old backups from my drive",
        ] {
            assert!(
                matches!(
                    classify_intent(complex),
                    IntentResolution::FallbackToReasoning { .. }
                ),
                "expected FallbackToReasoning for '{complex}'"
            );
        }

        // Total runtime for all 15+ test classifications must be well below 30 ms!
        assert!(t0.elapsed().as_millis() < 30);
    }

    #[test]
    fn intent_context_cycles_other_window_cleanly() {
        let ctx = IntentContext::default();
        ctx.record_window_candidates(101, &[101, 202, 303]);
        assert_eq!(ctx.cycle_other_window(&[101, 202, 303]), Some(202));
        assert_eq!(ctx.cycle_other_window(&[101, 202, 303]), Some(303));
    }
}
