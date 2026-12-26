//! Pure-Rust RFC 6455 synchronous WebSocket client (`ws://` and `wss://` via rustls ring + webpki-roots).
//!
//! Designed for low-latency live voice/vision streaming:
//! - Explicit `ring` CryptoProvider (zero `aws-lc-rs`, zero `tokio`)
//! - CSPRNG client masking keys via `getrandom`
//! - Short 20 ms default socket read timeout so `<150 ms` barge-in never blocks on reads
//! - Handles fragmentation, interleaved ping/pong, close handshake, and buffered partial TLS records

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONTROL_PAYLOAD: usize = 125;
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_millis(20);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsFrame {
    Text(String),
    Binary(Vec<u8>),
    Pong(Vec<u8>),
    Close(Option<u16>, String),
}

enum WsStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl WsStream {
    fn sock(&self) -> &TcpStream {
        match self {
            WsStream::Plain(s) => s,
            WsStream::Tls(t) => &t.sock,
        }
    }

    fn set_read_timeout(&self, dur: Option<Duration>) {
        let _ = self.sock().set_read_timeout(dur);
    }

    fn set_write_timeout(&self, dur: Option<Duration>) {
        let _ = self.sock().set_write_timeout(dur);
    }
}

impl Read for WsStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            WsStream::Plain(s) => s.read(buf),
            WsStream::Tls(t) => t.read(buf),
        }
    }
}

impl Write for WsStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            WsStream::Plain(s) => s.write(buf),
            WsStream::Tls(t) => t.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            WsStream::Plain(s) => s.flush(),
            WsStream::Tls(t) => t.flush(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedWsUrl {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    pub host_header: String,
    pub target: String,
}

impl ParsedWsUrl {
    pub fn is_loopback(&self) -> bool {
        let h = self.host.trim_start_matches('[').trim_end_matches(']');
        h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1"
    }
}

pub fn parse_ws_url(url: &str) -> Result<ParsedWsUrl, String> {
    let trimmed = url.trim();
    let (tls, rest) = if let Some(r) = trimmed.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("ws://") {
        (false, r)
    } else {
        return Err("WebSocket URL must start with ws:// or wss://".into());
    };
    if rest.contains('\r') || rest.contains('\n') || rest.contains(' ') {
        return Err("WebSocket URL contains illegal control or whitespace characters".into());
    }
    let default_port = if tls { 443 } else { 80 };
    let (authority, target) = match rest.find(['/', '?']) {
        Some(idx) => {
            let (a, t) = rest.split_at(idx);
            let target = if t.starts_with('?') {
                format!("/{t}")
            } else {
                t.to_string()
            };
            (a, target)
        }
        None => (rest, "/".to_string()),
    };
    // Strip fragment if present.
    let target = target.split('#').next().unwrap_or("/").to_string();
    if authority.is_empty() || authority.contains('@') {
        return Err("WebSocket URL authority is empty or contains disallowed userinfo".into());
    }
    let (host, port, host_header) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open
            .find(']')
            .ok_or_else(|| "unterminated IPv6 literal in WebSocket URL".to_string())?;
        let host = after_open[..close].to_string();
        let tail = &after_open[close + 1..];
        let port = if tail.is_empty() {
            default_port
        } else if let Some(pstr) = tail.strip_prefix(':') {
            pstr.parse::<u16>()
                .map_err(|_| "invalid port in WebSocket URL".to_string())?
        } else {
            return Err("invalid IPv6 authority in WebSocket URL".into());
        };
        let host_header = if port == default_port {
            format!("[{host}]")
        } else {
            format!("[{host}]:{port}")
        };
        (host, port, host_header)
    } else if let Some((h, pstr)) = authority.rsplit_once(':') {
        let port = pstr
            .parse::<u16>()
            .map_err(|_| "invalid port in WebSocket URL".to_string())?;
        if h.is_empty() {
            return Err("empty host in WebSocket URL".into());
        }
        let host_header = if port == default_port {
            h.to_string()
        } else {
            format!("{h}:{port}")
        };
        (h.to_string(), port, host_header)
    } else {
        (authority.to_string(), default_port, authority.to_string())
    };
    Ok(ParsedWsUrl {
        tls,
        host,
        port,
        host_header,
        target,
    })
}

/// Sanitize a WebSocket URL for logs/errors by stripping any query string.
pub fn redact_ws_url(url: &str) -> String {
    url.split('?').next().unwrap_or(url).to_string()
}

/// Pure-Rust FIPS 180-4 SHA-1 used exclusively for RFC 6455 `Sec-WebSocket-Accept`.
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub(crate) fn compute_accept_key(client_key: &str) -> String {
    let mut combined = String::with_capacity(client_key.len() + WS_GUID.len());
    combined.push_str(client_key.trim());
    combined.push_str(WS_GUID);
    B64.encode(sha1(combined.as_bytes()))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn build_tls_config() -> Result<Arc<ClientConfig>, String> {
    let mut root_store = RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("rustls protocol versions: {e}"))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

fn validate_handshake_response(raw: &str, expected_accept: &str) -> Result<(), String> {
    let mut lines = raw.split("\r\n");
    let status = lines.next().unwrap_or("");
    let mut parts = status.split_whitespace();
    let http_ver = parts.next().unwrap_or("");
    let code = parts.next().unwrap_or("");
    if !http_ver.starts_with("HTTP/1.") || code != "101" {
        return Err(format!("WebSocket upgrade failed: status '{status}'"));
    }

    let mut upgrade_ok = false;
    let mut conn_ok = false;
    let mut accept_val: Option<&str> = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let n = name.trim().to_ascii_lowercase();
        let v = val.trim();
        match n.as_str() {
            "upgrade" => {
                if v.eq_ignore_ascii_case("websocket") {
                    upgrade_ok = true;
                }
            }
            "connection" => {
                if v.split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
                {
                    conn_ok = true;
                }
            }
            "sec-websocket-accept" => {
                accept_val = Some(v);
            }
            _ => {}
        }
    }
    if !upgrade_ok {
        return Err("WebSocket upgrade missing 'Upgrade: websocket'".into());
    }
    if !conn_ok {
        return Err("WebSocket upgrade missing 'Connection: Upgrade'".into());
    }
    let Some(got) = accept_val else {
        return Err("WebSocket upgrade missing 'Sec-WebSocket-Accept'".into());
    };
    if !ct_eq(got.as_bytes(), expected_accept.as_bytes()) {
        return Err("WebSocket upgrade 'Sec-WebSocket-Accept' mismatch".into());
    }
    Ok(())
}

pub struct WsClient {
    stream: WsStream,
    read_buf: Vec<u8>,
    read_pos: usize,
    frag_opcode: Option<u8>,
    frag_buf: Vec<u8>,
    closed: bool,
    close_sent: bool,
}

impl WsClient {
    pub fn connect(url: &str, headers: &[(&str, &str)]) -> Result<Self, String> {
        Self::connect_with_timeout(url, headers, DEFAULT_CONNECT_TIMEOUT)
    }

    pub fn connect_with_timeout(
        url: &str,
        headers: &[(&str, &str)],
        connect_timeout: Duration,
    ) -> Result<Self, String> {
        let parsed = parse_ws_url(url)?;
        for (k, v) in headers {
            if k.contains('\r') || k.contains('\n') || v.contains('\r') || v.contains('\n') {
                return Err("WebSocket header contains illegal CRLF".into());
            }
            if k.trim().is_empty() || k.contains(':') {
                return Err("WebSocket header name is invalid".into());
            }
        }

        let safe_url = redact_ws_url(url);
        let addr_host = if parsed.host.contains(':') {
            format!("[{}]:{}", parsed.host, parsed.port)
        } else {
            format!("{}:{}", parsed.host, parsed.port)
        };
        let addrs: Vec<_> = addr_host
            .to_socket_addrs()
            .map_err(|e| format!("resolve {safe_url}: {e}"))?
            .collect();
        if addrs.is_empty() {
            return Err(format!("no addresses resolved for {safe_url}"));
        }

        let mut tcp = None;
        let mut last_err = String::new();
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, connect_timeout) {
                Ok(s) => {
                    tcp = Some(s);
                    break;
                }
                Err(e) => last_err = e.to_string(),
            }
        }
        let tcp = tcp.ok_or_else(|| format!("connect {safe_url}: {last_err}"))?;
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_read_timeout(Some(connect_timeout));
        let _ = tcp.set_write_timeout(Some(connect_timeout));

        let mut stream = if parsed.tls {
            let tls_cfg = build_tls_config()?;
            let server_name = ServerName::try_from(parsed.host.clone())
                .map_err(|_| format!("invalid TLS server name for {safe_url}"))?;
            let conn = ClientConnection::new(tls_cfg, server_name)
                .map_err(|e| format!("TLS init {safe_url}: {e}"))?;
            WsStream::Tls(Box::new(StreamOwned::new(conn, tcp)))
        } else {
            WsStream::Plain(tcp)
        };

        let mut key_bytes = [0u8; 16];
        getrandom::getrandom(&mut key_bytes)
            .map_err(|e| format!("CSPRNG failed for WebSocket key: {e}"))?;
        let client_key = B64.encode(key_bytes);
        let expected_accept = compute_accept_key(&client_key);

        let mut req = format!(
            "GET {} HTTP/1.1\r\n\
             Host: {}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {}\r\n\
             Sec-WebSocket-Version: 13\r\n",
            parsed.target, parsed.host_header, client_key
        );
        for (k, v) in headers {
            req.push_str(k.trim());
            req.push_str(": ");
            req.push_str(v.trim());
            req.push_str("\r\n");
        }
        req.push_str("\r\n");

        stream
            .write_all(req.as_bytes())
            .and_then(|_| stream.flush())
            .map_err(|e| format!("WebSocket handshake write {safe_url}: {e}"))?;

        let mut hdr_buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 1024];
        let hdr_end = loop {
            match stream.read(&mut tmp) {
                Ok(0) => {
                    return Err(format!("WebSocket handshake closed early by {safe_url}"));
                }
                Ok(n) => {
                    hdr_buf.extend_from_slice(&tmp[..n]);
                    if let Some(end) = find_header_end(&hdr_buf) {
                        break end;
                    }
                    if hdr_buf.len() > MAX_HTTP_HEADER_BYTES {
                        return Err("WebSocket handshake response headers exceeded 16 KiB".into());
                    }
                }
                Err(e) => {
                    return Err(format!("WebSocket handshake read {safe_url}: {e}"));
                }
            }
        };

        let hdr_text = std::str::from_utf8(&hdr_buf[..hdr_end])
            .map_err(|_| "WebSocket handshake headers were not valid UTF-8".to_string())?;
        validate_handshake_response(hdr_text, &expected_accept)?;

        let trailing = hdr_buf[hdr_end..].to_vec();
        stream.set_read_timeout(Some(DEFAULT_READ_TIMEOUT));
        stream.set_write_timeout(Some(Duration::from_secs(5)));

        Ok(Self {
            stream,
            read_buf: trailing,
            read_pos: 0,
            frag_opcode: None,
            frag_buf: Vec::new(),
            closed: false,
            close_sent: false,
        })
    }

    #[allow(dead_code)]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes())
    }

    #[allow(dead_code)]
    pub fn send_binary(&mut self, data: &[u8]) -> Result<(), String> {
        self.send_frame(0x2, data)
    }

    #[allow(dead_code)]
    pub fn send_ping(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() > MAX_CONTROL_PAYLOAD {
            return Err("WebSocket ping payload exceeds 125 bytes".into());
        }
        self.send_frame(0x9, data)
    }

    fn send_pong(&mut self, data: &[u8]) -> Result<(), String> {
        let take = data.len().min(MAX_CONTROL_PAYLOAD);
        self.send_frame(0xA, &data[..take])
    }

    pub fn close(&mut self) -> Result<(), String> {
        if self.closed && self.close_sent {
            return Ok(());
        }
        let mut payload = [0u8; 2];
        payload.copy_from_slice(&1000u16.to_be_bytes());
        let res = if !self.close_sent {
            self.close_sent = true;
            self.send_frame_raw(0x8, &payload)
        } else {
            Ok(())
        };
        self.closed = true;
        res
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        if self.closed {
            return Err("WebSocket connection is closed".into());
        }
        self.send_frame_raw(opcode, payload)
    }

    fn send_frame_raw(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut mask = [0u8; 4];
        getrandom::getrandom(&mut mask)
            .map_err(|e| format!("CSPRNG failed for WebSocket mask: {e}"))?;

        let mut header = Vec::with_capacity(14);
        header.push(0x80 | (opcode & 0x0F)); // FIN=1
        let len = payload.len();
        if len <= 125 {
            header.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            header.push(0x80 | 126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(0x80 | 127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
        header.extend_from_slice(&mask);

        let mut frame = Vec::with_capacity(header.len() + len);
        frame.extend_from_slice(&header);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }

        self.stream
            .write_all(&frame)
            .and_then(|_| self.stream.flush())
            .map_err(|e| format!("WebSocket write failed: {e}"))
    }

    /// Poll for the next complete WebSocket frame, waiting at most `timeout`.
    /// Automatically responds to incoming `Ping` frames with `Pong`.
    /// Returns `Ok(None)` when `timeout` elapses with no complete frame yet.
    pub fn poll_frame(&mut self, timeout: Duration) -> Result<Option<WsFrame>, String> {
        if self.closed {
            return Ok(None);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some((fin, opcode, payload)) = self.try_parse_buffered_frame()? {
                match opcode {
                    0x8 => {
                        let (code, reason) = parse_close_payload(&payload);
                        if !self.close_sent {
                            self.close_sent = true;
                            let echo = code.map(|c| c.to_be_bytes().to_vec()).unwrap_or_default();
                            let _ = self.send_frame_raw(0x8, &echo);
                        }
                        self.closed = true;
                        return Ok(Some(WsFrame::Close(code, reason)));
                    }
                    0x9 => {
                        if !fin || payload.len() > MAX_CONTROL_PAYLOAD {
                            return Err("invalid WebSocket ping control frame".into());
                        }
                        let _ = self.send_pong(&payload);
                        continue;
                    }
                    0xA => {
                        if !fin || payload.len() > MAX_CONTROL_PAYLOAD {
                            return Err("invalid WebSocket pong control frame".into());
                        }
                        return Ok(Some(WsFrame::Pong(payload)));
                    }
                    0x0 => {
                        let Some(kind) = self.frag_opcode else {
                            return Err("unexpected WebSocket continuation frame".into());
                        };
                        if self.frag_buf.len().saturating_add(payload.len()) > MAX_MESSAGE_BYTES {
                            return Err("WebSocket fragmented message exceeded 16 MiB cap".into());
                        }
                        self.frag_buf.extend_from_slice(&payload);
                        if fin {
                            let full = std::mem::take(&mut self.frag_buf);
                            self.frag_opcode = None;
                            return decode_data_frame(kind, full).map(Some);
                        }
                        continue;
                    }
                    0x1 | 0x2 => {
                        if self.frag_opcode.is_some() {
                            return Err("received new data frame during open fragmentation".into());
                        }
                        if payload.len() > MAX_MESSAGE_BYTES {
                            return Err("WebSocket frame exceeded 16 MiB cap".into());
                        }
                        if fin {
                            return decode_data_frame(opcode, payload).map(Some);
                        }
                        self.frag_opcode = Some(opcode);
                        self.frag_buf = payload;
                        continue;
                    }
                    other => {
                        return Err(format!("unsupported WebSocket opcode 0x{other:x}"));
                    }
                }
            }

            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let wait = (deadline - now)
                .min(DEFAULT_READ_TIMEOUT)
                .max(Duration::from_millis(1));
            self.stream.set_read_timeout(Some(wait));

            let mut tmp = [0u8; 8192];
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    self.closed = true;
                    return Ok(Some(WsFrame::Close(None, "EOF".into())));
                }
                Ok(n) => {
                    self.compact_if_needed();
                    self.read_buf.extend_from_slice(&tmp[..n]);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => {
                    self.closed = true;
                    return Err(format!("WebSocket read failed: {e}"));
                }
            }
        }
    }

    fn compact_if_needed(&mut self) {
        if self.read_pos == 0 {
            return;
        }
        if self.read_pos >= self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
        } else if self.read_pos >= 8192 {
            self.read_buf.drain(0..self.read_pos);
            self.read_pos = 0;
        }
    }

    fn try_parse_buffered_frame(&mut self) -> Result<Option<(bool, u8, Vec<u8>)>, String> {
        let avail = &self.read_buf[self.read_pos..];
        if avail.len() < 2 {
            return Ok(None);
        }
        let b0 = avail[0];
        let b1 = avail[1];
        if (b0 & 0x70) != 0 {
            return Err("WebSocket RSV bits set without negotiated extension".into());
        }
        let fin = (b0 & 0x80) != 0;
        let opcode = b0 & 0x0F;
        let masked = (b1 & 0x80) != 0;
        if masked {
            return Err("server sent masked WebSocket frame (violates RFC 6455)".into());
        }
        if opcode >= 0x8 && !fin {
            return Err("server sent fragmented WebSocket control frame".into());
        }

        let mut idx = 2usize;
        let len_code = (b1 & 0x7F) as u64;
        let payload_len = match len_code {
            0..=125 => len_code,
            126 => {
                if avail.len() < idx + 2 {
                    return Ok(None);
                }
                let n = u16::from_be_bytes([avail[idx], avail[idx + 1]]) as u64;
                idx += 2;
                n
            }
            127 => {
                if avail.len() < idx + 8 {
                    return Ok(None);
                }
                let n = u64::from_be_bytes([
                    avail[idx],
                    avail[idx + 1],
                    avail[idx + 2],
                    avail[idx + 3],
                    avail[idx + 4],
                    avail[idx + 5],
                    avail[idx + 6],
                    avail[idx + 7],
                ]);
                if (n >> 63) != 0 {
                    return Err("WebSocket 64-bit frame length MSB set".into());
                }
                idx += 8;
                n
            }
            _ => unreachable!(),
        };
        if opcode >= 0x8 && payload_len > MAX_CONTROL_PAYLOAD as u64 {
            return Err("WebSocket control frame exceeds 125 bytes".into());
        }
        if payload_len > MAX_MESSAGE_BYTES as u64 {
            return Err("WebSocket frame length exceeds 16 MiB cap".into());
        }
        let plen = payload_len as usize;
        if avail.len() < idx + plen {
            return Ok(None);
        }
        let payload = avail[idx..idx + plen].to_vec();
        self.read_pos += idx + plen;
        self.compact_if_needed();
        Ok(Some((fin, opcode, payload)))
    }
}

fn decode_data_frame(opcode: u8, payload: Vec<u8>) -> Result<WsFrame, String> {
    if opcode == 0x1 {
        let s = String::from_utf8(payload)
            .map_err(|_| "WebSocket text frame was not valid UTF-8".to_string())?;
        Ok(WsFrame::Text(s))
    } else {
        Ok(WsFrame::Binary(payload))
    }
}

fn parse_close_payload(payload: &[u8]) -> (Option<u16>, String) {
    if payload.len() >= 2 {
        let code = u16::from_be_bytes([payload[0], payload[1]]);
        let reason = String::from_utf8_lossy(&payload[2..]).into_owned();
        (Some(code), reason)
    } else {
        (None, String::new())
    }
}

#[cfg(test)]
pub(crate) mod test_util {
    use super::*;
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    pub fn spawn_mock_ws_server<F>(handler: F) -> (String, JoinHandle<()>)
    where
        F: FnOnce(TcpStream, Vec<(String, String)>, String) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let jh = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            let end = loop {
                let n = sock.read(&mut tmp).unwrap();
                assert!(n > 0, "client closed during mock handshake");
                buf.extend_from_slice(&tmp[..n]);
                if let Some(e) = find_header_end(&buf) {
                    break e;
                }
            };
            let hdr_str = std::str::from_utf8(&buf[..end]).unwrap();
            let mut lines = hdr_str.split("\r\n");
            let req_line = lines.next().unwrap().to_string();
            let mut headers = Vec::new();
            let mut ws_key = String::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let kl = k.trim().to_ascii_lowercase();
                    let vv = v.trim().to_string();
                    if kl == "sec-websocket-key" {
                        ws_key = vv.clone();
                    }
                    headers.push((kl, vv));
                }
            }
            let accept = compute_accept_key(&ws_key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            sock.write_all(resp.as_bytes()).unwrap();
            sock.flush().unwrap();
            handler(sock, headers, req_line);
        });
        (format!("ws://127.0.0.1:{port}/ws"), jh)
    }

    pub fn read_client_frame(sock: &mut TcpStream) -> (bool, u8, Vec<u8>) {
        let mut h = [0u8; 2];
        sock.read_exact(&mut h).unwrap();
        let fin = (h[0] & 0x80) != 0;
        let opcode = h[0] & 0x0F;
        let masked = (h[1] & 0x80) != 0;
        assert!(masked, "client frames must be masked");
        let len = match h[1] & 0x7F {
            126 => {
                let mut b = [0u8; 2];
                sock.read_exact(&mut b).unwrap();
                u16::from_be_bytes(b) as usize
            }
            127 => {
                let mut b = [0u8; 8];
                sock.read_exact(&mut b).unwrap();
                u64::from_be_bytes(b) as usize
            }
            n => n as usize,
        };
        let mut mask = [0u8; 4];
        sock.read_exact(&mut mask).unwrap();
        let mut payload = vec![0u8; len];
        sock.read_exact(&mut payload).unwrap();
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
        (fin, opcode, payload)
    }

    pub fn write_server_frame(sock: &mut TcpStream, fin: bool, opcode: u8, payload: &[u8]) {
        let mut out = Vec::with_capacity(payload.len() + 10);
        out.push((if fin { 0x80 } else { 0x00 }) | (opcode & 0x0F));
        if payload.len() <= 125 {
            out.push(payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            out.push(126);
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            out.push(127);
            out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        out.extend_from_slice(payload);
        sock.write_all(&out).unwrap();
        sock.flush().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_util::*;

    #[test]
    fn sha1_nist_and_rfc6455_vectors() {
        assert_eq!(
            crate::fsutil::hex_encode(&sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            crate::fsutil::hex_encode(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            compute_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn parses_ws_and_wss_urls_and_rejects_bad_headers() {
        let u = parse_ws_url("wss://api.example.com/v1/realtime?model=test").unwrap();
        assert!(u.tls);
        assert_eq!(u.host, "api.example.com");
        assert_eq!(u.port, 443);
        assert_eq!(u.target, "/v1/realtime?model=test");
        assert!(!u.is_loopback());

        let v6 = parse_ws_url("ws://[::1]:8080/live").unwrap();
        assert!(!v6.tls);
        assert_eq!(v6.port, 8080);
        assert!(v6.is_loopback());

        assert!(parse_ws_url("https://example.com").is_err());
        assert!(WsClient::connect("ws://127.0.0.1:1/ws", &[("X-Bad", "a\r\nb")]).is_err());
        assert_eq!(
            redact_ws_url("wss://host/path?key=secret"),
            "wss://host/path"
        );
    }

    #[test]
    fn mock_ws_roundtrip_fragmentation_ping_pong_and_close() {
        let (url, jh) = spawn_mock_ws_server(|mut sock, headers, req_line| {
            assert!(req_line.starts_with("GET /ws HTTP/1.1"));
            assert!(headers.iter().any(|(k, v)| k == "x-test" && v == "ok"));

            let (fin, op, body) = read_client_frame(&mut sock);
            assert!(fin && op == 0x1 && body == b"hello");

            let (fin2, op2, body2) = read_client_frame(&mut sock);
            assert!(fin2 && op2 == 0x2 && body2 == [1, 2, 3, 4]);

            // Send fragmented text frame with interleaved Ping.
            write_server_frame(&mut sock, false, 0x1, b"frag-");
            write_server_frame(&mut sock, true, 0x9, b"ping!");
            let (pfin, pop, pbody) = read_client_frame(&mut sock);
            assert!(pfin && pop == 0xA && pbody == b"ping!");
            write_server_frame(&mut sock, true, 0x0, b"done");

            // Send close frame.
            let mut close_body = 1000u16.to_be_bytes().to_vec();
            close_body.extend_from_slice(b"bye");
            write_server_frame(&mut sock, true, 0x8, &close_body);
            let (_cfin, cop, _cbody) = read_client_frame(&mut sock);
            assert_eq!(cop, 0x8);
        });

        let mut ws = WsClient::connect(&url, &[("X-Test", "ok")]).unwrap();
        ws.send_text("hello").unwrap();
        ws.send_binary(&[1, 2, 3, 4]).unwrap();
        let f = ws.poll_frame(Duration::from_secs(2)).unwrap().unwrap();
        assert_eq!(f, WsFrame::Text("frag-done".into()));
        let c = ws.poll_frame(Duration::from_secs(2)).unwrap().unwrap();
        assert_eq!(c, WsFrame::Close(Some(1000), "bye".into()));
        assert!(ws.is_closed());
        jh.join().unwrap();
    }

    #[test]
    fn poll_frame_timeout_returns_none_promptly() {
        let (url, jh) = spawn_mock_ws_server(|mut sock, _, _| {
            std::thread::sleep(Duration::from_millis(120));
            write_server_frame(&mut sock, true, 0x8, &1000u16.to_be_bytes());
        });
        let mut ws = WsClient::connect(&url, &[]).unwrap();
        let t0 = Instant::now();
        let res = ws.poll_frame(Duration::from_millis(25)).unwrap();
        assert!(res.is_none());
        assert!(t0.elapsed() < Duration::from_millis(100));
        let _ = ws.close();
        jh.join().unwrap();
    }
}
