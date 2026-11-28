//! Zero-dependency offline canonicalization and verification for Atava / Optera
//! `optera.provenance.v1` receipts and Signet-sealed `.optera.json` bundles.
//!
//! Byte-identical to Python `atava_engine.canonical.canonical`, `@convexityos/sdk`,
//! `convexity-sdk`, and `optera.one/verify` (digest schema v1, `DIGEST_DP = 6`,
//! round-half-to-even, compact sorted-key ASCII-escaped JSON, NP-7 non-finite
//! float refusal).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

pub const OPTERA_PROVENANCE_SCHEMA_VERSION: &str = "optera.provenance.v1";
pub const ATAVA_DIGEST_SCHEMA_V1: u8 = 1;
pub const ATAVA_DIGEST_DP: i32 = 6;
pub const ATAVA_SEAL_SCHEMA: i64 = 1;

/// Offline audit verdict for one `optera.provenance.v1` receipt or `.optera.json` bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpteraProvenanceAudit {
    pub source_file: String,
    pub is_valid: bool,
    pub valid_schema: bool,
    pub sealed: bool,
    pub hash_matches_seal: bool,
    pub recomputed_payload_sha256: Option<String>,
    pub claimed_payload_sha256: Option<String>,
    pub determinism_digest: Option<String>,
    pub sealed_at: Option<String>,
    pub canonical_bytes: Option<usize>,
    pub subject_kind: Option<String>,
    pub subject_id: Option<String>,
    pub claim_count: usize,
    pub source_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

fn escape_ascii_json_string(raw: &str, out: &mut String) {
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if c.is_ascii() => out.push(c),
            c => {
                let mut utf16 = [0u16; 2];
                for unit in c.encode_utf16(&mut utf16) {
                    let _ = write!(out, "\\u{:04x}", unit);
                }
            }
        }
    }
    out.push('"');
}

fn serialize_float_atava(value: f64, out: &mut String) -> Result<(), String> {
    if !value.is_finite() {
        return Err(format!(
            "cannot canonicalize non-finite float {} (numeric policy NP-7)",
            value
        ));
    }
    if value == 0.0 && value.is_sign_negative() {
        out.push_str("-0.0");
        return Ok(());
    }
    let factor = 10_f64.powi(ATAVA_DIGEST_DP);
    let quantized = (value * factor).round_ties_even() / factor;
    if quantized == 0.0 && quantized.is_sign_negative() {
        out.push_str("-0.0");
        return Ok(());
    }
    if quantized.fract() == 0.0 {
        let _ = write!(out, "{:.1}", quantized);
    } else {
        let _ = write!(out, "{}", quantized);
    }
    Ok(())
}

fn write_canonical(value: &Value, out: &mut String) -> Result<(), String> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                let _ = write!(out, "{}", i);
            } else if let Some(u) = n.as_u64() {
                let _ = write!(out, "{}", u);
            } else if let Some(f) = n.as_f64() {
                serialize_float_atava(f, out)?;
            } else {
                return Err("cannot canonicalize unsupported numeric value (NP-7)".to_string());
            }
        }
        Value::String(s) => escape_ascii_json_string(s, out),
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (idx, key) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                escape_ascii_json_string(key, out);
                out.push(':');
                if let Some(entry) = map.get(*key) {
                    write_canonical(entry, out)?;
                }
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Serialize a JSON value identically to Python `atava_engine.canonical.canonical(obj, schema=1)`.
pub fn canonical_atava_json(value: &Value) -> Result<String, String> {
    let mut out = String::new();
    write_canonical(value, &mut out)?;
    Ok(out)
}

/// Compute lowercase 64-char SHA-256 hex digest, UTF-8 byte length, and canonical JSON string.
pub fn hash_optera_provenance_receipt(receipt: &Value) -> Result<(String, usize, String), String> {
    let canonical = canonical_atava_json(receipt)?;
    let bytes = canonical.as_bytes();
    let digest = hex::encode(Sha256::digest(bytes));
    Ok((digest, bytes.len(), canonical))
}

/// Validate structural invariants of an `optera.provenance.v1` receipt.
pub fn validate_optera_provenance_receipt(receipt: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(obj) = receipt.as_object() else {
        return vec!["receipt must be a JSON object.".to_string()];
    };

    match obj.get("schema_version").and_then(Value::as_str) {
        Some(v) if v == OPTERA_PROVENANCE_SCHEMA_VERSION => {}
        other => errors.push(format!(
            "schema_version must be '{}', got {:?}.",
            OPTERA_PROVENANCE_SCHEMA_VERSION, other
        )),
    }

    match obj.get("subject_kind").and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => {}
        _ => errors.push("subject_kind must be a non-empty string.".to_string()),
    }

    match obj.get("subject_id").and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => {}
        _ => errors.push("subject_id must be a non-empty string.".to_string()),
    }

    if let Some(d) = obj.get("determinism_digest") {
        if !d.is_null() && !d.is_string() {
            errors.push("determinism_digest must be a string or null.".to_string());
        }
    }

    if !obj.get("freshness").is_some_and(Value::is_object) {
        errors.push("freshness must be an object.".to_string());
    }

    match obj.get("claims").and_then(Value::as_array) {
        Some(claims) => {
            if let Some(cc) = obj.get("claim_count").and_then(Value::as_u64) {
                if cc as usize != claims.len() {
                    errors.push(format!(
                        "claim_count ({}) does not match len(claims) ({}).",
                        cc,
                        claims.len()
                    ));
                }
            }
        }
        None => errors.push("claims must be a list.".to_string()),
    }

    match obj.get("sources").and_then(Value::as_array) {
        Some(sources) => {
            if let Some(sc) = obj.get("source_count").and_then(Value::as_u64) {
                if sc as usize != sources.len() {
                    errors.push(format!(
                        "source_count ({}) does not match len(sources) ({}).",
                        sc,
                        sources.len()
                    ));
                }
            }
        }
        None => errors.push("sources must be a list.".to_string()),
    }

    errors
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Offline audit of a raw `optera.provenance.v1` receipt or `{ receipt, signet_seal }`
/// `.optera.json` bundle. Zero network calls; deliverable contents stay local.
pub fn audit_optera_provenance_json(
    source_file: impl Into<String>,
    content: &str,
    require_seal: bool,
) -> OpteraProvenanceAudit {
    let source_file = source_file.into();
    let parsed: Value = match serde_json::from_str(content) {
        Ok(v) => v,
        Err(e) => {
            return OpteraProvenanceAudit {
                source_file,
                is_valid: false,
                valid_schema: false,
                sealed: false,
                hash_matches_seal: false,
                recomputed_payload_sha256: None,
                claimed_payload_sha256: None,
                determinism_digest: None,
                sealed_at: None,
                canonical_bytes: None,
                subject_kind: None,
                subject_id: None,
                claim_count: 0,
                source_count: 0,
                reason: Some("invalid_json".to_string()),
                warnings: Vec::new(),
                errors: vec![format!("invalid optera provenance JSON: {}", e)],
            };
        }
    };

    let Some(root_obj) = parsed.as_object() else {
        return OpteraProvenanceAudit {
            source_file,
            is_valid: false,
            valid_schema: false,
            sealed: false,
            hash_matches_seal: false,
            recomputed_payload_sha256: None,
            claimed_payload_sha256: None,
            determinism_digest: None,
            sealed_at: None,
            canonical_bytes: None,
            subject_kind: None,
            subject_id: None,
            claim_count: 0,
            source_count: 0,
            reason: Some("invalid_bundle".to_string()),
            warnings: Vec::new(),
            errors: vec!["Input must be a JSON object.".to_string()],
        };
    };

    let (receipt, signet_opt) = match root_obj.get("receipt") {
        Some(r) if r.is_object() => (r, root_obj.get("signet_seal")),
        _ => (&parsed, None),
    };

    let schema_errors = validate_optera_provenance_receipt(receipt);
    let subject_kind = receipt
        .get("subject_kind")
        .and_then(Value::as_str)
        .map(str::to_string);
    let subject_id = receipt
        .get("subject_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let claim_count = receipt
        .get("claims")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let source_count = receipt
        .get("sources")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);

    if !schema_errors.is_empty() {
        let first = schema_errors[0].clone();
        return OpteraProvenanceAudit {
            source_file,
            is_valid: false,
            valid_schema: false,
            sealed: false,
            hash_matches_seal: false,
            recomputed_payload_sha256: None,
            claimed_payload_sha256: None,
            determinism_digest: None,
            sealed_at: None,
            canonical_bytes: None,
            subject_kind,
            subject_id,
            claim_count,
            source_count,
            reason: Some(format!("invalid_receipt:{}", first)),
            warnings: Vec::new(),
            errors: schema_errors,
        };
    }

    let (recomputed_sha, canonical_bytes, _) = match hash_optera_provenance_receipt(receipt) {
        Ok(res) => res,
        Err(err) => {
            return OpteraProvenanceAudit {
                source_file,
                is_valid: false,
                valid_schema: false,
                sealed: false,
                hash_matches_seal: false,
                recomputed_payload_sha256: None,
                claimed_payload_sha256: None,
                determinism_digest: None,
                sealed_at: None,
                canonical_bytes: None,
                subject_kind,
                subject_id,
                claim_count,
                source_count,
                reason: Some(format!("non_canonical_receipt:{}", err)),
                warnings: Vec::new(),
                errors: vec![err],
            };
        }
    };

    let signet_val = match signet_opt {
        None | Some(Value::Null) => {
            let mut warnings = Vec::new();
            let mut errors = Vec::new();
            if require_seal {
                errors.push(
                    "optera.provenance.v1 receipt is unsealed (--require-optera-seal enabled)"
                        .to_string(),
                );
            } else {
                warnings.push(
                    "optera.provenance.v1 receipt has no Signet seal (unsealed; not attested)"
                        .to_string(),
                );
            }
            return OpteraProvenanceAudit {
                source_file,
                is_valid: errors.is_empty(),
                valid_schema: true,
                sealed: false,
                hash_matches_seal: false,
                recomputed_payload_sha256: Some(recomputed_sha),
                claimed_payload_sha256: None,
                determinism_digest: receipt
                    .get("determinism_digest")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                sealed_at: None,
                canonical_bytes: Some(canonical_bytes),
                subject_kind,
                subject_id,
                claim_count,
                source_count,
                reason: Some("unsealed".to_string()),
                warnings,
                errors,
            };
        }
        Some(v) => v,
    };

    let Some(signet) = signet_val.as_object() else {
        return OpteraProvenanceAudit {
            source_file,
            is_valid: false,
            valid_schema: true,
            sealed: true,
            hash_matches_seal: false,
            recomputed_payload_sha256: Some(recomputed_sha),
            claimed_payload_sha256: None,
            determinism_digest: None,
            sealed_at: None,
            canonical_bytes: Some(canonical_bytes),
            subject_kind,
            subject_id,
            claim_count,
            source_count,
            reason: Some("invalid_signet_seal".to_string()),
            warnings: Vec::new(),
            errors: vec!["signet_seal must be an object or null.".to_string()],
        };
    };

    let seal_schema = signet
        .get("schema_version")
        .and_then(Value::as_i64)
        .unwrap_or(ATAVA_SEAL_SCHEMA);
    let claimed_sha = signet
        .get("payload_sha256")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let claimed_digest = signet
        .get("determinism_digest")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let claimed_at = signet
        .get("sealed_at")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let claimed_seal = signet
        .get("seal")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if seal_schema != ATAVA_SEAL_SCHEMA {
        return OpteraProvenanceAudit {
            source_file,
            is_valid: false,
            valid_schema: true,
            sealed: true,
            hash_matches_seal: false,
            recomputed_payload_sha256: Some(recomputed_sha),
            claimed_payload_sha256: (!claimed_sha.is_empty()).then_some(claimed_sha),
            determinism_digest: (!claimed_digest.is_empty()).then_some(claimed_digest),
            sealed_at: (!claimed_at.is_empty()).then_some(claimed_at),
            canonical_bytes: Some(canonical_bytes),
            subject_kind,
            subject_id,
            claim_count,
            source_count,
            reason: Some("unsupported_seal_schema".to_string()),
            warnings: Vec::new(),
            errors: vec![format!(
                "Unsupported Signet seal schema_version {}.",
                seal_schema
            )],
        };
    }

    if !is_hex64(&claimed_sha)
        || !is_hex64(&claimed_digest)
        || !is_hex64(&claimed_seal)
        || claimed_at.len() < 4
        || claimed_at.len() > 40
    {
        return OpteraProvenanceAudit {
            source_file,
            is_valid: false,
            valid_schema: true,
            sealed: true,
            hash_matches_seal: false,
            recomputed_payload_sha256: Some(recomputed_sha),
            claimed_payload_sha256: (!claimed_sha.is_empty()).then_some(claimed_sha),
            determinism_digest: (!claimed_digest.is_empty()).then_some(claimed_digest),
            sealed_at: (!claimed_at.is_empty()).then_some(claimed_at),
            canonical_bytes: Some(canonical_bytes),
            subject_kind,
            subject_id,
            claim_count,
            source_count,
            reason: Some("invalid_seal_fields".to_string()),
            warnings: Vec::new(),
            errors: vec![
                "signet_seal fields must carry 64-char hex digests and a valid sealed_at timestamp."
                    .to_string(),
            ],
        };
    }

    if recomputed_sha != claimed_sha {
        return OpteraProvenanceAudit {
            source_file,
            is_valid: false,
            valid_schema: true,
            sealed: true,
            hash_matches_seal: false,
            recomputed_payload_sha256: Some(recomputed_sha),
            claimed_payload_sha256: Some(claimed_sha),
            determinism_digest: Some(claimed_digest),
            sealed_at: Some(claimed_at),
            canonical_bytes: Some(canonical_bytes),
            subject_kind,
            subject_id,
            claim_count,
            source_count,
            reason: Some("payload_sha256_mismatch".to_string()),
            warnings: Vec::new(),
            errors: vec![
                "Recomputed canonical SHA-256 does not match signet_seal.payload_sha256 (receipt was altered after sealing)."
                    .to_string(),
            ],
        };
    }

    OpteraProvenanceAudit {
        source_file,
        is_valid: true,
        valid_schema: true,
        sealed: true,
        hash_matches_seal: true,
        recomputed_payload_sha256: Some(recomputed_sha),
        claimed_payload_sha256: Some(claimed_sha),
        determinism_digest: Some(claimed_digest),
        sealed_at: Some(claimed_at),
        canonical_bytes: Some(canonical_bytes),
        subject_kind,
        subject_id,
        claim_count,
        source_count,
        reason: None,
        warnings: Vec::new(),
        errors: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN_SHA256: &str = "e787e96f6dcaf7e9a0a4f1708a83882bbbdabf43cb61632868acaaddf903928d";

    fn golden_bundle_json() -> Value {
        serde_json::json!({
            "receipt": {
                "schema_version": "optera.provenance.v1",
                "subject_kind": "lightfold_workbook",
                "subject_id": "lightfold:MSFT:annual:golden",
                "determinism_digest": "a".repeat(64),
                "freshness": {
                    "data_as_of": "2026-06-30T00:00:00Z",
                    "source_count": 1,
                    "analyst_override_count": 0,
                    "oldest_source_at": "2026-06-30T00:00:00Z",
                    "newest_source_at": "2026-06-30T00:00:00Z"
                },
                "claims": [
                    {
                        "claim_id": "cell:Income!B2",
                        "label": "Caf\u{00e9} revenue",
                        "value": 245122,
                        "margin": 0.123456789,
                        "near_one": 1.0000001,
                        "delta": -42.5,
                        "override": false,
                        "note": null,
                        "source_ids": ["sec_edgar:0000789019:2026-06-30"]
                    }
                ],
                "sources": [
                    {
                        "source_id": "sec_edgar:0000789019:2026-06-30",
                        "kind": "sec_edgar",
                        "label": "MSFT 10-K FY2026",
                        "uri": null,
                        "observed_at": "2026-06-30T00:00:00Z"
                    }
                ],
                "claim_count": 1,
                "source_count": 1,
                "discrepancy_count": 0
            },
            "signet_seal": {
                "schema_version": 1,
                "payload_sha256": GOLDEN_SHA256,
                "determinism_digest": "a".repeat(64),
                "sealed_at": "2026-11-27T17:00:00Z",
                "seal": "f".repeat(64),
                "canonical_bytes": 805
            }
        })
    }

    #[test]
    fn golden_vector_matches_python_ts_and_browser_canonical_sha256() {
        let bundle = golden_bundle_json();
        let (sha, n_bytes, _) =
            hash_optera_provenance_receipt(&bundle["receipt"]).expect("canonical hash");
        assert_eq!(n_bytes, 805);
        assert_eq!(sha, GOLDEN_SHA256);

        let audit = audit_optera_provenance_json(
            "golden.optera.json",
            &serde_json::to_string(&bundle).unwrap(),
            true,
        );
        assert!(audit.is_valid, "errors: {:?}", audit.errors);
        assert!(audit.valid_schema);
        assert!(audit.sealed);
        assert!(audit.hash_matches_seal);
        assert_eq!(audit.recomputed_payload_sha256.as_deref(), Some(GOLDEN_SHA256));
        assert_eq!(audit.canonical_bytes, Some(805));
    }

    #[test]
    fn detects_tampering_and_enforces_unsealed_honesty() {
        let mut tampered = golden_bundle_json();
        tampered["receipt"]["claims"][0]["value"] = serde_json::json!(999999);
        let bad = audit_optera_provenance_json(
            "tampered.optera.json",
            &serde_json::to_string(&tampered).unwrap(),
            false,
        );
        assert!(!bad.is_valid);
        assert!(bad.valid_schema);
        assert!(bad.sealed);
        assert!(!bad.hash_matches_seal);
        assert_eq!(bad.reason.as_deref(), Some("payload_sha256_mismatch"));

        let mut unsealed = golden_bundle_json();
        unsealed["signet_seal"] = Value::Null;
        let warn = audit_optera_provenance_json(
            "unsealed.optera.json",
            &serde_json::to_string(&unsealed).unwrap(),
            false,
        );
        assert!(warn.is_valid);
        assert!(!warn.sealed);
        assert_eq!(warn.reason.as_deref(), Some("unsealed"));
        assert!(!warn.warnings.is_empty());

        let strict = audit_optera_provenance_json(
            "unsealed.optera.json",
            &serde_json::to_string(&unsealed).unwrap(),
            true,
        );
        assert!(!strict.is_valid);
        assert!(!strict.errors.is_empty());
    }
}
