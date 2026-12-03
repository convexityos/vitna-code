//! End-to-end integration tests for brokered `net:http_fetch` egress through
//! `OrchestrationEngine`: exact-action approval with `effect_class == "network"`,
//! fail-closed allowlist enforcement, redacted `vitna.audit.v1.EgressCall`
//! hash-chained audit events, `broker_observed` evidence, and signed receipt
//! verification via `ReceiptVerifier`.

use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vitna_orchestration::audit;
use vitna_orchestration::{
    ApprovalDecision, ApprovalRequest, Approver, OrchestrationConfig, OrchestrationEngine,
    MAX_ROUNDS,
};
use vitna_protocol::messages::ToolProposed;
use vitna_protocol::type_url;
use vitna_providers::{
    Provider, ProviderRequest, ProviderResponse, ProviderStreamEvent, ProviderToolCall,
};
use vitna_receipt_verify::ReceiptVerifier;
use vitna_receipts::{generate_signing_key, EgressCallRecord};
use vitna_runner::FakeRunner;
use vitna_store::EventStore;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn scratch_workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "vitna_egress_orch_{}_{}_{}",
        tag,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("workspace");
    fs::write(dir.join("index.html"), "<html><body>Local App Ready</body></html>")
        .expect("seed html");
    dir
}

struct ScriptedProvider {
    replies: Mutex<VecDeque<Result<ProviderResponse, String>>>,
}

impl ScriptedProvider {
    fn new(replies: Vec<Result<ProviderResponse, String>>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
        }
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        "scripted"
    }
    fn parse_sse_event(&self, _: &str, _: &str) -> Result<Vec<ProviderStreamEvent>, String> {
        Ok(Vec::new())
    }
    async fn complete(&self, _req: &ProviderRequest) -> Result<ProviderResponse, String> {
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err("script exhausted".to_string()))
    }
}

fn say(text: &str) -> Result<ProviderResponse, String> {
    Ok(ProviderResponse {
        content: text.to_string(),
        finish_reason: "stop".to_string(),
        prompt_tokens: 10,
        completion_tokens: 5,
        model: Some("vitna/code".to_string()),
        ..Default::default()
    })
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> Result<ProviderResponse, String> {
    Ok(ProviderResponse {
        tool_calls: vec![ProviderToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments,
        }],
        finish_reason: "tool_calls".to_string(),
        prompt_tokens: 10,
        completion_tokens: 5,
        model: Some("vitna/code".to_string()),
        ..Default::default()
    })
}

struct RecordingApprover {
    decision: ApprovalDecision,
    asked: Mutex<Vec<ApprovalRequest>>,
}

impl RecordingApprover {
    fn new(decision: ApprovalDecision) -> Arc<Self> {
        Arc::new(Self {
            decision,
            asked: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl Approver for RecordingApprover {
    fn asks_a_person(&self) -> bool {
        true
    }
    async fn decide(&self, request: &ApprovalRequest) -> ApprovalDecision {
        self.asked.lock().unwrap().push(request.clone());
        self.decision.clone()
    }
}

async fn spawn_http_server(body: &'static str) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), hits)
}

fn build_engine(
    tag: &str,
    approver: Arc<RecordingApprover>,
    allowlist: Vec<String>,
) -> (OrchestrationEngine, Arc<Mutex<EventStore>>, PathBuf, String) {
    let root = scratch_workspace(tag);
    let store = Arc::new(Mutex::new(EventStore::open_in_memory().expect("store")));
    let runner = Arc::new(Mutex::new(
        FakeRunner::new(root.join("runner.journal")).expect("runner"),
    ));
    let key = generate_signing_key();
    let public_key = hex::encode(key.verifying_key().to_bytes());
    let config = OrchestrationConfig {
        session_id: format!("sess-{tag}"),
        run_id: format!("run-{tag}"),
        workspace_root: root.clone(),
        auto_approve: false,
        model_sku: "vitna/code".to_string(),
        provider_name: "scripted".to_string(),
        sandbox_guarantee: "guarded".to_string(),
        verification_command: None,
        allow_unsandboxed: false,
    };
    let mut engine = OrchestrationEngine::new(config, store.clone(), runner, key)
        .with_approver(approver)
        .with_egress_allowlist(allowlist);
    engine.routing_reason = "runtime_lane:vitna/code".to_string();
    (engine, store, root, public_key)
}

#[tokio::test]
async fn http_fetch_requires_network_approval_redacts_query_and_signs_egress_receipt() {
    let body = "vitna-egress-verified-payload";
    let (base_url, hits) = spawn_http_server(body).await;
    let approver = RecordingApprover::new(ApprovalDecision::Approved);
    let (mut engine, store, root, public_key) = build_engine(
        "http_fetch_ok",
        approver.clone(),
        vec!["127.0.0.1".to_string()],
    );

    let url_with_secret = format!("{base_url}/status?api_key=should-never-appear-in-receipt");
    let provider = ScriptedProvider::new(vec![
        call(
            "call-fetch-1",
            "http_fetch",
            json!({ "url": url_with_secret, "method": "GET" }),
        ),
        say("Fetched status cleanly."),
    ]);

    let turn = engine
        .run_agent_turn(&provider, &[], "Check local status endpoint", MAX_ROUNDS)
        .await
        .expect("turn should complete");
    assert_eq!(turn.text, "Fetched status cleanly.");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Operator was prompted for exact-action approval on http_fetch.
    {
        let asked = approver.asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].tool_name, "http_fetch");
        assert!(asked[0].description.contains("127.0.0.1"));
    }

    let receipt = engine.finalize_run().await.expect("finalize receipt");

    // Verify hash-chained events include ToolProposed(network) and EgressCall.
    let events = store
        .lock()
        .unwrap()
        .get_events(&receipt.run_id, 0)
        .expect("events");
    let proposed = events
        .iter()
        .find(|e| e.type_url == type_url::event::TOOL_PROPOSED)
        .expect("ToolProposed event");
    let proposed_msg: ToolProposed = serde_json::from_slice(&proposed.encrypted_payload).unwrap();
    assert_eq!(proposed_msg.effect_class, "network");

    let egress_event = events
        .iter()
        .find(|e| e.type_url == audit::EGRESS_CALL)
        .expect("vitna.audit.v1.EgressCall event must be recorded");
    let payload_text = String::from_utf8_lossy(&egress_event.encrypted_payload);
    assert!(
        !payload_text.contains("should-never-appear-in-receipt"),
        "query secret must be stripped from audit event: {payload_text}"
    );
    let event_rec: EgressCallRecord =
        serde_json::from_slice(&egress_event.encrypted_payload).unwrap();
    assert_eq!(event_rec.target_domain, "127.0.0.1");
    assert_eq!(event_rec.status_code, 200);

    // Verify signed receipt carries the exact EgressCallRecord and broker_observed evidence.
    let expected_sha = hex::encode(Sha256::digest(body.as_bytes()));
    assert_eq!(receipt.egress_calls.len(), 1);
    assert_eq!(receipt.egress_calls[0].target_domain, "127.0.0.1");
    assert_eq!(receipt.egress_calls[0].method, "GET");
    assert_eq!(receipt.egress_calls[0].status_code, 200);
    assert_eq!(receipt.egress_calls[0].response_sha256, expected_sha);
    assert!(
        !receipt.egress_calls[0]
            .redacted_url
            .contains("should-never-appear-in-receipt"),
        "query secret must be stripped from receipt"
    );
    assert!(receipt.evidence_items.iter().any(|ev| {
        ev.grade == "broker_observed"
            && ev.description.contains("Brokered HTTP GET")
            && ev.artifact_digest.as_deref() == Some(expected_sha.as_str())
    }));

    let report = ReceiptVerifier::verify_receipt(&receipt, Some(&public_key))
        .expect("verifier must succeed");
    assert!(report.is_valid, "errors: {:?}", report.errors);
    assert!(report.signature_verified);

    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn http_fetch_denied_by_operator_makes_zero_network_requests() {
    let (base_url, hits) = spawn_http_server("unreachable").await;
    let approver = RecordingApprover::new(ApprovalDecision::Rejected(
        "operator declined network fetch".to_string(),
    ));
    let (mut engine, store, root, public_key) = build_engine(
        "http_fetch_rejected",
        approver.clone(),
        vec!["127.0.0.1".to_string()],
    );

    let provider = ScriptedProvider::new(vec![
        call(
            "call-fetch-reject",
            "http_fetch",
            json!({ "url": format!("{base_url}/status") }),
        ),
        say("Understood, network fetch was declined."),
    ]);

    engine
        .run_agent_turn(&provider, &[], "Fetch status", MAX_ROUNDS)
        .await
        .expect("turn completes cleanly after rejection");
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let receipt = engine.finalize_run().await.expect("receipt");
    assert!(receipt.egress_calls.is_empty());
    let events = store
        .lock()
        .unwrap()
        .get_events(&receipt.run_id, 0)
        .expect("events");
    assert!(events.iter().all(|e| e.type_url != audit::EGRESS_CALL));

    let report = ReceiptVerifier::verify_receipt(&receipt, Some(&public_key)).unwrap();
    assert!(report.is_valid, "errors: {:?}", report.errors);

    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn http_fetch_fails_closed_without_allowlist_even_when_approved() {
    let (base_url, hits) = spawn_http_server("unreachable").await;
    let approver = RecordingApprover::new(ApprovalDecision::Approved);
    let (mut engine, _store, root, public_key) =
        build_engine("http_fetch_unallowlisted", approver.clone(), Vec::new());

    let provider = ScriptedProvider::new(vec![
        call(
            "call-fetch-denied",
            "http_fetch",
            json!({ "url": format!("{base_url}/status") }),
        ),
        say("Host is not allowlisted."),
    ]);

    engine
        .run_agent_turn(&provider, &[], "Fetch unallowlisted", MAX_ROUNDS)
        .await
        .expect("turn completes cleanly after broker denial");
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let receipt = engine.finalize_run().await.expect("receipt");
    assert!(receipt.egress_calls.is_empty());
    let report = ReceiptVerifier::verify_receipt(&receipt, Some(&public_key)).unwrap();
    assert!(report.is_valid, "errors: {:?}", report.errors);

    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn browser_verify_remote_requires_network_approval_while_local_file_stays_read_only() {
    let (base_url, hits) = spawn_http_server("<html><body>Remote Health OK</body></html>").await;
    let approver = RecordingApprover::new(ApprovalDecision::Approved);
    let (mut engine, store, root, public_key) = build_engine(
        "browser_verify_split",
        approver.clone(),
        vec!["127.0.0.1".to_string()],
    );

    let provider = ScriptedProvider::new(vec![
        call(
            "call-bv-local",
            "browser_verify",
            json!({ "url_or_path": "index.html", "expected_text": "Local App Ready" }),
        ),
        call(
            "call-bv-remote",
            "browser_verify",
            json!({ "url_or_path": format!("{base_url}/health"), "expected_text": "Remote Health OK" }),
        ),
        say("Both local and remote checks passed."),
    ]);

    engine
        .run_agent_turn(&provider, &[], "Verify local and remote", MAX_ROUNDS)
        .await
        .expect("turn completes");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Only the remote browser_verify call should have asked the operator for approval.
    {
        let asked = approver.asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].tool_name, "browser_verify");
    }

    let receipt = engine.finalize_run().await.expect("receipt");
    assert_eq!(receipt.egress_calls.len(), 1);
    assert_eq!(receipt.egress_calls[0].target_domain, "127.0.0.1");

    // Verify ToolProposed effect classes: local was "read", remote was "network".
    let events = store
        .lock()
        .unwrap()
        .get_events(&receipt.run_id, 0)
        .expect("events");
    let proposed_classes: Vec<String> = events
        .iter()
        .filter(|e| e.type_url == type_url::event::TOOL_PROPOSED)
        .map(|e| {
            serde_json::from_slice::<ToolProposed>(&e.encrypted_payload)
                .unwrap()
                .effect_class
        })
        .collect();
    assert_eq!(proposed_classes, vec!["read", "network"]);

    let report = ReceiptVerifier::verify_receipt(&receipt, Some(&public_key)).unwrap();
    assert!(report.is_valid, "errors: {:?}", report.errors);
    assert!(report.signature_verified);

    let _ = fs::remove_dir_all(&root);
}

const ORCH_SAMPLE_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
    0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15,
    0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T',
    0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
    0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
];

async fn spawn_orch_mock_cdp(
    dom_html: &'static str,
    visible_text: &'static str,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback mock CDP");
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);

    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            hits_c.fetch_add(1, Ordering::SeqCst);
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
                let accept = vitna_tools::cdp::compute_ws_accept_key(&key);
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
                    let mut head = [0u8; 2];
                    if reader.read_exact(&mut head).await.is_err() {
                        break;
                    }
                    let opcode = head[0] & 0x0f;
                    let masked = (head[1] & 0x80) != 0;
                    let len7 = head[1] & 0x7f;
                    let payload_len: usize = if len7 < 126 {
                        len7 as usize
                    } else if len7 == 126 {
                        let mut ext = [0u8; 2];
                        if reader.read_exact(&mut ext).await.is_err() {
                            break;
                        }
                        u16::from_be_bytes(ext) as usize
                    } else {
                        let mut ext = [0u8; 8];
                        if reader.read_exact(&mut ext).await.is_err() {
                            break;
                        }
                        u64::from_be_bytes(ext) as usize
                    };
                    let mask = if masked {
                        let mut mk = [0u8; 4];
                        if reader.read_exact(&mut mk).await.is_err() {
                            break;
                        }
                        Some(mk)
                    } else {
                        None
                    };
                    let mut payload = vec![0u8; payload_len];
                    if payload_len > 0 && reader.read_exact(&mut payload).await.is_err() {
                        break;
                    }
                    if let Some(mk) = mask {
                        for (i, b) in payload.iter_mut().enumerate() {
                            *b ^= mk[i % 4];
                        }
                    }
                    if opcode == 0x8 {
                        break;
                    }
                    if opcode != 0x1 {
                        continue;
                    }
                    let Ok(req) = serde_json::from_slice::<serde_json::Value>(&payload) else {
                        break;
                    };
                    let id = req.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let reply = match method {
                        "Page.enable" => json!({ "id": id, "result": {} }),
                        "Page.navigate" => {
                            json!({ "id": id, "result": { "frameId": "f1", "loaderId": "l1" } })
                        }
                        "Runtime.evaluate" => {
                            let expr = req
                                .get("params")
                                .and_then(|p| p.get("expression"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let val = if expr.contains("outerHTML") {
                                dom_html
                            } else {
                                visible_text
                            };
                            json!({
                                "id": id,
                                "result": { "result": { "type": "string", "value": val } }
                            })
                        }
                        "Page.captureScreenshot" => json!({
                            "id": id,
                            "result": { "data": vitna_tools::cdp::base64_encode(ORCH_SAMPLE_PNG) }
                        }),
                        _ => json!({ "id": id, "error": { "code": -32601, "message": "unknown" } }),
                    };
                    let bytes = reply.to_string().into_bytes();
                    let mut frame = Vec::with_capacity(bytes.len() + 10);
                    frame.push(0x81);
                    if bytes.len() < 126 {
                        frame.push(bytes.len() as u8);
                    } else {
                        frame.push(126);
                        frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
                    }
                    frame.extend_from_slice(&bytes);
                    if reader.get_mut().write_all(&frame).await.is_err() {
                        break;
                    }
                    let _ = reader.get_mut().flush().await;
                }
            });
        }
    });

    (
        format!("ws://127.0.0.1:{port}/devtools/page/orch-1"),
        hits,
        handle,
    )
}

#[tokio::test]
async fn browser_verify_cdp_requires_network_approval_records_audit_events_and_signs_receipt() {
    let dom = "<html><body><h1>CDP Hydrated OK</h1></body></html>";
    let text = "CDP Hydrated OK";
    let (cdp_ws_url, hits, server) = spawn_orch_mock_cdp(dom, text).await;

    let approver = RecordingApprover::new(ApprovalDecision::Approved);
    let (engine, store, root, public_key) = build_engine(
        "browser_verify_cdp_ok",
        approver.clone(),
        vec!["127.0.0.1".to_string()],
    );
    let mut engine = engine.with_browser_cdp_url(Some(cdp_ws_url));

    let target_url = "http://127.0.0.1:4173/app?api_key=must-not-leak";
    let provider = ScriptedProvider::new(vec![
        call(
            "call-bv-cdp-1",
            "browser_verify",
            json!({
                "url_or_path": target_url,
                "expected_text": "CDP Hydrated OK",
                "render_mode": "cdp",
                "capture_screenshot": true,
            }),
        ),
        say("Rendered DOM and screenshot verified."),
    ]);

    let turn = engine
        .run_agent_turn(&provider, &[], "Verify SPA via headless CDP", MAX_ROUNDS)
        .await
        .expect("CDP turn completes");
    assert_eq!(turn.text, "Rendered DOM and screenshot verified.");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    {
        let asked = approver.asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].tool_name, "browser_verify");
        assert!(asked[0].description.contains("127.0.0.1"));
        assert!(asked[0].description.contains("[render_mode=cdp]"));
    }

    let receipt = engine.finalize_run().await.expect("finalize CDP receipt");

    let expected_dom_sha = hex::encode(Sha256::digest(dom.as_bytes()));
    let expected_text_sha = hex::encode(Sha256::digest(text.as_bytes()));
    let expected_png_sha = hex::encode(Sha256::digest(ORCH_SAMPLE_PNG));

    // Verify hash-chained events carry effect_class == "network" and renderer == "cdp".
    let events = store
        .lock()
        .unwrap()
        .get_events(&receipt.run_id, 0)
        .expect("events");
    let proposed = events
        .iter()
        .find(|e| e.type_url == type_url::event::TOOL_PROPOSED)
        .expect("ToolProposed event");
    let proposed_msg: ToolProposed = serde_json::from_slice(&proposed.encrypted_payload).unwrap();
    assert_eq!(proposed_msg.effect_class, "network");

    let egress_event = events
        .iter()
        .find(|e| e.type_url == audit::EGRESS_CALL)
        .expect("vitna.audit.v1.EgressCall event must exist");
    let egress_val: serde_json::Value =
        serde_json::from_slice(&egress_event.encrypted_payload).unwrap();
    assert_eq!(egress_val["renderer"], "cdp");
    assert_eq!(egress_val["dom_sha256"], expected_dom_sha);
    assert_eq!(egress_val["text_sha256"], expected_text_sha);
    assert_eq!(egress_val["screenshot_sha256"], expected_png_sha);
    let event_text = String::from_utf8_lossy(&egress_event.encrypted_payload);
    assert!(
        !event_text.contains("must-not-leak"),
        "query secret must be stripped from audit event: {event_text}"
    );

    // Verify signed receipt carries EgressCallRecord + broker_observed DOM and PNG evidence.
    assert_eq!(receipt.egress_calls.len(), 1);
    assert_eq!(receipt.egress_calls[0].target_domain, "127.0.0.1");
    assert_eq!(receipt.egress_calls[0].method, "CDP_NAVIGATE");
    assert_eq!(
        receipt.egress_calls[0].redacted_url,
        "http://127.0.0.1:4173/app"
    );
    assert_eq!(receipt.egress_calls[0].response_sha256, expected_dom_sha);
    assert!(receipt.evidence_items.iter().any(|ev| {
        ev.grade == "broker_observed"
            && ev.description.contains("renderer=cdp")
            && ev.description.contains("rendered DOM")
            && ev.artifact_digest.as_deref() == Some(expected_dom_sha.as_str())
    }));
    assert!(receipt.evidence_items.iter().any(|ev| {
        ev.grade == "broker_observed"
            && ev.description.contains("renderer=cdp")
            && ev.description.contains("screenshot PNG")
            && ev.artifact_digest.as_deref() == Some(expected_png_sha.as_str())
    }));

    let report = ReceiptVerifier::verify_receipt(&receipt, Some(&public_key))
        .expect("ReceiptVerifier must succeed");
    assert!(report.is_valid, "errors: {:?}", report.errors);
    assert!(report.signature_verified);

    server.abort();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn browser_verify_cdp_rejected_or_unallowlisted_makes_zero_cdp_connections() {
    let (cdp_ws_url, hits, server) =
        spawn_orch_mock_cdp("<html><body>nope</body></html>", "nope").await;

    // Case 1: Operator rejects network approval -> zero CDP connections.
    let reject_approver = RecordingApprover::new(ApprovalDecision::Rejected(
        "operator declined CDP navigation".to_string(),
    ));
    let (engine, _store, root1, public_key1) = build_engine(
        "browser_verify_cdp_rejected",
        reject_approver,
        vec!["127.0.0.1".to_string()],
    );
    let mut engine = engine.with_browser_cdp_url(Some(cdp_ws_url.clone()));
    let provider1 = ScriptedProvider::new(vec![
        call(
            "call-bv-cdp-rej",
            "browser_verify",
            json!({
                "url_or_path": "http://127.0.0.1:4173/app",
                "render_mode": "cdp",
            }),
        ),
        say("Declined by operator."),
    ]);
    engine
        .run_agent_turn(&provider1, &[], "Verify rejected CDP", MAX_ROUNDS)
        .await
        .expect("turn finishes cleanly after rejection");
    let receipt1 = engine.finalize_run().await.expect("receipt1");
    assert!(receipt1.egress_calls.is_empty());
    assert!(ReceiptVerifier::verify_receipt(&receipt1, Some(&public_key1))
        .unwrap()
        .is_valid);

    // Case 2: Approved by operator, but empty egress allowlist -> zero CDP connections.
    let approve_approver = RecordingApprover::new(ApprovalDecision::Approved);
    let (engine2, _store2, root2, public_key2) = build_engine(
        "browser_verify_cdp_denied",
        approve_approver,
        Vec::new(),
    );
    let mut engine2 = engine2.with_browser_cdp_url(Some(cdp_ws_url));
    let provider2 = ScriptedProvider::new(vec![
        call(
            "call-bv-cdp-unallow",
            "browser_verify",
            json!({
                "url_or_path": "http://127.0.0.1:4173/app",
                "render_mode": "cdp",
            }),
        ),
        say("Refused by egress policy."),
    ]);
    engine2
        .run_agent_turn(&provider2, &[], "Verify unallowlisted CDP", MAX_ROUNDS)
        .await
        .expect("turn finishes cleanly after broker denial");
    let receipt2 = engine2.finalize_run().await.expect("receipt2");
    assert!(receipt2.egress_calls.is_empty());
    assert!(ReceiptVerifier::verify_receipt(&receipt2, Some(&public_key2))
        .unwrap()
        .is_valid);

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "neither rejected nor unallowlisted CDP calls may connect to CDP"
    );

    server.abort();
    let _ = fs::remove_dir_all(&root1);
    let _ = fs::remove_dir_all(&root2);
}
