//! Secret redaction engine and zeroized secret vault (pure Rust, ReDoS-free).

use std::fmt;
use std::sync::atomic::{compiler_fence, Ordering};
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use serde_json::Value;

const REDACTED: &str = "[REDACTED]";
const REDACTED_B64: &str = "[REDACTED:b64]";
const MAX_B64_PROBES: usize = 32;
const MAX_URL_PROBES: usize = 64;
const MAX_PROBE_LEN: usize = 4096;

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // Volatile write prevents dead-store elimination before memory release.
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// In-memory vault of literal secret byte strings, zeroized on clear and drop.
#[derive(Default)]
pub struct SecretVault {
    entries: Vec<Vec<u8>>,
}

impl fmt::Debug for SecretVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretVault")
            .field("count", &self.entries.len())
            .finish()
    }
}

#[allow(dead_code)]
impl SecretVault {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn insert(&mut self, secret: &str) {
        let trimmed = secret.trim();
        if trimmed.len() < 4 {
            return;
        }
        let bytes = trimmed.as_bytes();
        if !self.entries.iter().any(|e| e.as_slice() == bytes) {
            self.entries.push(bytes.to_vec());
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn clear(&mut self) {
        for e in &mut self.entries {
            zeroize_bytes(e);
        }
        self.entries.clear();
    }

    fn snapshot(&self) -> Vec<Vec<u8>> {
        self.entries.clone()
    }
}

impl Drop for SecretVault {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Thread-safe secret redactor combining a zeroized literal vault with structural matchers.
///
/// Catches:
/// - Registered literal secrets (from vault / environment)
/// - Known API key/token prefixes (`sk-`, `sk-proj-`, `sk-ant-`, `AIza`, `ghp_`, `gho_`,
///   `github_pat_`, `xoxb-`, `xoxp-`, `AKIA`, `ASIA`, `hf_`, `glpat-`, `SG.`, `sk_live_`, JWT)
/// - PEM private key blocks (closed or truncated)
/// - Case-insensitive `bearer ` / `basic ` tokens and auth/cookie headers
/// - Sensitive env / key-value assignments (`*_API_KEY`, `*_ACCESS_KEY`, `*_SECRET_KEY`,
///   `*_PRIVATE_KEY`, `*_TOKEN`, `*_SECRET`, `*_PASSWORD`, `AUTHORIZATION`, `COOKIE`)
/// - URL query params (`key`, `token`, `access_token`, `sig`, `signature`, `password`, `secret`)
/// - URL-encoded, base64-wrapped (bounded probe), and ANSI-split secrets
/// - Sensitive JSON keys and secret-labeled recording steps
#[derive(Clone, Default)]
pub struct Redactor {
    vault: Arc<Mutex<SecretVault>>,
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.vault.lock().map(|v| v.len()).unwrap_or(0);
        f.debug_struct("Redactor")
            .field("vault_entries", &count)
            .finish()
    }
}

impl Redactor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a redactor pre-seeded from process environment variables whose names
    /// match sensitive suffixes (`*_API_KEY`, `*_TOKEN`, etc.). Values shorter than
    /// 8 chars are ignored to avoid clobbering ordinary text.
    pub fn from_env() -> Self {
        let r = Self::new();
        for (k, v) in std::env::vars() {
            if is_sensitive_env_name(&k) && v.trim().len() >= 8 {
                r.register_secret(&v);
            }
        }
        r
    }

    pub fn register_secret(&self, secret: &str) {
        if let Ok(mut v) = self.vault.lock() {
            v.insert(secret);
        }
    }

    #[allow(dead_code)]
    pub fn clear_vault(&self) {
        if let Ok(mut v) = self.vault.lock() {
            v.clear();
        }
    }

    #[allow(dead_code)]
    pub fn contains_secret(&self, input: &str) -> bool {
        if input.is_empty() {
            return false;
        }
        self.redact_str(input) != input
    }

    pub fn redact_str(&self, input: &str) -> String {
        if input.is_empty() {
            return String::new();
        }
        let vault_items = self.vault.lock().map(|v| v.snapshot()).unwrap_or_default();
        let mut out = self.redact_with_vault(input, &vault_items, true);
        // Zeroize temporary snapshot copy.
        for mut item in vault_items {
            zeroize_bytes(&mut item);
        }
        out = out.shrink_to_fit_noop();
        out
    }

    fn redact_with_vault(
        &self,
        input: &str,
        vault_items: &[Vec<u8>],
        allow_decode_probes: bool,
    ) -> String {
        let (stripped, byte_map) = strip_ansi_with_map(input);
        let mut spans: Vec<(usize, usize, &'static str)> = Vec::new();

        // 1. Direct vault matches on ANSI-stripped text (also catches ANSI-split vault secrets).
        collect_vault_spans(&stripped, vault_items, &mut spans);
        // 2. Structural pattern matches on ANSI-stripped text.
        collect_pattern_spans(&stripped, &mut spans);

        // 3. URL-encoded probe (bounded, up to 2 passes of decoding).
        if allow_decode_probes && stripped.contains('%') {
            collect_url_encoded_spans(&stripped, vault_items, &mut spans);
        }

        // 4. Base64-wrapped secret probe (bounded).
        if allow_decode_probes {
            collect_base64_spans(&stripped, vault_items, &mut spans);
        }

        if spans.is_empty() {
            return input.to_string();
        }

        // Map spans from stripped indices back to original byte offsets.
        let mut orig_spans: Vec<(usize, usize, &'static str)> = Vec::with_capacity(spans.len());
        for (s, e, tag) in spans {
            if s >= e || e > stripped.len() {
                continue;
            }
            let os = byte_map.get(s).copied().unwrap_or(0);
            let oe = if e < byte_map.len() {
                // End at end of the last included original char/byte rather than eating trailing ANSI.
                let prev = byte_map[e - 1];
                prev + char_len_at(input, prev)
            } else {
                input.len()
            };
            if os < oe && oe <= input.len() {
                orig_spans.push((os, oe, tag));
            }
        }
        apply_spans(input, orig_spans)
    }

    pub fn redact_json(&self, value: &Value) -> Value {
        self.redact_json_inner(value, false)
    }

    fn redact_json_inner(&self, value: &Value, force_redact: bool) -> Value {
        match value {
            Value::String(s) => {
                if force_redact && !s.is_empty() {
                    Value::String(REDACTED.to_string())
                } else {
                    Value::String(self.redact_str(s))
                }
            }
            Value::Number(_) | Value::Bool(_) if force_redact => {
                Value::String(REDACTED.to_string())
            }
            Value::Array(arr) => Value::Array(
                arr.iter()
                    .map(|item| {
                        if force_redact && !matches!(item, Value::Object(_)) {
                            Value::String(REDACTED.to_string())
                        } else {
                            self.redact_json_inner(item, false)
                        }
                    })
                    .collect(),
            ),
            Value::Object(map) => {
                let obj_looks_secret = step_metadata_looks_secret(map);
                let mut out = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    let key_secret = is_sensitive_json_key(k);
                    let field_secret = obj_looks_secret && is_step_value_key(k);
                    if (key_secret || field_secret) && !matches!(v, Value::Object(_) | Value::Null)
                    {
                        out.insert(k.clone(), Value::String(REDACTED.to_string()));
                    } else if key_secret && matches!(v, Value::Object(_)) {
                        out.insert(k.clone(), self.redact_json_inner(v, true));
                    } else {
                        out.insert(k.clone(), self.redact_json_inner(v, force_redact));
                    }
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }

    /// Redact a recorded desktop/browser/terminal step before persisting to workflows or SQLite.
    pub fn redact_step_for_recording(&self, step: &Value) -> Value {
        let mut redacted = self.redact_json(step);
        if let Value::Object(ref mut map) = redacted {
            let meta_secret = step_metadata_looks_secret(map);
            if meta_secret {
                for key in ["text", "value", "keys", "input", "chars"] {
                    if let Some(slot) = map.get_mut(key) {
                        if !slot.is_null() {
                            *slot = Value::String(REDACTED.to_string());
                        }
                    }
                }
                if let Some(Value::Object(ref mut args)) = map.get_mut("args") {
                    for key in ["text", "value", "keys", "input", "chars"] {
                        if let Some(slot) = args.get_mut(key) {
                            if !slot.is_null() {
                                *slot = Value::String(REDACTED.to_string());
                            }
                        }
                    }
                }
            }
        }
        redacted
    }
}

trait StringNoop {
    fn shrink_to_fit_noop(self) -> Self;
}
impl StringNoop for String {
    fn shrink_to_fit_noop(self) -> Self {
        self
    }
}

fn char_len_at(s: &str, idx: usize) -> usize {
    s.get(idx..)
        .and_then(|sub| sub.chars().next())
        .map(char::len_utf8)
        .unwrap_or(1)
}

/// Strip ANSI CSI/OSC escape sequences and keep a byte map from stripped -> original indices.
fn strip_ansi_with_map(input: &str) -> (String, Vec<usize>) {
    let bytes = input.as_bytes();
    if !bytes.contains(&0x1b) {
        return (input.to_string(), (0..bytes.len()).collect());
    }
    let mut out = String::with_capacity(input.len());
    let mut map = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'[' => {
                    // CSI: ESC [ params intermediates final_byte(@..~)
                    i += 2;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    continue;
                }
                b']' => {
                    // OSC: ESC ] ... BEL or ESC \
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                _ => {
                    i += 2;
                    continue;
                }
            }
        }
        let ch_len = char_len_at(input, i);
        let end = (i + ch_len).min(bytes.len());
        out.push_str(&input[i..end]);
        for pos in i..end {
            map.push(pos);
        }
        i = end;
    }
    (out, map)
}

fn collect_vault_spans(
    s: &str,
    vault_items: &[Vec<u8>],
    spans: &mut Vec<(usize, usize, &'static str)>,
) {
    let hay = s.as_bytes();
    for secret in vault_items {
        if secret.len() < 4 || secret.len() > hay.len() {
            continue;
        }
        let mut start = 0usize;
        while start + secret.len() <= hay.len() {
            if let Some(pos) = find_subslice(&hay[start..], secret) {
                let abs = start + pos;
                spans.push((abs, abs + secret.len(), REDACTED));
                start = abs + secret.len();
            } else {
                break;
            }
        }
    }
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn collect_pattern_spans(s: &str, spans: &mut Vec<(usize, usize, &'static str)>) {
    collect_pem_spans(s, spans);
    collect_prefix_and_jwt_spans(s, spans);
    collect_auth_header_spans(s, spans);
    collect_env_kv_spans(s, spans);
    collect_url_query_spans(s, spans);
}

fn collect_pem_spans(s: &str, spans: &mut Vec<(usize, usize, &'static str)>) {
    const BEGIN: &str = "-----BEGIN ";
    let mut pos = 0usize;
    while let Some(rel) = s[pos..].find(BEGIN) {
        let start = pos + rel;
        let header_end = s[start..].find("-----").map(|_| {
            s[start + BEGIN.len()..]
                .find("-----")
                .map(|e| start + BEGIN.len() + e + 5)
        });
        let Some(Some(after_header)) = header_end else {
            break;
        };
        let header = &s[start..after_header];
        let is_secret_pem = header.contains("PRIVATE KEY")
            || header.contains("ENCRYPTED")
            || header.contains("RSA")
            || header.contains("OPENSSH")
            || header.contains("PGP PRIVATE");
        if is_secret_pem {
            let end = if let Some(er) = s[after_header..].find("-----END ") {
                let end_start = after_header + er;
                if let Some(close) = s[end_start + 9..].find("-----") {
                    end_start + 9 + close + 5
                } else {
                    s.len()
                }
            } else {
                s.len()
            };
            spans.push((start, end, REDACTED));
            pos = end;
        } else {
            pos = after_header;
        }
    }
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+' | b'/' | b'=')
}

fn is_prefix_boundary(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_')
}

fn collect_prefix_and_jwt_spans(s: &str, spans: &mut Vec<(usize, usize, &'static str)>) {
    let bytes = s.as_bytes();
    const PREFIXES: &[(&str, usize)] = &[
        ("sk-svcacct-", 12),
        ("sk-proj-", 12),
        ("sk-ant-", 12),
        ("sk-or-", 12),
        ("sk_live_", 12),
        ("sk_test_", 12),
        ("pk_live_", 16),
        ("rk_live_", 12),
        ("whsec_", 12),
        ("github_pat_", 20),
        ("ghp_", 20),
        ("gho_", 20),
        ("ghu_", 20),
        ("ghs_", 20),
        ("ghr_", 20),
        ("xoxb-", 12),
        ("xoxp-", 12),
        ("xoxa-", 12),
        ("xoxr-", 12),
        ("xoxs-", 12),
        ("AIza", 20),
        ("AKIA", 16),
        ("ASIA", 16),
        ("glpat-", 16),
        ("hf_", 20),
        ("npm_", 20),
        ("SG.", 20),
        ("sk-", 16),
    ];

    let mut i = 0usize;
    while i < bytes.len() {
        if !is_prefix_boundary(bytes, i) {
            i += 1;
            continue;
        }
        // JWT: eyJ<b64>.eyJ<b64>.<sig>
        if bytes[i..].starts_with(b"eyJ") {
            let mut end = i;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'-' | b'_' | b'.'))
            {
                end += 1;
            }
            let cand = &s[i..end];
            let mut parts = cand.split('.');
            if let (Some(p1), Some(p2), Some(p3), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            {
                if p1.len() >= 10 && p2.starts_with("eyJ") && p2.len() >= 10 && p3.len() >= 6 {
                    spans.push((i, end, REDACTED));
                    i = end;
                    continue;
                }
            }
        }
        let mut matched = false;
        for &(pfx, min_tail) in PREFIXES {
            if bytes[i..].starts_with(pfx.as_bytes()) {
                let tail_start = i + pfx.len();
                let mut end = tail_start;
                while end < bytes.len() && is_token_byte(bytes[end]) {
                    end += 1;
                }
                if end - tail_start >= min_tail {
                    spans.push((i, end, REDACTED));
                    i = end;
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            i += 1;
        }
    }
}

fn collect_auth_header_spans(s: &str, spans: &mut Vec<(usize, usize, &'static str)>) {
    let lower = s.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    const SCHEMES: &[&str] = &["bearer ", "basic "];
    for &scheme in SCHEMES {
        let mut pos = 0usize;
        while let Some(rel) = lower[pos..].find(scheme) {
            let abs = pos + rel;
            if is_prefix_boundary(bytes, abs) {
                let val_start = abs + scheme.len();
                let mut end = val_start;
                while end < s.len() {
                    let b = s.as_bytes()[end];
                    if b.is_ascii_whitespace()
                        || matches!(b, b'"' | b'\'' | b',' | b';' | b')' | b'}' | b'>' | b']')
                    {
                        break;
                    }
                    end += 1;
                }
                if end - val_start >= 6 {
                    spans.push((val_start, end, REDACTED));
                }
                pos = end.max(abs + scheme.len());
            } else {
                pos = abs + scheme.len();
            }
        }
    }

    const HEADERS: &[&str] = &[
        "proxy-authorization:",
        "authorization:",
        "x-goog-api-key:",
        "x-api-key:",
        "api-key:",
        "set-cookie:",
        "cookie:",
    ];
    for &hdr in HEADERS {
        let mut pos = 0usize;
        while let Some(rel) = lower[pos..].find(hdr) {
            let abs = pos + rel;
            if is_prefix_boundary(bytes, abs) {
                let mut val_start = abs + hdr.len();
                while val_start < s.len() && matches!(s.as_bytes()[val_start], b' ' | b'\t') {
                    val_start += 1;
                }
                let mut end = val_start;
                while end < s.len() && !matches!(s.as_bytes()[end], b'\r' | b'\n') {
                    // Stop at closing JSON quote if header appeared inside JSON string.
                    if s.as_bytes()[end] == b'"' && end > val_start {
                        break;
                    }
                    end += 1;
                }
                if end > val_start {
                    spans.push((val_start, end, REDACTED));
                }
                pos = end.max(abs + hdr.len());
            } else {
                pos = abs + hdr.len();
            }
        }
    }
}

fn collect_env_kv_spans(s: &str, spans: &mut Vec<(usize, usize, &'static str)>) {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            i += 1;
            continue;
        }
        let key_start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
        {
            i += 1;
        }
        let key = &s[key_start..i];
        if !is_sensitive_env_name(key) {
            continue;
        }
        let mut j = i;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'"' | b'\'') {
            j += 1;
        }
        if j >= bytes.len() || !matches!(bytes[j], b'=' | b':') {
            continue;
        }
        j += 1;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
            j += 1;
        }
        if j >= bytes.len() {
            continue;
        }
        let quote = if matches!(bytes[j], b'"' | b'\'') {
            let q = bytes[j];
            j += 1;
            Some(q)
        } else {
            None
        };
        let val_start = j;
        let mut end = val_start;
        while end < bytes.len() {
            let b = bytes[end];
            if let Some(q) = quote {
                if b == q {
                    break;
                }
            } else if b.is_ascii_whitespace()
                || matches!(b, b'&' | b';' | b',' | b')' | b'}' | b']' | b'"' | b'\'')
            {
                break;
            }
            end += 1;
        }
        if end > val_start && &s[val_start..end] != REDACTED {
            spans.push((val_start, end, REDACTED));
        }
        i = end.max(i + 1);
    }
}

fn collect_url_query_spans(s: &str, spans: &mut Vec<(usize, usize, &'static str)>) {
    const PARAMS: &[&str] = &[
        "x-amz-security-token",
        "x-amz-signature",
        "access_token",
        "refresh_token",
        "client_secret",
        "id_token",
        "api_key",
        "apikey",
        "signature",
        "password",
        "passwd",
        "session",
        "secret",
        "token",
        "auth",
        "sig",
        "key",
    ];
    let lower = s.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !matches!(bytes[i], b'?' | b'&') {
            i += 1;
            continue;
        }
        let name_start = i + 1;
        let mut eq = name_start;
        while eq < bytes.len()
            && bytes[eq] != b'='
            && !matches!(bytes[eq], b'&' | b'#' | b' ' | b'\n' | b'\r')
        {
            eq += 1;
        }
        if eq >= bytes.len() || bytes[eq] != b'=' {
            i = eq.max(i + 1);
            continue;
        }
        let name = &lower[name_start..eq];
        if PARAMS.contains(&name) {
            let val_start = eq + 1;
            let mut end = val_start;
            while end < bytes.len()
                && !matches!(bytes[end], b'&' | b'#' | b'"' | b'\'' | b')' | b'}' | b'>')
                && !bytes[end].is_ascii_whitespace()
            {
                end += 1;
            }
            if end > val_start {
                spans.push((val_start, end, REDACTED));
            }
            i = end;
        } else {
            i = eq + 1;
        }
    }
}

fn percent_decode_once(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn contains_secret_inner(s: &str, vault_items: &[Vec<u8>]) -> bool {
    let mut tmp = Vec::new();
    collect_vault_spans(s, vault_items, &mut tmp);
    if !tmp.is_empty() {
        return true;
    }
    collect_pattern_spans(s, &mut tmp);
    !tmp.is_empty()
}

fn collect_url_encoded_spans(
    s: &str,
    vault_items: &[Vec<u8>],
    spans: &mut Vec<(usize, usize, &'static str)>,
) {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut probes = 0usize;
    while i < bytes.len() && probes < MAX_URL_PROBES {
        let is_url_byte = |b: u8| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'%' | b'-' | b'_' | b'.' | b'~' | b'+' | b'=' | b'/' | b':' | b'&' | b'?'
                )
        };
        if !is_url_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_url_byte(bytes[i]) {
            i += 1;
        }
        let end = i;
        if end - start < 8 || end - start > MAX_PROBE_LEN {
            continue;
        }
        let chunk = &s[start..end];
        if !chunk.contains('%') {
            continue;
        }
        probes += 1;
        let dec1 = percent_decode_once(chunk);
        if dec1 != chunk && contains_secret_inner(&dec1, vault_items) {
            spans.push((start, end, REDACTED));
            continue;
        }
        if dec1.contains('%') {
            let dec2 = percent_decode_once(&dec1);
            if dec2 != dec1 && contains_secret_inner(&dec2, vault_items) {
                spans.push((start, end, REDACTED));
            }
        }
    }
}

fn collect_base64_spans(
    s: &str,
    vault_items: &[Vec<u8>],
    spans: &mut Vec<(usize, usize, &'static str)>,
) {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut probes = 0usize;
    while i < bytes.len() && probes < MAX_B64_PROBES {
        // '=' is only valid as trailing padding (max 2 bytes), never as a prefix like `payload=`.
        let is_b64_body =
            |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'_' | b'-');
        if !is_b64_body(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_b64_body(bytes[i]) {
            i += 1;
        }
        let mut pad = 0usize;
        while i < bytes.len() && bytes[i] == b'=' && pad < 2 {
            i += 1;
            pad += 1;
        }
        let end = i;
        let len = end - start;
        if !(20..=MAX_PROBE_LEN).contains(&len) {
            continue;
        }
        if spans.iter().any(|&(s0, e0, _)| s0 <= start && end <= e0) {
            continue;
        }
        let chunk = &s[start..end];
        probes += 1;
        let trimmed = chunk.trim_end_matches('=');
        let decoded = STANDARD
            .decode(chunk)
            .or_else(|_| STANDARD_NO_PAD.decode(trimmed))
            .or_else(|_| URL_SAFE.decode(chunk))
            .or_else(|_| URL_SAFE_NO_PAD.decode(trimmed));
        if let Ok(raw) = decoded {
            if let Ok(text) = std::str::from_utf8(&raw) {
                if contains_secret_inner(text, vault_items) {
                    spans.push((start, end, REDACTED_B64));
                }
            }
        }
    }
}

fn apply_spans(input: &str, mut spans: Vec<(usize, usize, &'static str)>) -> String {
    if spans.is_empty() {
        return input.to_string();
    }
    spans.sort_by_key(|&(s, e, _)| (s, std::cmp::Reverse(e)));
    let mut merged: Vec<(usize, usize, &'static str)> = Vec::with_capacity(spans.len());
    for (s, e, tag) in spans {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                if e > last.1 {
                    last.1 = e;
                }
                continue;
            }
        }
        merged.push((s, e, tag));
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    for (s, e, tag) in merged {
        out.push_str(&input[cursor..s]);
        out.push_str(tag);
        cursor = e;
    }
    out.push_str(&input[cursor..]);
    out
}

pub fn is_sensitive_env_name(name: &str) -> bool {
    let up = name.to_ascii_uppercase().replace('-', "_");
    const EXACT: &[&str] = &[
        "AUTHORIZATION",
        "PROXY_AUTHORIZATION",
        "COOKIE",
        "SET_COOKIE",
        "PASSWORD",
        "PASSWD",
        "SECRET",
        "API_KEY",
        "APIKEY",
        "ACCESS_KEY",
        "SECRET_KEY",
        "PRIVATE_KEY",
        "ACCESS_TOKEN",
        "REFRESH_TOKEN",
        "ID_TOKEN",
        "AUTH_TOKEN",
        "CLIENT_SECRET",
        "CREDENTIAL",
        "CREDENTIALS",
        "SESSION_TOKEN",
        "DATABASE_URL",
        "REDIS_URL",
    ];
    if EXACT.contains(&up.as_str()) {
        return true;
    }
    const SUFFIXES: &[&str] = &[
        "_API_KEY",
        "_ACCESS_KEY",
        "_SECRET_KEY",
        "_PRIVATE_KEY",
        "_TOKEN",
        "_SECRET",
        "_PASSWORD",
        "_PASSWD",
        "_AUTHORIZATION",
        "_COOKIE",
    ];
    SUFFIXES.iter().any(|sfx| up.ends_with(sfx))
}

fn is_sensitive_json_key(key: &str) -> bool {
    let norm: String = key
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect();
    matches!(
        norm.as_str(),
        "password"
            | "passwd"
            | "secret"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "idtoken"
            | "authtoken"
            | "apikey"
            | "accesskey"
            | "secretkey"
            | "privatekey"
            | "clientsecret"
            | "authorization"
            | "proxyauthorization"
            | "cookie"
            | "setcookie"
            | "xapikey"
            | "xgoogapikey"
            | "bearer"
            | "otp"
            | "cvv"
            | "cvc"
            | "ssn"
            | "credential"
            | "credentials"
            | "sessiontoken"
            | "sessionid"
    )
}

fn is_step_value_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "text" | "value" | "keys" | "input" | "chars"
    )
}

fn step_metadata_looks_secret(map: &serde_json::Map<String, Value>) -> bool {
    for meta_key in [
        "label",
        "name",
        "field",
        "target",
        "selector",
        "aria_label",
        "autocomplete",
        "input_type",
        "type",
    ] {
        if let Some(Value::String(s)) = map.get(meta_key) {
            let l = s.to_ascii_lowercase();
            if l.contains("password")
                || l.contains("passwd")
                || l.contains("secret")
                || l.contains("token")
                || l.contains("api_key")
                || l.contains("api-key")
                || l.contains("apikey")
                || l.contains("one-time-code")
                || l.contains("otp")
                || l.contains("cvv")
                || l.contains("cvc")
                || l.contains("cc-")
                || l.contains("ssn")
                || l.contains("credential")
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_prefixes_pem_jwt_headers_and_query_params() {
        let r = Redactor::new();
        let samples = [
            "key=sk-proj-1234567890abcdefghijklmnop",
            "sk-ant-api03-abcdefghijklmnopqrstuvwxyz",
            "AIzaSyA1234567890abcdefghijklmno",
            "ghp_1234567890abcdefghijklmnopqrstuv",
            "gho_1234567890abcdefghijklmnopqrstuv",
            "github_pat_11AAAAAA0123456789abcdefABCDEF",
            "xoxb-123456789012-123456789012-abcdef",
            "xoxp-123456789012-123456789012-abcdef",
            "AKIAIOSFODNN7EXAMPLE",
            "ASIAIOSFODNN7EXAMPLE",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
            "Authorization: Bearer super_secret_token_value",
            "bearer lower_case_secret_token_999",
            "Cookie: sid=abcdef1234567890; theme=dark",
            "https://api.example.com/v1?access_token=topsecret123&ok=1",
            "https://api.example.com/dl?sig=deadbeef9876&name=doc",
            "OPENAI_API_KEY=custom_value_not_prefixed_12345",
        ];
        for s in samples {
            let out = r.redact_str(s);
            assert!(out.contains("[REDACTED"), "failed to redact: {s} -> {out}");
        }
        assert_eq!(
            r.redact_str("normal text with ok=1"),
            "normal text with ok=1"
        );
    }

    #[test]
    fn redacts_url_encoded_base64_and_ansi_split_secrets() {
        let r = Redactor::new();
        let raw_secret = "sk-proj-Z9x8C7v6B5n4M3l2K1j0";
        let url_enc = "https://x.test/?api_key%3Dsk%2Dproj%2DZ9x8C7v6B5n4M3l2K1j0";
        let url_out = r.redact_str(url_enc);
        assert!(!url_out.contains("Z9x8C7v6"), "url leak: {url_out}");

        let b64 = STANDARD.encode(format!("TOKEN={raw_secret}"));
        let b64_out = r.redact_str(&format!("payload={b64}"));
        assert!(!b64_out.contains(&b64), "b64 leak: {b64_out}");
        assert!(b64_out.contains(REDACTED_B64));

        let ansi = "sk-\x1b[31mproj-Z9x8C7v6\x1b[0mB5n4M3l2K1j0";
        let ansi_out = r.redact_str(ansi);
        assert!(!ansi_out.contains("Z9x8C7v6"), "ansi leak: {ansi_out}");
        assert!(
            !ansi_out.contains("B5n4M3l2K1j0"),
            "ansi leak tail: {ansi_out}"
        );

        // Vault secret with ANSI split.
        r.register_secret("MyCustomVaultSecret#99");
        let vault_ansi = "val=MyCustom\x1b[1mVaultSecret#99\x1b[0m!";
        let vault_out = r.redact_str(vault_ansi);
        assert!(
            !vault_out.contains("VaultSecret"),
            "vault ansi leak: {vault_out}"
        );
        assert!(vault_out.contains("val=") && vault_out.ends_with('!'));
        r.clear_vault();
    }

    #[test]
    fn redacts_json_and_recording_steps() {
        let r = Redactor::new();
        let j = json!({
            "user": "alice",
            "apiKey": "my-secret-value-123",
            "nested": { "Authorization": "Bearer abcdefgh1234", "safe": 42 },
            "step": { "action": "type", "label": "One-time-code OTP", "text": "847291" }
        });
        let out = r.redact_json(&j);
        assert_eq!(out["user"], "alice");
        assert_eq!(out["apiKey"], REDACTED);
        assert_eq!(out["nested"]["Authorization"], REDACTED);
        assert_eq!(out["nested"]["safe"], 42);
        assert_eq!(out["step"]["text"], REDACTED);

        let rec = r.redact_step_for_recording(&json!({
            "tool": "browser_act",
            "autocomplete": "cc-number",
            "args": { "value": "4111222233334444" }
        }));
        assert_eq!(rec["args"]["value"], REDACTED);
    }

    #[test]
    fn fuzz_corpus_550_secrets_zero_leaks() {
        let r = Redactor::new();
        let prefixes = [
            "sk-",
            "sk-proj-",
            "sk-ant-",
            "AIza",
            "ghp_",
            "gho_",
            "github_pat_",
            "xoxb-",
            "xoxp-",
            "AKIA",
            "ASIA",
        ];
        let mut leaks = 0usize;
        let mut total = 0usize;
        for i in 0..550usize {
            total += 1;
            let pfx = prefixes[i % prefixes.len()];
            let suffix = if pfx == "AKIA" || pfx == "ASIA" {
                format!("{:016X}", 0x1234_5678_9ABC_0000u64 + i as u64)
            } else {
                format!("SecretCorpusToken{:08x}XyZ{:04}", i * 7919, i)
            };
            let secret = format!("{pfx}{suffix}");
            let sentinel = &suffix[..10];
            let mutated = match i % 5 {
                0 => format!("raw {secret} end"),
                1 => format!("https://example.org/cb?token={secret}&ok=1"),
                2 => format!("header: bearer {secret}"),
                3 => {
                    let mid = secret.len() / 2;
                    format!("ansi {}\x1b[32m{}\x1b[0m", &secret[..mid], &secret[mid..])
                }
                _ => {
                    let b64 = STANDARD.encode(&secret);
                    format!("wrap={b64}")
                }
            };
            let redacted = r.redact_str(&mutated);
            let leaked_raw = redacted.contains(sentinel);
            let leaked_b64 = i % 5 == 4 && redacted.contains(&STANDARD.encode(&secret));
            if leaked_raw || leaked_b64 {
                leaks += 1;
            }
        }
        assert!(total >= 500);
        assert_eq!(
            leaks, 0,
            "detected {leaks} secret leaks across {total} samples"
        );
    }

    #[test]
    fn vault_debug_never_prints_secret() {
        let r = Redactor::new();
        r.register_secret("UltraSecret9999");
        let dbg = format!("{r:?}");
        assert!(!dbg.contains("UltraSecret9999"));
        assert!(dbg.contains("vault_entries: 1"));
    }
}
