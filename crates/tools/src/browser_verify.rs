//! Document, brokered HTTP, and opt-in headless CDP verification.
//!
//! Historically this tool answered for remote targets by writing a fabricated
//! page, hashing it, and reporting that hash as captured evidence with zero
//! network I/O. That defect was eliminated on 2026-09-20 (#14) and is guarded
//! permanently by `test_the_source_carries_no_stand_in_document`.
//!
//! Every mode here reports only bytes actually observed from a real source:
//! - Local workspace files: read-only (`effect_class == "read"`), contained
//!   through `workspace_fs`, digested as bytes on disk with no renderer.
//! - Remote `http://` / `https://` URLs with default `render_mode: "http"`:
//!   refused fail-closed without `--allow-egress`, gated by exact-action
//!   `network` approval, fetched through [`EgressBroker`], and explicitly
//!   labeled as raw HTTP bytes (no JS renderer ran).
//! - Remote `http://` / `https://` URLs with opt-in `render_mode: "cdp"`:
//!   first validated through `EgressBroker::validate_target` (host allowlist,
//!   scheme/userinfo check, DNS resolution, SSRF/private/metadata IP refusal)
//!   before connecting to a strictly loopback `ws://` Chrome DevTools Protocol
//!   endpoint (`Page.enable` -> `Page.navigate` -> `Runtime.evaluate` ->
//!   optional `Page.captureScreenshot`). Fails closed if no loopback CDP
//!   endpoint is configured or reachable, never falling back silently to
//!   unrendered HTTP or synthetic content.

use crate::cdp::{
    self, validate_cdp_ws_url, validate_vitna_browser_bin, CdpLimits, EphemeralVitnaBrowser,
    CDP_WS_URL_ENV, DEFAULT_CDP_TIMEOUT_MS, MAX_CDP_TIMEOUT_MS, VITNA_BROWSER_BIN_ENV,
};
use crate::egress::{EgressBroker, EgressPolicy, NETWORK_DESTINATION_DENIED};
use crate::workspace_fs::{read_up_to, sha256_hex, Resolved, Workspace, MAX_FILE_BYTES};
use crate::{
    remote_url_scheme, BrowserVerificationMetadata, Tool, ToolContext, ToolDefinition, ToolResult,
};
use async_trait::async_trait;
use serde_json::json;
use vitna_receipts::EgressCallRecord;

pub struct BrowserVerifyTool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderMode {
    Http,
    Cdp,
}

fn parse_render_mode(args: &serde_json::Value) -> Result<RenderMode, String> {
    match args.get("render_mode") {
        None | Some(serde_json::Value::Null) => Ok(RenderMode::Http),
        Some(serde_json::Value::String(raw)) => match raw.trim().to_ascii_lowercase().as_str() {
            "http" => Ok(RenderMode::Http),
            "cdp" => Ok(RenderMode::Cdp),
            other => Err(format!(
                "Invalid render_mode '{other}': expected 'http' or 'cdp'"
            )),
        },
        Some(_) => Err("Invalid 'render_mode' parameter: expected string 'http' or 'cdp'".to_string()),
    }
}

fn parse_capture_screenshot(args: &serde_json::Value) -> Result<bool, String> {
    match args.get("capture_screenshot") {
        None | Some(serde_json::Value::Null) => Ok(true),
        Some(serde_json::Value::Bool(v)) => Ok(*v),
        Some(_) => Err("Invalid 'capture_screenshot' parameter: expected boolean".to_string()),
    }
}

fn parse_timeout_ms(args: &serde_json::Value) -> Result<u64, String> {
    match args.get("timeout_ms") {
        None | Some(serde_json::Value::Null) => Ok(DEFAULT_CDP_TIMEOUT_MS),
        Some(v) => {
            let ms = v.as_u64().ok_or_else(|| {
                "Invalid 'timeout_ms' parameter: expected positive integer".to_string()
            })?;
            if ms == 0 || ms > MAX_CDP_TIMEOUT_MS {
                return Err(format!(
                    "Invalid 'timeout_ms' ({ms}): must be between 1 and {MAX_CDP_TIMEOUT_MS}"
                ));
            }
            Ok(ms)
        }
    }
}

fn resolve_cdp_ws_url(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> Result<Option<String>, String> {
    let arg_url = match args.get("cdp_ws_url") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(format!(
                    "{NETWORK_DESTINATION_DENIED}: 'cdp_ws_url' must not be empty"
                ));
            }
            Some(trimmed)
        }
        Some(_) => {
            return Err("Invalid 'cdp_ws_url' parameter: expected string".to_string());
        }
    };

    match (arg_url, ctx.browser_cdp_url.as_deref()) {
        (Some(requested), Some(configured)) => {
            if requested != configured.trim() {
                return Err(format!(
                    "{NETWORK_DESTINATION_DENIED}: requested cdp_ws_url does not match operator-configured browser_cdp_url"
                ));
            }
            Ok(Some(requested.to_string()))
        }
        (Some(requested), None) => Ok(Some(requested.to_string())),
        (None, Some(configured)) => Ok(Some(configured.trim().to_string())),
        (None, None) => Ok(std::env::var(CDP_WS_URL_ENV)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())),
    }
}

fn missing_cdp_error() -> String {
    format!(
        "Headless CDP verification requested (render_mode='cdp'), but no loopback \
         CDP WebSocket endpoint or {VITNA_BROWSER_BIN_ENV} binary is configured. Start a local \
         vitna-browser or headless Chromium/Edge/Chrome instance and supply a loopback \
         ws://127.0.0.1:<port>/... endpoint via 'cdp_ws_url', --browser-cdp-url, or \
         {CDP_WS_URL_ENV}, or set {VITNA_BROWSER_BIN_ENV} to an absolute vitna-browser binary path. \
         Refusing fail-closed without falling back to unrendered HTTP or synthetic output."
    )
}

/// The scheme of a remote target, when `target` names one.
fn remote_scheme(target: &str) -> Option<&str> {
    remote_url_scheme(target)
}

/// True when `haystack` contains `needle`. Compared as bytes, so the answer
/// is about what the file holds rather than about a lossy rendering of it.
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|window| window == needle)
}

#[async_trait]
impl Tool for BrowserVerifyTool {
    fn name(&self) -> &str {
        "browser_verify"
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser_verify".to_string(),
            description: "Digest a workspace document or an operator-allowlisted HTTP/HTTPS URL through the egress broker and check it for expected text. Local files are read on disk with no renderer; remote URLs require explicit egress allowlist + exact-action approval and default to raw brokered HTTP bytes (render_mode='http'), or perform opt-in headless Chrome DevTools Protocol DOM rendering and PNG screenshot digest capture when render_mode='cdp' is explicitly requested with a loopback CDP WebSocket endpoint.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "url_or_path": {
                        "type": "string",
                        "description": "Path to a document within the workspace, or an HTTP/HTTPS URL on an operator-allowlisted host."
                    },
                    "expected_text": {
                        "type": "string",
                        "description": "Optional substring expected in the document's bytes (local/http) or rendered DOM text (cdp)."
                    },
                    "render_mode": {
                        "type": "string",
                        "enum": ["http", "cdp"],
                        "description": "Rendering mode for remote HTTP/HTTPS URLs: 'http' (default, raw brokered HTTP bytes) or 'cdp' (opt-in headless CDP DOM rendering and optional PNG screenshot digest)."
                    },
                    "cdp_ws_url": {
                        "type": "string",
                        "description": "Optional loopback CDP WebSocket URL (ws://127.0.0.1:<port>/..., ws://localhost:<port>/..., or ws://[::1]:<port>/...) when render_mode is 'cdp'. Defaults to operator-configured browser_cdp_url or VITNA_BROWSER_CDP_URL."
                    },
                    "capture_screenshot": {
                        "type": "boolean",
                        "description": "When render_mode is 'cdp', capture a PNG screenshot via Page.captureScreenshot and report screenshot_sha256 (default: true)."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_CDP_TIMEOUT_MS,
                        "description": "Optional timeout in milliseconds for CDP rendering (default: 15000)."
                    }
                },
                "required": ["url_or_path"]
            }),
            // Local workspace file verification is read-only. When invoked with
            // a remote URL, OrchestrationEngine gates execution behind
            // exact-action approval and EgressBroker enforces the host allowlist.
            is_mutating: false,
            requires_approval: false,
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolResult, String> {
        let target = args
            .get("url_or_path")
            .and_then(|u| u.as_str())
            .ok_or_else(|| "Missing required 'url_or_path' parameter".to_string())?;

        let expected_text = args.get("expected_text").and_then(|e| e.as_str());
        let render_mode = parse_render_mode(&args)?;

        // Remote targets are refused fail-closed when no egress allowlist is
        // granted, and otherwise validated/fetched strictly through
        // `EgressBroker` with full `EgressCallRecord` emission.
        if let Some(scheme) = remote_scheme(target) {
            if ctx.egress_allowlist.is_empty() {
                return Err(format!(
                    "{NETWORK_DESTINATION_DENIED}: browser_verify cannot retrieve '{}': no egress \
                     allowlist is configured so it performs no network I/O, has no '{}' content \
                     to digest, and reports none. Pass --allow-egress <host> (with exact-action \
                     approval) or save the document into the workspace and verify that file.",
                    target, scheme
                ));
            }

            let policy = EgressPolicy::with_allowlist(ctx.egress_allowlist.clone());

            if render_mode == RenderMode::Cdp {
                // Step 1: Enforce exact EgressBroker allowlist + URL + DNS/SSRF
                // validation BEFORE touching any CDP endpoint.
                let validated = EgressBroker::validate_target(&policy, target).await?;

                // Step 2: Resolve strictly loopback CDP endpoint, or launch an
                // ephemeral loopback vitna-browser when VITNA_BROWSER_BIN is set.
                let capture_screenshot = parse_capture_screenshot(&args)?;
                let timeout_ms = parse_timeout_ms(&args)?;
                let (cdp_endpoint, ephemeral_browser) =
                    if let Some(raw_cdp_ws) = resolve_cdp_ws_url(&args, ctx)? {
                        (validate_cdp_ws_url(&raw_cdp_ws)?, None)
                    } else if let Some(raw_bin) = std::env::var(VITNA_BROWSER_BIN_ENV)
                        .ok()
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                    {
                        let bin_path = validate_vitna_browser_bin(&raw_bin)?;
                        let allow_loopback = matches!(
                            validated.host.as_str(),
                            "127.0.0.1" | "localhost" | "::1"
                        );
                        let launched =
                            EphemeralVitnaBrowser::spawn(&bin_path, allow_loopback, timeout_ms)
                                .await?;
                        let ep = launched.endpoint().clone();
                        (ep, Some(launched))
                    } else {
                        return Err(missing_cdp_error());
                    };

                // Step 3: Drive real Chrome DevTools Protocol over loopback WebSocket,
                // guaranteeing ephemeral child teardown regardless of render outcome.
                let render_result = cdp::render_page(
                    &cdp_endpoint,
                    validated.url.as_str(),
                    capture_screenshot,
                    timeout_ms,
                    CdpLimits::default(),
                )
                .await;
                if let Some(launched) = ephemeral_browser {
                    launched.shutdown().await;
                }
                let rendered = render_result?;

                // Step 4: Compute real cryptographic SHA-256 digests over captured artifacts.
                let dom_sha256 = sha256_hex(rendered.dom_html.as_bytes());
                let text_sha256 = sha256_hex(rendered.visible_text.as_bytes());
                let screenshot_sha256 = rendered
                    .screenshot_png
                    .as_ref()
                    .map(|bytes| sha256_hex(bytes));
                let screenshot_bytes = rendered
                    .screenshot_png
                    .as_ref()
                    .map(|bytes| bytes.len() as u64);

                let status_ok = (200..400).contains(&rendered.status_code);
                let text_matched = match expected_text {
                    Some(exp) => contains_bytes(rendered.visible_text.as_bytes(), exp.as_bytes()),
                    None => true,
                };
                let success = status_ok && text_matched;

                let redacted_nav_req = json!({
                    "method": "Page.navigate",
                    "url": validated.redacted_url,
                })
                .to_string();
                let request_sha256 = sha256_hex(redacted_nav_req.as_bytes());

                let record = EgressCallRecord {
                    target_domain: validated.host,
                    method: "CDP_NAVIGATE".to_string(),
                    redacted_url: validated.redacted_url.clone(),
                    request_sha256,
                    status_code: rendered.status_code,
                    response_sha256: dom_sha256.clone(),
                    bytes_sent: rendered.bytes_sent,
                    bytes_received: rendered.dom_html.len() as u64,
                    latency_ms: rendered.latency_ms,
                };

                let mut output = format!(
                    "Headless CDP Verification Report for '{}'\n",
                    validated.redacted_url
                );
                output.push_str("Renderer: cdp\n");
                output.push_str(&format!("CDP Endpoint: {}\n", cdp_endpoint.redacted_url));
                output.push_str(&format!("HTTP Status: {}\n", rendered.status_code));
                output.push_str(&format!("DOM SHA-256 (dom_sha256): {}\n", dom_sha256));
                output.push_str(&format!("DOM Length: {} bytes\n", rendered.dom_html.len()));
                output.push_str(&format!("Text SHA-256 (text_sha256): {}\n", text_sha256));
                output.push_str(&format!(
                    "Text Length: {} bytes\n",
                    rendered.visible_text.len()
                ));
                if let (Some(ss_hash), Some(ss_len)) = (&screenshot_sha256, screenshot_bytes) {
                    output.push_str(&format!(
                        "Screenshot SHA-256 (screenshot_sha256): {}\n",
                        ss_hash
                    ));
                    output.push_str(&format!("Screenshot Length: {} bytes (image/png)\n", ss_len));
                    output.push_str(
                        "Captured: headless CDP rendered DOM and PNG screenshot via Chrome DevTools Protocol (Page.enable -> Page.navigate -> Runtime.evaluate -> Page.captureScreenshot).\n",
                    );
                } else {
                    output.push_str("Screenshot: omitted (capture_screenshot=false)\n");
                    output.push_str(
                        "Captured: headless CDP rendered DOM via Chrome DevTools Protocol (Page.enable -> Page.navigate -> Runtime.evaluate).\n",
                    );
                }

                if !status_ok {
                    output.push_str(&format!(
                        "HTTP Assertion: FAIL (non-success status {})\n",
                        rendered.status_code
                    ));
                }
                if let Some(exp) = expected_text {
                    if text_matched {
                        output.push_str(&format!(
                            "Verification Assertion: PASS (found expected text '{}' in rendered DOM text)\n",
                            exp
                        ));
                    } else {
                        output.push_str(&format!(
                            "Verification Assertion: FAIL (missing expected text '{}' in rendered DOM text)\n",
                            exp
                        ));
                    }
                }

                return Ok(ToolResult {
                    call_id: String::new(),
                    tool_name: "browser_verify".to_string(),
                    success,
                    output,
                    preimage_hash: None,
                    postimage_hash: Some(dom_sha256.clone()),
                    diff: None,
                    exit_code: None,
                    sandbox_backend: None,
                    sandbox_enforcement: None,
                    egress_calls: vec![record],
                    browser_verification: Some(BrowserVerificationMetadata {
                        renderer: "cdp".to_string(),
                        dom_sha256: Some(dom_sha256),
                        text_sha256: Some(text_sha256),
                        screenshot_sha256,
                        screenshot_bytes,
                    }),
                });
            }

            let fetched = EgressBroker::fetch(&policy, "GET", target).await?;
            let status_ok = (200..400).contains(&fetched.status_code);
            let text_matched = match expected_text {
                Some(exp) => contains_bytes(&fetched.body, exp.as_bytes()),
                None => true,
            };
            let success = status_ok && text_matched;

            let mut output = format!(
                "Brokered HTTP Verification Report for '{}'\n",
                fetched.record.redacted_url
            );
            output.push_str("Renderer: http\n");
            output.push_str(&format!("HTTP Status: {}\n", fetched.status_code));
            output.push_str(&format!("SHA-256: {}\n", fetched.record.response_sha256));
            output.push_str(&format!("Content Length: {} bytes\n", fetched.body.len()));
            output.push_str(
                "Captured: brokered HTTP response bytes via EgressBroker. No JS browser renderer ran, so this is the raw HTTP response payload and not a rendered DOM.\n",
            );

            if !status_ok {
                output.push_str(&format!(
                    "HTTP Assertion: FAIL (non-success status {})\n",
                    fetched.status_code
                ));
            }
            if let Some(exp) = expected_text {
                if text_matched {
                    output.push_str(&format!(
                        "Verification Assertion: PASS (found expected text '{}')\n",
                        exp
                    ));
                } else {
                    output.push_str(&format!(
                        "Verification Assertion: FAIL (missing expected text '{}')\n",
                        exp
                    ));
                }
            }

            return Ok(ToolResult {
                call_id: String::new(),
                tool_name: "browser_verify".to_string(),
                success,
                output,
                preimage_hash: None,
                postimage_hash: Some(fetched.record.response_sha256.clone()),
                diff: None,
                exit_code: None,
                sandbox_backend: None,
                sandbox_enforcement: None,
                egress_calls: vec![fetched.record],
                browser_verification: Some(BrowserVerificationMetadata {
                    renderer: "http".to_string(),
                    dom_sha256: None,
                    text_sha256: None,
                    screenshot_sha256: None,
                    screenshot_bytes: None,
                }),
            });
        }

        if render_mode == RenderMode::Cdp {
            return Err(format!(
                "render_mode='cdp' requires an allowlisted http:// or https:// URL; local workspace path '{}' is never handed to a browser renderer",
                target
            ));
        }

        // Local workspace file path: resolved on the real filesystem, links
        // included, and only a regular file is opened.
        let workspace = Workspace::new(&ctx.workspace_root)?;
        let real_path = match workspace.resolve(target)? {
            Resolved::Existing(real_path) => real_path,
            Resolved::Missing(_) => return Err(format!("Document does not exist: {}", target)),
        };
        let relative = workspace.relative(&real_path);
        let mut file = workspace.open_regular(&real_path, target)?;

        let (content, longer) = read_up_to(&mut file, MAX_FILE_BYTES)
            .map_err(|e| format!("Failed to read document {}: {}", target, e))?;

        // A digest over part of a document would read as the document's, and
        // an assertion over part of it could miss text further in. Neither is
        // worth reporting, so nothing is.
        if longer {
            return Err(format!(
                "'{}' is larger than the {} bytes browser_verify reads, so neither its digest \
                 nor an assertion over it would describe the whole document.",
                target, MAX_FILE_BYTES
            ));
        }

        let content_hash = sha256_hex(&content);

        let text_matched = match expected_text {
            Some(exp) => contains_bytes(&content, exp.as_bytes()),
            None => true,
        };

        let mut output = format!("Document Verification Report for '{}'\n", relative);
        output.push_str(&format!("SHA-256: {}\n", content_hash));
        output.push_str(&format!("Content Length: {} bytes\n", content.len()));
        output.push_str("Captured: bytes on disk, read by this process. No renderer ran, so this is the document as stored and not a rendered DOM.\n");

        if let Some(exp) = expected_text {
            if text_matched {
                output.push_str(&format!("Verification Assertion: PASS (found expected text '{}')\n", exp));
            } else {
                output.push_str(&format!("Verification Assertion: FAIL (missing expected text '{}')\n", exp));
            }
        }

        Ok(ToolResult {
            call_id: String::new(),
            tool_name: "browser_verify".to_string(),
            success: text_matched,
            output,
            preimage_hash: None,
            postimage_hash: Some(content_hash),
            diff: None,
            // No process ran. An exit code here would read in the receipt as
            // one that did.
            exit_code: None,
            browser_verification: Some(BrowserVerificationMetadata {
                renderer: "local_file".to_string(),
                dom_sha256: None,
                text_sha256: None,
                screenshot_sha256: None,
                screenshot_bytes: None,
            }),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{dir_link, file_link, Scratch};
    use std::fs;

    const SYNTHETIC: &str = "App Loaded";

    async fn verify(s: &Scratch, args: serde_json::Value) -> Result<ToolResult, String> {
        BrowserVerifyTool.execute(args, &s.ctx()).await
    }

    /// The regression this tool shipped with: it answered for a URL nothing
    /// served, and the answer was PASS over a string it had just written.
    /// Any implementation may refuse or may really fetch; none may report a
    /// match against bytes no source produced. Port 9 is discard, so nothing
    /// answers HTTP there on any machine.
    #[tokio::test]
    async fn test_expected_text_cannot_pass_for_a_url_nothing_served() {
        let s = Scratch::new("bv_nothing_served");
        let res = verify(
            &s,
            json!({ "url_or_path": "http://127.0.0.1:9/", "expected_text": SYNTHETIC }),
        )
        .await;

        match res {
            Err(message) => assert!(
                !message.contains(SYNTHETIC),
                "a refusal must not quote content it invented: {}",
                message
            ),
            Ok(result) => {
                assert!(
                    !result.success,
                    "nothing served this URL, so nothing can have matched: {}",
                    result.output
                );
                assert!(
                    !result.output.contains("PASS"),
                    "reported a passing assertion over content nothing served: {}",
                    result.output
                );
            }
        }
    }

    /// The other half of the same defect: a digest was emitted for a URL, and
    /// it was the digest of a string this process wrote. A hash may only
    /// describe bytes that came from somewhere.
    #[tokio::test]
    async fn test_a_url_yields_no_digest_of_invented_content() {
        let s = Scratch::new("bv_no_invented_digest");
        let res = verify(&s, json!({ "url_or_path": "https://example.invalid/app" })).await;

        match res {
            Err(message) => {
                assert!(
                    message.contains("no network I/O"),
                    "the refusal must name why it cannot answer: {}",
                    message
                );
                assert!(
                    !message.contains("SHA-256") && !message.contains("Digest"),
                    "a refusal must carry no digest: {}",
                    message
                );
            }
            Ok(result) => assert!(
                result.postimage_hash.is_none(),
                "a digest was reported for a URL, so it must be of bytes something served"
            ),
        }
    }

    /// Absent `expected_text` the old code reported success unconditionally,
    /// which is the same fabrication with nothing to assert against.
    #[tokio::test]
    async fn test_a_url_does_not_succeed_without_an_assertion() {
        let s = Scratch::new("bv_url_bare");
        let res = verify(&s, json!({ "url_or_path": "http://127.0.0.1:9/" })).await;
        if let Ok(result) = res {
            assert!(!result.success, "nothing served this URL: {}", result.output);
        }
    }

    /// The scheme test is about reaching off this machine, not about the two
    /// spellings the old branch happened to check.
    #[tokio::test]
    async fn test_every_remote_scheme_is_refused() {
        let s = Scratch::new("bv_schemes");
        for target in [
            "http://localhost:3000/",
            "https://example.invalid/",
            "file:///etc/passwd",
            "ftp://example.invalid/app.html",
            "HTTP://EXAMPLE.INVALID/",
        ] {
            let res = verify(&s, json!({ "url_or_path": target, "expected_text": SYNTHETIC })).await;
            let message = res.expect_err(&format!("'{}' must be refused", target));
            assert!(
                !message.contains(SYNTHETIC),
                "'{}' produced invented content: {}",
                target,
                message
            );
        }
    }

    /// A drive letter is a path. `C:` must not read as a URL scheme, or the
    /// refusal would swallow an absolute Windows path and call it egress.
    #[test]
    fn test_a_drive_letter_is_not_a_scheme() {
        assert_eq!(remote_scheme("http://x/"), Some("http"));
        assert_eq!(remote_scheme("ftp://x/"), Some("ftp"));
        assert_eq!(remote_scheme("C://weird/path"), None);
        assert_eq!(remote_scheme("c:/src/index.html"), None);
        assert_eq!(remote_scheme("src/index.html"), None);
        assert_eq!(remote_scheme("./a:b//c"), None);
    }

    #[tokio::test]
    async fn test_reads_a_real_file_and_digests_its_actual_bytes() {
        let s = Scratch::new("bv_local_read");
        let body = "<html><body><h1>Dashboard</h1></body></html>";
        fs::write(s.ws().join("index.html"), body).unwrap();

        let res = verify(
            &s,
            json!({ "url_or_path": "index.html", "expected_text": "Dashboard" }),
        )
        .await
        .expect("read");

        assert!(res.success);
        assert!(res.output.contains("PASS"), "{}", res.output);
        // The digest is of what is on disk, not of anything this tool composed.
        let on_disk = sha256_hex(body.as_bytes());
        assert_eq!(res.postimage_hash.as_deref(), Some(on_disk.as_str()));
        assert!(res.output.contains(&on_disk), "{}", res.output);
        assert!(res.exit_code.is_none(), "no process ran, so no exit code");
    }

    #[tokio::test]
    async fn test_missing_expected_text_fails_against_a_real_file() {
        let s = Scratch::new("bv_local_fail");
        fs::write(s.ws().join("index.html"), "<html>nothing here</html>").unwrap();

        let res = verify(
            &s,
            json!({ "url_or_path": "index.html", "expected_text": SYNTHETIC }),
        )
        .await
        .expect("read");

        assert!(!res.success);
        assert!(res.output.contains("FAIL"), "{}", res.output);
        // The digest still describes the file, which is the point of it.
        assert_eq!(
            res.postimage_hash,
            Some(sha256_hex(b"<html>nothing here</html>"))
        );
    }

    #[tokio::test]
    async fn test_a_missing_document_is_not_invented() {
        let s = Scratch::new("bv_local_missing");
        let err = verify(
            &s,
            json!({ "url_or_path": "nope.html", "expected_text": SYNTHETIC }),
        )
        .await
        .unwrap_err();
        assert!(err.contains("does not exist"), "{}", err);
        assert!(!err.contains(SYNTHETIC), "{}", err);
    }

    #[tokio::test]
    async fn test_traversal_out_of_the_workspace_is_denied() {
        let s = Scratch::new("bv_traversal");
        let err = verify(&s, json!({ "url_or_path": "../outside/secret.txt" }))
            .await
            .unwrap_err();
        assert!(err.contains("escapes workspace root"), "{}", err);
        assert!(!err.contains("TOP SECRET"), "{}", err);
    }

    #[tokio::test]
    async fn test_an_absolute_path_out_of_the_workspace_is_denied() {
        let s = Scratch::new("bv_absolute");
        let outside = s.outside().join("secret.txt");
        let err = verify(&s, json!({ "url_or_path": outside.to_string_lossy() }))
            .await
            .unwrap_err();
        assert!(err.contains("escapes workspace root"), "{}", err);
        assert!(!err.contains("TOP SECRET"), "{}", err);
    }

    #[tokio::test]
    async fn test_link_out_of_the_workspace_is_denied() {
        let s = Scratch::new("bv_link_out");
        if !file_link(&s.outside().join("secret.txt"), &s.ws().join("page.html")) {
            eprintln!("skipped: this machine cannot create symbolic links");
            return;
        }
        let err = verify(&s, json!({ "url_or_path": "page.html" })).await.unwrap_err();
        assert!(err.contains("Access denied"), "{}", err);
        assert!(!err.contains("TOP SECRET"), "{}", err);
    }

    #[tokio::test]
    async fn test_directory_link_out_of_the_workspace_is_denied() {
        let s = Scratch::new("bv_dir_link_out");
        if !dir_link(&s.outside(), &s.ws().join("pages")) {
            eprintln!("skipped: this machine cannot create directory links");
            return;
        }
        let err = verify(&s, json!({ "url_or_path": "pages/secret.txt" }))
            .await
            .unwrap_err();
        assert!(err.contains("Access denied"), "{}", err);
    }

    #[tokio::test]
    async fn test_a_directory_is_refused() {
        let s = Scratch::new("bv_directory");
        fs::create_dir_all(s.ws().join("site")).unwrap();
        let err = verify(&s, json!({ "url_or_path": "site" })).await.unwrap_err();
        assert!(err.contains("not a regular file"), "{}", err);
    }

    #[cfg(unix)]
    #[test]
    fn test_a_fifo_is_refused_without_blocking() {
        let s = Scratch::new("bv_fifo");
        if !crate::test_support::mkfifo(&s.ws().join("pipe")) {
            eprintln!("skipped: mkfifo is unavailable");
            return;
        }
        let err = crate::test_support::execute_bounded(
            BrowserVerifyTool,
            json!({ "url_or_path": "pipe" }),
            s.ctx(),
        )
        .unwrap_err();
        assert!(err.contains("a FIFO"), "{}", err);
    }

    /// The tool must hold no copy of a document to fall back on. A sweep of
    /// its own source is the only check that stays true for code nobody has
    /// written yet, which is what the "hermetic test mode" comment cost.
    #[test]
    fn test_the_source_carries_no_stand_in_document() {
        let source = include_str!("browser_verify.rs");
        let body = source
            .split("#[cfg(test)]")
            .next()
            .expect("source has a non-test half");
        assert!(
            !body.contains("<html"),
            "browser_verify must not carry markup to answer with"
        );
        assert!(
            !body.contains(SYNTHETIC),
            "browser_verify must not carry a stand-in document"
        );
    }

    async fn serve_once(status_line: &str, body: &str) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().unwrap().port();
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let handle = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://127.0.0.1:{port}/index?token=secret123"), handle)
    }

    #[tokio::test]
    async fn test_allowlisted_loopback_http_verifies_real_bytes_and_emits_egress_record() {
        let s = Scratch::new("bv_loopback_ok");
        let page = "<html><body><h1>Live Preview Ready</h1></body></html>";
        let (url, server) = serve_once("200 OK", page).await;

        let mut ctx = s.ctx();
        ctx.egress_allowlist = vec!["127.0.0.1".to_string()];

        let res = BrowserVerifyTool
            .execute(
                json!({ "url_or_path": url, "expected_text": "Live Preview Ready" }),
                &ctx,
            )
            .await
            .expect("allowlisted loopback verify succeeds");
        server.await.unwrap();

        assert!(res.success, "output: {}", res.output);
        assert!(res.output.contains("PASS"));
        assert!(res.output.contains("No JS browser renderer ran"));
        let expected_hash = sha256_hex(page.as_bytes());
        assert_eq!(res.postimage_hash.as_deref(), Some(expected_hash.as_str()));
        assert_eq!(res.egress_calls.len(), 1);
        assert_eq!(res.egress_calls[0].target_domain, "127.0.0.1");
        assert_eq!(res.egress_calls[0].status_code, 200);
        assert_eq!(res.egress_calls[0].response_sha256, expected_hash);
        assert!(
            !res.egress_calls[0].redacted_url.contains("secret123"),
            "query string must be stripped from redacted_url"
        );
    }

    #[tokio::test]
    async fn test_allowlisted_loopback_http_fails_on_500_or_missing_text() {
        let s = Scratch::new("bv_loopback_500");
        let page = "<html><body><h1>Internal Error</h1></body></html>";
        let (url, server) = serve_once("500 Internal Server Error", page).await;

        let mut ctx = s.ctx();
        ctx.egress_allowlist = vec!["127.0.0.1".to_string()];

        let res = BrowserVerifyTool
            .execute(
                json!({ "url_or_path": url, "expected_text": "Internal Error" }),
                &ctx,
            )
            .await
            .expect("returns report for 500");
        server.await.unwrap();

        assert!(!res.success, "HTTP 500 must fail verification");
        assert_eq!(res.egress_calls.len(), 1);
        assert_eq!(res.egress_calls[0].status_code, 500);
    }

    #[tokio::test]
    async fn test_non_allowlisted_host_is_denied_even_when_other_host_is_allowlisted() {
        let s = Scratch::new("bv_other_host_denied");
        let mut ctx = s.ctx();
        ctx.egress_allowlist = vec!["127.0.0.1".to_string()];

        let err = BrowserVerifyTool
            .execute(
                json!({ "url_or_path": "https://example.invalid/app" }),
                &ctx,
            )
            .await
            .expect_err("non-allowlisted host must fail closed");
        assert!(err.contains(NETWORK_DESTINATION_DENIED), "err={err}");
    }

    // --- Opt-in Headless CDP (RFC 6455 WebSocket) Integration Tests ---

    /// Minimal valid 1x1 RGBA PNG bytes for authentic screenshot digest tests.
    const SAMPLE_PNG_BYTES: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
        0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R', // IHDR
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15,
        0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', // IDAT
        0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
        0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82, // IEND
    ];

    fn cdp_env_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    #[derive(Clone)]
    struct MockCdpConfig {
        dom_html: String,
        visible_text: String,
        screenshot_bytes: Vec<u8>,
        navigate_error_text: Option<String>,
        stall_on_navigate_ms: Option<u64>,
        emit_status_event: Option<u16>,
        send_ping_before_dom: bool,
        fragment_dom_response: bool,
    }

    impl Default for MockCdpConfig {
        fn default() -> Self {
            Self {
                dom_html: "<html><body><main><h1>Hydrated SPA</h1><p>Status OK</p></main></body></html>"
                    .to_string(),
                visible_text: "Hydrated SPA\nStatus OK".to_string(),
                screenshot_bytes: SAMPLE_PNG_BYTES.to_vec(),
                navigate_error_text: None,
                stall_on_navigate_ms: None,
                emit_status_event: Some(200),
                send_ping_before_dom: true,
                fragment_dom_response: true,
            }
        }
    }

    struct MockCdpServer {
        ws_url: String,
        connections: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        methods: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        navigated_urls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        received_pong: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockCdpServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn ws_write_server_frame(
        stream: &mut tokio::net::TcpStream,
        fin: bool,
        opcode: u8,
        payload: &[u8],
    ) -> Result<(), std::io::Error> {
        use tokio::io::AsyncWriteExt;
        let mut header = Vec::with_capacity(10);
        header.push((if fin { 0x80 } else { 0x00 }) | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            header.push(len as u8);
        } else if len <= u16::MAX as usize {
            header.push(126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
        stream.write_all(&header).await?;
        stream.write_all(payload).await?;
        stream.flush().await?;
        Ok(())
    }

    async fn ws_read_client_frame(
        reader: &mut tokio::io::BufReader<tokio::net::TcpStream>,
    ) -> Result<(u8, Vec<u8>), std::io::Error> {
        use tokio::io::AsyncReadExt;
        let mut head = [0u8; 2];
        reader.read_exact(&mut head).await?;
        let opcode = head[0] & 0x0f;
        let masked = (head[1] & 0x80) != 0;
        let len7 = head[1] & 0x7f;
        let payload_len: usize = if len7 < 126 {
            len7 as usize
        } else if len7 == 126 {
            let mut ext = [0u8; 2];
            reader.read_exact(&mut ext).await?;
            u16::from_be_bytes(ext) as usize
        } else {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext).await?;
            u64::from_be_bytes(ext) as usize
        };
        let mask = if masked {
            let mut mk = [0u8; 4];
            reader.read_exact(&mut mk).await?;
            Some(mk)
        } else {
            None
        };
        let mut payload = vec![0u8; payload_len];
        if payload_len > 0 {
            reader.read_exact(&mut payload).await?;
        }
        if let Some(mk) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mk[i % 4];
            }
        }
        Ok((opcode, payload))
    }

    async fn spawn_mock_cdp_server(cfg: MockCdpConfig) -> MockCdpServer {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock CDP server");
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let methods = Arc::new(Mutex::new(Vec::new()));
        let navigated_urls = Arc::new(Mutex::new(Vec::new()));
        let received_pong = Arc::new(AtomicBool::new(false));

        let conn_c = Arc::clone(&connections);
        let methods_c = Arc::clone(&methods);
        let nav_c = Arc::clone(&navigated_urls);
        let pong_c = Arc::clone(&received_pong);

        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                conn_c.fetch_add(1, Ordering::SeqCst);
                let cfg = cfg.clone();
                let methods_c = Arc::clone(&methods_c);
                let nav_c = Arc::clone(&nav_c);
                let pong_c = Arc::clone(&pong_c);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    let mut ws_key = None;
                    loop {
                        let mut line = String::new();
                        let Ok(n) = reader.read_line(&mut line).await else {
                            return;
                        };
                        if n == 0 || line == "\r\n" || line == "\n" {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("sec-websocket-key") {
                                ws_key = Some(v.trim().to_string());
                            }
                        }
                    }
                    let Some(key) = ws_key else {
                        return;
                    };
                    let accept = cdp::compute_ws_accept_key(&key);
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\n\
                         Upgrade: websocket\r\n\
                         Connection: Upgrade\r\n\
                         Sec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    if reader.get_mut().write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = reader.get_mut().flush().await;

                    loop {
                        let Ok((opcode, payload)) = ws_read_client_frame(&mut reader).await else {
                            break;
                        };
                        if opcode == 0x8 {
                            // Close frame
                            break;
                        }
                        if opcode == 0xA {
                            // Pong reply from client
                            pong_c.store(true, Ordering::SeqCst);
                            continue;
                        }
                        if opcode != 0x1 {
                            continue;
                        }
                        let Ok(req) = serde_json::from_slice::<serde_json::Value>(&payload) else {
                            break;
                        };
                        let id = req.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                        let method = req
                            .get("method")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        methods_c.lock().unwrap().push(method.clone());

                        match method.as_str() {
                            "Page.enable" => {
                                let reply = json!({ "id": id, "result": {} }).to_string();
                                let _ = ws_write_server_frame(
                                    reader.get_mut(),
                                    true,
                                    0x1,
                                    reply.as_bytes(),
                                )
                                .await;
                            }
                            "Page.navigate" => {
                                if let Some(u) = req
                                    .get("params")
                                    .and_then(|p| p.get("url"))
                                    .and_then(|v| v.as_str())
                                {
                                    nav_c.lock().unwrap().push(u.to_string());
                                }
                                if let Some(delay) = cfg.stall_on_navigate_ms {
                                    tokio::time::sleep(std::time::Duration::from_millis(delay))
                                        .await;
                                }
                                if let Some(status) = cfg.emit_status_event {
                                    let ev = json!({
                                        "method": "Network.responseReceived",
                                        "params": {
                                            "type": "Document",
                                            "response": { "status": status }
                                        }
                                    })
                                    .to_string();
                                    let _ = ws_write_server_frame(
                                        reader.get_mut(),
                                        true,
                                        0x1,
                                        ev.as_bytes(),
                                    )
                                    .await;
                                }
                                let load_ev = json!({
                                    "method": "Page.loadEventFired",
                                    "params": { "timestamp": 123.45 }
                                })
                                .to_string();
                                let _ = ws_write_server_frame(
                                    reader.get_mut(),
                                    true,
                                    0x1,
                                    load_ev.as_bytes(),
                                )
                                .await;

                                let result = if let Some(ref err_text) = cfg.navigate_error_text {
                                    json!({ "frameId": "frame-1", "errorText": err_text })
                                } else {
                                    json!({ "frameId": "frame-1", "loaderId": "loader-1" })
                                };
                                let reply = json!({ "id": id, "result": result }).to_string();
                                let _ = ws_write_server_frame(
                                    reader.get_mut(),
                                    true,
                                    0x1,
                                    reply.as_bytes(),
                                )
                                .await;
                            }
                            "Runtime.evaluate" => {
                                let expr = req
                                    .get("params")
                                    .and_then(|p| p.get("expression"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                if expr.contains("outerHTML") {
                                    if cfg.send_ping_before_dom {
                                        let _ = ws_write_server_frame(
                                            reader.get_mut(),
                                            true,
                                            0x9,
                                            b"keepalive",
                                        )
                                        .await;
                                    }
                                    let reply = json!({
                                        "id": id,
                                        "result": {
                                            "result": { "type": "string", "value": cfg.dom_html }
                                        }
                                    })
                                    .to_string();
                                    let bytes = reply.as_bytes();
                                    if cfg.fragment_dom_response && bytes.len() > 8 {
                                        let mid = bytes.len() / 2;
                                        let _ = ws_write_server_frame(
                                            reader.get_mut(),
                                            false,
                                            0x1,
                                            &bytes[..mid],
                                        )
                                        .await;
                                        let _ = ws_write_server_frame(
                                            reader.get_mut(),
                                            true,
                                            0x0,
                                            &bytes[mid..],
                                        )
                                        .await;
                                    } else {
                                        let _ = ws_write_server_frame(
                                            reader.get_mut(),
                                            true,
                                            0x1,
                                            bytes,
                                        )
                                        .await;
                                    }
                                } else {
                                    let reply = json!({
                                        "id": id,
                                        "result": {
                                            "result": { "type": "string", "value": cfg.visible_text }
                                        }
                                    })
                                    .to_string();
                                    let _ = ws_write_server_frame(
                                        reader.get_mut(),
                                        true,
                                        0x1,
                                        reply.as_bytes(),
                                    )
                                    .await;
                                }
                            }
                            "Page.captureScreenshot" => {
                                let b64 = cdp::base64_encode(&cfg.screenshot_bytes);
                                let reply = json!({
                                    "id": id,
                                    "result": { "data": b64 }
                                })
                                .to_string();
                                let _ = ws_write_server_frame(
                                    reader.get_mut(),
                                    true,
                                    0x1,
                                    reply.as_bytes(),
                                )
                                .await;
                            }
                            other => {
                                let reply = json!({
                                    "id": id,
                                    "error": { "code": -32601, "message": format!("unknown method {other}") }
                                })
                                .to_string();
                                let _ = ws_write_server_frame(
                                    reader.get_mut(),
                                    true,
                                    0x1,
                                    reply.as_bytes(),
                                )
                                .await;
                            }
                        }
                    }
                });
            }
        });

        MockCdpServer {
            ws_url: format!("ws://127.0.0.1:{port}/devtools/page/mock-target?session=secret-tok"),
            connections,
            methods,
            navigated_urls,
            received_pong,
            handle,
        }
    }

    #[tokio::test]
    async fn test_cdp_refuses_unallowlisted_target_with_zero_cdp_messages() {
        use std::sync::atomic::Ordering;
        let s = Scratch::new("bv_cdp_unallowlisted");
        let cdp_srv = spawn_mock_cdp_server(MockCdpConfig::default()).await;

        // 1. Empty allowlist refuses fail-closed before touching CDP.
        let err = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "http://127.0.0.1:8080/dashboard",
                    "render_mode": "cdp",
                    "cdp_ws_url": cdp_srv.ws_url,
                }),
                &s.ctx(),
            )
            .await
            .expect_err("empty allowlist must refuse CDP");
        assert!(err.contains(NETWORK_DESTINATION_DENIED), "err={err}");

        // 2. Non-matching allowlist host also refuses before touching CDP.
        let mut ctx = s.ctx();
        ctx.egress_allowlist = vec!["allowed.example.com".to_string()];
        let err2 = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "https://blocked.example.invalid/app",
                    "render_mode": "cdp",
                    "cdp_ws_url": cdp_srv.ws_url,
                }),
                &ctx,
            )
            .await
            .expect_err("non-allowlisted target host must refuse CDP");
        assert!(err2.contains(NETWORK_DESTINATION_DENIED), "err2={err2}");

        assert_eq!(
            cdp_srv.connections.load(Ordering::SeqCst),
            0,
            "zero TCP/WS connections may reach CDP when target is not allowlisted"
        );
        assert!(cdp_srv.methods.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_cdp_refuses_metadata_ip_target_with_zero_cdp_messages() {
        use std::sync::atomic::Ordering;
        let s = Scratch::new("bv_cdp_metadata_ip");
        let cdp_srv = spawn_mock_cdp_server(MockCdpConfig::default()).await;

        let mut ctx = s.ctx();
        ctx.egress_allowlist = vec!["169.254.169.254".to_string()];
        let err = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "http://169.254.169.254/latest/meta-data/",
                    "render_mode": "cdp",
                    "cdp_ws_url": cdp_srv.ws_url,
                }),
                &ctx,
            )
            .await
            .expect_err("cloud metadata IP must always fail closed");
        assert!(err.contains(NETWORK_DESTINATION_DENIED), "err={err}");
        assert_eq!(cdp_srv.connections.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_cdp_refuses_non_loopback_endpoint_and_operator_mismatch() {
        let s = Scratch::new("bv_cdp_bad_endpoint");
        let mut ctx = s.ctx();
        ctx.egress_allowlist = vec!["127.0.0.1".to_string()];

        for bad_ws in [
            "ws://evil.example.com:9222/devtools/page/1",
            "ws://169.254.169.254:9222/devtools/page/1",
            "wss://127.0.0.1:9222/devtools/page/1",
            "http://127.0.0.1:9222/json/list",
            "ws://user:secret@127.0.0.1:9222/devtools/page/1",
        ] {
            let err = BrowserVerifyTool
                .execute(
                    json!({
                        "url_or_path": "http://127.0.0.1:8080/app",
                        "render_mode": "cdp",
                        "cdp_ws_url": bad_ws,
                    }),
                    &ctx,
                )
                .await
                .expect_err(&format!("must refuse CDP endpoint '{bad_ws}'"));
            assert!(err.contains(NETWORK_DESTINATION_DENIED), "err={err}");
        }

        // Operator-configured CDP URL cannot be overridden to a different endpoint by tool args.
        ctx.browser_cdp_url = Some("ws://127.0.0.1:9222/devtools/page/pinned".to_string());
        let err = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "http://127.0.0.1:8080/app",
                    "render_mode": "cdp",
                    "cdp_ws_url": "ws://127.0.0.1:9333/devtools/page/other",
                }),
                &ctx,
            )
            .await
            .expect_err("mismatched cdp_ws_url must be refused when operator pinned endpoint");
        assert!(err.contains(NETWORK_DESTINATION_DENIED), "err={err}");
    }

    #[tokio::test]
    async fn test_cdp_fails_closed_when_no_endpoint_configured() {
        let _guard = cdp_env_lock().lock().await;
        let prev = std::env::var(CDP_WS_URL_ENV).ok();
        std::env::remove_var(CDP_WS_URL_ENV);

        let s = Scratch::new("bv_cdp_missing_endpoint");
        let mut ctx = s.ctx();
        ctx.egress_allowlist = vec!["127.0.0.1".to_string()];

        let err = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "http://127.0.0.1:8080/app",
                    "render_mode": "cdp",
                }),
                &ctx,
            )
            .await
            .expect_err("CDP mode without endpoint must fail closed without falling back");

        if let Some(val) = prev {
            std::env::set_var(CDP_WS_URL_ENV, val);
        }

        assert!(err.contains("fail-closed"), "err={err}");
        assert!(!err.contains("SHA-256"), "refusal must carry no digest: {err}");
    }

    #[tokio::test]
    async fn test_cdp_refuses_local_workspace_file_and_unknown_render_mode() {
        let s = Scratch::new("bv_cdp_local_refused");
        fs::write(s.ws().join("index.html"), "<html><body>local</body></html>").unwrap();

        let err_local = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "index.html",
                    "render_mode": "cdp",
                    "cdp_ws_url": "ws://127.0.0.1:9222/devtools/page/1",
                }),
                &s.ctx(),
            )
            .await
            .expect_err("local file path must be refused in CDP mode");
        assert!(err_local.contains("http:// or https://"), "err={err_local}");

        let err_mode = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "index.html",
                    "render_mode": "playwright",
                }),
                &s.ctx(),
            )
            .await
            .expect_err("unknown render_mode must fail closed");
        assert!(err_mode.contains("Invalid render_mode"), "err={err_mode}");
    }

    #[tokio::test]
    async fn test_cdp_full_protocol_handshake_digests_match_and_signed_receipt() {
        use std::sync::atomic::Ordering;
        use vitna_receipts::{
            generate_signing_key, ChangeSetRecord, ModelSelectionRecord, VitnaRunReceiptV1,
        };

        let s = Scratch::new("bv_cdp_ok");
        let cfg = MockCdpConfig::default();
        let expected_dom_sha = sha256_hex(cfg.dom_html.as_bytes());
        let expected_text_sha = sha256_hex(cfg.visible_text.as_bytes());
        let expected_png_sha = sha256_hex(&cfg.screenshot_bytes);
        let cdp_srv = spawn_mock_cdp_server(cfg).await;

        let mut ctx = s.ctx();
        ctx.egress_allowlist = vec!["127.0.0.1".to_string()];

        let res = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "http://127.0.0.1:4173/dashboard?token=super-secret-query",
                    "expected_text": "Hydrated SPA",
                    "render_mode": "cdp",
                    "cdp_ws_url": cdp_srv.ws_url,
                    "capture_screenshot": true,
                }),
                &ctx,
            )
            .await
            .expect("CDP verification should succeed");

        assert!(res.success, "output: {}", res.output);
        assert!(res.output.contains("Renderer: cdp"), "{}", res.output);
        assert!(res.output.contains("PASS"), "{}", res.output);
        assert!(res.output.contains(&expected_dom_sha), "{}", res.output);
        assert!(res.output.contains(&expected_text_sha), "{}", res.output);
        assert!(res.output.contains(&expected_png_sha), "{}", res.output);
        assert!(
            !res.output.contains("super-secret-query") && !res.output.contains("secret-tok"),
            "query secrets must be redacted from report: {}",
            res.output
        );

        let meta = res
            .browser_verification
            .as_ref()
            .expect("browser_verification metadata present");
        assert_eq!(meta.renderer, "cdp");
        assert_eq!(meta.dom_sha256.as_deref(), Some(expected_dom_sha.as_str()));
        assert_eq!(
            meta.text_sha256.as_deref(),
            Some(expected_text_sha.as_str())
        );
        assert_eq!(
            meta.screenshot_sha256.as_deref(),
            Some(expected_png_sha.as_str())
        );
        assert_eq!(meta.screenshot_bytes, Some(SAMPLE_PNG_BYTES.len() as u64));
        assert_eq!(
            res.postimage_hash.as_deref(),
            Some(expected_dom_sha.as_str())
        );

        // Verify exact ordered CDP command sequence & WebSocket Pong handling.
        assert_eq!(
            *cdp_srv.methods.lock().unwrap(),
            vec![
                "Page.enable",
                "Page.navigate",
                "Runtime.evaluate",
                "Runtime.evaluate",
                "Page.captureScreenshot",
            ]
        );
        assert!(
            cdp_srv.received_pong.load(Ordering::SeqCst),
            "client must respond to server RFC 6455 Ping with Pong"
        );
        assert_eq!(
            cdp_srv.navigated_urls.lock().unwrap().as_slice(),
            &["http://127.0.0.1:4173/dashboard?token=super-secret-query".to_string()]
        );

        // Verify EgressCallRecord and Ed25519 signed VitnaRunReceiptV1 verification.
        assert_eq!(res.egress_calls.len(), 1);
        let rec = &res.egress_calls[0];
        assert_eq!(rec.target_domain, "127.0.0.1");
        assert_eq!(rec.method, "CDP_NAVIGATE");
        assert_eq!(rec.redacted_url, "http://127.0.0.1:4173/dashboard");
        assert_eq!(rec.status_code, 200);
        assert_eq!(rec.response_sha256, expected_dom_sha);
        assert!(rec.bytes_sent > 0);
        assert!(rec.bytes_received > 0);

        let key = generate_signing_key();
        let vk = key.verifying_key();
        let mut receipt = VitnaRunReceiptV1 {
            schema_version: "vitna-run-receipt-v1".to_string(),
            run_id: "run-cdp-test-1".to_string(),
            session_id: "sess-cdp-test-1".to_string(),
            workspace_fingerprint: "ws-fp-cdp".to_string(),
            base_commit_sha: "0000000000000000000000000000000000000000".to_string(),
            model_selection: ModelSelectionRecord {
                provider: "fake".to_string(),
                model_sku: "test-model".to_string(),
                routing_reason: "cdp_test".to_string(),
                policy_digest: None,
            },
            event_hash_chain_root: "0000000000000000000000000000000000000000000000000000000000000000"
                .to_string(),
            isolation_label: "guarded".to_string(),
            completion_state: "completed_with_evidence".to_string(),
            evidence_items: Vec::new(),
            changeset: ChangeSetRecord {
                files_modified: Vec::new(),
                diff_digest: sha256_hex(b""),
            },
            runner_execution_statements: Vec::new(),
            egress_calls: res.egress_calls.clone(),
            child_receipt_roots: Vec::new(),
            device_public_key: None,
            mandate_provenance: None,
            device_signature: String::new(),
        };
        receipt.sign(&key).expect("sign CDP receipt");
        assert!(receipt.verify_signature(&vk).expect("verify CDP receipt"));
        receipt.egress_calls[0].response_sha256 = "0".repeat(64);
        assert!(
            !receipt.verify_signature(&vk).unwrap_or(false),
            "tampering with CDP dom_sha256 in receipt must invalidate signature"
        );
    }

    #[tokio::test]
    async fn test_cdp_expected_text_mismatch_fails_honestly_with_real_digests() {
        let s = Scratch::new("bv_cdp_mismatch");
        let cfg = MockCdpConfig::default();
        let expected_dom_sha = sha256_hex(cfg.dom_html.as_bytes());
        let expected_png_sha = sha256_hex(&cfg.screenshot_bytes);
        let cdp_srv = spawn_mock_cdp_server(cfg).await;

        let mut ctx = s.ctx();
        ctx.egress_allowlist = vec!["127.0.0.1".to_string()];

        let res = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "http://127.0.0.1:4173/dashboard",
                    "expected_text": "Text That Never Rendered",
                    "render_mode": "cdp",
                    "cdp_ws_url": cdp_srv.ws_url,
                }),
                &ctx,
            )
            .await
            .expect("mismatch returns verification report with success=false");

        assert!(!res.success, "missing expected_text must fail verification");
        assert!(res.output.contains("FAIL"), "{}", res.output);
        let meta = res.browser_verification.as_ref().unwrap();
        assert_eq!(meta.renderer, "cdp");
        assert_eq!(meta.dom_sha256.as_deref(), Some(expected_dom_sha.as_str()));
        assert_eq!(
            meta.screenshot_sha256.as_deref(),
            Some(expected_png_sha.as_str())
        );
        assert_eq!(res.egress_calls.len(), 1);
    }

    #[tokio::test]
    async fn test_cdp_capture_screenshot_false_omits_screenshot_command_and_digest() {
        let s = Scratch::new("bv_cdp_no_shot");
        let cdp_srv = spawn_mock_cdp_server(MockCdpConfig::default()).await;

        let mut ctx = s.ctx();
        ctx.egress_allowlist = vec!["127.0.0.1".to_string()];

        let res = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "http://127.0.0.1:4173/dashboard",
                    "render_mode": "cdp",
                    "cdp_ws_url": cdp_srv.ws_url,
                    "capture_screenshot": false,
                }),
                &ctx,
            )
            .await
            .expect("CDP without screenshot succeeds");

        assert!(res.success);
        let meta = res.browser_verification.as_ref().unwrap();
        assert!(meta.screenshot_sha256.is_none());
        assert!(meta.screenshot_bytes.is_none());
        assert!(!res.output.contains("screenshot_sha256"));
        assert_eq!(
            *cdp_srv.methods.lock().unwrap(),
            vec![
                "Page.enable",
                "Page.navigate",
                "Runtime.evaluate",
                "Runtime.evaluate",
            ]
        );
    }

    #[tokio::test]
    async fn test_cdp_timeout_and_navigation_error_and_size_caps_fail_closed() {
        let s = Scratch::new("bv_cdp_faults");
        let mut ctx = s.ctx();
        ctx.egress_allowlist = vec!["127.0.0.1".to_string()];

        // 1. Timeout handling
        let slow_srv = spawn_mock_cdp_server(MockCdpConfig {
            stall_on_navigate_ms: Some(2_000),
            ..MockCdpConfig::default()
        })
        .await;
        let err_timeout = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "http://127.0.0.1:4173/slow",
                    "render_mode": "cdp",
                    "cdp_ws_url": slow_srv.ws_url,
                    "timeout_ms": 150,
                }),
                &ctx,
            )
            .await
            .expect_err("slow CDP server must time out");
        assert!(
            err_timeout.contains("timed out"),
            "expected timeout error, got: {err_timeout}"
        );

        // 2. Navigation errorText fails closed
        let nav_err_srv = spawn_mock_cdp_server(MockCdpConfig {
            navigate_error_text: Some("net::ERR_CONNECTION_REFUSED".to_string()),
            ..MockCdpConfig::default()
        })
        .await;
        let err_nav = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "http://127.0.0.1:4173/down",
                    "render_mode": "cdp",
                    "cdp_ws_url": nav_err_srv.ws_url,
                }),
                &ctx,
            )
            .await
            .expect_err("Page.navigate errorText must fail closed");
        assert!(
            err_nav.contains("ERR_CONNECTION_REFUSED"),
            "err_nav={err_nav}"
        );

        // 3. Invalid PNG bytes fail closed
        let bad_png_srv = spawn_mock_cdp_server(MockCdpConfig {
            screenshot_bytes: b"not-a-real-png-payload".to_vec(),
            ..MockCdpConfig::default()
        })
        .await;
        let err_png = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "http://127.0.0.1:4173/badpng",
                    "render_mode": "cdp",
                    "cdp_ws_url": bad_png_srv.ws_url,
                }),
                &ctx,
            )
            .await
            .expect_err("non-PNG screenshot bytes must fail closed");
        assert!(err_png.contains("valid PNG"), "err_png={err_png}");

        // 4. Byte caps fail closed without truncated digests
        let big_srv = spawn_mock_cdp_server(MockCdpConfig {
            dom_html: format!("<html><body>{}</body></html>", "A".repeat(4096)),
            ..MockCdpConfig::default()
        })
        .await;
        let endpoint = validate_cdp_ws_url(&big_srv.ws_url).unwrap();
        let tight_limits = CdpLimits {
            max_ws_message_bytes: 512,
            ..CdpLimits::default()
        };
        let err_cap = cdp::render_page(
            &endpoint,
            "http://127.0.0.1:4173/big",
            false,
            5_000,
            tight_limits,
        )
        .await
        .expect_err("oversized CDP frame must fail closed");
        assert!(
            err_cap.contains("exceeded maximum allowed size"),
            "err_cap={err_cap}"
        );
    }

    #[tokio::test]
    async fn test_cdp_uses_operator_ctx_and_env_fallback() {
        let _guard = cdp_env_lock().lock().await;
        let prev = std::env::var(CDP_WS_URL_ENV).ok();
        std::env::remove_var(CDP_WS_URL_ENV);

        let s = Scratch::new("bv_cdp_config_sources");
        let cdp_srv = spawn_mock_cdp_server(MockCdpConfig::default()).await;

        // 1. Operator ToolContext::browser_cdp_url
        let mut ctx = s.ctx();
        ctx.egress_allowlist = vec!["127.0.0.1".to_string()];
        ctx.browser_cdp_url = Some(cdp_srv.ws_url.clone());

        let res_ctx = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "http://127.0.0.1:4173/ctx-ok",
                    "expected_text": "Status OK",
                    "render_mode": "cdp",
                }),
                &ctx,
            )
            .await
            .expect("operator browser_cdp_url succeeds");
        assert!(res_ctx.success);

        // 2. VITNA_BROWSER_CDP_URL fallback when ctx.browser_cdp_url is None
        ctx.browser_cdp_url = None;
        std::env::set_var(CDP_WS_URL_ENV, &cdp_srv.ws_url);
        let res_env = BrowserVerifyTool
            .execute(
                json!({
                    "url_or_path": "http://127.0.0.1:4173/env-ok",
                    "expected_text": "Status OK",
                    "render_mode": "cdp",
                }),
                &ctx,
            )
            .await;

        if let Some(val) = prev {
            std::env::set_var(CDP_WS_URL_ENV, val);
        } else {
            std::env::remove_var(CDP_WS_URL_ENV);
        }

        let res_env = res_env.expect("VITNA_BROWSER_CDP_URL fallback succeeds");
        assert!(res_env.success);
        assert_eq!(
            res_env.browser_verification.as_ref().unwrap().renderer,
            "cdp"
        );
    }
}
