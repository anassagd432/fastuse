//! Windows turn ownership. Never put UIA, browser waits or consent on the audio thread.
use super::*;
use crate::platform::win::capsule::voice;
use std::sync::mpsc::{self, Receiver, SyncSender};

pub(super) enum Work {
    Context(bool),
    Call {
        epoch: u64,
        id: String,
        name: String,
        args: Value,
        mode: SessionMode,
    },
}
type Frame = Option<(Vec<u8>, usize, usize)>;
pub(super) enum Reply {
    Context(String, Frame),
    Tool(u64, String, String, Result<Value, String>),
}
pub(super) fn worker(
    mut hooks: LiveHostHooks,
    deps: LiveDeps,
    turn: Arc<TurnEpoch>,
) -> (SyncSender<Work>, Receiver<Reply>) {
    let (tx, rx) = mpsc::sync_channel(4);
    let (out, results) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(job) = rx.recv() {
            if deps.task_ctrl.token().is_cancelled() {
                break;
            }
            let reply = match job {
                Work::Context(visual) => Reply::Context(
                    (hooks.read_tree)().unwrap_or_default(),
                    if visual {
                        (hooks.capture_frame)().ok().flatten()
                    } else {
                        None
                    },
                ),
                Work::Call {
                    epoch,
                    id,
                    name,
                    args,
                    mode,
                } => {
                    let tok = turn.current_token();
                    if !turn.should_dispatch_tool(epoch)
                        || !turn.register_tool_request(epoch, id.clone(), tok.clone(), None)
                    {
                        continue;
                    }
                    let res = (|| {
                        tok.check()?;
                        // The server gates every expanded browser/desktop step, including
                        // actual tab taint and the session permission. Don't ask twice.
                        if !matches!(name.as_str(), "browser_act" | "act")
                            || args["tainted_hint"] == true
                        {
                            authorize_tool_call(
                                &deps,
                                &turn,
                                deps.task_ctrl.task_id(),
                                &id,
                                &name,
                                &args,
                                args["tainted_hint"] == true,
                            )?;
                        }
                        tok.check()?;
                        if !turn.should_dispatch_tool(epoch) {
                            return Err("Turn cancelled".into());
                        }
                        turn.mark_dispatched(&id, epoch, &name, !is_read_only_tool(&name));
                        match name.as_str() {
                            "guide_show" => {
                                (hooks.show_guide)(parse_guide_cues(&args, &deps.redactor));
                                Ok(json!({"ok":true}))
                            }
                            "guide_clear" => {
                                (hooks.clear_guide)();
                                Ok(json!({"ok":true}))
                            }
                            _ => (hooks.dispatch_tool)(&name, &args, mode, epoch, &tok),
                        }
                    })();
                    turn.unregister_tool_request(&id);
                    if res.is_ok() {
                        turn.mark_completed(&id)
                    } else {
                        turn.mark_ambiguous_if_dispatched(&id);
                    }
                    Reply::Tool(epoch, id, name, res)
                }
            };
            if out.send(reply).is_err() {
                break;
            }
        }
        (hooks.clear_guide)();
    });
    (tx, results)
}

#[derive(Default)]
pub(super) struct Guard {
    pub blocked: bool,
    pub busy: bool,
    pub speaking: bool,
    pub context: bool,
    pub muted: bool,
    seen: std::collections::HashSet<String>,
    fragments: String,
    last: String,
    repeated: bool,
}
impl Guard {
    pub fn fresh(&mut self) {
        self.blocked = false;
        self.busy = false;
        self.speaking = false;
        self.seen.clear();
        self.fragments.clear();
        self.last.clear();
        self.repeated = false;
    }
    pub fn accept(&mut self, name: &str, a: &Value) -> bool {
        if self.blocked || self.busy || self.speaking {
            return false;
        }
        let mut key = a.clone();
        if let Some(obj) = key.as_object_mut() {
            obj.remove("request_id");
            obj.remove("state_id");
        }
        if !is_read_only_tool(name)
            && (key["steps"].as_array().is_some_and(|steps| {
                steps.iter().any(|s| {
                    let k = s["key"]
                        .as_str()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .replace([' ', '-'], "");
                    matches!(
                        k.as_str(),
                        "ctrl+w" | "control+w" | "cmd+w" | "ctrlw" | "ctrl+f4"
                    )
                })
            }) || self.seen.len() >= 32
                || !self.seen.insert(format!("{name}{key}")))
        {
            return false;
        }
        self.busy = true;
        true
    }
    pub fn caption(&mut self, txt: &str, done: bool, text: bool) -> Option<String> {
        if self.blocked || self.speaking || self.repeated {
            return None;
        }
        if !done {
            if self.fragments.len() < 4096 {
                self.fragments.push_str(txt)
            }
            return None;
        }
        let fragments = std::mem::take(&mut self.fragments);
        let line = if txt.trim().is_empty() {
            fragments.trim()
        } else {
            txt.trim()
        };
        if line.is_empty() {
            return None;
        }
        if line == self.last {
            self.repeated = true;
            return None;
        }
        self.last = line.to_string();
        if text {
            return Some(line.into());
        }
        line.strip_prefix("[note]").map(|t| t.trim().to_owned())
    }
    pub fn quiet(&self) -> bool {
        self.blocked || self.speaking || self.repeated || voice::text_only() || voice::cancelled()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn queued_and_late_retry_need_fresh_instruction() {
        let mut g = Guard::default();
        let a = json!({"steps":[{"tool":"close_tab","tab":9}]});
        assert!(g.accept("browser_act", &a));
        assert!(!g.accept("browser_act", &a));
        g.busy = false;
        g.blocked = true;
        assert!(!g.accept(
            "browser_act",
            &json!({"steps":[{"tool":"close_tab","tab":8}]})
        ));
        assert!(g.quiet());
        assert_eq!(g.caption("Closing…", true, true), None);
        g.fresh();
        assert!(!g.accept(
            "act",
            &json!({"steps":[{"tool":"press_key","key":"Ctrl+W"}]})
        ));
        assert!(g.accept("browser_act", &a));
    }
    #[test]
    fn text_once_and_intentional_notes() {
        let mut g = Guard::default();
        assert_eq!(g.caption("one", false, true), None);
        assert_eq!(g.caption(" two", false, true), None);
        assert_eq!(g.caption("", true, true).as_deref(), Some("one two"));
        assert_eq!(g.caption("one two", true, true), None);
        g.fresh();
        assert_eq!(g.caption("Hi", true, false), None);
        assert_eq!(
            g.caption("[note] Read step 2", true, false).as_deref(),
            Some("Read step 2")
        );
    }
}
