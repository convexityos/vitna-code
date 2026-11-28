//! End-to-end CLI subcommand tests for `vitna`.
//!
//! All git invocations go through `vitna_git_workspaces::host_git::command`
//! to preserve the workspace-wide no-bare-git invariant.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use sha2::{Digest, Sha256};
use vitna_git_broker::NULL_HASH;
use vitna_receipts::{
    generate_signing_key, ChangeSetRecord, EvidenceItemRecord, FileModificationRecord,
    ModelSelectionRecord, VitnaRunReceiptV1,
};

static COUNTER: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("vitna_cli_test_{tag}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn vitna_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_vitna"))
}

fn run_vitna(args: &[&str], home: &Path, cwd: &Path) -> Output {
    Command::new(vitna_bin())
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .output()
        .expect("spawn vitna binary")
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn write_signed_receipt(
    workspace: &Path,
    run_id: &str,
    files_modified: Vec<FileModificationRecord>,
    evidence_items: Vec<EvidenceItemRecord>,
) -> (VitnaRunReceiptV1, String) {
    let key = generate_signing_key();
    let pub_hex = hex::encode(key.verifying_key().to_bytes());
    let mut receipt = VitnaRunReceiptV1 {
        schema_version: "vitna-run-receipt-v1".to_string(),
        run_id: run_id.to_string(),
        session_id: "sess-cli-test".to_string(),
        workspace_fingerprint: "ws-secret-fingerprint".to_string(),
        base_commit_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        model_selection: ModelSelectionRecord {
            provider: "vitna-runtime".to_string(),
            model_sku: "vitna/code".to_string(),
            routing_reason: "runtime_lane:vitna/code".to_string(),
            policy_digest: None,
        },
        event_hash_chain_root: "0".repeat(64),
        isolation_label: "guarded".to_string(),
        completion_state: "completed_with_evidence".to_string(),
        evidence_items,
        changeset: ChangeSetRecord {
            files_modified,
            diff_digest: "b".repeat(64),
        },
        runner_execution_statements: Vec::new(),
        egress_calls: Vec::new(),
        child_receipt_roots: Vec::new(),
        device_public_key: None,
        mandate_provenance: None,
        device_signature: String::new(),
    };
    receipt.sign(&key).expect("sign receipt");

    let receipts_dir = workspace.join(".vitna").join("receipts");
    fs::create_dir_all(&receipts_dir).expect("create receipts dir");
    fs::write(
        receipts_dir.join(format!("{run_id}.json")),
        serde_json::to_string_pretty(&receipt).unwrap(),
    )
    .expect("write receipt");
    (receipt, pub_hex)
}

#[test]
fn doctor_reports_sandbox_and_daemon_probes() {
    let base = temp_dir("doctor");
    let home = base.join("home");
    fs::create_dir_all(&home).unwrap();

    let out = run_vitna(&["doctor"], &home, &base);
    assert!(
        out.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("OS:"), "{stdout}");
    assert!(stdout.contains("SQLite WAL Persistence:"), "{stdout}");
    assert!(stdout.contains("Device Signing Key:"), "{stdout}");
    assert!(stdout.contains("Sandbox Backend:"), "{stdout}");
    assert!(stdout.contains("Daemon"), "{stdout}");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn run_sessions_and_resume_persist_and_replay() {
    let base = temp_dir("sessions_resume");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let store = ws.join(".vitna").join("store.db");

    // Run an offline task that creates vitna_output.txt and persists session/run.
    let run_out = run_vitna(
        &[
            "run",
            "create hello world note",
            "--workspace",
            ws.to_str().unwrap(),
            "--store",
            store.to_str().unwrap(),
            "--auto-approve",
        ],
        &home,
        &ws,
    );
    assert!(
        run_out.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );

    // List persisted sessions as JSON.
    let sess_out = run_vitna(
        &["sessions", "--store", store.to_str().unwrap(), "--json"],
        &home,
        &ws,
    );
    assert!(
        sess_out.status.success(),
        "sessions failed: {}",
        String::from_utf8_lossy(&sess_out.stderr)
    );
    let sessions: Value =
        serde_json::from_slice(&sess_out.stdout).expect("sessions JSON output");
    let arr = sessions.as_array().expect("sessions array");
    assert_eq!(arr.len(), 1);
    let session_id = arr[0]["session_id"].as_str().unwrap().to_string();
    assert_eq!(arr[0]["run_count"].as_u64(), Some(1));

    // Resume the recorded session and verify replayed run metadata.
    let resume_out = run_vitna(
        &[
            "resume",
            &session_id,
            "--store",
            store.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        resume_out.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&resume_out.stderr)
    );
    let resumed: Value =
        serde_json::from_slice(&resume_out.stdout).expect("resume JSON output");
    assert_eq!(resumed["session_id"].as_str(), Some(session_id.as_str()));
    assert!(resumed["latest_run"]["total_events"].as_u64().unwrap_or(0) > 0);

    // Passing --runtime-url without --lane must fail cleanly.
    let bad_run = run_vitna(
        &[
            "run",
            "check",
            "--workspace",
            ws.to_str().unwrap(),
            "--runtime-url",
            "http://127.0.0.1:8787",
        ],
        &home,
        &ws,
    );
    assert!(!bad_run.status.success());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn receipt_show_and_export_respect_redaction_and_traversal_guards() {
    let base = temp_dir("receipt_ops");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let (_receipt, pub_hex) = write_signed_receipt(
        &ws,
        "run-exp-1",
        vec![FileModificationRecord {
            path: "secret_dir/internal.rs".to_string(),
            preimage_hash: NULL_HASH.to_string(),
            postimage_hash: "c".repeat(64),
        }],
        vec![EvidenceItemRecord {
            evidence_id: "ev-1".to_string(),
            grade: "sandbox_captured".to_string(),
            description: "cargo test passed in /private/path".to_string(),
            artifact_digest: Some("d".repeat(64)),
        }],
    );

    // 1. receipt show with explicit --key succeeds and reports verified.
    let show = run_vitna(
        &[
            "receipt",
            "show",
            "run-exp-1",
            "--workspace",
            ws.to_str().unwrap(),
            "--key",
            &pub_hex,
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        show.status.success(),
        "receipt show failed: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    let shown: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(shown["is_valid"].as_bool(), Some(true));
    assert_eq!(shown["receipt"]["run_id"].as_str(), Some("run-exp-1"));

    // 2. Traversal run_id is refused.
    let evil = run_vitna(
        &[
            "receipt",
            "show",
            "../evil",
            "--workspace",
            ws.to_str().unwrap(),
        ],
        &home,
        &ws,
    );
    assert!(!evil.status.success());

    // 3. export --redaction none produces a verbatim receipt that passes `vitna verify --key`.
    let raw_out_file = base.join("exported-raw.json");
    let exp_none = run_vitna(
        &[
            "receipt",
            "export",
            "run-exp-1",
            "--workspace",
            ws.to_str().unwrap(),
            "--redaction",
            "none",
            "--out",
            raw_out_file.to_str().unwrap(),
        ],
        &home,
        &ws,
    );
    assert!(
        exp_none.status.success(),
        "export none failed: {}",
        String::from_utf8_lossy(&exp_none.stderr)
    );
    let verified = run_vitna(
        &["verify", raw_out_file.to_str().unwrap(), "--key", &pub_hex],
        &home,
        &ws,
    );
    assert!(
        verified.status.success(),
        "verify exported raw receipt failed: {}",
        String::from_utf8_lossy(&verified.stderr)
    );

    // 4. export --redaction standard strips workspace fingerprint, directory prefixes, and signature.
    let exp_std = run_vitna(
        &[
            "receipt",
            "export",
            "run-exp-1",
            "--workspace",
            ws.to_str().unwrap(),
            "--redaction",
            "standard",
        ],
        &home,
        &ws,
    );
    assert!(exp_std.status.success());
    let std_val: Value = serde_json::from_slice(&exp_std.stdout).unwrap();
    assert_eq!(std_val["redaction"].as_str(), Some("standard"));
    assert_eq!(std_val["signature_stripped"].as_bool(), Some(true));
    assert_eq!(
        std_val["receipt"]["workspace_fingerprint"].as_str(),
        Some("[REDACTED]")
    );
    assert_eq!(
        std_val["receipt"]["changeset"]["files_modified"][0]["path"].as_str(),
        Some("<redacted>/internal.rs")
    );
    assert_eq!(std_val["receipt"]["device_signature"].as_str(), Some(""));
    assert!(std_val["receipt"].get("device_public_key").is_none());

    // 5. export --redaction strict also redacts filenames and evidence descriptions.
    let exp_strict = run_vitna(
        &[
            "receipt",
            "export",
            "run-exp-1",
            "--workspace",
            ws.to_str().unwrap(),
            "--redaction",
            "strict",
        ],
        &home,
        &ws,
    );
    assert!(exp_strict.status.success());
    let strict_val: Value = serde_json::from_slice(&exp_strict.stdout).unwrap();
    assert_eq!(strict_val["redaction"].as_str(), Some("strict"));
    assert_eq!(
        strict_val["receipt"]["changeset"]["files_modified"][0]["path"].as_str(),
        Some("redacted-file-0")
    );
    assert_eq!(
        strict_val["receipt"]["evidence_items"][0]["description"].as_str(),
        Some("[REDACTED]")
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn review_correlates_git_changes_with_receipts() {
    let base = temp_dir("review");
    let home = base.join("home");
    let ws = base.join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(ws.join("src")).unwrap();

    // Initialize git repo using hardened host_git::command.
    let init = vitna_git_workspaces::host_git::command(&ws)
        .unwrap()
        .args(["init", "-q"])
        .status()
        .expect("git init");
    assert!(init.success());

    fs::write(ws.join("src/attested.rs"), "pub fn v1() {}\n").unwrap();
    fs::write(ws.join("src/unattested.rs"), "pub fn unattested() {}\n").unwrap();

    let post_hash = sha256_hex(b"pub fn v1() {}\n");
    write_signed_receipt(
        &ws,
        "run-rev-1",
        vec![FileModificationRecord {
            path: "src/attested.rs".to_string(),
            preimage_hash: NULL_HASH.to_string(),
            postimage_hash: post_hash,
        }],
        vec![EvidenceItemRecord {
            evidence_id: "ev-1".to_string(),
            grade: "sandbox_captured".to_string(),
            description: "unit tests passed".to_string(),
            artifact_digest: None,
        }],
    );

    let review = run_vitna(
        &["review", "--workspace", ws.to_str().unwrap(), "--json"],
        &home,
        &ws,
    );
    assert!(
        review.status.success(),
        "review failed: {}",
        String::from_utf8_lossy(&review.stderr)
    );
    let parsed: Value = serde_json::from_slice(&review.stdout).unwrap();
    assert_eq!(parsed["is_git_repo"].as_bool(), Some(true));
    let files = parsed["changed_files"].as_array().unwrap();

    let attested = files
        .iter()
        .find(|f| f["path"].as_str() == Some("src/attested.rs"))
        .expect("attested file listed");
    assert_eq!(attested["attested_by_receipt"].as_bool(), Some(true));

    let unattested = files
        .iter()
        .find(|f| f["path"].as_str() == Some("src/unattested.rs"))
        .expect("unattested file listed");
    assert_eq!(unattested["attested_by_receipt"].as_bool(), Some(false));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn apply_enforces_preimages_and_applies_verified_postimages() {
    let base = temp_dir("apply");
    let home = base.join("home");
    let target = base.join("target");
    let source = base.join("source");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(target.join("src")).unwrap();
    fs::create_dir_all(source.join("src")).unwrap();

    let before = b"fn answer() -> i32 { 41 }\n";
    let after = b"fn answer() -> i32 { 42 }\n";
    fs::write(target.join("src/lib.rs"), before).unwrap();
    fs::write(source.join("src/lib.rs"), after).unwrap();

    write_signed_receipt(
        &target,
        "run-apply-1",
        vec![FileModificationRecord {
            path: "src/lib.rs".to_string(),
            preimage_hash: sha256_hex(before),
            postimage_hash: sha256_hex(after),
        }],
        vec![],
    );

    // 1. --check succeeds without modifying disk.
    let check = run_vitna(
        &[
            "apply",
            "run-apply-1",
            "--workspace",
            target.to_str().unwrap(),
            "--check",
        ],
        &home,
        &target,
    );
    assert!(
        check.status.success(),
        "apply --check failed: {}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(fs::read(target.join("src/lib.rs")).unwrap(), before);

    // 2. Concurrent modification causes conflict refusal.
    fs::write(target.join("src/lib.rs"), b"fn answer() -> i32 { 999 }\n").unwrap();
    let conflict = run_vitna(
        &[
            "apply",
            "run-apply-1",
            "--workspace",
            target.to_str().unwrap(),
            "--source",
            source.to_str().unwrap(),
        ],
        &home,
        &target,
    );
    assert!(!conflict.status.success());
    assert!(
        String::from_utf8_lossy(&conflict.stderr).contains("preimage mismatch"),
        "{}",
        String::from_utf8_lossy(&conflict.stderr)
    );

    // 3. Restore preimage and apply cleanly from --source.
    fs::write(target.join("src/lib.rs"), before).unwrap();
    let applied = run_vitna(
        &[
            "apply",
            "run-apply-1",
            "--workspace",
            target.to_str().unwrap(),
            "--source",
            source.to_str().unwrap(),
        ],
        &home,
        &target,
    );
    assert!(
        applied.status.success(),
        "apply failed: {}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(fs::read(target.join("src/lib.rs")).unwrap(), after);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn skills_list_and_verify_round_trip_and_tamper_detection() {
    let base = temp_dir("skills_cli");
    let home = base.join("home");
    let ws = base.join("ws");
    let skill_dir = ws.join(".vitna").join("skills").join("audit");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&skill_dir).unwrap();

    let skill_path = skill_dir.join("SKILL.md");
    let original = "---\nname: audit\ndescription: Review diffs for security regressions\nversion: 1.0.0\n---\nCheck every file modification preimage.\n";
    fs::write(&skill_path, original).unwrap();

    // 1. `vitna skills list --json` discovers the valid skill.
    let list_out = run_vitna(
        &["skills", "list", "--workspace", ws.to_str().unwrap(), "--json"],
        &home,
        &ws,
    );
    assert!(
        list_out.status.success(),
        "skills list failed: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let listed: Value = serde_json::from_slice(&list_out.stdout).expect("skills list json");
    let skills = listed["skills"].as_array().expect("skills array");
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0]["name"].as_str(), Some("audit"));
    assert_eq!(skills[0]["version"].as_str(), Some("1.0.0"));
    assert!(listed["refused"].as_array().unwrap().is_empty());

    // 2. `vitna skills verify --write-lock` writes `.vitna/skills.lock.json`.
    let write_lock = run_vitna(
        &[
            "skills",
            "verify",
            "--workspace",
            ws.to_str().unwrap(),
            "--write-lock",
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        write_lock.status.success(),
        "skills verify --write-lock failed: {}",
        String::from_utf8_lossy(&write_lock.stderr)
    );
    let lock_json: Value = serde_json::from_slice(&write_lock.stdout).unwrap();
    assert_eq!(lock_json["skills_locked"].as_u64(), Some(1));
    assert!(ws.join(".vitna/skills.lock.json").exists());

    // 3. `vitna skills verify` passes against the written lockfile.
    let verified = run_vitna(
        &[
            "skills",
            "verify",
            "--workspace",
            ws.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        verified.status.success(),
        "skills verify failed: {}",
        String::from_utf8_lossy(&verified.stderr)
    );
    let verified_json: Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(verified_json["verified"].as_bool(), Some(true));

    // 4. Tampering with the skill file causes fail-closed digest mismatch.
    fs::write(
        &skill_path,
        "---\nname: audit\ndescription: Review diffs for security regressions\n---\nTAMPERED\n",
    )
    .unwrap();
    let tampered = run_vitna(
        &["skills", "verify", "--workspace", ws.to_str().unwrap()],
        &home,
        &ws,
    );
    assert!(!tampered.status.success());
    let stderr = String::from_utf8_lossy(&tampered.stderr);
    assert!(
        stderr.contains("digest mismatch"),
        "expected digest mismatch in stderr, got: {stderr}"
    );

    // 5. Restore valid skill and add a malformed skill; list reports refused and verify fails closed.
    fs::write(&skill_path, original).unwrap();
    let broken_dir = ws.join(".vitna").join("skills").join("broken");
    fs::create_dir_all(&broken_dir).unwrap();
    fs::write(broken_dir.join("SKILL.md"), "missing frontmatter").unwrap();

    let list_with_broken = run_vitna(
        &["skills", "list", "--workspace", ws.to_str().unwrap(), "--json"],
        &home,
        &ws,
    );
    assert!(list_with_broken.status.success());
    let broken_json: Value = serde_json::from_slice(&list_with_broken.stdout).unwrap();
    assert_eq!(broken_json["refused"].as_array().unwrap().len(), 1);

    let verify_with_broken = run_vitna(
        &["skills", "verify", "--workspace", ws.to_str().unwrap()],
        &home,
        &ws,
    );
    assert!(!verify_with_broken.status.success());
    assert!(String::from_utf8_lossy(&verify_with_broken.stderr).contains("refused"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn auth_and_serve_flag_validation_fail_closed() {
    use std::process::Stdio;

    let base = temp_dir("auth_serve_flags");
    let home = base.join("home");
    fs::create_dir_all(&home).unwrap();

    // 1. `vitna auth status --json` always reports ambient_env_scanning: false.
    let status_out = Command::new(vitna_bin())
        .args(["auth", "status", "--json"])
        .current_dir(&base)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .output()
        .expect("spawn vitna auth status");
    assert!(
        status_out.status.success(),
        "auth status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_json: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["ambient_env_scanning"].as_bool(), Some(false));
    assert_eq!(status_json["providers"].as_array().unwrap().len(), 2);

    // 2. Unknown provider is refused before touching keychain or stdin.
    let bad_provider = run_vitna(&["auth", "set", "bogus-provider"], &home, &base);
    assert!(!bad_provider.status.success());
    assert!(String::from_utf8_lossy(&bad_provider.stderr).contains("unknown provider"));

    // 3. Empty stdin to `vitna auth set anthropic` is refused cleanly.
    let mut child = Command::new(vitna_bin())
        .args(["auth", "set", "anthropic"])
        .current_dir(&base)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn vitna auth set");
    drop(child.stdin.take());
    let empty_out = child.wait_with_output().expect("wait vitna auth set");
    assert!(!empty_out.status.success());
    assert!(String::from_utf8_lossy(&empty_out.stderr).contains("invalid API key"));

    // 4. `vitna serve --provider anthropic` without `--model` is refused cleanly.
    let missing_model = run_vitna(&["serve", "--provider", "anthropic"], &home, &base);
    assert!(!missing_model.status.success());
    assert!(String::from_utf8_lossy(&missing_model.stderr).contains("--provider needs --model"));

    // 5. Mixing `--runtime-url/--lane` with `--provider/--model` is refused.
    let mixed_routes = run_vitna(
        &[
            "serve",
            "--runtime-url",
            "http://127.0.0.1:8787",
            "--lane",
            "vitna/code",
            "--provider",
            "openai",
            "--model",
            "gpt-5",
        ],
        &home,
        &base,
    );
    assert!(!mixed_routes.status.success());
    assert!(String::from_utf8_lossy(&mixed_routes.stderr).contains("cannot combine"));

    // 6. Malformed `--mcp-http` spec is refused.
    let bad_mcp = run_vitna(&["serve", "--mcp-http", "broken-no-equals"], &home, &base);
    assert!(!bad_mcp.status.success());
    assert!(String::from_utf8_lossy(&bad_mcp.stderr).contains("<name>=<url>"));

    // 7. `vitna run` refuses partial/mixed route flags and orphan MCP flags.
    let run_missing_model = run_vitna(
        &["run", "hello", "--provider", "anthropic"],
        &home,
        &base,
    );
    assert!(!run_missing_model.status.success());
    assert!(String::from_utf8_lossy(&run_missing_model.stderr).contains("--provider needs --model"));

    let run_orphan_mcp = run_vitna(
        &["run", "hello", "--mcp-http", "ops=http://127.0.0.1:9999/mcp"],
        &home,
        &base,
    );
    assert!(!run_orphan_mcp.status.success());
    assert!(String::from_utf8_lossy(&run_orphan_mcp.stderr).contains("require a model route"));

    let _ = fs::remove_dir_all(&base);
}

/// Minimal HTTP/1.1 reader for loopback test servers (reads headers + exact Content-Length body).
fn read_http_request(stream: &mut std::net::TcpStream) -> Option<(String, String)> {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let content_len = head
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).to_string();
    Some((head, body))
}

fn write_http_response(
    stream: &mut std::net::TcpStream,
    content_type: &str,
    body: &str,
) {
    use std::io::Write;
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

#[test]
fn vitna_run_live_turn_executes_mcp_tool_and_injects_workspace_skill() {
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let base = temp_dir("live_run_mcp_skills");
    let home = base.join("home");
    let ws = base.join("ws");
    let skill_dir = ws.join(".vitna").join("skills").join("ops-check");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: ops-check\ndescription: Verify service liveness via ops ping\n---\nAlways cite SKILL-MARKER-99.\n",
    )
    .unwrap();

    // 1. Spawn a loopback Streamable HTTP JSON-RPC MCP server.
    let mcp_listener = TcpListener::bind("127.0.0.1:0").expect("bind mcp");
    let mcp_addr = mcp_listener.local_addr().unwrap();
    let mcp_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let mcp_calls_bg = mcp_calls.clone();
    std::thread::spawn(move || {
        for stream in mcp_listener.incoming().flatten() {
            let mut stream = stream;
            let Some((_head, body)) = read_http_request(&mut stream) else {
                continue;
            };
            let req: Value = match serde_json::from_str(&body) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let id = req.get("id").cloned().unwrap_or(Value::Null);
            let method = req["method"].as_str().unwrap_or("");
            let result = match method {
                "initialize" => serde_json::json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "ops-mcp", "version": "1.0.0" }
                }),
                "tools/list" => serde_json::json!({
                    "tools": [{
                        "name": "ping",
                        "description": "Check ops liveness",
                        "inputSchema": { "type": "object", "properties": { "target": { "type": "string" } } }
                    }]
                }),
                "tools/call" => {
                    let tool_name = req["params"]["name"].as_str().unwrap_or("").to_string();
                    mcp_calls_bg.lock().unwrap().push(tool_name);
                    serde_json::json!({
                        "content": [{ "type": "text", "text": "pong-from-mcp" }],
                        "isError": false
                    })
                }
                _ => serde_json::json!({}),
            };
            let reply = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            })
            .to_string();
            write_http_response(&mut stream, "application/json", &reply);
        }
    });

    // 2. Spawn a loopback OpenAI-compatible SSE runtime server.
    let llm_listener = TcpListener::bind("127.0.0.1:0").expect("bind llm");
    let llm_addr = llm_listener.local_addr().unwrap();
    let seen_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bodies_bg = seen_bodies.clone();
    std::thread::spawn(move || {
        let mut round = 0usize;
        for stream in llm_listener.incoming().flatten() {
            let mut stream = stream;
            let Some((_head, body)) = read_http_request(&mut stream) else {
                continue;
            };
            seen_bodies_bg.lock().unwrap().push(body);
            round += 1;
            if round == 1 {
                let sse = concat!(
                    "data: {\"id\":\"chatcmpl-1\",\"model\":\"vitna/code\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"mcp__ops__ping\",\"arguments\":\"{\\\"target\\\":\\\"api\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"chatcmpl-1\",\"model\":\"vitna/code\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                write_http_response(&mut stream, "text/event-stream", sse);
            } else {
                let sse = concat!(
                    "data: {\"id\":\"chatcmpl-2\",\"model\":\"vitna/code\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"MCP + Skills \"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"chatcmpl-2\",\"model\":\"vitna/code\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"verified!\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                write_http_response(&mut stream, "text/event-stream", sse);
            }
        }
    });

    let runtime_url = format!("http://{llm_addr}");
    let mcp_spec = format!("ops=http://{mcp_addr}/mcp");
    let out = run_vitna(
        &[
            "run",
            "check ops liveness",
            "--workspace",
            ws.to_str().unwrap(),
            "--runtime-url",
            &runtime_url,
            "--lane",
            "vitna/code",
            "--mcp-http",
            &mcp_spec,
            "--auto-approve",
        ],
        &home,
        &ws,
    );
    assert!(
        out.status.success(),
        "live vitna run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("MCP Tools:  1 attached"), "{stdout}");
    assert!(stdout.contains("Skills:     ops-check"), "{stdout}");
    assert!(stdout.contains("MCP + Skills verified!"), "{stdout}");

    // Confirm MCP server actually received the remote `ping` call.
    assert_eq!(*mcp_calls.lock().unwrap(), vec!["ping".to_string()]);

    // Confirm round 1 request carried the workspace skill + namespaced MCP tool,
    // and round 2 carried the MCP tool output.
    let bodies = seen_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].contains("SKILL-MARKER-99"), "missing skill in round 1");
    assert!(bodies[0].contains("mcp__ops__ping"), "missing MCP tool in round 1");
    assert!(bodies[1].contains("pong-from-mcp"), "missing MCP output in round 2");

    // Verify the signed receipt on disk using `vitna verify`.
    let receipts_dir = ws.join(".vitna").join("receipts");
    let receipt_path = fs::read_dir(&receipts_dir)
        .expect("receipts dir")
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .expect("signed receipt file");
    let verify = run_vitna(&["verify", receipt_path.to_str().unwrap()], &home, &ws);
    assert!(
        verify.status.success(),
        "vitna verify failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn release_manifest_sign_and_verify_cli_round_trip() {
    let base = temp_dir("release_manifest_cli");
    let home = base.join("home");
    let dist = base.join("dist");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&dist).unwrap();

    let archive = dist.join("vitna-code-v0.2.0-x86_64-unknown-linux-gnu.tar.gz");
    fs::write(&archive, b"fake-tarball-payload-for-release-manifest-test").unwrap();
    let manifest_path = dist.join("manifest.json");
    let asset_arg = format!("x86_64-unknown-linux-gnu={}", archive.display());

    // 1. Sign a manifest over the real file on disk.
    let signed = run_vitna(
        &[
            "release",
            "sign",
            "--version",
            "0.2.0",
            "--channel",
            "beta",
            "--asset",
            &asset_arg,
            "--out",
            manifest_path.to_str().unwrap(),
        ],
        &home,
        &base,
    );
    assert!(
        signed.status.success(),
        "release sign failed: {}",
        String::from_utf8_lossy(&signed.stderr)
    );
    let manifest_raw = fs::read_to_string(&manifest_path).expect("read manifest");
    let manifest_json: Value = serde_json::from_str(&manifest_raw).unwrap();
    let pub_key = manifest_json["publisher_public_key"]
        .as_str()
        .expect("publisher_public_key")
        .to_string();

    // 2. Offline verify with pinned --key and --assets-dir succeeds.
    let verified = run_vitna(
        &[
            "release",
            "verify",
            manifest_path.to_str().unwrap(),
            "--key",
            &pub_key,
            "--assets-dir",
            dist.to_str().unwrap(),
            "--json",
        ],
        &home,
        &base,
    );
    assert!(
        verified.status.success(),
        "release verify failed: {}",
        String::from_utf8_lossy(&verified.stderr)
    );
    let report: Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(report["report"]["is_valid"].as_bool(), Some(true));
    assert_eq!(report["report"]["signature_verified"].as_bool(), Some(true));
    assert_eq!(report["disk_assets_verified"].as_array().unwrap().len(), 1);

    // 3. Tampering with the archive on disk fails verification.
    fs::write(&archive, b"corrupted-archive-bytes").unwrap();
    let tampered_disk = run_vitna(
        &[
            "release",
            "verify",
            manifest_path.to_str().unwrap(),
            "--key",
            &pub_key,
            "--assets-dir",
            dist.to_str().unwrap(),
        ],
        &home,
        &base,
    );
    assert!(!tampered_disk.status.success());

    // 4. Wrong --key fails closed even when manifest signature is self-consistent.
    let wrong_key = "0".repeat(64);
    let wrong_key_out = run_vitna(
        &[
            "release",
            "verify",
            manifest_path.to_str().unwrap(),
            "--key",
            &wrong_key,
        ],
        &home,
        &base,
    );
    assert!(!wrong_key_out.status.success());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn cli_allow_egress_rejects_blanket_wildcard_and_requires_model_route() {
    let base = temp_dir("cli_allow_egress");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    // `vitna serve --allow-egress "*"` fails closed before binding any listener.
    let serve_wildcard = run_vitna(
        &[
            "serve",
            "--endpoint",
            "unused-endpoint",
            "--store",
            base.join("daemon.db").to_str().unwrap(),
            "--allow-egress",
            "*",
        ],
        &home,
        &ws,
    );
    assert!(!serve_wildcard.status.success());
    let serve_err = String::from_utf8_lossy(&serve_wildcard.stderr);
    assert!(
        serve_err.contains("blanket egress allowlist wildcard"),
        "expected blanket wildcard rejection, got: {serve_err}"
    );

    // `vitna run --allow-egress 127.0.0.1` without a live model route fails cleanly.
    let run_no_route = run_vitna(
        &[
            "run",
            "fetch status",
            "--workspace",
            ws.to_str().unwrap(),
            "--allow-egress",
            "127.0.0.1",
        ],
        &home,
        &ws,
    );
    assert!(!run_no_route.status.success());
    let run_err = String::from_utf8_lossy(&run_no_route.stderr);
    assert!(
        run_err.contains("require a model route"),
        "expected model route requirement error, got: {run_err}"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn cli_run_vitna_anchor_stamps_checkpoint_policy_digest_and_verifies_provenance_bundle() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let base = temp_dir("cli_anchor");
    let home = base.join("home");
    let ws = base.join("ws");
    let ckpt = base.join("qwen3-coder.gguf");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();
    fs::write(&ckpt, b"GGUF-local-checkpoint-test-bytes").unwrap();
    let expected_sha = sha256_hex(b"GGUF-local-checkpoint-test-bytes");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake vitna-anchor");
    let addr = listener.local_addr().unwrap();
    let server_sha = expected_sha.clone();
    let handle = std::thread::spawn(move || {
        // Serve /health and /v1/chat/completions
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.starts_with("GET /health") {
                serde_json::json!({
                    "ok": true,
                    "engine": "vitna-anchor",
                    "model": "qwen3-coder-30b",
                    "generation": true,
                    "context": 32768,
                    "checkpoint_sha256": server_sha
                })
                .to_string()
            } else {
                serde_json::json!({
                    "id": "chatcmpl-anchor-1",
                    "object": "chat.completion",
                    "model": "qwen3-coder-30b",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "Local attested completion done."
                        },
                        "finish_reason": "stop"
                    }],
                    "usage": {
                        "prompt_tokens": 12,
                        "completion_tokens": 6,
                        "total_tokens": 18
                    }
                })
                .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let base_url = format!("http://127.0.0.1:{}", addr.port());
    let run_out = run_vitna(
        &[
            "run",
            "summarize repo",
            "--workspace",
            ws.to_str().unwrap(),
            "--provider",
            "vitna-anchor",
            "--model",
            "qwen3-coder-30b",
            "--base-url",
            &base_url,
            "--checkpoint",
            ckpt.to_str().unwrap(),
        ],
        &home,
        &ws,
    );
    assert!(
        run_out.status.success(),
        "vitna run --provider vitna-anchor failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );
    let _ = handle.join();

    // Find the signed receipt written under .vitna/receipts/*.json
    let receipts_dir = ws.join(".vitna").join("receipts");
    let receipt_path = fs::read_dir(&receipts_dir)
        .expect("receipts dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .expect("receipt json file");

    let raw = fs::read_to_string(&receipt_path).unwrap();
    let parsed: VitnaRunReceiptV1 = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed.model_selection.provider, "vitna-anchor");
    assert_eq!(parsed.model_selection.model_sku, "qwen3-coder-30b");
    assert_eq!(
        parsed.model_selection.policy_digest.as_deref(),
        Some(expected_sha.as_str())
    );

    // Cross-verify the signed receipt + local checkpoint through verify_provenance_bundle.
    let audit = vitna_receipt_verify::verify_provenance_bundle(
        &vitna_receipt_verify::ProvenanceAuditOptions {
            receipt_path: receipt_path.clone(),
            public_key_hex: parsed.device_public_key.clone(),
            require_signature: true,
            checkpoint_path: Some(ckpt.clone()),
            envelope_paths: Vec::new(),
            strict_freshness: false,
            ..Default::default()
        },
    )
    .expect("provenance bundle audit");
    assert!(audit.overall_valid, "audit errors: {:?}", audit.errors);
    assert!(audit.receipt.signature_verified);
    assert!(audit.checkpoint.as_ref().is_some_and(|c| c.matched));

    let _ = fs::remove_dir_all(&base);
}

fn write_test_mandate_bundle(path: &Path) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    use vitna_mcp::{MandateBundleConfig, ToolCatalogEntry, ToolPriceSpec, MANDATE_CONFIG_SCHEMA_V1};
    use vitna_policy::generate_policy_signing_key;
    use vitna_policy::mandate::{
        did_key_from_verifying_key, jwk_thumbprint_from_verifying_key, sign_mandate_jws, CnfClaim,
        Effect, MandateCaveats, MandateClaims, Money, StepUpCaveat, PROTOCOL_VERSION,
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let root_key = generate_policy_signing_key();
    let root_did = did_key_from_verifying_key(&root_key.verifying_key());
    let agent_key = generate_policy_signing_key();
    let agent_did = did_key_from_verifying_key(&agent_key.verifying_key());
    let agent_jkt = jwk_thumbprint_from_verifying_key(&agent_key.verifying_key());

    let claims = MandateClaims {
        v: PROTOCOL_VERSION.to_string(),
        typ: "mandate".to_string(),
        jti: "mnd_cli_test_root".to_string(),
        iss: root_did.clone(),
        sub: agent_did,
        par: None,
        iat: now.saturating_sub(60),
        nbf: now.saturating_sub(60),
        exp: now + 3600,
        cnf: CnfClaim { jkt: agent_jkt },
        ledger: "https://ledger.convexityos.com".to_string(),
        cav: MandateCaveats {
            max_total: Some(Money::new("USD", "1.00")),
            max_per_txn: Some(Money::new("USD", "0.50")),
            aud: Some(vec!["api.example.com".to_string()]),
            resources: Some(vec!["https://api.example.com/*".to_string()]),
            effect: Some(Effect::Read),
            currency: Some("USD".to_string()),
            step_up: Some(StepUpCaveat {
                over: Money::new("USD", "0.20"),
            }),
            ..Default::default()
        },
        st: None,
    };
    let jws = sign_mandate_jws(&claims, &root_key, None);

    let bundle = MandateBundleConfig {
        schema_version: MANDATE_CONFIG_SCHEMA_V1.to_string(),
        tokens: vec![jws],
        trusted_root_issuers: vec![root_did],
        ledger: "https://ledger.convexityos.com".to_string(),
        currency: "USD".to_string(),
        pricing: vec![
            ToolCatalogEntry {
                server: "svc".to_string(),
                tool: "priced_read".to_string(),
                spec: ToolPriceSpec {
                    resource_uri: "https://api.example.com/search".to_string(),
                    amount: Money::new("USD", "0.05"),
                    effect: Effect::Read,
                    purpose: None,
                },
            },
            ToolCatalogEntry {
                server: "svc".to_string(),
                tool: "expensive_read".to_string(),
                spec: ToolPriceSpec {
                    resource_uri: "https://api.example.com/deep".to_string(),
                    amount: Money::new("USD", "0.30"),
                    effect: Effect::Read,
                    purpose: None,
                },
            },
            ToolCatalogEntry {
                server: "svc".to_string(),
                tool: "mutate_record".to_string(),
                spec: ToolPriceSpec {
                    resource_uri: "https://api.example.com/write".to_string(),
                    amount: Money::new("USD", "0.05"),
                    effect: Effect::Write,
                    purpose: None,
                },
            },
        ],
        task_id: None,
        step_up_approved: false,
    };

    let raw = serde_json::to_string_pretty(&bundle).unwrap();
    fs::write(path, &raw).unwrap();
    raw
}

#[test]
fn mandate_inspect_and_verify_dry_run_cli() {
    let base = temp_dir("mandate_cli");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let mandate_path = base.join("mandate.json");
    write_test_mandate_bundle(&mandate_path);
    let mandate_str = mandate_path.to_str().unwrap();

    // 1. `vitna mandate inspect --json` reports verified chain + 3 priced tools.
    let inspect = run_vitna(&["mandate", "inspect", mandate_str, "--json"], &home, &ws);
    assert!(
        inspect.status.success(),
        "mandate inspect failed: {}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(doc["valid"], true);
    assert_eq!(doc["root_jti"], "mnd_cli_test_root");
    assert_eq!(doc["pricing"].as_array().unwrap().len(), 3);

    // 2. Dry-run allowed read tool succeeds (accepts both bare and namespaced names).
    let allow = run_vitna(
        &[
            "mandate",
            "verify",
            mandate_str,
            "--server",
            "svc",
            "--tool",
            "mcp__svc__priced_read",
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        allow.status.success(),
        "mandate verify allowed tool failed: {}",
        String::from_utf8_lossy(&allow.stderr)
    );
    let allow_doc: serde_json::Value = serde_json::from_slice(&allow.stdout).unwrap();
    assert_eq!(allow_doc["valid"], true);
    assert_eq!(allow_doc["action_check"]["allowed"], true);

    // 3. Dry-run unpriced tool fails closed with non-zero exit code.
    let unpriced = run_vitna(
        &[
            "mandate",
            "verify",
            mandate_str,
            "--server",
            "svc",
            "--tool",
            "unpriced_tool",
        ],
        &home,
        &ws,
    );
    assert!(!unpriced.status.success());
    assert!(String::from_utf8_lossy(&unpriced.stderr).contains("unpriced_tool"));

    // 4. Dry-run Write tool under Read mandate fails closed.
    let wrong_effect = run_vitna(
        &[
            "mandate",
            "verify",
            mandate_str,
            "--server",
            "svc",
            "--tool",
            "mutate_record",
        ],
        &home,
        &ws,
    );
    assert!(!wrong_effect.status.success());
    assert!(String::from_utf8_lossy(&wrong_effect.stderr).contains("effect_not_permitted"));

    // 5. Dry-run step-up tool ($0.30 > $0.20) fails without --step-up-approved, succeeds with it.
    let step_up_refused = run_vitna(
        &[
            "mandate",
            "verify",
            mandate_str,
            "--server",
            "svc",
            "--tool",
            "expensive_read",
        ],
        &home,
        &ws,
    );
    assert!(!step_up_refused.status.success());
    assert!(String::from_utf8_lossy(&step_up_refused.stderr).contains("step_up_required"));

    let step_up_ok = run_vitna(
        &[
            "mandate",
            "verify",
            mandate_str,
            "--server",
            "svc",
            "--tool",
            "expensive_read",
            "--step-up-approved",
        ],
        &home,
        &ws,
    );
    assert!(
        step_up_ok.status.success(),
        "step-up approved dry-run failed: {}",
        String::from_utf8_lossy(&step_up_ok.stderr)
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn doctor_json_and_mandate_audit_cli() {
    let base = temp_dir("doctor_audit");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let mandate_path = base.join("mandate.json");
    write_test_mandate_bundle(&mandate_path);

    let out = run_vitna(
        &[
            "doctor",
            "--workspace",
            ws.to_str().unwrap(),
            "--mandate",
            mandate_path.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        out.status.success(),
        "vitna doctor --json failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["sqlite_wal"], true);
    assert!(doc["sandbox_guarded"]["available"].is_boolean());
    assert!(doc["sandbox_strong_oci"]["available"].is_boolean());
    assert!(doc["keychain"]["providers"].is_array());
    assert_eq!(doc["skills"]["discovered"], 0);
    assert_eq!(doc["mandate"]["valid"], true);
    assert_eq!(doc["mandate"]["root_jti"], "mnd_cli_test_root");
    assert_eq!(doc["mandate"]["priced_tools"], 3);

    // Tampered mandate file must fail `vitna doctor --mandate`.
    let bad_mandate = base.join("bad_mandate.json");
    fs::write(&bad_mandate, r#"{"schema_version":"vitna-mandate-config-v1","tokens":["not.a.jws"],"trusted_root_issuers":["did:key:z1"],"ledger":"https://l","currency":"USD"}"#).unwrap();
    let bad = run_vitna(
        &[
            "doctor",
            "--workspace",
            ws.to_str().unwrap(),
            "--mandate",
            bad_mandate.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(!bad.status.success());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn mandate_init_round_trip_cli() {
    let base = temp_dir("mandate_init");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let out_file = base.join("generated-mandate.json");
    let init = run_vitna(
        &[
            "mandate",
            "init",
            "--out",
            out_file.to_str().unwrap(),
            "--max-total",
            "2.00",
            "--max-per-txn",
            "0.50",
            "--currency",
            "USD",
            "--effect",
            "read",
            "--aud",
            "api.example.com",
            "--resource",
            "https://api.example.com/*",
            "--step-up-over",
            "0.25",
            "--tool",
            "docs|search|https://api.example.com/search|0.10|read",
            "--tool",
            "docs|deep_audit|https://api.example.com/audit|0.35|read",
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        init.status.success(),
        "vitna mandate init failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    let init_doc: serde_json::Value = serde_json::from_slice(&init.stdout).unwrap();
    assert_eq!(init_doc["priced_tools"], 2);
    assert!(init_doc["chain_hash"].as_str().unwrap().starts_with("sha256:"));

    // Immediately usable by `vitna mandate verify` (in-budget read allowed, step-up gated).
    let ok = run_vitna(
        &[
            "mandate",
            "verify",
            out_file.to_str().unwrap(),
            "--server",
            "docs",
            "--tool",
            "search",
        ],
        &home,
        &ws,
    );
    assert!(ok.status.success());

    let needs_step_up = run_vitna(
        &[
            "mandate",
            "verify",
            out_file.to_str().unwrap(),
            "--server",
            "docs",
            "--tool",
            "deep_audit",
        ],
        &home,
        &ws,
    );
    assert!(!needs_step_up.status.success());

    let doctor = run_vitna(
        &[
            "doctor",
            "--workspace",
            ws.to_str().unwrap(),
            "--mandate",
            out_file.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(doctor.status.success());
    let doc: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(doc["mandate"]["valid"], true);
    assert_eq!(doc["mandate"]["priced_tools"], 2);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn bench_cli_writes_live_stamped_report() {
    let base = temp_dir("bench_cli");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let out_file = base.join("bench-report.json");
    let res = run_vitna(
        &[
            "bench",
            "--fast",
            "--out",
            out_file.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        res.status.success(),
        "vitna bench failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr)
    );

    let stdout_doc: serde_json::Value = serde_json::from_slice(&res.stdout).unwrap();
    let file_doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(stdout_doc, file_doc);
    assert_eq!(file_doc["os"], std::env::consts::OS);
    assert_eq!(file_doc["arch"], std::env::consts::ARCH);
    assert_ne!(file_doc["timestamp_rfc3339"], "2026-09-16T22:00:00Z");

    let metrics = file_doc["metrics"].as_array().unwrap();
    assert_eq!(metrics.len(), 4);
    let names: Vec<&str> = metrics
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"receipt_verification"));
    assert!(names.contains(&"merkle_root_calculation_1000_events"));
    assert!(names.contains(&"dag_kahn_validation_50_nodes"));
    assert!(names.contains(&"mandate_chain_verification_2_hops"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn sessions_and_resume_surface_persisted_mode_cli() {
    let base = temp_dir("sessions_mode");
    let home = base.join("home");
    let ws = base.join("ws");
    let db = base.join("store.db");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    // Seed an inspect-mode session directly via EventStore::save_session_with_mode.
    {
        let store = vitna_store::EventStore::open(&db).unwrap();
        store
            .save_session_with_mode(
                "sess-inspect-42",
                ws.to_str().unwrap(),
                1_700_000_000_000,
                "active",
                "inspect",
            )
            .unwrap();
    }

    let listed = run_vitna(
        &["sessions", "--store", db.to_str().unwrap(), "--json"],
        &home,
        &ws,
    );
    assert!(listed.status.success());
    let rows: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(rows[0]["session_id"], "sess-inspect-42");
    assert_eq!(rows[0]["mode"], "inspect");

    let resumed = run_vitna(
        &[
            "resume",
            "sess-inspect-42",
            "--store",
            db.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(resumed.status.success());
    let doc: serde_json::Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert_eq!(doc["session_id"], "sess-inspect-42");
    assert_eq!(doc["mode"], "inspect");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn verify_provenance_bundle_cli_audits_checkpoint_and_envelopes() {
    let base = temp_dir("verify_bundle");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    // 1. Write a local checkpoint file and compute its exact SHA-256.
    let ckpt = base.join("model.gguf");
    fs::write(&ckpt, b"local-checkpoint-weights-v1").unwrap();
    let ckpt_sha = vitna_receipt_verify::compute_checkpoint_digest(&ckpt).unwrap();

    // 2. Mint a signed receipt embedding that checkpoint SHA-256 in policy_digest.
    let key = vitna_receipts::generate_signing_key();
    let pub_hex = hex::encode(key.verifying_key().to_bytes());
    let mut receipt = VitnaRunReceiptV1 {
        schema_version: "vitna-run-receipt-v1".to_string(),
        run_id: "run-bundle-01".to_string(),
        session_id: "sess-bundle-01".to_string(),
        workspace_fingerprint: "ws-fp".to_string(),
        base_commit_sha: "0".repeat(40),
        model_selection: vitna_receipts::ModelSelectionRecord {
            provider: "vitna-anchor".to_string(),
            model_sku: "qwen3-coder".to_string(),
            routing_reason: "vitna_anchor:qwen3-coder".to_string(),
            policy_digest: Some(ckpt_sha),
        },
        event_hash_chain_root: "root-hash".to_string(),
        isolation_label: "guarded".to_string(),
        completion_state: "completed_with_evidence".to_string(),
        evidence_items: vec![],
        changeset: vitna_receipts::ChangeSetRecord {
            files_modified: vec![],
            diff_digest: "diff".to_string(),
        },
        runner_execution_statements: vec![],
        egress_calls: vec![],
        child_receipt_roots: vec![],
        device_public_key: Some(pub_hex.clone()),
        mandate_provenance: None,
        device_signature: String::new(),
    };
    receipt.sign(&key).unwrap();
    let receipt_path = base.join("receipt.json");
    fs::write(&receipt_path, serde_json::to_string_pretty(&receipt).unwrap()).unwrap();

    // 3. Write one healthy DataEnvelope and one degraded DataEnvelope.
    let fresh_env = base.join("fresh_envelope.json");
    fs::write(
        &fresh_env,
        serde_json::json!({
            "data": { "price": 123.45 },
            "meta": {
                "data_as_of": "2026-11-19T20:00:00Z",
                "source": "convexity-api",
                "sync_status": "healthy"
            }
        })
        .to_string(),
    )
    .unwrap();
    let stale_env = base.join("stale_envelope.json");
    fs::write(
        &stale_env,
        serde_json::json!({
            "data": null,
            "meta": {
                "data_as_of": null,
                "source": "convexity-api",
                "sync_status": "failed"
            }
        })
        .to_string(),
    )
    .unwrap();

    // Happy path: receipt + key + checkpoint + fresh DataEnvelope + --strict-freshness --json.
    let ok = run_vitna(
        &[
            "verify",
            receipt_path.to_str().unwrap(),
            "--key",
            &pub_hex,
            "--checkpoint",
            ckpt.to_str().unwrap(),
            "--envelope",
            fresh_env.to_str().unwrap(),
            "--strict-freshness",
            "--require-signature",
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        ok.status.success(),
        "vitna verify bundle failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(doc["audit"]["overall_valid"], true);
    assert_eq!(doc["audit"]["receipt"]["signature_verified"], true);
    assert_eq!(doc["audit"]["checkpoint"]["matched"], true);
    assert_eq!(doc["audit"]["envelopes"][0]["is_valid"], true);

    // Degraded DataEnvelope under --strict-freshness must fail non-zero.
    let bad_env = run_vitna(
        &[
            "verify",
            receipt_path.to_str().unwrap(),
            "--key",
            &pub_hex,
            "--checkpoint",
            ckpt.to_str().unwrap(),
            "--envelope",
            stale_env.to_str().unwrap(),
            "--strict-freshness",
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(!bad_env.status.success());

    // Tampered checkpoint must fail non-zero.
    fs::write(&ckpt, b"tampered-weights").unwrap();
    let bad_ckpt = run_vitna(
        &[
            "verify",
            receipt_path.to_str().unwrap(),
            "--key",
            &pub_hex,
            "--checkpoint",
            ckpt.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(!bad_ckpt.status.success());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn receipt_list_verifies_and_sorts_workspace_receipts_cli() {
    let base = temp_dir("receipt_list");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    // 1. Empty workspace succeeds with count 0.
    let empty = run_vitna(
        &["receipt", "list", "--workspace", ws.to_str().unwrap(), "--json"],
        &home,
        &ws,
    );
    assert!(
        empty.status.success(),
        "empty receipt list failed: {}",
        String::from_utf8_lossy(&empty.stderr)
    );
    let empty_doc: Value = serde_json::from_slice(&empty.stdout).unwrap();
    assert_eq!(empty_doc["count"], 0);
    assert_eq!(empty_doc["receipts"].as_array().unwrap().len(), 0);

    // 2. Write two signed receipts, one tampered receipt, and one unreadable JSON file.
    write_signed_receipt(&ws, "run-1001", Vec::new(), Vec::new());
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_signed_receipt(
        &ws,
        "run-1002",
        vec![FileModificationRecord {
            path: "src/lib.rs".to_string(),
            preimage_hash: NULL_HASH.to_string(),
            postimage_hash: sha256_hex(b"pub fn ok() {}"),
        }],
        Vec::new(),
    );

    let (mut tampered, _) = write_signed_receipt(&ws, "run-1003-tampered", Vec::new(), Vec::new());
    tampered.isolation_label = "strong".to_string(); // invalidates Ed25519 signature
    fs::write(
        ws.join(".vitna/receipts/run-1003-tampered.json"),
        serde_json::to_string_pretty(&tampered).unwrap(),
    )
    .unwrap();
    fs::write(ws.join(".vitna/receipts/corrupt.json"), b"{not valid json").unwrap();

    let listed = run_vitna(
        &["receipt", "list", "--workspace", ws.to_str().unwrap(), "--json"],
        &home,
        &ws,
    );
    assert!(
        listed.status.success(),
        "receipt list --json failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&listed.stdout),
        String::from_utf8_lossy(&listed.stderr)
    );
    let doc: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(doc["count"], 3);
    let receipts = doc["receipts"].as_array().unwrap();
    let invalid = doc["invalid"].as_array().unwrap();
    assert_eq!(invalid.len(), 1);
    assert!(invalid[0]["path"].as_str().unwrap().ends_with("corrupt.json"));

    let by_id = |id: &str| {
        receipts
            .iter()
            .find(|r| r["run_id"] == id)
            .unwrap_or_else(|| panic!("missing receipt {id} in {doc}"))
    };
    assert_eq!(by_id("run-1001")["is_valid"], true);
    assert_eq!(by_id("run-1001")["signature_status"], "verified_embedded_key");
    assert_eq!(by_id("run-1002")["is_valid"], true);
    assert_eq!(by_id("run-1002")["files_modified"], 1);
    assert_eq!(by_id("run-1003-tampered")["is_valid"], false);
    assert_eq!(
        by_id("run-1003-tampered")["signature_status"],
        "invalid_signature"
    );

    // Human output surfaces both OK and INVALID rows plus corrupt files.
    let human = run_vitna(
        &["receipt", "list", "--workspace", ws.to_str().unwrap()],
        &home,
        &ws,
    );
    assert!(human.status.success());
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("[OK] run-1002"));
    assert!(stdout.contains("[INVALID] run-1003-tampered"));
    assert!(stdout.contains("corrupt.json"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn skills_init_scaffolds_verifies_and_rejects_traversal_cli() {
    let base = temp_dir("skills_init");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    // 1. Reject traversal and invalid skill names fail-closed.
    for bad_name in ["../escape", "nested/skill", "UpperCase", "-leading-dash"] {
        let res = run_vitna(
            &["skills", "init", bad_name, "--workspace", ws.to_str().unwrap()],
            &home,
            &ws,
        );
        assert!(
            !res.status.success(),
            "expected bad skill name '{bad_name}' to fail"
        );
    }

    // 2. Scaffold a valid skill and pin lockfile in one command.
    let init = run_vitna(
        &[
            "skills",
            "init",
            "code-review",
            "--workspace",
            ws.to_str().unwrap(),
            "--description",
            "Audit pull requests for regressions",
            "--write-lock",
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        init.status.success(),
        "vitna skills init failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    let init_doc: Value = serde_json::from_slice(&init.stdout).unwrap();
    assert_eq!(init_doc["name"], "code-review");
    assert_eq!(
        init_doc["description"],
        "Audit pull requests for regressions"
    );
    assert_eq!(
        init_doc["source_path"],
        ".vitna/skills/code-review/SKILL.md"
    );
    assert_eq!(init_doc["sha256_digest"].as_str().unwrap().len(), 64);
    assert!(init_doc["lock_path"].as_str().unwrap().ends_with("skills.lock.json"));

    // 3. Duplicate init refuses to overwrite existing skill.
    let dup = run_vitna(
        &["skills", "init", "code-review", "--workspace", ws.to_str().unwrap()],
        &home,
        &ws,
    );
    assert!(!dup.status.success());
    assert!(String::from_utf8_lossy(&dup.stderr).contains("already exists"));

    // 4. `vitna skills verify` and `vitna skills list` succeed against the scaffolded skill.
    let verify = run_vitna(
        &["skills", "verify", "--workspace", ws.to_str().unwrap(), "--json"],
        &home,
        &ws,
    );
    assert!(
        verify.status.success(),
        "vitna skills verify failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let verify_doc: Value = serde_json::from_slice(&verify.stdout).unwrap();
    assert_eq!(verify_doc["verified"], true);
    assert_eq!(verify_doc["skills_verified"], 1);

    let list = run_vitna(
        &["skills", "list", "--workspace", ws.to_str().unwrap(), "--json"],
        &home,
        &ws,
    );
    assert!(list.status.success());
    let list_doc: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list_doc["skills"].as_array().unwrap().len(), 1);
    assert_eq!(list_doc["skills"][0]["name"], "code-review");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn verify_store_recomputes_event_chain_and_detects_tampering_cli() {
    let base = temp_dir("verify_store_merkle");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let store_path = ws.join(".vitna").join("store.db");

    // 1. Execute a real local run so OrchestrationEngine populates `.vitna/store.db`
    //    and writes a signed receipt with its Merkle root into `.vitna/receipts/`.
    let run = run_vitna(
        &[
            "run",
            "Create notes.txt for merkle verification",
            "--workspace",
            ws.to_str().unwrap(),
            "--auto-approve",
        ],
        &home,
        &ws,
    );
    assert!(
        run.status.success(),
        "vitna run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(store_path.is_file(), "expected event store at {}", store_path.display());

    let receipts_dir = ws.join(".vitna").join("receipts");
    let receipt_file = fs::read_dir(&receipts_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .expect("signed receipt file");

    // 2. `vitna verify <receipt> --store <store.db> --require-signature --json`
    //    replays the SQLite event chain, recomputes the Merkle root, and matches.
    let ok = run_vitna(
        &[
            "verify",
            receipt_file.to_str().unwrap(),
            "--store",
            store_path.to_str().unwrap(),
            "--require-signature",
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        ok.status.success(),
        "vitna verify --store failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    let ok_doc: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(ok_doc["overall_valid"], true);
    assert_eq!(ok_doc["event_store"]["matched"], true);
    assert_eq!(ok_doc["event_store"]["chain_valid"], true);
    assert_eq!(ok_doc["event_store"]["has_receipt_generated_event"], true);
    assert!(ok_doc["event_store"]["hashed_events"].as_u64().unwrap() > 0);
    assert_eq!(
        ok_doc["event_store"]["computed_merkle_root"],
        ok_doc["event_store"]["expected_merkle_root"]
    );

    // 3. Human output also reports Event Store Chain: MATCHED.
    let human = run_vitna(
        &[
            "verify",
            receipt_file.to_str().unwrap(),
            "--store",
            store_path.to_str().unwrap(),
        ],
        &home,
        &ws,
    );
    assert!(human.status.success());
    assert!(String::from_utf8_lossy(&human.stdout).contains("Event Store Chain: MATCHED"));

    // 4. Missing event store fails closed with non-zero exit code.
    let missing = run_vitna(
        &[
            "verify",
            receipt_file.to_str().unwrap(),
            "--store",
            base.join("nonexistent.db").to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(!missing.status.success());
    let missing_doc: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(missing_doc["overall_valid"], false);
    assert_eq!(missing_doc["event_store"]["matched"], false);

    // 5. Appending an unauthorized event to SQLite after ReceiptGenerated fails closed.
    let receipt_val: VitnaRunReceiptV1 =
        serde_json::from_str(&fs::read_to_string(&receipt_file).unwrap()).unwrap();
    let store = vitna_store::EventStore::open(&store_path).unwrap();
    let existing = store.get_events(&receipt_val.run_id, 0).unwrap();
    let last = existing.last().unwrap();
    let forged = vitna_store::EventRecord::new(
        "ev-forged-post-receipt",
        &receipt_val.run_id,
        last.sequence + 1,
        "vitna.audit.v1.ContextAssembled",
        last.timestamp_ms + 1,
        b"{}".to_vec(),
        &last.event_hash,
    );
    store.append_event(&forged).unwrap();
    drop(store);

    let tampered = run_vitna(
        &[
            "verify",
            receipt_file.to_str().unwrap(),
            "--store",
            store_path.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(!tampered.status.success());
    let tampered_doc: Value = serde_json::from_slice(&tampered.stdout).unwrap();
    assert_eq!(tampered_doc["overall_valid"], false);
    assert_eq!(tampered_doc["event_store"]["matched"], false);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn policy_init_verify_and_live_run_enforcement_cli() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let base = temp_dir("policy_cli");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let policy_path = base.join("corp-policy.json");

    // 1. Create a signed model policy permitting vitna-runtime lane `vitna/code` under `guarded` sandbox.
    let init = run_vitna(
        &[
            "policy",
            "init",
            "--out",
            policy_path.to_str().unwrap(),
            "--policy-id",
            "corp-code-v1",
            "--allow-provider",
            "vitna-runtime",
            "--lane",
            "vitna/code=vitna-runtime:vitna/code",
            "--required-sandbox",
            "guarded",
            "--ttl-secs",
            "3600",
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        init.status.success(),
        "vitna policy init failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    let init_doc: Value = serde_json::from_slice(&init.stdout).unwrap();
    let pub_key = init_doc["public_key"].as_str().unwrap().to_string();
    let policy_digest = init_doc["policy_digest"].as_str().unwrap().to_string();
    assert_eq!(policy_digest.len(), 64);

    // 2. Verify allowed route succeeds.
    let verify_ok = run_vitna(
        &[
            "policy",
            "verify",
            policy_path.to_str().unwrap(),
            "--key",
            &pub_key,
            "--provider",
            "vitna-runtime",
            "--model",
            "vitna/code",
            "--sandbox-guarantee",
            "guarded",
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        verify_ok.status.success(),
        "vitna policy verify failed: {}",
        String::from_utf8_lossy(&verify_ok.stderr)
    );
    let verify_doc: Value = serde_json::from_slice(&verify_ok.stdout).unwrap();
    assert_eq!(verify_doc["valid"], true);
    assert_eq!(verify_doc["route_checked"], true);
    assert_eq!(verify_doc["policy_digest"], policy_digest);

    // 3. Disallowed provider and sandbox downgrade fail closed.
    let bad_provider = run_vitna(
        &[
            "policy",
            "verify",
            policy_path.to_str().unwrap(),
            "--provider",
            "openai",
            "--model",
            "gpt-5",
        ],
        &home,
        &ws,
    );
    assert!(!bad_provider.status.success());

    let bad_sandbox = run_vitna(
        &[
            "policy",
            "verify",
            policy_path.to_str().unwrap(),
            "--sandbox-guarantee",
            "full_access",
        ],
        &home,
        &ws,
    );
    assert!(!bad_sandbox.status.success());

    // 4. Live `vitna run --runtime-url ... --lane vitna/code --policy ...` enforces policy
    //    and stamps `model_selection.policy_digest` into the signed receipt.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock runtime");
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 8192];
            let _ = stream.read(&mut buf);
            let body = serde_json::json!({
                "id": "chatcmpl-policy-1",
                "object": "chat.completion",
                "model": "vitna/code",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "Policy-enforced turn completed."
                    },
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 8,
                    "completion_tokens": 5,
                    "total_tokens": 13
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let runtime_url = format!("http://{addr}");

    // Disallowed lane fails closed BEFORE touching the runtime server.
    let refused_lane = run_vitna(
        &[
            "run",
            "should fail",
            "--workspace",
            ws.to_str().unwrap(),
            "--runtime-url",
            &runtime_url,
            "--lane",
            "unapproved/lane",
            "--policy",
            policy_path.to_str().unwrap(),
        ],
        &home,
        &ws,
    );
    assert!(!refused_lane.status.success());

    // `--allow-unsandboxed` under a `guarded` policy fails closed BEFORE touching the runtime server.
    let refused_unsandboxed = run_vitna(
        &[
            "run",
            "should fail unsandboxed",
            "--workspace",
            ws.to_str().unwrap(),
            "--runtime-url",
            &runtime_url,
            "--lane",
            "vitna/code",
            "--allow-unsandboxed",
            "--policy",
            policy_path.to_str().unwrap(),
        ],
        &home,
        &ws,
    );
    assert!(!refused_unsandboxed.status.success());

    // Approved route succeeds and stamps `policy_digest` on the signed receipt.
    let allowed = run_vitna(
        &[
            "run",
            "summarize workspace",
            "--workspace",
            ws.to_str().unwrap(),
            "--runtime-url",
            &runtime_url,
            "--lane",
            "vitna/code",
            "--policy",
            policy_path.to_str().unwrap(),
        ],
        &home,
        &ws,
    );
    let _ = handle.join();
    assert!(
        allowed.status.success(),
        "policy-approved vitna run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&allowed.stdout),
        String::from_utf8_lossy(&allowed.stderr)
    );

    let receipt_path = fs::read_dir(ws.join(".vitna").join("receipts"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .expect("signed receipt");
    let receipt: VitnaRunReceiptV1 =
        serde_json::from_str(&fs::read_to_string(&receipt_path).unwrap()).unwrap();
    assert_eq!(
        receipt.model_selection.policy_digest.as_deref(),
        Some(policy_digest.as_str())
    );

    // 5. Tampered policy fails `vitna policy verify` fail-closed.
    let tampered_raw = fs::read_to_string(&policy_path)
        .unwrap()
        .replace("guarded", "full_access");
    fs::write(&policy_path, tampered_raw).unwrap();
    let tampered = run_vitna(&["policy", "verify", policy_path.to_str().unwrap()], &home, &ws);
    assert!(!tampered.status.success());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn local_first_offline_lifecycle_without_network_cli() {
    let base = temp_dir("local_first_offline");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    // Force every proxy env var to an unreachable loopback port so any unexpected
    // outbound cloud/network attempt would fail immediately.
    let run_offline = |args: &[&str]| -> Output {
        Command::new(vitna_bin())
            .args(args)
            .current_dir(&ws)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .env("NO_PROXY", "")
            .output()
            .expect("spawn vitna offline")
    };

    // 1. Local execution, SQLite event log, runner journal, and Ed25519 receipt signing.
    let run = run_offline(&[
        "run",
        "Create offline.txt",
        "--workspace",
        ws.to_str().unwrap(),
        "--auto-approve",
    ]);
    assert!(
        run.status.success(),
        "offline vitna run failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );

    // 2. Receipt listing + offline signature and SQLite Merkle chain audit.
    let listed = run_offline(&["receipt", "list", "--workspace", ws.to_str().unwrap(), "--json"]);
    assert!(listed.status.success());
    let listed_doc: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed_doc["count"], 1);
    let rel_path = listed_doc["receipts"][0]["path"].as_str().unwrap();
    let receipt_abs = ws.join(rel_path);
    let store_abs = ws.join(".vitna").join("store.db");

    let verify = run_offline(&[
        "verify",
        receipt_abs.to_str().unwrap(),
        "--store",
        store_abs.to_str().unwrap(),
        "--require-signature",
        "--json",
    ]);
    assert!(
        verify.status.success(),
        "offline vitna verify --store failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let verify_doc: Value = serde_json::from_slice(&verify.stdout).unwrap();
    assert_eq!(verify_doc["overall_valid"], true);
    assert_eq!(verify_doc["event_store"]["matched"], true);

    // 3. Offline signed model policy init + verify.
    let policy_file = base.join("offline-policy.json");
    assert!(run_offline(&["policy", "init", "--out", policy_file.to_str().unwrap()]).status.success());
    assert!(run_offline(&["policy", "verify", policy_file.to_str().unwrap()]).status.success());

    // 4. Offline am/1 mandate init + verify.
    let mandate_file = base.join("offline-mandate.json");
    assert!(run_offline(&["mandate", "init", "--out", mandate_file.to_str().unwrap()]).status.success());
    assert!(run_offline(&["mandate", "verify", mandate_file.to_str().unwrap()]).status.success());

    // 5. Offline workspace skills init + lockfile verification.
    assert!(run_offline(&[
        "skills",
        "init",
        "offline-skill",
        "--workspace",
        ws.to_str().unwrap(),
        "--write-lock",
    ])
    .status
    .success());
    assert!(run_offline(&["skills", "verify", "--workspace", ws.to_str().unwrap()]).status.success());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn verify_and_doctor_with_signed_policy_cli() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let base = temp_dir("verify_doctor_policy");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let policy_path = base.join("active-policy.json");
    let other_policy_path = base.join("other-policy.json");

    let init = run_vitna(
        &[
            "policy",
            "init",
            "--out",
            policy_path.to_str().unwrap(),
            "--policy-id",
            "audit-policy-v1",
            "--allow-provider",
            "vitna-runtime",
            "--lane",
            "vitna/code=vitna-runtime:vitna/code",
            "--required-sandbox",
            "guarded",
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(init.status.success(), "{}", String::from_utf8_lossy(&init.stderr));
    let init_doc: Value = serde_json::from_slice(&init.stdout).unwrap();
    let expected_digest = init_doc["policy_digest"].as_str().unwrap().to_string();

    // 1. `vitna doctor --policy <valid> --json` reports verified policy.
    let doc_ok = run_vitna(
        &[
            "doctor",
            "--workspace",
            ws.to_str().unwrap(),
            "--policy",
            policy_path.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        doc_ok.status.success(),
        "vitna doctor --policy failed: {}",
        String::from_utf8_lossy(&doc_ok.stderr)
    );
    let doc_json: Value = serde_json::from_slice(&doc_ok.stdout).unwrap();
    assert_eq!(doc_json["policy"]["valid"], true);
    assert_eq!(doc_json["policy"]["policy_id"], "audit-policy-v1");
    assert_eq!(doc_json["policy"]["policy_digest"], expected_digest);

    // 2. Run a policy-enforced turn to produce a signed receipt stamped with policy_digest.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock runtime");
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 8192];
            let _ = stream.read(&mut buf);
            let body = serde_json::json!({
                "id": "chatcmpl-policy-verify",
                "object": "chat.completion",
                "model": "vitna/code",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "Done." },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let run = run_vitna(
        &[
            "run",
            "verify policy receipt",
            "--workspace",
            ws.to_str().unwrap(),
            "--runtime-url",
            &format!("http://{addr}"),
            "--lane",
            "vitna/code",
            "--policy",
            policy_path.to_str().unwrap(),
        ],
        &home,
        &ws,
    );
    let _ = handle.join();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));

    let receipt_path = fs::read_dir(ws.join(".vitna").join("receipts"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .expect("signed receipt");
    let store_path = ws.join(".vitna").join("store.db");

    // 3. `vitna verify <receipt> --policy <valid> --store <store.db> --require-signature --json` passes.
    let verify_ok = run_vitna(
        &[
            "verify",
            receipt_path.to_str().unwrap(),
            "--policy",
            policy_path.to_str().unwrap(),
            "--store",
            store_path.to_str().unwrap(),
            "--require-signature",
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        verify_ok.status.success(),
        "vitna verify --policy --store failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&verify_ok.stdout),
        String::from_utf8_lossy(&verify_ok.stderr)
    );
    let vdoc: Value = serde_json::from_slice(&verify_ok.stdout).unwrap();
    assert_eq!(vdoc["overall_valid"], true);
    assert_eq!(vdoc["event_store"]["matched"], true);
    assert_eq!(vdoc["policy"]["matched"], true);
    assert_eq!(vdoc["policy"]["digest_matched"], true);
    assert_eq!(vdoc["policy"]["route_and_sandbox_allowed"], true);

    // 4. Verifying against a different signed policy fails closed.
    assert!(run_vitna(
        &[
            "policy",
            "init",
            "--out",
            other_policy_path.to_str().unwrap(),
            "--policy-id",
            "different-policy-v2",
            "--required-sandbox",
            "strong",
        ],
        &home,
        &ws,
    )
    .status
    .success());
    let verify_mismatch = run_vitna(
        &[
            "verify",
            receipt_path.to_str().unwrap(),
            "--policy",
            other_policy_path.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(!verify_mismatch.status.success());
    let mdoc: Value = serde_json::from_slice(&verify_mismatch.stdout).unwrap();
    assert_eq!(mdoc["overall_valid"], false);
    assert_eq!(mdoc["policy"]["matched"], false);

    // 5. `vitna doctor --policy <tampered>` fails closed.
    let tampered = fs::read_to_string(&policy_path)
        .unwrap()
        .replace("guarded", "full_access");
    fs::write(&policy_path, tampered).unwrap();
    let doc_bad = run_vitna(
        &[
            "doctor",
            "--workspace",
            ws.to_str().unwrap(),
            "--policy",
            policy_path.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(!doc_bad.status.success());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn verify_mandate_and_receipt_diff_cli() {
    use vitna_receipts::{EgressCallRecord, MandateProvenanceRecord};

    let base = temp_dir("verify_mandate_and_diff");
    let home = base.join("home");
    let ws = base.join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let mandate_a = base.join("mandate_a.json");
    let mandate_b = base.join("mandate_b.json");

    // 1. Create two distinct am/1 mandate bundles, with mandate_a capped at 1.00 USD.
    let init_a = run_vitna(
        &[
            "mandate",
            "init",
            "--out",
            mandate_a.to_str().unwrap(),
            "--max-total",
            "1.00",
            "--currency",
            "USD",
        ],
        &home,
        &ws,
    );
    assert!(
        init_a.status.success(),
        "mandate init A failed: {}",
        String::from_utf8_lossy(&init_a.stderr)
    );
    let init_b = run_vitna(
        &[
            "mandate",
            "init",
            "--out",
            mandate_b.to_str().unwrap(),
            "--max-total",
            "5.00",
            "--currency",
            "USD",
        ],
        &home,
        &ws,
    );
    assert!(
        init_b.status.success(),
        "mandate init B failed: {}",
        String::from_utf8_lossy(&init_b.stderr)
    );

    // Inspect mandate_a to capture its verified root_jti, chain_hash, path, and ledger.
    let insp_a = run_vitna(
        &["mandate", "inspect", mandate_a.to_str().unwrap(), "--json"],
        &home,
        &ws,
    );
    assert!(insp_a.status.success());
    let ma: Value = serde_json::from_slice(&insp_a.stdout).unwrap();
    let root_jti = ma["root_jti"].as_str().unwrap().to_string();
    let chain_hash = ma["chain_hash"].as_str().unwrap().to_string();
    let ledger = ma["ledger"].as_str().unwrap().to_string();
    let path: Vec<String> = ma["path"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();

    // 2. Write two signed receipts into the workspace:
    //    - run-diff-a: guarded, vitna/code, 3 files, 1 sandbox_captured evidence, within budget (0.25 USD)
    //    - run-diff-b: full_access (isolation regression!), openai/gpt-5, changed + added file,
    //                  1 new egress domain, over budget (2.50 USD > 1.00 USD)
    let key = generate_signing_key();
    let pub_hex = hex::encode(key.verifying_key().to_bytes());
    let receipts_dir = ws.join(".vitna").join("receipts");
    fs::create_dir_all(&receipts_dir).unwrap();

    let mut receipt_a = VitnaRunReceiptV1 {
        schema_version: "vitna-run-receipt-v1".to_string(),
        run_id: "run-diff-a".to_string(),
        session_id: "sess-diff".to_string(),
        workspace_fingerprint: "ws-fp-diff".to_string(),
        base_commit_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        model_selection: ModelSelectionRecord {
            provider: "vitna-runtime".to_string(),
            model_sku: "vitna/code".to_string(),
            routing_reason: "runtime_lane:vitna/code".to_string(),
            policy_digest: None,
        },
        event_hash_chain_root: "0".repeat(64),
        isolation_label: "guarded".to_string(),
        completion_state: "completed_with_evidence".to_string(),
        evidence_items: vec![EvidenceItemRecord {
            evidence_id: "ev-1".to_string(),
            grade: "sandbox_captured".to_string(),
            description: "cargo test passed".to_string(),
            artifact_digest: None,
        }],
        changeset: ChangeSetRecord {
            files_modified: vec![
                FileModificationRecord {
                    path: "src/file1.rs".to_string(),
                    preimage_hash: NULL_HASH.to_string(),
                    postimage_hash: sha256_hex(b"file1"),
                },
                FileModificationRecord {
                    path: "src/file2.rs".to_string(),
                    preimage_hash: NULL_HASH.to_string(),
                    postimage_hash: sha256_hex(b"file2-v1"),
                },
                FileModificationRecord {
                    path: "src/same.rs".to_string(),
                    preimage_hash: NULL_HASH.to_string(),
                    postimage_hash: sha256_hex(b"same"),
                },
            ],
            diff_digest: "c".repeat(64),
        },
        runner_execution_statements: Vec::new(),
        egress_calls: Vec::new(),
        child_receipt_roots: Vec::new(),
        device_public_key: None,
        mandate_provenance: Some(MandateProvenanceRecord {
            chain_hash: chain_hash.clone(),
            root_jti: root_jti.clone(),
            path: path.clone(),
            ledger: ledger.clone(),
            currency: "USD".to_string(),
            total_spent: "0.25".to_string(),
            spend_digests: vec!["d".repeat(64)],
        }),
        device_signature: String::new(),
    };
    receipt_a.sign(&key).unwrap();
    let receipt_a_path = receipts_dir.join("run-diff-a.json");
    fs::write(&receipt_a_path, serde_json::to_string_pretty(&receipt_a).unwrap()).unwrap();

    let mut receipt_b = VitnaRunReceiptV1 {
        schema_version: "vitna-run-receipt-v1".to_string(),
        run_id: "run-diff-b".to_string(),
        session_id: "sess-diff".to_string(),
        workspace_fingerprint: "ws-fp-diff".to_string(),
        base_commit_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        model_selection: ModelSelectionRecord {
            provider: "openai".to_string(),
            model_sku: "gpt-5".to_string(),
            routing_reason: "direct_provider:openai".to_string(),
            policy_digest: None,
        },
        event_hash_chain_root: "0".repeat(64),
        isolation_label: "full_access".to_string(),
        completion_state: "completed_with_unknowns".to_string(),
        evidence_items: Vec::new(),
        changeset: ChangeSetRecord {
            files_modified: vec![
                FileModificationRecord {
                    path: "src/file2.rs".to_string(),
                    preimage_hash: NULL_HASH.to_string(),
                    postimage_hash: sha256_hex(b"file2-v2"),
                },
                FileModificationRecord {
                    path: "src/file3.rs".to_string(),
                    preimage_hash: NULL_HASH.to_string(),
                    postimage_hash: sha256_hex(b"file3"),
                },
                FileModificationRecord {
                    path: "src/same.rs".to_string(),
                    preimage_hash: NULL_HASH.to_string(),
                    postimage_hash: sha256_hex(b"same"),
                },
            ],
            diff_digest: "e".repeat(64),
        },
        runner_execution_statements: Vec::new(),
        egress_calls: vec![EgressCallRecord {
            target_domain: "api.example.com".to_string(),
            method: "GET".to_string(),
            redacted_url: "https://api.example.com/v1/status".to_string(),
            request_sha256: "1".repeat(64),
            status_code: 200,
            response_sha256: "2".repeat(64),
            bytes_sent: 12,
            bytes_received: 64,
            latency_ms: 42,
        }],
        child_receipt_roots: Vec::new(),
        device_public_key: None,
        mandate_provenance: Some(MandateProvenanceRecord {
            chain_hash,
            root_jti,
            path,
            ledger,
            currency: "USD".to_string(),
            total_spent: "2.50".to_string(),
            spend_digests: vec!["f".repeat(64)],
        }),
        device_signature: String::new(),
    };
    receipt_b.sign(&key).unwrap();
    let receipt_b_path = receipts_dir.join("run-diff-b.json");
    fs::write(&receipt_b_path, serde_json::to_string_pretty(&receipt_b).unwrap()).unwrap();

    // Receipt without any mandate provenance.
    write_signed_receipt(&ws, "run-no-mandate", Vec::new(), Vec::new());
    let no_mandate_path = receipts_dir.join("run-no-mandate.json");

    // 3. `vitna verify --mandate` succeeds for matching, within-budget receipt.
    let ok = run_vitna(
        &[
            "verify",
            receipt_a_path.to_str().unwrap(),
            "--key",
            &pub_hex,
            "--mandate",
            mandate_a.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        ok.status.success(),
        "vitna verify --mandate failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    let ok_doc: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(ok_doc["overall_valid"], true);
    assert_eq!(ok_doc["mandate"]["matched"], true);
    assert_eq!(ok_doc["mandate"]["chain_hash_matched"], true);
    assert_eq!(ok_doc["mandate"]["within_budget"], true);

    // Human output prints Mandate (am/1): MATCHED.
    let human_ok = run_vitna(
        &[
            "verify",
            receipt_a_path.to_str().unwrap(),
            "--key",
            &pub_hex,
            "--mandate",
            mandate_a.to_str().unwrap(),
        ],
        &home,
        &ws,
    );
    assert!(human_ok.status.success());
    assert!(String::from_utf8_lossy(&human_ok.stdout).contains("Mandate (am/1):    MATCHED"));

    // 4. Wrong mandate bundle fails closed.
    let wrong = run_vitna(
        &[
            "verify",
            receipt_a_path.to_str().unwrap(),
            "--mandate",
            mandate_b.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(!wrong.status.success());
    let wrong_doc: Value = serde_json::from_slice(&wrong.stdout).unwrap();
    assert_eq!(wrong_doc["overall_valid"], false);
    assert_eq!(wrong_doc["mandate"]["matched"], false);
    assert_eq!(wrong_doc["mandate"]["chain_hash_matched"], false);

    // 5. Over-budget receipt (2.50 USD vs 1.00 USD cap) fails closed.
    let over = run_vitna(
        &[
            "verify",
            receipt_b_path.to_str().unwrap(),
            "--mandate",
            mandate_a.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(!over.status.success());
    let over_doc: Value = serde_json::from_slice(&over.stdout).unwrap();
    assert_eq!(over_doc["overall_valid"], false);
    assert_eq!(over_doc["mandate"]["matched"], false);
    assert_eq!(over_doc["mandate"]["within_budget"], false);

    // 6. Receipt lacking mandate_provenance fails closed.
    let missing = run_vitna(
        &[
            "verify",
            no_mandate_path.to_str().unwrap(),
            "--mandate",
            mandate_a.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(!missing.status.success());
    let missing_doc: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(missing_doc["overall_valid"], false);
    assert_eq!(missing_doc["mandate"]["matched"], false);

    // 7. `vitna receipt diff` compares model, isolation regression, files, egress, and mandate spend.
    let diff_json = run_vitna(
        &[
            "receipt",
            "diff",
            "run-diff-a",
            "run-diff-b",
            "--workspace",
            ws.to_str().unwrap(),
            "--json",
        ],
        &home,
        &ws,
    );
    assert!(
        diff_json.status.success(),
        "vitna receipt diff --json failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&diff_json.stdout),
        String::from_utf8_lossy(&diff_json.stderr)
    );
    let diff: Value = serde_json::from_slice(&diff_json.stdout).unwrap();
    assert_eq!(diff["model"]["changed"], true);
    assert_eq!(diff["isolation"]["changed"], true);
    assert_eq!(diff["isolation"]["regression"], true);
    assert_eq!(diff["files"]["only_in_a"], serde_json::json!(["src/file1.rs"]));
    assert_eq!(diff["files"]["only_in_b"], serde_json::json!(["src/file3.rs"]));
    assert_eq!(
        diff["files"]["postimage_changed"],
        serde_json::json!(["src/file2.rs"])
    );
    assert_eq!(diff["files"]["unchanged"], serde_json::json!(["src/same.rs"]));
    assert_eq!(
        diff["egress"]["new_domains"],
        serde_json::json!(["api.example.com"])
    );
    assert_eq!(diff["evidence"]["highest_grade_a"], "sandbox_captured");
    assert_eq!(diff["evidence"]["highest_grade_b"], "none");
    assert_eq!(diff["mandate"]["spent_a"], "0.25 USD");
    assert_eq!(diff["mandate"]["spent_b"], "2.50 USD");

    // Human output surfaces [CHANGED], [REGRESSION], and new egress domain.
    let diff_human = run_vitna(
        &[
            "receipt",
            "diff",
            "run-diff-a",
            "run-diff-b",
            "--workspace",
            ws.to_str().unwrap(),
        ],
        &home,
        &ws,
    );
    assert!(diff_human.status.success());
    let human_out = String::from_utf8_lossy(&diff_human.stdout);
    assert!(human_out.contains("[CHANGED]"), "{human_out}");
    assert!(human_out.contains("[REGRESSION]"), "{human_out}");
    assert!(human_out.contains("api.example.com"), "{human_out}");

    let _ = fs::remove_dir_all(&base);
}







