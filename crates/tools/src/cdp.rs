//! Loopback-only RFC 6455 WebSocket and Chrome DevTools Protocol (CDP) client
//! for opt-in headless browser verification (`browser_verify` with
//! `render_mode: "cdp"`).
//!
//! Security boundaries enforced here:
//! - Only loopback `ws://` endpoints (`127.0.0.1`, `localhost`, or `[::1]`)
//!   with an explicit non-zero port and no embedded credentials are accepted.
//! - DNS resolution for the CDP endpoint is verified up front so every resolved
//!   socket address must be a loopback IP before opening a TCP connection.
//! - Every WebSocket handshake validates HTTP 101 Switching Protocols, Upgrade,
//!   Connection, and the RFC 6455 `Sec-WebSocket-Accept` SHA-1 digest.
//! - Every frame and decoded artifact (DOM HTML, visible text, PNG screenshot)
//!   enforces strict pre-allocation byte caps and an overall timeout.
//! - Never falls back silently to unrendered HTTP or synthetic content.

use crate::egress::NETWORK_DESTINATION_DENIED;
use rand_core::{OsRng, RngCore};
use reqwest::Url;
use ring::digest::{digest, SHA1_FOR_LEGACY_USE_ONLY};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// Environment variable naming an operator-configured loopback CDP WebSocket URL.
pub const CDP_WS_URL_ENV: &str = "VITNA_BROWSER_CDP_URL";

/// Environment variable naming an operator-configured absolute path to the
/// lightweight `vitna-browser` executable for ephemeral loopback CDP sessions.
pub const VITNA_BROWSER_BIN_ENV: &str = "VITNA_BROWSER_BIN";

/// Default timeout in milliseconds for an end-to-end CDP render session.
pub const DEFAULT_CDP_TIMEOUT_MS: u64 = 15_000;

/// Maximum permitted timeout in milliseconds for a CDP render session.
pub const MAX_CDP_TIMEOUT_MS: u64 = 120_000;

/// Maximum HTTP handshake response header block accepted from a CDP server.
const MAX_WS_HANDSHAKE_BYTES: usize = 16 * 1024;

/// Default maximum assembled RFC 6455 text message size (16 MiB).
pub const DEFAULT_MAX_CDP_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Default maximum rendered DOM outerHTML byte length (8 MiB).
pub const DEFAULT_MAX_CDP_DOM_BYTES: usize = 8 * 1024 * 1024;

/// Default maximum rendered visible innerText byte length (4 MiB).
pub const DEFAULT_MAX_CDP_TEXT_BYTES: usize = 4 * 1024 * 1024;

/// Default maximum decoded PNG screenshot byte length (8 MiB).
pub const DEFAULT_MAX_CDP_SCREENSHOT_BYTES: usize = 8 * 1024 * 1024;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CdpLimits {
    pub max_ws_message_bytes: usize,
    pub max_dom_bytes: usize,
    pub max_text_bytes: usize,
    pub max_screenshot_bytes: usize,
}

impl Default for CdpLimits {
    fn default() -> Self {
        Self {
            max_ws_message_bytes: DEFAULT_MAX_CDP_WS_MESSAGE_BYTES,
            max_dom_bytes: DEFAULT_MAX_CDP_DOM_BYTES,
            max_text_bytes: DEFAULT_MAX_CDP_TEXT_BYTES,
            max_screenshot_bytes: DEFAULT_MAX_CDP_SCREENSHOT_BYTES,
        }
    }
}

/// A validated, loopback-only Chrome DevTools Protocol WebSocket endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedCdpEndpoint {
    pub host: String,
    pub port: u16,
    pub request_target: String,
    pub redacted_url: String,
}

/// Real artifacts captured from a headless CDP rendering session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpRenderOutput {
    pub dom_html: String,
    pub visible_text: String,
    pub screenshot_png: Option<Vec<u8>>,
    pub status_code: u16,
    pub bytes_sent: u64,
    pub latency_ms: u64,
}

fn normalize_host(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('.');
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    unbracketed.to_ascii_lowercase()
}

/// Validates that `raw` is a loopback-only `ws://` CDP WebSocket endpoint with
/// an explicit non-zero port and no embedded credentials.
pub fn validate_cdp_ws_url(raw: &str) -> Result<ValidatedCdpEndpoint, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "{NETWORK_DESTINATION_DENIED}: CDP WebSocket URL must be non-empty"
        ));
    }

    let url = Url::parse(trimmed)
        .map_err(|e| format!("{NETWORK_DESTINATION_DENIED}: invalid CDP WebSocket URL '{trimmed}': {e}"))?;

    if url.scheme() != "ws" {
        return Err(format!(
            "{NETWORK_DESTINATION_DENIED}: CDP endpoint scheme '{}' is not permitted; only loopback 'ws://' endpoints are allowed",
            url.scheme()
        ));
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!(
            "{NETWORK_DESTINATION_DENIED}: CDP WebSocket URLs containing embedded credentials/userinfo are prohibited"
        ));
    }

    let raw_host = url
        .host_str()
        .ok_or_else(|| format!("{NETWORK_DESTINATION_DENIED}: CDP WebSocket URL is missing a host"))?;
    let host = normalize_host(raw_host);
    if !matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return Err(format!(
            "{NETWORK_DESTINATION_DENIED}: CDP endpoint host '{host}' is refused; only loopback endpoints (127.0.0.1, localhost, or ::1) are permitted"
        ));
    }

    let port = url.port().ok_or_else(|| {
        format!(
            "{NETWORK_DESTINATION_DENIED}: CDP WebSocket URL must specify an explicit port (for example ws://127.0.0.1:9222/devtools/page/...)"
        )
    })?;
    if port == 0 {
        return Err(format!(
            "{NETWORK_DESTINATION_DENIED}: CDP WebSocket URL port must be non-zero"
        ));
    }

    let path = if url.path().is_empty() { "/" } else { url.path() };
    let request_target = match url.query() {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    };
    if request_target.contains('\r') || request_target.contains('\n') {
        return Err(format!(
            "{NETWORK_DESTINATION_DENIED}: CDP WebSocket URL path/query contains forbidden control characters"
        ));
    }

    let display_host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let redacted_url = format!("ws://{display_host}:{port}{path}");

    Ok(ValidatedCdpEndpoint {
        host,
        port,
        request_target,
        redacted_url,
    })
}

/// Computes the RFC 6455 `Sec-WebSocket-Accept` header value for a client key.
pub fn compute_ws_accept_key(client_key: &str) -> String {
    let mut input = String::with_capacity(client_key.len() + WS_GUID.len());
    input.push_str(client_key.trim());
    input.push_str(WS_GUID);
    let sha1 = digest(&SHA1_FOR_LEGACY_USE_ONLY, input.as_bytes());
    base64_encode(sha1.as_ref())
}

/// Standard RFC 4648 base64 encoder.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Strict RFC 4648 base64 decoder with a pre-allocation decoded byte cap.
pub fn base64_decode(input: &str, max_decoded_bytes: usize) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.is_empty() {
        return Ok(Vec::new());
    }
    if !clean.len().is_multiple_of(4) {
        return Err("invalid base64 length".to_string());
    }

    let padding = if clean.ends_with(b"==") {
        2
    } else if clean.ends_with(b"=") {
        1
    } else {
        0
    };
    let decoded_len = (clean.len() / 4) * 3 - padding;
    if decoded_len > max_decoded_bytes {
        return Err(format!(
            "decoded base64 artifact ({decoded_len} bytes) exceeds maximum allowed size of {max_decoded_bytes} bytes"
        ));
    }

    fn decode_val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let mut out = Vec::with_capacity(decoded_len);
    let total_chunks = clean.len() / 4;
    for (idx, chunk) in clean.as_chunks::<4>().0.iter().enumerate() {
        let is_last = idx + 1 == total_chunks;
        let a = decode_val(chunk[0]).ok_or_else(|| "invalid base64 character".to_string())?;
        let b = decode_val(chunk[1]).ok_or_else(|| "invalid base64 character".to_string())?;
        let c_pad = chunk[2] == b'=';
        let d_pad = chunk[3] == b'=';

        if (c_pad || d_pad) && !is_last {
            return Err("unexpected base64 padding before end of input".to_string());
        }
        if c_pad && !d_pad {
            return Err("invalid base64 padding".to_string());
        }

        if c_pad && d_pad {
            out.push((a << 2) | (b >> 4));
        } else if d_pad {
            let c = decode_val(chunk[2]).ok_or_else(|| "invalid base64 character".to_string())?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = decode_val(chunk[2]).ok_or_else(|| "invalid base64 character".to_string())?;
            let d = decode_val(chunk[3]).ok_or_else(|| "invalid base64 character".to_string())?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }

    Ok(out)
}

async fn resolve_loopback_addr(endpoint: &ValidatedCdpEndpoint) -> Result<SocketAddr, String> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((endpoint.host.as_str(), endpoint.port))
        .await
        .map_err(|e| {
            format!(
                "Failed to resolve CDP endpoint '{}': {e}",
                endpoint.redacted_url
            )
        })?
        .collect();

    if addrs.is_empty() {
        return Err(format!(
            "{NETWORK_DESTINATION_DENIED}: CDP endpoint '{}' resolved to no addresses",
            endpoint.redacted_url
        ));
    }

    for addr in &addrs {
        if !addr.ip().is_loopback() {
            return Err(format!(
                "{NETWORK_DESTINATION_DENIED}: CDP endpoint '{}' resolved to non-loopback IP {}",
                endpoint.redacted_url,
                addr.ip()
            ));
        }
    }

    Ok(addrs[0])
}

struct CdpWsClient {
    stream: BufReader<TcpStream>,
    bytes_sent: u64,
}

async fn read_line_bounded(
    stream: &mut BufReader<TcpStream>,
    max_bytes: usize,
) -> Result<String, String> {
    let mut buf = Vec::new();
    let mut limited = stream.take((max_bytes.saturating_add(1)) as u64);
    let n = limited
        .read_until(b'\n', &mut buf)
        .await
        .map_err(|e| format!("Failed reading CDP WebSocket handshake line: {e}"))?;
    if n > max_bytes {
        return Err("CDP WebSocket handshake headers exceeded maximum size".to_string());
    }
    String::from_utf8(buf)
        .map_err(|e| format!("CDP WebSocket handshake header was not valid UTF-8: {e}"))
}

impl CdpWsClient {
    async fn connect(endpoint: &ValidatedCdpEndpoint) -> Result<Self, String> {
        let addr = resolve_loopback_addr(endpoint).await?;
        let tcp = TcpStream::connect(addr).await.map_err(|e| {
            format!(
                "Failed to connect to headless CDP endpoint '{}': {e}. Ensure a local Chromium/Edge/Chrome instance is listening with --remote-debugging-port.",
                endpoint.redacted_url
            )
        })?;
        let mut stream = BufReader::new(tcp);

        let mut nonce = [0u8; 16];
        OsRng.fill_bytes(&mut nonce);
        let ws_key = base64_encode(&nonce);
        let expected_accept = compute_ws_accept_key(&ws_key);

        let host_header = if endpoint.host.contains(':') {
            format!("[{}]:{}", endpoint.host, endpoint.port)
        } else {
            format!("{}:{}", endpoint.host, endpoint.port)
        };

        let request = format!(
            "GET {} HTTP/1.1\r\n\
             Host: {}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             \r\n",
            endpoint.request_target, host_header, ws_key
        );

        stream
            .get_mut()
            .write_all(request.as_bytes())
            .await
            .map_err(|e| format!("Failed writing CDP WebSocket handshake: {e}"))?;
        stream
            .get_mut()
            .flush()
            .await
            .map_err(|e| format!("Failed flushing CDP WebSocket handshake: {e}"))?;

        let mut remaining_header_bytes = MAX_WS_HANDSHAKE_BYTES;
        let status_line = read_line_bounded(&mut stream, remaining_header_bytes).await?;
        if status_line.is_empty() {
            return Err("CDP endpoint closed connection during WebSocket handshake".to_string());
        }
        remaining_header_bytes = remaining_header_bytes.saturating_sub(status_line.len());

        let mut status_parts = status_line.split_whitespace();
        let http_ver = status_parts.next().unwrap_or("");
        let status_code = status_parts.next().unwrap_or("");
        if !http_ver.starts_with("HTTP/1.1") || status_code != "101" {
            return Err(format!(
                "CDP endpoint refused WebSocket upgrade (status: '{}')",
                status_line.trim()
            ));
        }

        let mut upgrade_ok = false;
        let mut connection_ok = false;
        let mut accept_value: Option<String> = None;

        loop {
            if remaining_header_bytes == 0 {
                return Err("CDP WebSocket handshake headers exceeded maximum size".to_string());
            }
            let line = read_line_bounded(&mut stream, remaining_header_bytes).await?;
            if line.is_empty() {
                return Err(
                    "CDP endpoint closed connection before completing WebSocket handshake"
                        .to_string(),
                );
            }
            remaining_header_bytes = remaining_header_bytes.saturating_sub(line.len());
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, val)) = trimmed.split_once(':') {
                let name_lower = name.trim().to_ascii_lowercase();
                let val_trimmed = val.trim();
                match name_lower.as_str() {
                    "upgrade" => {
                        if val_trimmed.eq_ignore_ascii_case("websocket") {
                            upgrade_ok = true;
                        }
                    }
                    "connection" => {
                        if val_trimmed
                            .split(',')
                            .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
                        {
                            connection_ok = true;
                        }
                    }
                    "sec-websocket-accept" => {
                        accept_value = Some(val_trimmed.to_string());
                    }
                    _ => {}
                }
            }
        }

        if !upgrade_ok || !connection_ok {
            return Err(
                "CDP WebSocket handshake missing required Upgrade/Connection headers".to_string(),
            );
        }
        if accept_value.as_deref() != Some(expected_accept.as_str()) {
            return Err(
                "CDP WebSocket handshake Sec-WebSocket-Accept digest mismatch".to_string(),
            );
        }

        Ok(Self {
            stream,
            bytes_sent: 0,
        })
    }

    async fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut header = Vec::with_capacity(14);
        header.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            header.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            header.push(0x80 | 126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(0x80 | 127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }

        let mut mask = [0u8; 4];
        OsRng.fill_bytes(&mut mask);
        header.extend_from_slice(&mask);

        let mut masked = Vec::with_capacity(len);
        for (i, byte) in payload.iter().enumerate() {
            masked.push(byte ^ mask[i % 4]);
        }

        self.stream
            .get_mut()
            .write_all(&header)
            .await
            .map_err(|e| format!("Failed writing CDP WebSocket frame header: {e}"))?;
        self.stream
            .get_mut()
            .write_all(&masked)
            .await
            .map_err(|e| format!("Failed writing CDP WebSocket frame payload: {e}"))?;
        self.stream
            .get_mut()
            .flush()
            .await
            .map_err(|e| format!("Failed flushing CDP WebSocket frame: {e}"))?;
        Ok(())
    }

    async fn send_text(&mut self, text: &str) -> Result<(), String> {
        let bytes = text.as_bytes();
        self.write_frame(0x1, bytes).await?;
        self.bytes_sent = self.bytes_sent.saturating_add(bytes.len() as u64);
        Ok(())
    }

    async fn send_close(&mut self) {
        let _ = self.write_frame(0x8, &1000u16.to_be_bytes()).await;
    }

    async fn recv_text(&mut self, max_message_bytes: usize) -> Result<String, String> {
        let mut accumulated: Vec<u8> = Vec::new();
        let mut in_fragment = false;

        loop {
            let mut head = [0u8; 2];
            self.stream
                .read_exact(&mut head)
                .await
                .map_err(|e| format!("Failed reading CDP WebSocket frame header: {e}"))?;

            let fin = (head[0] & 0x80) != 0;
            let rsv = head[0] & 0x70;
            if rsv != 0 {
                return Err("CDP WebSocket server sent unsupported RSV extension bits".to_string());
            }
            let opcode = head[0] & 0x0f;
            let masked = (head[1] & 0x80) != 0;
            let len7 = head[1] & 0x7f;

            let payload_len_u64: u64 = if len7 < 126 {
                len7 as u64
            } else if len7 == 126 {
                let mut ext = [0u8; 2];
                self.stream
                    .read_exact(&mut ext)
                    .await
                    .map_err(|e| format!("Failed reading CDP WebSocket 16-bit length: {e}"))?;
                u16::from_be_bytes(ext) as u64
            } else {
                let mut ext = [0u8; 8];
                self.stream
                    .read_exact(&mut ext)
                    .await
                    .map_err(|e| format!("Failed reading CDP WebSocket 64-bit length: {e}"))?;
                let v = u64::from_be_bytes(ext);
                if (v & (1u64 << 63)) != 0 {
                    return Err("CDP WebSocket server sent invalid 64-bit payload length".to_string());
                }
                v
            };

            let is_control = opcode >= 0x8;
            if is_control && (!fin || payload_len_u64 > 125) {
                return Err("CDP WebSocket server sent invalid control frame".to_string());
            }

            let payload_len = usize::try_from(payload_len_u64).map_err(|_| {
                format!(
                    "CDP WebSocket frame length {payload_len_u64} exceeds maximum allowed size of {max_message_bytes} bytes"
                )
            })?;

            if !is_control
                && accumulated.len().saturating_add(payload_len) > max_message_bytes
            {
                return Err(format!(
                    "CDP WebSocket message exceeded maximum allowed size of {max_message_bytes} bytes; refusing truncated capture"
                ));
            }

            let mask_key = if masked {
                let mut mk = [0u8; 4];
                self.stream
                    .read_exact(&mut mk)
                    .await
                    .map_err(|e| format!("Failed reading CDP WebSocket mask key: {e}"))?;
                Some(mk)
            } else {
                None
            };

            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 {
                self.stream
                    .read_exact(&mut payload)
                    .await
                    .map_err(|e| format!("Failed reading CDP WebSocket frame payload: {e}"))?;
            }
            if let Some(mk) = mask_key {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mk[i % 4];
                }
            }

            match opcode {
                0x9 => {
                    // Ping -> Pong reply
                    self.write_frame(0xA, &payload).await?;
                }
                0xA => {
                    // Pong -> ignore
                }
                0x8 => {
                    self.send_close().await;
                    return Err("CDP WebSocket connection closed by browser peer".to_string());
                }
                0x1 => {
                    if in_fragment {
                        return Err(
                            "CDP WebSocket server sent unexpected text frame during fragmentation"
                                .to_string(),
                        );
                    }
                    accumulated.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(accumulated)
                            .map_err(|e| format!("CDP WebSocket text frame was not valid UTF-8: {e}"));
                    }
                    in_fragment = true;
                }
                0x0 => {
                    if !in_fragment {
                        return Err(
                            "CDP WebSocket server sent unexpected continuation frame".to_string(),
                        );
                    }
                    accumulated.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(accumulated)
                            .map_err(|e| format!("CDP WebSocket text frame was not valid UTF-8: {e}"));
                    }
                }
                other => {
                    return Err(format!(
                        "CDP WebSocket server sent unsupported frame opcode 0x{other:x}"
                    ));
                }
            }
        }
    }

    async fn call(
        &mut self,
        next_id: &mut u64,
        method: &str,
        params: Value,
        limits: &CdpLimits,
        observed_status: &mut Option<u16>,
    ) -> Result<Value, String> {
        *next_id += 1;
        let id = *next_id;
        let req = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        let req_text = serde_json::to_string(&req)
            .map_err(|e| format!("Failed serializing CDP command '{method}': {e}"))?;
        self.send_text(&req_text).await?;

        loop {
            let msg_text = self.recv_text(limits.max_ws_message_bytes).await?;
            let msg: Value = serde_json::from_str(&msg_text)
                .map_err(|e| format!("CDP server returned invalid JSON: {e}"))?;

            if let Some(resp_id) = msg.get("id").and_then(|v| v.as_u64()) {
                if resp_id == id {
                    if let Some(err_obj) = msg.get("error").filter(|v| !v.is_null()) {
                        return Err(format!("CDP {method} returned error: {err_obj}"));
                    }
                    return Ok(msg.get("result").cloned().unwrap_or_else(|| json!({})));
                }
                continue;
            }

            // Asynchronous CDP event (for example Page.loadEventFired or Network.responseReceived).
            if msg.get("method").and_then(|v| v.as_str()) == Some("Network.responseReceived") {
                if let Some(params_obj) = msg.get("params") {
                    let is_doc = params_obj
                        .get("type")
                        .and_then(|v| v.as_str())
                        .is_none_or(|t| t == "Document");
                    if is_doc {
                        if let Some(code) = params_obj
                            .get("response")
                            .and_then(|r| r.get("status"))
                            .and_then(|s| s.as_u64())
                        {
                            if (100..=599).contains(&code) {
                                *observed_status = Some(code as u16);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn extract_runtime_string(result: &Value, label: &str) -> Result<String, String> {
    if let Some(exc) = result.get("exceptionDetails").filter(|v| !v.is_null()) {
        return Err(format!(
            "CDP Runtime.evaluate for {label} threw an exception: {exc}"
        ));
    }
    result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| {
            format!(
                "CDP Runtime.evaluate for {label} did not return a string value (got {result})"
            )
        })
}

/// Validates an operator-configured path to the `vitna-browser` executable.
/// Requires an explicit absolute path to an existing regular file with no
/// control characters so `browser_verify` never resolves arbitrary PATH entries.
pub fn validate_vitna_browser_bin(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.chars().any(|c| c.is_control()) {
        return Err(format!(
            "{NETWORK_DESTINATION_DENIED}: {VITNA_BROWSER_BIN_ENV} must be a non-empty path without control characters"
        ));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(format!(
            "{NETWORK_DESTINATION_DENIED}: {VITNA_BROWSER_BIN_ENV} must be an absolute path to the vitna-browser binary"
        ));
    }
    let meta = std::fs::metadata(&path).map_err(|e| {
        format!(
            "{NETWORK_DESTINATION_DENIED}: {VITNA_BROWSER_BIN_ENV} '{}' is not accessible: {e}",
            path.display()
        )
    })?;
    if !meta.is_file() {
        return Err(format!(
            "{NETWORK_DESTINATION_DENIED}: {VITNA_BROWSER_BIN_ENV} '{}' must be a regular executable file",
            path.display()
        ));
    }
    Ok(path)
}

/// Ephemeral loopback-only `vitna-browser serve --cdp` child process scoped to a
/// single `browser_verify` call, with `kill_on_drop(true)` and explicit shutdown.
pub struct EphemeralVitnaBrowser {
    child: tokio::process::Child,
    endpoint: ValidatedCdpEndpoint,
}

impl EphemeralVitnaBrowser {
    pub async fn spawn(
        bin_path: &Path,
        allow_loopback_target: bool,
        timeout_ms: u64,
    ) -> Result<Self, String> {
        // Reserve a free ephemeral loopback port on 127.0.0.1.
        let probe = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("Failed allocating loopback port for vitna-browser: {e}"))?;
        let port = probe
            .local_addr()
            .map_err(|e| format!("Failed reading allocated loopback port: {e}"))?
            .port();
        drop(probe);

        let bind_arg = format!("127.0.0.1:{port}");
        let mut cmd = tokio::process::Command::new(bin_path);
        cmd.arg("serve")
            .arg("--bind")
            .arg(&bind_arg)
            .arg("--cdp")
            .arg("--max-concurrent")
            .arg("1");
        if allow_loopback_target {
            cmd.arg("--allow-loopback");
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "Failed spawning vitna-browser '{}' for headless CDP verification: {e}",
                bin_path.display()
            )
        })?;

        let endpoint = validate_cdp_ws_url(&format!("ws://127.0.0.1:{port}/devtools/page/1"))?;
        let startup_deadline = Instant::now() + Duration::from_millis(timeout_ms.min(5_000));

        loop {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!(
                    "vitna-browser exited before opening loopback CDP endpoint '{}' (status: {status})",
                    endpoint.redacted_url
                ));
            }
            if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                return Ok(Self { child, endpoint });
            }
            if Instant::now() >= startup_deadline {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(format!(
                    "Timed out waiting for vitna-browser loopback CDP endpoint '{}'",
                    endpoint.redacted_url
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn endpoint(&self) -> &ValidatedCdpEndpoint {
        &self.endpoint
    }

    pub async fn shutdown(mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

/// Connects to a validated loopback CDP WebSocket endpoint, navigates to
/// `target_url`, captures the rendered DOM outerHTML, rendered visible
/// innerText, and optional PNG screenshot, enforcing `timeout_ms` and `limits`.
pub async fn render_page(
    endpoint: &ValidatedCdpEndpoint,
    target_url: &str,
    capture_screenshot: bool,
    timeout_ms: u64,
    limits: CdpLimits,
) -> Result<CdpRenderOutput, String> {
    let started = Instant::now();
    let timeout = Duration::from_millis(timeout_ms);

    let session_fut = async {
        let mut ws = CdpWsClient::connect(endpoint).await?;
        let mut next_id = 0u64;
        let mut observed_status: Option<u16> = None;

        // 1. Enable Page domain events.
        ws.call(&mut next_id, "Page.enable", json!({}), &limits, &mut observed_status)
            .await?;

        // 2. Navigate to the already-allowlisted, DNS-validated target URL.
        let nav_res = ws
            .call(
                &mut next_id,
                "Page.navigate",
                json!({ "url": target_url }),
                &limits,
                &mut observed_status,
            )
            .await?;
        if let Some(error_text) = nav_res
            .get("errorText")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            ws.send_close().await;
            return Err(format!("CDP Page.navigate failed: {error_text}"));
        }

        // 3. Evaluate rendered DOM HTML (`document.documentElement.outerHTML`).
        let dom_eval = ws
            .call(
                &mut next_id,
                "Runtime.evaluate",
                json!({
                    "expression": "document.documentElement.outerHTML",
                    "returnByValue": true
                }),
                &limits,
                &mut observed_status,
            )
            .await?;
        let dom_html = extract_runtime_string(&dom_eval, "document.documentElement.outerHTML")?;
        if dom_html.len() > limits.max_dom_bytes {
            ws.send_close().await;
            return Err(format!(
                "CDP rendered DOM ({} bytes) exceeded maximum allowed size of {} bytes; refusing truncated digest",
                dom_html.len(),
                limits.max_dom_bytes
            ));
        }

        // 4. Evaluate rendered visible text (`document.body.innerText`).
        let text_eval = ws
            .call(
                &mut next_id,
                "Runtime.evaluate",
                json!({
                    "expression": "document.body ? document.body.innerText : ''",
                    "returnByValue": true
                }),
                &limits,
                &mut observed_status,
            )
            .await?;
        let visible_text = extract_runtime_string(&text_eval, "document.body.innerText")?;
        if visible_text.len() > limits.max_text_bytes {
            ws.send_close().await;
            return Err(format!(
                "CDP rendered visible text ({} bytes) exceeded maximum allowed size of {} bytes; refusing truncated digest",
                visible_text.len(),
                limits.max_text_bytes
            ));
        }

        // 5. Optional PNG screenshot capture (`Page.captureScreenshot`).
        let screenshot_png = if capture_screenshot {
            let shot_res = ws
                .call(
                    &mut next_id,
                    "Page.captureScreenshot",
                    json!({ "format": "png" }),
                    &limits,
                    &mut observed_status,
                )
                .await?;
            let data_b64 = shot_res
                .get("data")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    "CDP Page.captureScreenshot returned no base64 PNG data".to_string()
                })?;
            let decoded = base64_decode(data_b64, limits.max_screenshot_bytes)
                .map_err(|e| format!("CDP Page.captureScreenshot decode failed: {e}"))?;
            if decoded.len() < PNG_MAGIC.len() || &decoded[..PNG_MAGIC.len()] != PNG_MAGIC {
                ws.send_close().await;
                return Err(
                    "CDP Page.captureScreenshot did not return valid PNG image bytes".to_string(),
                );
            }
            Some(decoded)
        } else {
            None
        };

        ws.send_close().await;

        Ok::<CdpRenderOutput, String>(CdpRenderOutput {
            dom_html,
            visible_text,
            screenshot_png,
            status_code: observed_status.unwrap_or(200),
            bytes_sent: ws.bytes_sent,
            latency_ms: started.elapsed().as_millis() as u64,
        })
    };

    tokio::time::timeout(timeout, session_fut)
        .await
        .map_err(|_| {
            format!(
                "CDP rendering timed out after {} ms against '{}'",
                timeout_ms, endpoint.redacted_url
            )
        })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4648_base64_roundtrip_and_vectors() {
        let vectors = [
            (b"".as_slice(), ""),
            (b"f".as_slice(), "Zg=="),
            (b"fo".as_slice(), "Zm8="),
            (b"foo".as_slice(), "Zm9v"),
            (b"foob".as_slice(), "Zm9vYg=="),
            (b"fooba".as_slice(), "Zm9vYmE="),
            (b"foobar".as_slice(), "Zm9vYmFy"),
        ];
        for (raw, encoded) in vectors {
            assert_eq!(base64_encode(raw), encoded);
            assert_eq!(base64_decode(encoded, 1024).unwrap(), raw);
        }

        // RFC 6455 section 1.3 handshake vector.
        assert_eq!(
            compute_ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );

        // Cap enforcement before decoding.
        assert!(base64_decode("Zm9vYmFy", 3).is_err());
        assert!(base64_decode("not!valid", 64).is_err());
    }

    #[test]
    fn cdp_ws_url_validation_is_strictly_loopback() {
        let ok = validate_cdp_ws_url("ws://127.0.0.1:9222/devtools/page/ABC?token=secret").unwrap();
        assert_eq!(ok.host, "127.0.0.1");
        assert_eq!(ok.port, 9222);
        assert_eq!(ok.request_target, "/devtools/page/ABC?token=secret");
        assert_eq!(ok.redacted_url, "ws://127.0.0.1:9222/devtools/page/ABC");

        let ok_local = validate_cdp_ws_url("ws://localhost:9222/devtools/page/1").unwrap();
        assert_eq!(ok_local.host, "localhost");

        let ok_v6 = validate_cdp_ws_url("ws://[::1]:9222/devtools/page/1").unwrap();
        assert_eq!(ok_v6.host, "::1");
        assert_eq!(ok_v6.redacted_url, "ws://[::1]:9222/devtools/page/1");

        for bad in [
            "",
            "http://127.0.0.1:9222/json",
            "wss://127.0.0.1:9222/devtools/page/1",
            "ws://example.com:9222/devtools/page/1",
            "ws://169.254.169.254:9222/devtools/page/1",
            "ws://10.0.0.5:9222/devtools/page/1",
            "ws://user:pass@127.0.0.1:9222/devtools/page/1",
            "ws://127.0.0.1/devtools/page/1",
            "ws://127.0.0.1:0/devtools/page/1",
        ] {
            let err = validate_cdp_ws_url(bad).expect_err(&format!("must reject '{bad}'"));
            assert!(
                err.contains(NETWORK_DESTINATION_DENIED),
                "expected NetworkDestinationDenied for '{bad}', got: {err}"
            );
        }
    }

    #[test]
    fn vitna_browser_bin_validation_enforces_absolute_regular_file() {
        assert!(validate_vitna_browser_bin("").is_err());
        assert!(validate_vitna_browser_bin("vitna-browser").is_err());
        assert!(validate_vitna_browser_bin("./vitna-browser").is_err());
        assert!(validate_vitna_browser_bin("/nonexistent/vitna-browser-missing").is_err());
        let dir = std::env::temp_dir();
        assert!(validate_vitna_browser_bin(&dir.to_string_lossy()).is_err());
        let file = dir.join(format!("vitna-browser-bin-check-{}.tmp", std::process::id()));
        std::fs::write(&file, b"stub").unwrap();
        let ok = validate_vitna_browser_bin(&file.to_string_lossy());
        let _ = std::fs::remove_file(&file);
        assert!(ok.is_ok());
    }
}
