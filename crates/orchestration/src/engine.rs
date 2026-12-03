use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use vitna_context::{ContextAssembler, ContextMessage};
use vitna_receipts::{
    ChangeSetRecord, EgressCallRecord, EvidenceItemRecord, FileModificationRecord,
    ModelSelectionRecord, RunnerExecutionStatementRecord, VitnaRunReceiptV1,
};
use vitna_protocol::messages::{
    run_state, tool_status, DiffChanged, RunStateChanged, ToolOutput, ToolProposed,
};
use vitna_protocol::type_url;
use vitna_runner::Runner;
use vitna_store::{EventRecord, EventStore, GENESIS_HASH};
use vitna_tools::{ToolContext, ToolRegistry, ToolResult};

use crate::approval::{ApprovalDecision, ApprovalRequest, Approver};
use crate::control::RunControl;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchestrationConfig {
    pub session_id: String,
    pub run_id: String,
    pub workspace_root: PathBuf,
    pub auto_approve: bool,
    pub model_sku: String,
    pub provider_name: String,
    pub sandbox_guarantee: String,
    pub verification_command: Option<String>,
    /// Explicit operator approval to run commands with no OS sandbox.
    ///
    /// Deliberately not folded into `auto_approve`. Approving the actions a run
    /// wants to take and approving that they run outside a sandbox are
    /// different decisions, and `serde` defaults this to false so a config
    /// written before this field existed does not silently grant it.
    #[serde(default)]
    pub allow_unsandboxed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepType {
    InspectWorkspace,
    ProposeEdit { path: String, content: String },
    RunVerification { command: String },
}

pub struct OrchestrationEngine {
    pub config: OrchestrationConfig,
    pub store: Arc<Mutex<EventStore>>,
    pub runner: Arc<dyn Runner>,
    pub tool_registry: ToolRegistry,
    pub context_assembler: ContextAssembler,
    pub signing_key: SigningKey,
    pub sequence_counter: u64,
    /// How many tool calls this run has made, for minting `tool_call_id`.
    ///
    /// The declared events link an approval to the tool it gates and to that
    /// tool's start and finish through this id, so a client can tell which
    /// tool an approval answered. Nothing linked them before it existed.
    pub tool_calls: u64,
    /// How many approvals this run has asked for, for minting `approval_id`.
    pub approvals: u64,
    pub last_event_hash: String,
    pub recorded_event_hashes: Vec<String>,
    pub changeset_modifications: Vec<FileModificationRecord>,
    pub accumulated_diffs: Vec<String>,
    pub runner_statements: Vec<RunnerExecutionStatementRecord>,
    pub egress_calls: Vec<EgressCallRecord>,
    pub evidence_items: Vec<EvidenceItemRecord>,
    pub history: Vec<ContextMessage>,
    /// Who is asked about a mutating action. `None` keeps the rule `vitna run`
    /// has always had: `auto_approve` grants, anything else refuses.
    pub approver: Option<Arc<dyn Approver>>,
    /// How long an approval waits for a person, as `ApprovalRequested`
    /// declares it to them.
    pub approval_timeout_ms: u64,
    /// The declared run state, moved by [`set_run_state`](Self::set_run_state).
    pub run_state: String,
    /// What the receipt will say about how the run ended. Defaults to the
    /// completed case and is lowered by whoever cuts the run short, so a
    /// stopped or failed run cannot be signed as a finished one.
    pub completion_state: String,
    /// Why this model served the run, as the receipt records it.
    pub routing_reason: String,
    /// Cooperative cancel/steer/pause signals for an active turn.
    pub control: Option<Arc<RunControl>>,
    /// Optional Trust Level 5 untrusted workspace skill instructions block.
    pub skill_instructions: Option<String>,
    /// Names of verified workspace skills included in this run's context.
    pub loaded_skills: Vec<String>,
    /// Operator-configured destination hosts permitted for brokered
    /// `net:http_fetch` tool calls (`http_fetch` and remote `browser_verify`).
    pub egress_allowlist: Vec<String>,
    /// Optional operator-configured loopback CDP WebSocket endpoint
    /// (`ws://127.0.0.1:<port>/...`) for opt-in `browser_verify` CDP rendering.
    pub browser_cdp_url: Option<String>,
    /// Optional policy or local checkpoint SHA-256 digest stamped into
    /// `ModelSelectionRecord.policy_digest` on the signed receipt.
    pub policy_digest: Option<String>,
    /// Explicit OCI container image used when `config.sandbox_guarantee == "strong"`.
    pub sandbox_image: Option<String>,
    /// Optional snapshot callback returning live `am/1` Agent Mandate provenance
    /// (including accumulated spend) at `finalize_run` time.
    pub mandate_provenance_fn:
        Option<Arc<dyn Fn() -> vitna_receipts::MandateProvenanceRecord + Send + Sync>>,
    /// When true (`inspect` mode), mutating tools are refused fail-closed by
    /// policy before requesting approval, and `run_command` is clamped to
    /// `SandboxGuarantee::ReadOnly`.
    pub read_only_mode: bool,
}

/// How long a person has to answer an approval before it is refused.
///
/// Long enough to read a diff, short enough that a run whose operator walked
/// away ends rather than holding its session open indefinitely.
pub const APPROVAL_TIMEOUT_MS: u64 = 15 * 60 * 1000;

/// True when `browser_verify` is called with a remote URL (`http://`, `https://`, etc.)
/// rather than a local workspace file path.
fn is_remote_browser_verify(tool_name: &str, args: &serde_json::Value) -> bool {
    tool_name == "browser_verify"
        && args
            .get("url_or_path")
            .and_then(|v| v.as_str())
            .is_some_and(vitna_tools::is_remote_url)
}

/// The `effect_class` `ToolProposed` declares: "read", "write", "execute", "network".
fn effect_class(tool_name: &str, is_mutating: bool, args: &serde_json::Value) -> &'static str {
    if tool_name == "http_fetch" || is_remote_browser_verify(tool_name, args) {
        "network"
    } else if tool_name == "run_command" {
        "execute"
    } else if is_mutating {
        "write"
    } else {
        "read"
    }
}

/// Milliseconds since the epoch.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// A short, human-readable account of what a tool was asked to do.
///
/// The declared `ApprovalRequested` carries no arguments field, so this string
/// is the ONLY place an operator can see what they are approving. It is
/// written for a person, and it is truncated rather than allowed to run to the
/// length of a file's contents.
fn describe_arguments(args: &serde_json::Value) -> String {
    const LIMIT: usize = 120;
    // The argument that says what the action touches, in the order a reader
    // cares about. Falls back to the whole object when a tool uses none of them.
    let mut summary = ["command", "path", "url", "url_or_path", "query"]
        .iter()
        .find_map(|key| args.get(key).and_then(|v| v.as_str()).map(str::to_string))
        .unwrap_or_else(|| args.to_string());

    if args
        .get("render_mode")
        .and_then(|v| v.as_str())
        .is_some_and(|m| m.eq_ignore_ascii_case("cdp"))
    {
        summary.push_str(" [render_mode=cdp]");
    }

    if summary.chars().count() > LIMIT {
        let kept: String = summary.chars().take(LIMIT).collect();
        format!("{kept}...")
    } else {
        summary
    }
}

impl OrchestrationEngine {
    pub fn new(
        config: OrchestrationConfig,
        store: Arc<Mutex<EventStore>>,
        runner: Arc<dyn Runner>,
        signing_key: SigningKey,
    ) -> Self {
        Self {
            config,
            store,
            runner,
            tool_registry: ToolRegistry::standard(),
            context_assembler: ContextAssembler::new(),
            signing_key,
            // Not 0. A subscriber resuming "after 0" would never be sent an
            // event numbered 0, which is a session's first. See
            // vitna_protocol::FIRST_EVENT_SEQUENCE. A run that is not a
            // session's first continues from where the last one stopped,
            // through `continuing_at`.
            sequence_counter: vitna_protocol::FIRST_EVENT_SEQUENCE,
            tool_calls: 0,
            approvals: 0,
            last_event_hash: GENESIS_HASH.to_string(),
            recorded_event_hashes: Vec::new(),
            changeset_modifications: Vec::new(),
            accumulated_diffs: Vec::new(),
            runner_statements: Vec::new(),
            egress_calls: Vec::new(),
            evidence_items: Vec::new(),
            history: Vec::new(),
            approver: None,
            approval_timeout_ms: APPROVAL_TIMEOUT_MS,
            run_state: run_state::QUEUED.to_string(),
            completion_state: "completed_with_evidence".to_string(),
            routing_reason: "pinned_profile".to_string(),
            control: None,
            skill_instructions: None,
            loaded_skills: Vec::new(),
            egress_allowlist: Vec::new(),
            browser_cdp_url: None,
            policy_digest: None,
            sandbox_image: None,
            mandate_provenance_fn: None,
            read_only_mode: false,
        }
    }

    /// Asks `approver` about every mutating action instead of applying
    /// `auto_approve`.
    pub fn with_approver(mut self, approver: Arc<dyn Approver>) -> Self {
        self.approver = Some(approver);
        self
    }

    /// Attaches cooperative run-control signals (cancel, steer, pause, resume).
    pub fn with_control(mut self, control: Arc<RunControl>) -> Self {
        self.control = Some(control);
        self
    }

    /// Registers additional brokered tools (such as external MCP tool bridges)
    /// without ever allowing an external tool to shadow an existing built-in tool.
    pub fn with_extra_tools(mut self, tools: Vec<Arc<dyn vitna_tools::Tool>>) -> Self {
        for tool in tools {
            if self.tool_registry.get(tool.name()).is_none() {
                self.tool_registry.register(tool);
            }
        }
        self
    }

    /// Attaches verified Trust Level 5 workspace skill instructions rendered as
    /// untrusted repository context.
    pub fn with_skill_instructions(
        mut self,
        block: String,
        skill_names: Vec<String>,
    ) -> Self {
        self.skill_instructions = Some(block);
        self.loaded_skills = skill_names;
        self
    }

    /// Configures operator-approved destination hosts permitted for brokered
    /// `net:http_fetch` tool calls (`http_fetch` and remote `browser_verify`).
    pub fn with_egress_allowlist(mut self, allowlist: Vec<String>) -> Self {
        self.egress_allowlist = allowlist;
        self
    }

    /// Configures an operator-approved loopback CDP WebSocket endpoint for
    /// opt-in `browser_verify` headless DOM rendering (`render_mode: "cdp"`).
    pub fn with_browser_cdp_url(mut self, url: Option<String>) -> Self {
        self.browser_cdp_url = url;
        self
    }

    /// Sets the optional policy or local `vitna-anchor` checkpoint SHA-256 digest
    /// recorded in `VitnaRunReceiptV1.model_selection.policy_digest`.
    pub fn with_policy_digest(mut self, digest: Option<String>) -> Self {
        self.policy_digest = digest;
        self
    }

    /// Sets the explicit OCI container image used when `config.sandbox_guarantee`
    /// is `"strong"`.
    pub fn with_sandbox_image(mut self, image: Option<String>) -> Self {
        self.sandbox_image = image;
        self
    }

    /// Attaches a live `am/1` Agent Mandate provenance snapshot callback invoked
    /// during [`finalize_run`](Self::finalize_run) before Ed25519 signing.
    pub fn with_mandate_provenance_fn(
        mut self,
        provider: Arc<dyn Fn() -> vitna_receipts::MandateProvenanceRecord + Send + Sync>,
    ) -> Self {
        self.mandate_provenance_fn = Some(provider);
        self
    }

    /// Enforces read-only `inspect` mode: mutating tools are refused by policy
    /// before approval, and `run_command` is clamped to `SandboxGuarantee::ReadOnly`.
    pub fn with_read_only_mode(mut self, read_only: bool) -> Self {
        self.read_only_mode = read_only;
        self
    }

    /// Moves the run to `new_state` and announces it. Moving to the state it
    /// is already in records nothing, so a caller need not track it.
    pub fn set_run_state(&mut self, new_state: &str, reason: &str) -> Result<(), String> {
        if self.run_state == new_state {
            return Ok(());
        }
        let previous_state = std::mem::replace(&mut self.run_state, new_state.to_string());
        self.record_event(
            type_url::event::RUN_STATE_CHANGED,
            &RunStateChanged {
                run_id: self.config.run_id.clone(),
                previous_state,
                new_state: new_state.to_string(),
                reason: reason.to_string(),
            },
        )?;
        Ok(())
    }

    /// Numbers this run's events from `next_sequence` instead of from the
    /// start, so a session's second run continues its first.
    ///
    /// The protocol numbers events per SESSION: `SubscribeEvents` carries one
    /// `resume_after_sequence` for the whole session, and a client keeps one
    /// cursor. Numbering every run from 1 made a second run's opening events
    /// indistinguishable from replays of the first run's, so they were dropped,
    /// and its next event then landed exactly contiguous, which hid the loss
    /// from both ends.
    ///
    /// The hash chain is untouched: it still starts from `GENESIS_HASH` for
    /// every run, since a receipt attests to one run. Only the numbering spans
    /// the session. A value below `FIRST_EVENT_SEQUENCE` is raised to it, for
    /// the reason that constant gives.
    pub fn continuing_at(mut self, next_sequence: u64) -> Self {
        self.sequence_counter = next_sequence.max(vitna_protocol::FIRST_EVENT_SEQUENCE);
        self
    }

    /// Records an event to the append-only event store with monotonic sequence and hash chaining.
    /// Records that an action needs a decision, as the declaration describes
    /// it, and returns the `approval_id` an answer must name.
    ///
    /// The id and the digest are both recorded because an answer has to match
    /// both: the id says WHICH request, and the digest says WHAT was asked, so
    /// a stale answer cannot land on a different action that happens to reuse
    /// an id.
    ///
    /// Fields left empty are ones this engine does not know. The resolved
    /// executable, the environment names and the bound mounts are the runner's,
    /// and it does not report them here yet; empty is proto3's "unset" and the
    /// honest reading is "not recorded" rather than "none".
    pub fn request_approval(
        &mut self,
        tool_call_id: &str,
        action_digest: &str,
        description: &str,
        timeout_ms: u64,
    ) -> Result<String, String> {
        self.approvals += 1;
        let approval_id = format!("ap-{}-{}", self.config.run_id, self.approvals);

        let canonical_cwd = fs::canonicalize(&self.config.workspace_root)
            .unwrap_or_else(|_| self.config.workspace_root.clone())
            .to_string_lossy()
            .to_string();

        self.record_event(
            vitna_protocol::type_url::event::APPROVAL_REQUESTED,
            &vitna_protocol::messages::ApprovalRequested {
                approval_id: approval_id.clone(),
                tool_call_id: tool_call_id.to_string(),
                action_digest: action_digest.to_string(),
                description: description.to_string(),
                executable_identity: String::new(),
                canonical_cwd,
                environment_names: Vec::new(),
                bound_mounts: vec![self.config.workspace_root.to_string_lossy().to_string()],
                timeout_ms,
            },
        )?;

        Ok(approval_id)
    }

    pub fn record_event<T: Serialize>(
        &mut self,
        type_url: &str,
        payload: &T,
    ) -> Result<String, String> {
        // Deny by default, at the one place every event passes through. An
        // event is either a message `events.proto` declares, or one of this
        // engine's own audit names; there is no third kind. A name that is
        // neither reaches a client as an undecodable frame, and the whole
        // reason the audit names carry their own prefix is that such a name
        // looks like a typo somebody should "fix" onto the declared one.
        //
        // Checked here rather than at each call site, because the call site
        // that skipped the convention is the one that would skip the check.
        if !vitna_protocol::type_url::EVENTS.contains(&type_url)
            && !crate::audit::is_audit(type_url)
        {
            return Err(format!(
                "{type_url} is neither an event events.proto declares nor a \
                 vitna.audit.v1 name; see crates/orchestration/src/audit.rs"
            ));
        }

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let event_id = format!("ev-{}-{}", self.config.run_id, self.sequence_counter);
        let payload_bytes = serde_json::to_vec(payload).map_err(|e| e.to_string())?;

        let event = EventRecord::new(
            &event_id,
            &self.config.run_id,
            self.sequence_counter,
            type_url,
            now_ms,
            payload_bytes,
            &self.last_event_hash,
        );

        let event_hash = event.event_hash.clone();
        {
            let store = self.store.lock().map_err(|e| e.to_string())?;
            store
                .append_event(&event)
                .map_err(|e| format!("Failed to append event: {}", e))?;
        }

        self.last_event_hash = event_hash.clone();
        self.recorded_event_hashes.push(event_hash.clone());
        self.sequence_counter += 1;

        Ok(event_hash)
    }

    /// Executes an end-to-end task step through the vertical slice:
    /// context assembly -> policy check -> tool execution -> evidence capture -> receipt emission.
    pub async fn execute_task_step(
        &mut self,
        step: StepType,
    ) -> Result<ToolResult, String> {
        // Step 1: Assemble context
        let active_diffs = self.accumulated_diffs.join("\n");
        let assembled = self.context_assembler.assemble(
            &self.config.workspace_root,
            &self.history,
            &self.tool_registry.definitions(),
            Some(&active_diffs),
        );

        self.record_event(
            crate::audit::CONTEXT_ASSEMBLED,
            &serde_json::json!({
                "context_digest": assembled.context_digest,
                "estimated_tokens": assembled.estimated_tokens,
            }),
        )?;

        // Step 2: Dispatch step action
        let (tool_name, args) = match &step {
            StepType::InspectWorkspace => {
                ("list_dir".to_string(), serde_json::json!({ "path": "." }))
            }
            StepType::ProposeEdit { path, content } => (
                "write_file".to_string(),
                serde_json::json!({ "path": path, "content": content }),
            ),
            StepType::RunVerification { command } => (
                "run_command".to_string(),
                serde_json::json!({ "command": command }),
            ),
        };

        self.execute_tool(&tool_name, args, None).await
    }

    /// The guarded path a tool call takes, whoever chose it.
    ///
    /// `execute_task_step` picks its tool from a fixed `StepType`; the agent
    /// loop picks it from what a model asked for. Both arrive here, so the
    /// approval gate, the hash-chained events and the evidence capture are one
    /// implementation rather than two. The guarantee a receipt claims IS this
    /// path, and a second copy of it is a second thing that can quietly stop
    /// matching the first.
    ///
    /// `call` is the model's id for the call, when a model made it. It then
    /// becomes the `tool_call_id` every declared event carries, so a client
    /// links the model's proposal to its approval, start and finish, and the
    /// call also announces `ToolProposed`, `DiffChanged` and the run's state.
    /// With `None` an id is minted, as a scripted step always had.
    pub async fn execute_tool(
        &mut self,
        tool_name: &str,
        args: serde_json::Value,
        call: Option<&str>,
    ) -> Result<ToolResult, String> {
        let tool_name = tool_name.to_string();
        let tool = self
            .tool_registry
            .get(&tool_name)
            .ok_or_else(|| format!("Tool not found: {}", tool_name))?;

        // Taken from the definition rather than from the caller, so the flag
        // the gate enforces is the same one the model was shown.
        let definition = tool.definition();
        let is_mutating = definition.is_mutating;
        let action_digest = tool.compute_action_digest(&args);

        // One id for this tool call, minted before the approval that gates it,
        // because the declared events link the approval, the start and the
        // finish through it. A client uses that link to decide an approval took
        // effect, so the id has to exist before anything is asked.
        self.tool_calls += 1;
        let tool_call_id = match call {
            Some(id) => id.to_string(),
            None => format!("tc-{}-{}", self.config.run_id, self.tool_calls),
        };

        if call.is_some() {
            self.record_event(
                type_url::event::TOOL_PROPOSED,
                &ToolProposed {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    tool_version: String::new(),
                    definition_digest: vitna_tools::canonical_digest(
                        &serde_json::to_value(&definition).unwrap_or_default(),
                    ),
                    argument_digest: vitna_tools::canonical_digest(&args),
                    effect_class: effect_class(&tool_name, is_mutating, &args).to_string(),
                    raw_arguments_json: serde_json::to_vec(&args).unwrap_or_default(),
                },
            )?;
        }

        // Step 2b: Read-only `inspect` mode policy enforcement (fail-closed
        // before asking approval or touching the runner).
        if self.read_only_mode && is_mutating {
            let reason = format!(
                "Mode 'inspect' is read-only: mutating tool '{tool_name}' is refused by policy"
            );
            self.record_event(
                crate::audit::APPROVAL_REJECTED,
                &serde_json::json!({
                    "tool_name": tool_name,
                    "action_digest": action_digest,
                    "reason": "inspect_mode_read_only",
                }),
            )?;
            if call.is_some() {
                self.finish_unstarted(&tool_call_id)?;
            }
            return Err(reason);
        }

        // Step 3: Exact-action capability & approval check
        let needs_approval = is_mutating
            || definition.requires_approval
            || is_remote_browser_verify(&tool_name, &args);
        if needs_approval {
            let description = format!("{tool_name}: {}", describe_arguments(&args));
            let refused_by_rule = format!(
                "Action requires human approval: {} (digest: {})",
                tool_name, action_digest
            );
            if let ApprovalDecision::Rejected(reason) = self
                .decide(
                    &tool_call_id,
                    &tool_name,
                    &action_digest,
                    &description,
                    self.config.auto_approve,
                    refused_by_rule,
                )
                .await?
            {
                if call.is_some() {
                    self.finish_unstarted(&tool_call_id)?;
                }
                return Err(reason);
            }

            self.record_event(
                crate::audit::APPROVAL_GRANTED,
                &serde_json::json!({
                    "tool_name": tool_name,
                    "action_digest": action_digest,
                }),
            )?;
        }

        let requested_guarantee = if self.read_only_mode {
            vitna_runner::SandboxGuarantee::ReadOnly
        } else {
            match self.config.sandbox_guarantee.as_str() {
                "read_only" => vitna_runner::SandboxGuarantee::ReadOnly,
                "guarded" => vitna_runner::SandboxGuarantee::Guarded,
                "strong" => vitna_runner::SandboxGuarantee::Strong,
                "full_access" => vitna_runner::SandboxGuarantee::FullAccess,
                other => {
                    return Err(format!(
                        "unsupported sandbox_guarantee '{other}': expected read_only, guarded, or strong"
                    ));
                }
            }
        };

        // Step 3b: Isolation is part of the policy decision, not a detail of
        // execution. A command that cannot be sandboxed needs its own approval,
        // and `auto_approve` does not supply it: the operator approved the work,
        // not the removal of the boundary around it.
        let mut unsandboxed_approved = self.config.allow_unsandboxed;
        if tool_name == "run_command" && self.runner.spawns_processes() {
            if let Err(reason) = vitna_runner::sandbox_status_for(
                &self.config.workspace_root,
                requested_guarantee,
                self.sandbox_image.as_deref(),
                false,
            ) {
                // A SECOND approval, kept apart from the one above on
                // purpose: approving the work and approving that it runs with
                // no boundary around it are different decisions. With an
                // approver it is put to the operator as its own question.
                let description = format!(
                    "{tool_name} with NO OS sandbox: {reason}. Approving this removes the \
                     boundary, not just the work."
                );
                let refused_by_rule = format!(
                    "No OS sandbox is available for this workspace ({}). Running \
                     '{}' unsandboxed requires explicit approval.",
                    reason, tool_name
                );
                if let ApprovalDecision::Rejected(reason) = self
                    .decide(
                        &tool_call_id,
                        &tool_name,
                        &action_digest,
                        &description,
                        self.config.allow_unsandboxed,
                        refused_by_rule,
                    )
                    .await?
                {
                    if call.is_some() {
                        self.finish_unstarted(&tool_call_id)?;
                    }
                    return Err(reason);
                }
                unsandboxed_approved = true;

                self.record_event(
                    crate::audit::APPROVAL_GRANTED,
                    &serde_json::json!({
                        "tool_name": tool_name,
                        "action_digest": action_digest,
                        "reason": "unsandboxed_execution_approved",
                    }),
                )?;
            }
        }

        // Step 4: Execute tool via guarded runner / sandbox
        let mut ctx = ToolContext::new(
            self.config.workspace_root.clone(),
            self.runner.clone(),
        );
        ctx.allow_unsandboxed = unsandboxed_approved;
        ctx.egress_allowlist = self.egress_allowlist.clone();
        ctx.browser_cdp_url = self.browser_cdp_url.clone();
        ctx.sandbox_guarantee = requested_guarantee;
        ctx.sandbox_image = self.sandbox_image.clone();

        if call.is_some() {
            self.set_run_state(run_state::RUNNING_TOOL, &tool_call_id)?;
        }
        let started_at_ms = now_ms();
        self.record_event(
            vitna_protocol::type_url::event::TOOL_STARTED,
            &vitna_protocol::messages::ToolStarted {
                tool_call_id: tool_call_id.clone(),
                started_at_ms,
            },
        )?;

        let result = match tool.execute(args.clone(), &ctx).await {
            Ok(result) => result,
            Err(e) => {
                // A started tool always finishes, so a client never holds a
                // call open that ended in an error.
                self.record_finished(&tool_call_id, 1, started_at_ms, tool_status::FAILED)?;
                if call.is_some() {
                    self.set_run_state(run_state::RUNNING_MODEL, "tool failed")?;
                }
                return Err(e);
            }
        };

        if call.is_some() && !result.output.is_empty() {
            const WIRE_OUTPUT_CAP: usize = 64 * 1024;
            let bytes = result.output.as_bytes();
            let capped = if bytes.len() > WIRE_OUTPUT_CAP {
                &bytes[..WIRE_OUTPUT_CAP]
            } else {
                bytes
            };
            self.record_event(
                type_url::event::TOOL_OUTPUT,
                &ToolOutput {
                    tool_call_id: tool_call_id.clone(),
                    stream: if result.success {
                        "stdout".to_string()
                    } else {
                        "stderr".to_string()
                    },
                    chunk: capped.to_vec(),
                },
            )?;
        }

        // A tool that runs no process has no exit code, so it reports success
        // rather than inventing a signal it never saw.
        let status = if result.success {
            tool_status::COMPLETED
        } else {
            tool_status::FAILED
        };
        self.record_finished(
            &tool_call_id,
            result.exit_code.unwrap_or(if result.success { 0 } else { 1 }),
            started_at_ms,
            status,
        )?;

        if call.is_some() {
            if let Some(diff) = result.diff.as_ref().filter(|d| !d.is_empty()) {
                self.record_event(
                    type_url::event::DIFF_CHANGED,
                    &DiffChanged {
                        agent_workspace_id: self.config.run_id.clone(),
                        diff_text: diff.clone(),
                        diff_digest: hex::encode(Sha256::digest(diff.as_bytes())),
                        modified_files: args
                            .get("path")
                            .and_then(|p| p.as_str())
                            .map(|p| vec![p.to_string()])
                            .unwrap_or_default(),
                    },
                )?;
            }
            self.set_run_state(run_state::RUNNING_MODEL, "tool finished")?;
        }

        // Step 5: Update state and track modifications (only mutating tools
        // modify files; read_file returns identical pre/post hashes for
        // reference and must never be stamped into changeset.files_modified).
        if is_mutating {
            if let (Some(pre), Some(post)) = (&result.preimage_hash, &result.postimage_hash) {
                if let Some(path) = args.get("path").and_then(|p| p.as_str()) {
                    self.changeset_modifications.push(FileModificationRecord {
                        path: path.to_string(),
                        preimage_hash: pre.clone(),
                        postimage_hash: post.clone(),
                    });
                }
            }
        }

        if let Some(diff) = &result.diff {
            self.accumulated_diffs.push(diff.clone());
        }

        if result.exit_code.is_some() {
            let stmt_digest = hex::encode(Sha256::digest(result.output.as_bytes()));
            let stmt_sig = self.signing_key.sign(stmt_digest.as_bytes());
            self.runner_statements.push(RunnerExecutionStatementRecord {
                action_id: format!("act-{}", self.runner_statements.len() + 1),
                statement_digest: stmt_digest,
                signature: hex::encode(stmt_sig.to_bytes()),
                sandbox_backend: result.sandbox_backend.clone(),
                sandbox_enforcement: result.sandbox_enforcement.clone(),
            });
        }

        // Step 5b: Record every brokered `net:http_fetch` / headless CDP egress
        // call in the append-only hash-chained event store, receipt, and evidence list.
        let bv_meta = result.browser_verification.as_ref();
        for egress in &result.egress_calls {
            let renderer = bv_meta
                .map(|m| m.renderer.as_str())
                .unwrap_or(if egress.method == "CDP_NAVIGATE" {
                    "cdp"
                } else {
                    "http"
                });
            let mut event_payload = serde_json::json!({
                "tool_call_id": tool_call_id,
                "tool_name": tool_name,
                "renderer": renderer,
                "target_domain": egress.target_domain,
                "method": egress.method,
                "redacted_url": egress.redacted_url,
                "request_sha256": egress.request_sha256,
                "status_code": egress.status_code,
                "response_sha256": egress.response_sha256,
                "bytes_sent": egress.bytes_sent,
                "bytes_received": egress.bytes_received,
                "latency_ms": egress.latency_ms,
            });
            if let Some(meta) = bv_meta {
                if let Some(obj) = event_payload.as_object_mut() {
                    if let Some(ref dom) = meta.dom_sha256 {
                        obj.insert("dom_sha256".to_string(), serde_json::json!(dom));
                    }
                    if let Some(ref text) = meta.text_sha256 {
                        obj.insert("text_sha256".to_string(), serde_json::json!(text));
                    }
                    if let Some(ref shot) = meta.screenshot_sha256 {
                        obj.insert("screenshot_sha256".to_string(), serde_json::json!(shot));
                    }
                }
            }
            self.record_event(crate::audit::EGRESS_CALL, &event_payload)?;

            if renderer == "cdp" {
                self.evidence_items.push(EvidenceItemRecord {
                    evidence_id: format!("ev-egress-{}", self.evidence_items.len() + 1),
                    grade: "broker_observed".to_string(),
                    description: format!(
                        "Headless CDP rendered DOM {} -> {} ({} bytes, renderer=cdp)",
                        egress.redacted_url, egress.status_code, egress.bytes_received
                    ),
                    artifact_digest: Some(egress.response_sha256.clone()),
                });
                if let Some(shot_sha) = bv_meta.and_then(|m| m.screenshot_sha256.as_ref()) {
                    let shot_bytes = bv_meta.and_then(|m| m.screenshot_bytes).unwrap_or(0);
                    self.evidence_items.push(EvidenceItemRecord {
                        evidence_id: format!("ev-egress-{}", self.evidence_items.len() + 1),
                        grade: "broker_observed".to_string(),
                        description: format!(
                            "Headless CDP screenshot PNG {} ({} bytes, renderer=cdp)",
                            egress.redacted_url, shot_bytes
                        ),
                        artifact_digest: Some(shot_sha.clone()),
                    });
                }
            } else {
                self.evidence_items.push(EvidenceItemRecord {
                    evidence_id: format!("ev-egress-{}", self.evidence_items.len() + 1),
                    grade: "broker_observed".to_string(),
                    description: format!(
                        "Brokered HTTP {} {} -> {} ({} bytes)",
                        egress.method, egress.redacted_url, egress.status_code, egress.bytes_received
                    ),
                    artifact_digest: Some(egress.response_sha256.clone()),
                });
            }
            self.egress_calls.push(egress.clone());
        }

        // Record turn in history
        self.history.push(ContextMessage {
            role: "assistant".to_string(),
            content: format!("Executed tool: {}", tool_name),
            tool_call_id: Some(action_digest),
            name: Some(tool_name.clone()),
        });

        self.history.push(ContextMessage {
            role: "tool".to_string(),
            content: result.output.clone(),
            tool_call_id: None,
            name: Some(tool_name),
        });

        Ok(result)
    }

    /// One approval: announced, then decided.
    ///
    /// With no approver the decision is the rule `vitna run` has always had,
    /// `by_rule`, and `refused_by_rule` is the refusal it gives. With one, the
    /// approver decides, and when it asks a person the run waits in
    /// `waiting_for_approval` with the request's deadline declared. A refusal
    /// an approver gives is recorded; the rule's is not, so a scripted run's
    /// journal is what it was.
    async fn decide(
        &mut self,
        tool_call_id: &str,
        tool_name: &str,
        action_digest: &str,
        description: &str,
        by_rule: bool,
        refused_by_rule: String,
    ) -> Result<ApprovalDecision, String> {
        let approver = self.approver.clone();
        let asks_a_person = approver.as_ref().is_some_and(|a| a.asks_a_person());
        // The deadline the request is held to. `codec.ts` reads 0 as "no
        // deadline given", which is the truth when nobody is waiting.
        let deadline = if asks_a_person { self.approval_timeout_ms } else { 0 };

        if asks_a_person {
            self.set_run_state(run_state::WAITING_FOR_APPROVAL, tool_call_id)?;
        }
        let approval_id = self.request_approval(tool_call_id, action_digest, description, deadline)?;

        let Some(approver) = approver else {
            return Ok(if by_rule {
                ApprovalDecision::Approved
            } else {
                ApprovalDecision::Rejected(refused_by_rule)
            });
        };

        let decision = approver
            .decide(&ApprovalRequest {
                approval_id,
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.to_string(),
                action_digest: action_digest.to_string(),
                description: description.to_string(),
                canonical_cwd: self.config.workspace_root.to_string_lossy().into_owned(),
                timeout_ms: deadline,
            })
            .await;

        if let ApprovalDecision::Rejected(reason) = &decision {
            self.record_event(
                crate::audit::APPROVAL_REJECTED,
                &serde_json::json!({
                    "tool_name": tool_name,
                    "action_digest": action_digest,
                    "reason": reason,
                }),
            )?;
        }
        Ok(decision)
    }

    fn record_finished(
        &mut self,
        tool_call_id: &str,
        exit_code: i32,
        started_at_ms: u64,
        status: &str,
    ) -> Result<(), String> {
        self.record_event(
            vitna_protocol::type_url::event::TOOL_FINISHED,
            &vitna_protocol::messages::ToolFinished {
                tool_call_id: tool_call_id.to_string(),
                exit_code,
                // The runner holds the real stream digests and does not report
                // them here yet. Empty means not recorded, never "no output".
                stdout_digest: String::new(),
                stderr_digest: String::new(),
                duration_ms: now_ms().saturating_sub(started_at_ms),
                status: status.to_string(),
            },
        )?;
        Ok(())
    }

    /// Closes a model's call that was refused before it started, and hands
    /// the run back to the model. It ran nothing, so it reports no duration.
    fn finish_unstarted(&mut self, tool_call_id: &str) -> Result<(), String> {
        self.record_finished(tool_call_id, 1, now_ms(), tool_status::CANCELLED)?;
        self.set_run_state(run_state::RUNNING_MODEL, "tool refused")
    }

    /// The isolation this run actually had, which is not always the one it was
    /// configured with.
    ///
    /// `docs/PLATFORM_MATRIX.md` defines full access as host execution with no
    /// OS sandbox and says it must never be described as sandboxed in a
    /// receipt. So a single action that ran unsandboxed decides the label for
    /// the whole run, however the config was written. Before this, the daemon's
    /// hardcoded "guarded" was copied into every receipt regardless.
    ///
    /// A runner that starts no process reports `no_process` and does not
    /// trigger the downgrade: there was nothing to confine, which is not the
    /// same as something having escaped confinement.
    fn observed_isolation_label(&self) -> String {
        let ran_unsandboxed = self.runner_statements.iter().any(|s| {
            s.sandbox_backend
                .as_deref()
                .map(|b| b == vitna_runner::BACKEND_NONE)
                .unwrap_or(false)
        });

        if ran_unsandboxed {
            return "full_access".to_string();
        }
        self.config.sandbox_guarantee.clone()
    }

    /// Finalizes the run, runs verification command if configured, and signs the cryptographic receipt.
    pub async fn finalize_run(&mut self) -> Result<VitnaRunReceiptV1, String> {
        // Run optional verification check to produce sandbox_captured evidence
        if let Some(cmd) = self.config.verification_command.clone() {
            let verify_res = self
                .execute_task_step(StepType::RunVerification { command: cmd.clone() })
                .await?;

            let evidence_id = format!("ev-proof-{}", self.evidence_items.len() + 1);
            let grade = if verify_res.success {
                "sandbox_captured".to_string()
            } else {
                "model_reported".to_string()
            };

            self.evidence_items.push(EvidenceItemRecord {
                evidence_id,
                grade,
                description: format!("Verification command '{}' completed with success={}", cmd, verify_res.success),
                artifact_digest: Some(hex::encode(Sha256::digest(verify_res.output.as_bytes()))),
            });
        }

        // Calculate Merkle root over event hashes
        let merkle_root = VitnaRunReceiptV1::compute_event_merkle_root(&self.recorded_event_hashes);

        // Calculate combined diff digest
        let all_diffs = self.accumulated_diffs.join("\n");
        let diff_digest = hex::encode(Sha256::digest(all_diffs.as_bytes()));

        let ws_fingerprint = hex::encode(Sha256::digest(
            self.config.workspace_root.to_string_lossy().as_bytes(),
        ));

        let mut receipt = VitnaRunReceiptV1 {
            schema_version: "vitna-run-receipt-v1".to_string(),
            run_id: self.config.run_id.clone(),
            session_id: self.config.session_id.clone(),
            workspace_fingerprint: ws_fingerprint,
            base_commit_sha: "0000000000000000000000000000000000000000".to_string(),
            model_selection: ModelSelectionRecord {
                provider: self.config.provider_name.clone(),
                model_sku: self.config.model_sku.clone(),
                routing_reason: self.routing_reason.clone(),
                policy_digest: self.policy_digest.clone(),
            },
            event_hash_chain_root: merkle_root,
            isolation_label: self.observed_isolation_label(),
            completion_state: self.completion_state.clone(),
            evidence_items: self.evidence_items.clone(),
            changeset: ChangeSetRecord {
                files_modified: self.changeset_modifications.clone(),
                diff_digest,
            },
            runner_execution_statements: self.runner_statements.clone(),
            egress_calls: self.egress_calls.clone(),
            child_receipt_roots: Vec::new(),
            device_public_key: None,
            mandate_provenance: self.mandate_provenance_fn.as_ref().map(|f| f()),
            device_signature: String::new(),
        };

        // Sign the receipt with the device key
        receipt
            .sign(&self.signing_key)
            .map_err(|e| format!("Failed to sign receipt: {}", e))?;

        // Write receipt to disk: .vitna/receipts/{run_id}.json
        let receipt_dir = self.config.workspace_root.join(".vitna").join("receipts");
        fs::create_dir_all(&receipt_dir)
            .map_err(|e| format!("Failed to create receipt directory: {}", e))?;

        let receipt_path = receipt_dir.join(format!("{}.json", self.config.run_id));
        let receipt_json = serde_json::to_string_pretty(&receipt)
            .map_err(|e| format!("Failed to serialize receipt: {}", e))?;

        fs::write(&receipt_path, receipt_json)
            .map_err(|e| format!("Failed to write receipt file: {}", e))?;

        self.record_event(
            crate::audit::RECEIPT_GENERATED,
            &serde_json::json!({
                "run_id": self.config.run_id,
                "receipt_path": receipt_path.to_string_lossy(),
                "device_signature": receipt.device_signature,
            }),
        )?;

        Ok(receipt)
    }
}
