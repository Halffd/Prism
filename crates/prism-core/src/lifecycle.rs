//! Tool-call lifecycle: the five states a tool call passes through, kept
//! separate so a surface can show what was proposed, what the gate
//! decided, what actually ran, and whether an independent check verified
//! the result.
//!
//! A host observes snapshots through [`ToolCallObserver`]. Every update
//! carries the full call state and the phase it just reached, so a
//! renderer can replace its row rather than reconstruct history. The
//! loop emits an update for each transition in order:
//!
//! `Proposed -> Validated -> Dispatched -> Completed -> Verified`
//!
//! `Validated` with a non-executing decision (`PolicyDenied`,
//! `AskDenied`, `Clamped`, `Repetition`) ends the call there: no
//! `Dispatched`, `Completed` or `Verified` follows. `Verified` always
//! follows `Completed`; its status is `Unverified` when no independent
//! verifier is installed, which is not a claim that the result is
//! correct.

use serde::{Deserialize, Serialize};

/// The five states of one tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolCallPhase {
    Proposed,
    Validated,
    Dispatched,
    Completed,
    Verified,
}

impl ToolCallPhase {
    /// Every phase in lifecycle order.
    pub const ALL: [ToolCallPhase; 5] = [
        ToolCallPhase::Proposed,
        ToolCallPhase::Validated,
        ToolCallPhase::Dispatched,
        ToolCallPhase::Completed,
        ToolCallPhase::Verified,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ToolCallPhase::Proposed => "PROPOSED",
            ToolCallPhase::Validated => "VALIDATED",
            ToolCallPhase::Dispatched => "DISPATCHED",
            ToolCallPhase::Completed => "COMPLETED",
            ToolCallPhase::Verified => "VERIFIED",
        }
    }

    /// Position in the lifecycle; later phases are not reachable once
    /// the call stops at an earlier one.
    pub fn index(self) -> usize {
        match self {
            ToolCallPhase::Proposed => 0,
            ToolCallPhase::Validated => 1,
            ToolCallPhase::Dispatched => 2,
            ToolCallPhase::Completed => 3,
            ToolCallPhase::Verified => 4,
        }
    }
}

/// What the validation gate decided about a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GateDecision {
    /// No decision yet (or not a gate decision).
    None,
    /// The tool's permission is `Allow` and it is advertised.
    Allowed,
    /// The tool's permission is `Ask` and the human approved it.
    AskApproved,
    /// The tool's permission is `Ask` and the human refused it.
    AskDenied,
    /// The tool's permission is `Deny`.
    PolicyDenied,
    /// The callsite tried to use a tool that was not advertised.
    Clamped,
    /// The repetition guard stopped the call before it ran.
    Repetition,
}

impl GateDecision {
    /// True when the call may proceed to dispatch.
    pub fn allows_execution(self) -> bool {
        matches!(self, GateDecision::Allowed | GateDecision::AskApproved)
    }

    pub fn label(self) -> &'static str {
        match self {
            GateDecision::None => "none",
            GateDecision::Allowed => "allowed",
            GateDecision::AskApproved => "ask approved",
            GateDecision::AskDenied => "ask denied",
            GateDecision::PolicyDenied => "denied by policy",
            GateDecision::Clamped => "clamped",
            GateDecision::Repetition => "repetition guard",
        }
    }
}

/// Independent verification of a completed call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerificationStatus {
    /// No independent verifier ran: execution is not proof of success.
    Unverified,
    /// The verifier confirmed the intended effect happened.
    Confirmed,
    /// The verifier found the intended effect did not happen.
    Rejected,
}

impl VerificationStatus {
    pub fn label(self) -> &'static str {
        match self {
            VerificationStatus::Unverified => "unverified",
            VerificationStatus::Confirmed => "confirmed",
            VerificationStatus::Rejected => "rejected",
        }
    }
}

/// The result an independent verifier returns for a completed call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationOutcome {
    pub confirmed: bool,
    pub detail: String,
}

/// One full snapshot of a call's lifecycle. The update's `phase` names
/// the transition that produced it; the remaining fields are the call's
/// state at that moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallUpdate {
    pub run_id: String,
    /// Unique per run, 1-based, in proposal order.
    pub call_id: u64,
    pub tool: String,
    /// The input that reached the gate (repaired when repair changed it).
    pub input: String,
    pub phase: ToolCallPhase,
    pub decision: GateDecision,
    /// `Some(true)` for a successful validation/execution, `Some(false)`
    /// for a denied or failed one, `None` while not yet decided.
    pub ok: Option<bool>,
    /// Short human-readable note for the phase this snapshot reached.
    pub detail: String,
    /// Wall time of execution, when the target platform has a clock.
    pub elapsed_ms: Option<u64>,
    pub verification: VerificationStatus,
    /// 1-based attempt number. Retries are not implicit in the tool
    /// layer, so this is 1 unless a host supplies its own retry loop.
    pub attempt: u32,
    /// Configured timeout for the tool, if the host enforces one.
    pub timeout_ms: Option<u64>,
}

impl ToolCallUpdate {
    /// The initial `Proposed` snapshot: no gate decision or execution.
    pub fn proposed(run_id: &str, call_id: u64, tool: &str, input: &str) -> Self {
        ToolCallUpdate {
            run_id: run_id.to_string(),
            call_id,
            tool: tool.to_string(),
            input: input.to_string(),
            phase: ToolCallPhase::Proposed,
            decision: GateDecision::None,
            ok: None,
            detail: String::new(),
            elapsed_ms: None,
            verification: VerificationStatus::Unverified,
            attempt: 1,
            timeout_ms: None,
        }
    }

    /// A validation snapshot that refuses the call. No execution follows.
    pub fn refused(mut self, decision: GateDecision, detail: impl Into<String>) -> Self {
        self.phase = ToolCallPhase::Validated;
        self.decision = decision;
        self.ok = Some(false);
        self.detail = detail.into();
        self
    }
}

/// A host-side independent check of a completed call. `None` means no
/// verifier is installed.
pub type Verifier = fn(&ToolCallUpdate) -> Option<VerificationOutcome>;

/// Receives one snapshot per lifecycle transition.
///
/// The loop calls `observe` from the run's thread, so implementations
/// must not block. `verify` is called once after `Completed`; its default
/// returns `None`, which is reported as [`VerificationStatus::Unverified`].
pub trait ToolCallObserver {
    fn observe(&self, update: &ToolCallUpdate);

    fn verify(&self, _call: &ToolCallUpdate) -> Option<VerificationOutcome> {
        None
    }
}

/// An observer that drops every update (the plain entry points).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoToolCallObserver;

impl ToolCallObserver for NoToolCallObserver {
    fn observe(&self, _update: &ToolCallUpdate) {}
}
