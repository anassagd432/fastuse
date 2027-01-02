//! Single live worker. A stopped worker must release its device before reconnecting.
use super::*;
use std::sync::atomic::Ordering::SeqCst;
static MIC: AtomicBool = AtomicBool::new(true);
pub fn running() -> bool {
    RUNNING.load(SeqCst)
}
pub fn mic() -> bool {
    MIC.load(SeqCst)
}
static RUNNING: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);
static INPUT: Mutex<Option<String>> = Mutex::new(None);
static NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());
pub fn submit(text: String) {
    *INPUT.lock().unwrap() = Some(text)
}
pub fn typed() -> Option<String> {
    INPUT.lock().unwrap().take()
}
pub fn text_only() -> bool {
    TEXT.load(SeqCst)
}
pub fn cancelled() -> bool {
    RUNNING.load(SeqCst) && CANCEL.load(SeqCst)
}
pub fn ready() {
    if RUNNING.load(SeqCst) && !cancelled() {
        event(30)
    }
}
pub fn show(s: &str) {
    if RUNNING.load(SeqCst) && !cancelled() {
        note(&mut NOTES.lock().unwrap(), s)
    }
}
pub fn drain(out: &mut Vec<String>) -> bool {
    let mut list = NOTES.lock().unwrap();
    let changed = !list.is_empty();
    for s in list.drain(..).rev() {
        note(out, &s)
    }
    changed
}
pub fn stop() {
    CANCEL.store(true, SeqCst);
    typed();
    NOTES.lock().unwrap().clear();
}
pub fn start(provider: &'static str, take: bool, mic: bool) -> bool {
    if RUNNING.swap(true, SeqCst) {
        return false;
    }
    CANCEL.store(false, SeqCst);
    MIC.store(mic, SeqCst);
    std::thread::spawn(move || {
        let rc = if let Ok(p) = crate::platform::win::WinPlatform::new() {
            let Ok(mut srv) = crate::server::Server::with_config(
                Box::new(p),
                crate::server::ServerConfig {
                    interactive_confirm_card: true,
                    ..Default::default()
                },
            ) else {
                typed();
                event(31);
                RUNNING.store(false, SeqCst);
                return;
            };
            srv.run_live_cli(&[
                "--provider".into(),
                provider.into(),
                "--mode".into(),
                if take { "takeover" } else { "guide" }.into(),
            ])
        } else {
            1
        };
        typed();
        if !cancelled() {
            event(if rc == 0 { 32 } else { 31 })
        }
        RUNNING.store(false, SeqCst);
    });
    true
}

pub fn configured(provider: &str) -> bool {
    let key = |k| std::env::var(k).is_ok_and(|s| !s.trim().is_empty());
    let openai = key("OPENAI_API_KEY");
    let gemini = key("GEMINI_API_KEY") || key("GOOGLE_API_KEY");
    match provider {
        "openai" => openai || key("FASTUSE_API_KEY"),
        "gemini" => gemini,
        _ => openai || gemini,
    }
}
