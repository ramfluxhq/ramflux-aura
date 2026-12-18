//! Deterministic state machine and Skydive safety gate for the desktop companion layer.
//!
//! Pure and synchronous (zero threads, zero I/O, explicit `now_ms` timestamps) so every
//! authorization rule, staleness fence, physical takeover deadband, double-Esc emergency stop,
//! and unbypassable `HumanConfirmProof` check is exhaustively testable.

use std::collections::HashSet;

use rfa_protocol::companion::{
    ActorOrigin, COMPANION_BASELINE_CONTEXT_TOKENS, CapabilityScope, CompanionAuthRequest,
    ConfirmMethod, ControlSafetyMode, DEFAULT_DOUBLE_ESC_WINDOW_MS, DEFAULT_PHYSICAL_DEBOUNCE_MS,
    DEFAULT_PHYSICAL_POINTER_DELTA_PX, DeliverMode, DesktopContextSnapshot, EnvelopeFence,
    HumanConfirmProof, PrivacyFilter, ProposedAction, RfChat, RfChatKind, RfMessagePayload,
    RfSender, RiskLevel, format_sanitized_context_block, is_valid_prx_session_key,
};
use serde::{Deserialize, Serialize};

/// Lifecycle state of one companion passthrough session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompanionState {
    Idle,
    Handshaking,
    Listening,
    Thinking,
    Speaking,
    ActionPendingConfirm {
        approval_id: String,
        requires_local_physical: bool,
    },
    ExecutingAction {
        approval_id: String,
        frame_rev: u64,
    },
    Interrupted,
    Paused {
        reason: String,
    },
    EmergencyStopped {
        reason: String,
    },
    Closed,
}

/// Configurable safety and privacy policy for a [`CompanionSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionPolicy {
    pub safety_mode: ControlSafetyMode,
    pub privacy_filter: PrivacyFilter,
    pub min_pointer_delta_px: u32,
    pub physical_debounce_ms: u64,
    pub double_esc_window_ms: u64,
    /// When `true` (default), destructive actions in `Drive` mode always require local physical
    /// desktop confirmation rather than remote mobile approval.
    pub require_local_physical_for_destructive_drive: bool,
    /// When `true`, elevated (non-destructive) actions may be confirmed by a paired mobile device
    /// using biometric/PIN signing if no local physical preemption is active.
    pub allow_mobile_biometric_confirm_for_elevated: bool,
}

impl Default for CompanionPolicy {
    fn default() -> Self {
        Self {
            safety_mode: ControlSafetyMode::DryRun,
            privacy_filter: PrivacyFilter::default(),
            min_pointer_delta_px: DEFAULT_PHYSICAL_POINTER_DELTA_PX,
            physical_debounce_ms: DEFAULT_PHYSICAL_DEBOUNCE_MS,
            double_esc_window_ms: DEFAULT_DOUBLE_ESC_WINDOW_MS,
            require_local_physical_for_destructive_drive: true,
            allow_mobile_biometric_confirm_for_elevated: true,
        }
    }
}

/// Pure side effects emitted by [`CompanionSession::handle`] for the runtime adapter to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionEffect {
    /// Forward sanitized perception snapshot to `tv-tcp/v1` (`StateTick`) / PRX Skydive.
    ForwardSanitizedTick(DesktopContextSnapshot),
    /// Fast-track voice utterance to local `tv` (`tv-tcp/v1`).
    RouteToLocalTv {
        session_key: String,
        text: String,
        context_block: Option<String>,
    },
    /// Asynchronously record a completed fast-track turn into PRX via `deliver: "context"`.
    SyncContextToPrx {
        session_key: String,
        payload: RfMessagePayload,
    },
    /// Dispatch a real execution turn to local PRX Gateway via `deliver: "turn"`.
    DispatchPrxTurn {
        session_key: String,
        payload: RfMessagePayload,
    },
    /// Request explicit human confirmation (`approval.request`).
    EmitApprovalRequest {
        approval_id: String,
        action_line: String,
        risk_level: RiskLevel,
        fence: EnvelopeFence,
        requires_local_physical: bool,
        confirm_nonce: String,
    },
    /// Emit final approval decision (`approval.resolved`).
    EmitApprovalResolved {
        approval_id: String,
        approved: bool,
        reason: String,
    },
    /// Actuate an approved desktop action (or highlight-only annotation in `Guide` mode).
    ActuateDesktopAction {
        approval_id: String,
        action_line: String,
        frame_rev: u64,
        annotation_only: bool,
    },
    /// Send urgent `ControlInterrupt` to local `tv-tcp/v1` (`<20 ms` target).
    CancelTvTurn { audio_end_ms: Option<u64> },
    /// Cancel an active PRX Gateway run (`POST /api/sessions/{id}/runs/{run_id}/cancel`).
    CancelPrxRun { session_key: String, run_id: String },
    /// Record an audit event (e.g. DryRun evaluation, redaction, or blocked action).
    AuditLog { code: String, detail: String },
}

/// Typed rejections returned when a command violates state, scope, freshness, or safety rules.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CompanionRejection {
    #[error("invalid state for operation: {state:?}")]
    InvalidState { state: CompanionState },
    #[error("invalid PRX session key: {0}")]
    InvalidSessionKey(String),
    #[error("missing required capability scope: {0:?}")]
    MissingScope(CapabilityScope),
    #[error("safety mode DryRun blocks desktop actuation")]
    DryRunBlocked,
    #[error("safety mode Guide permits annotation-only actions")]
    GuideModeAnnotationOnly,
    #[error("stale frame_rev: expected {expected}, latest is {latest}")]
    StaleFrameRev { expected: u64, latest: u64 },
    #[error("envelope fence expired: age {age_ms} ms exceeds {max_staleness_ms} ms")]
    EnvelopeExpired { age_ms: u64, max_staleness_ms: u64 },
    #[error("foreground context is redacted (privacy app or secure input)")]
    PrivacyRedactedContext,
    #[error(
        "automated or untrusted origin {0:?} cannot confirm destructive actions or clear stops"
    )]
    AutomatedOriginForbidden(ActorOrigin),
    #[error("local physical desktop confirmation is required")]
    LocalPhysicalRequired,
    #[error("invalid or mismatched confirmation proof: {0}")]
    InvalidConfirmProof(String),
    #[error("unknown or inactive approval_id: {0}")]
    UnknownApproval(String),
    #[error("non-monotonic frame_rev: received {received}, latest is {latest}")]
    NonMonotonicFrameRev { received: u64, latest: u64 },
    #[error("baseline_context_tokens {actual} is below the required 1M minimum ({minimum})")]
    BaselineContextBelowMinimum { actual: u32, minimum: u32 },
    #[error("HUD annotation must keep exclude_from_capture=true")]
    OverlayCaptureExclusionRequired,
}

/// Pending action awaiting human confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingApproval {
    action: ProposedAction,
    confirm_nonce: String,
    requires_local_physical: bool,
    captured_app_bundle_id: String,
}

/// Events fed into [`CompanionSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionInput {
    BeginHandshake(CompanionAuthRequest),
    CompleteAuth {
        session_key: String,
        device_id: String,
        granted_scopes: Vec<CapabilityScope>,
    },
    RejectAuth {
        reason: String,
    },
    DesktopTick {
        snapshot: DesktopContextSnapshot,
        now_ms: u64,
    },
    UtteranceReceived {
        client_message_id: String,
        text: String,
        requires_prx_agent: bool,
        reply_target: Option<String>,
        now_ms: u64,
    },
    ReplyStreamStarted {
        run_id: Option<String>,
    },
    LocalFastReplyCompleted {
        client_message_id: String,
        user_text: String,
        reply_text: String,
    },
    ReplyStreamFinished,
    ProposeAction {
        action: ProposedAction,
        confirm_nonce: String,
        now_ms: u64,
    },
    SubmitApprovalDecision {
        approval_id: String,
        approved: bool,
        proof: Option<HumanConfirmProof>,
        now_ms: u64,
    },
    ActionExecutionFinished {
        approval_id: String,
    },
    BargeIn {
        origin: ActorOrigin,
        audio_end_ms: Option<u64>,
    },
    PhysicalPointerActivity {
        pointer_delta_px: u32,
        now_ms: u64,
    },
    PhysicalEscPressed {
        now_ms: u64,
    },
    EmergencyStop {
        origin: ActorOrigin,
        reason: String,
    },
    Resume {
        proof: HumanConfirmProof,
    },
    Close {
        reason: String,
    },
}

/// Deterministic desktop companion session + Skydive physical safety controller.
#[derive(Debug, Clone)]
pub struct CompanionSession {
    policy: CompanionPolicy,
    state: CompanionState,
    session_key: Option<String>,
    paired_device_id: Option<String>,
    scopes: HashSet<CapabilityScope>,
    active_prx_run_id: Option<String>,
    latest_snapshot: Option<DesktopContextSnapshot>,
    latest_snapshot_ms: Option<u64>,
    pending_approval: Option<PendingApproval>,
    last_physical_trigger_ms: Option<u64>,
    last_esc_press_ms: Option<u64>,
    local_physical_preempted: bool,
}

impl CompanionSession {
    /// Create a new idle companion session governed by `policy`.
    pub fn new(policy: CompanionPolicy) -> Self {
        Self {
            policy,
            state: CompanionState::Idle,
            session_key: None,
            paired_device_id: None,
            scopes: HashSet::new(),
            active_prx_run_id: None,
            latest_snapshot: None,
            latest_snapshot_ms: None,
            pending_approval: None,
            last_physical_trigger_ms: None,
            last_esc_press_ms: None,
            local_physical_preempted: false,
        }
    }

    pub fn state(&self) -> &CompanionState {
        &self.state
    }

    pub fn session_key(&self) -> Option<&str> {
        self.session_key.as_deref()
    }

    pub fn has_scope(&self, scope: CapabilityScope) -> bool {
        self.scopes.contains(&scope)
    }

    pub fn latest_frame_rev(&self) -> Option<u64> {
        self.latest_snapshot.as_ref().map(|s| s.frame_rev)
    }

    pub fn is_locally_preempted(&self) -> bool {
        self.local_physical_preempted
    }

    /// Process one deterministic event and return the resulting pure effects.
    pub fn handle(
        &mut self,
        input: CompanionInput,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        match input {
            CompanionInput::BeginHandshake(req) => self.on_begin_handshake(req),
            CompanionInput::CompleteAuth {
                session_key,
                device_id,
                granted_scopes,
            } => self.on_complete_auth(session_key, device_id, granted_scopes),
            CompanionInput::RejectAuth { reason } => self.on_reject_auth(reason),
            CompanionInput::DesktopTick { snapshot, now_ms } => {
                self.on_desktop_tick(snapshot, now_ms)
            }
            CompanionInput::UtteranceReceived {
                client_message_id,
                text,
                requires_prx_agent,
                reply_target,
                now_ms,
            } => self.on_utterance(
                client_message_id,
                text,
                requires_prx_agent,
                reply_target,
                now_ms,
            ),
            CompanionInput::ReplyStreamStarted { run_id } => self.on_reply_started(run_id),
            CompanionInput::LocalFastReplyCompleted {
                client_message_id,
                user_text,
                reply_text,
            } => self.on_local_fast_reply_completed(client_message_id, user_text, reply_text),
            CompanionInput::ReplyStreamFinished => self.on_reply_finished(),
            CompanionInput::ProposeAction {
                action,
                confirm_nonce,
                now_ms,
            } => self.on_propose_action(action, confirm_nonce, now_ms),
            CompanionInput::SubmitApprovalDecision {
                approval_id,
                approved,
                proof,
                now_ms,
            } => self.on_approval_decision(approval_id, approved, proof, now_ms),
            CompanionInput::ActionExecutionFinished { approval_id } => {
                self.on_action_finished(approval_id)
            }
            CompanionInput::BargeIn {
                origin,
                audio_end_ms,
            } => self.on_barge_in(origin, audio_end_ms),
            CompanionInput::PhysicalPointerActivity {
                pointer_delta_px,
                now_ms,
            } => self.on_physical_pointer(pointer_delta_px, now_ms),
            CompanionInput::PhysicalEscPressed { now_ms } => self.on_physical_esc(now_ms),
            CompanionInput::EmergencyStop { origin, reason } => {
                self.on_emergency_stop(origin, reason)
            }
            CompanionInput::Resume { proof } => self.on_resume(proof),
            CompanionInput::Close { reason } => Ok(self.on_close(reason)),
        }
    }

    fn on_begin_handshake(
        &mut self,
        req: CompanionAuthRequest,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if self.state != CompanionState::Idle {
            return Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            });
        }
        if req.baseline_context_tokens < COMPANION_BASELINE_CONTEXT_TOKENS {
            return Err(CompanionRejection::BaselineContextBelowMinimum {
                actual: req.baseline_context_tokens,
                minimum: COMPANION_BASELINE_CONTEXT_TOKENS,
            });
        }
        self.state = CompanionState::Handshaking;
        Ok(vec![CompanionEffect::AuditLog {
            code: "companion.handshake_started".into(),
            detail: format!(
                "device={} client={:?} transport={:?} baseline_context_tokens={}",
                req.device_id, req.client_kind, req.transport, req.baseline_context_tokens
            ),
        }])
    }

    fn on_complete_auth(
        &mut self,
        session_key: String,
        device_id: String,
        granted_scopes: Vec<CapabilityScope>,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if self.state != CompanionState::Handshaking {
            return Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            });
        }
        if !is_valid_prx_session_key(&session_key) {
            return Err(CompanionRejection::InvalidSessionKey(session_key));
        }
        self.session_key = Some(session_key);
        self.paired_device_id = Some(device_id);
        self.scopes = granted_scopes.into_iter().collect();
        self.state = CompanionState::Listening;
        Ok(Vec::new())
    }

    fn on_reject_auth(
        &mut self,
        reason: String,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if self.state != CompanionState::Handshaking {
            return Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            });
        }
        self.state = CompanionState::Closed;
        Ok(vec![CompanionEffect::AuditLog {
            code: "companion.auth_rejected".into(),
            detail: reason,
        }])
    }

    fn on_desktop_tick(
        &mut self,
        snapshot: DesktopContextSnapshot,
        now_ms: u64,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if matches!(
            self.state,
            CompanionState::Idle | CompanionState::Handshaking | CompanionState::Closed
        ) {
            return Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            });
        }
        if !self.has_scope(CapabilityScope::DesktopContext)
            && !self.has_scope(CapabilityScope::SkydiveObserve)
        {
            return Err(CompanionRejection::MissingScope(
                CapabilityScope::DesktopContext,
            ));
        }
        if let Some(prev) = &self.latest_snapshot
            && snapshot.frame_rev <= prev.frame_rev
        {
            return Err(CompanionRejection::NonMonotonicFrameRev {
                received: snapshot.frame_rev,
                latest: prev.frame_rev,
            });
        }

        // Hard-strip excluded apps and secure input fields before data leaves Aura.
        let sanitized = self.policy.privacy_filter.sanitize_snapshot(&snapshot);
        let mut effects = Vec::new();
        if sanitized.redacted {
            effects.push(CompanionEffect::AuditLog {
                code: "companion.privacy_redacted".into(),
                detail: format!("frame_rev={}", sanitized.frame_rev),
            });
        }

        // If a confirmation is pending and focus shifted or secure input activated, invalidate it.
        if let Some(pending) = &self.pending_approval
            && (sanitized.redacted || sanitized.app_bundle_id != pending.captured_app_bundle_id)
        {
            let stale_id = pending.action.approval_id.clone();
            self.pending_approval = None;
            if matches!(self.state, CompanionState::ActionPendingConfirm { .. }) {
                self.state = CompanionState::Listening;
            }
            effects.push(CompanionEffect::EmitApprovalResolved {
                approval_id: stale_id,
                approved: false,
                reason: "invalidated by foreground focus change or privacy boundary".into(),
            });
        }

        self.latest_snapshot = Some(sanitized.clone());
        self.latest_snapshot_ms = Some(now_ms);
        effects.push(CompanionEffect::ForwardSanitizedTick(sanitized));
        Ok(effects)
    }

    fn on_utterance(
        &mut self,
        client_message_id: String,
        text: String,
        requires_prx_agent: bool,
        reply_target: Option<String>,
        _now_ms: u64,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if !matches!(
            self.state,
            CompanionState::Listening | CompanionState::Interrupted
        ) {
            return Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            });
        }
        if !self.has_scope(CapabilityScope::Voice) {
            return Err(CompanionRejection::MissingScope(CapabilityScope::Voice));
        }
        let session_key =
            self.session_key
                .clone()
                .ok_or_else(|| CompanionRejection::InvalidState {
                    state: self.state.clone(),
                })?;

        let context_block = if self.has_scope(CapabilityScope::DesktopContext) {
            self.latest_snapshot
                .as_ref()
                .map(format_sanitized_context_block)
        } else {
            None
        };

        self.state = CompanionState::Thinking;
        if requires_prx_agent {
            if !self.has_scope(CapabilityScope::PrxAgent) {
                self.state = CompanionState::Listening;
                return Err(CompanionRejection::MissingScope(CapabilityScope::PrxAgent));
            }
            let message = match context_block {
                Some(ctx) => format!("{ctx}\n{text}"),
                None => text,
            };
            let payload =
                build_rf_message(client_message_id, DeliverMode::Turn, message, reply_target);
            Ok(vec![CompanionEffect::DispatchPrxTurn {
                session_key,
                payload,
            }])
        } else {
            Ok(vec![CompanionEffect::RouteToLocalTv {
                session_key,
                text,
                context_block,
            }])
        }
    }

    fn on_reply_started(
        &mut self,
        run_id: Option<String>,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if self.state != CompanionState::Thinking {
            return Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            });
        }
        self.active_prx_run_id = run_id;
        self.state = CompanionState::Speaking;
        Ok(Vec::new())
    }

    fn on_local_fast_reply_completed(
        &mut self,
        client_message_id: String,
        user_text: String,
        reply_text: String,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if !matches!(
            self.state,
            CompanionState::Thinking | CompanionState::Speaking
        ) {
            return Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            });
        }
        self.active_prx_run_id = None;
        self.state = CompanionState::Listening;

        let mut effects = Vec::new();
        if self.has_scope(CapabilityScope::PrxAgent)
            && let Some(session_key) = self.session_key.clone()
        {
            let mut summary =
                format!("[Voice chitchat] User: {user_text}\nAssistant: {reply_text}");
            if let Some(snap) = &self.latest_snapshot
                && self.has_scope(CapabilityScope::DesktopContext)
            {
                summary = format!("{}\n{summary}", format_sanitized_context_block(snap));
            }
            effects.push(CompanionEffect::SyncContextToPrx {
                session_key,
                payload: build_rf_message(client_message_id, DeliverMode::Context, summary, None),
            });
        }
        Ok(effects)
    }

    fn on_reply_finished(&mut self) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if !matches!(
            self.state,
            CompanionState::Thinking | CompanionState::Speaking
        ) {
            return Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            });
        }
        self.active_prx_run_id = None;
        self.state = CompanionState::Listening;
        Ok(Vec::new())
    }

    fn on_propose_action(
        &mut self,
        action: ProposedAction,
        confirm_nonce: String,
        now_ms: u64,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if !matches!(
            self.state,
            CompanionState::Listening | CompanionState::Thinking | CompanionState::Speaking
        ) {
            return Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            });
        }

        // Scope check: Guide annotations need SkydiveObserve; actuation needs SkydiveAct.
        let required_scope =
            if self.policy.safety_mode == ControlSafetyMode::Guide && action.is_annotation_only {
                CapabilityScope::SkydiveObserve
            } else {
                CapabilityScope::SkydiveAct
            };
        if !self.has_scope(required_scope) {
            return Err(CompanionRejection::MissingScope(required_scope));
        }

        // Mode enforcement.
        match self.policy.safety_mode {
            ControlSafetyMode::DryRun => {
                return Err(CompanionRejection::DryRunBlocked);
            }
            ControlSafetyMode::Guide if !action.is_annotation_only => {
                return Err(CompanionRejection::GuideModeAnnotationOnly);
            }
            ControlSafetyMode::Guide | ControlSafetyMode::Background | ControlSafetyMode::Drive => {
            }
        }
        if action.is_annotation_only && !action.exclude_from_capture {
            return Err(CompanionRejection::OverlayCaptureExclusionRequired);
        }

        // Staleness envelope & privacy boundary validation.
        let app_bundle_id = self.validate_envelope(&action.fence, now_ms)?;

        // Risk & confirmation gate.
        let requires_confirm = match action.risk_level {
            RiskLevel::Low => false,
            RiskLevel::Elevated => !action.is_annotation_only,
            RiskLevel::Destructive => true,
        };

        if requires_confirm {
            let requires_local_physical = self.local_physical_preempted
                || (action.risk_level == RiskLevel::Destructive
                    && self.policy.safety_mode == ControlSafetyMode::Drive
                    && self.policy.require_local_physical_for_destructive_drive)
                || !self.policy.allow_mobile_biometric_confirm_for_elevated;

            self.state = CompanionState::ActionPendingConfirm {
                approval_id: action.approval_id.clone(),
                requires_local_physical,
            };
            self.pending_approval = Some(PendingApproval {
                action: action.clone(),
                confirm_nonce: confirm_nonce.clone(),
                requires_local_physical,
                captured_app_bundle_id: app_bundle_id,
            });
            return Ok(vec![CompanionEffect::EmitApprovalRequest {
                approval_id: action.approval_id,
                action_line: action.action_line,
                risk_level: action.risk_level,
                fence: action.fence,
                requires_local_physical,
                confirm_nonce,
            }]);
        }

        let frame_rev = action.fence.expected_frame_rev;
        self.state = CompanionState::ExecutingAction {
            approval_id: action.approval_id.clone(),
            frame_rev,
        };
        Ok(vec![CompanionEffect::ActuateDesktopAction {
            approval_id: action.approval_id,
            action_line: action.action_line,
            frame_rev,
            annotation_only: action.is_annotation_only,
        }])
    }

    fn on_approval_decision(
        &mut self,
        approval_id: String,
        approved: bool,
        proof: Option<HumanConfirmProof>,
        now_ms: u64,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        let Some(pending) = self.pending_approval.as_ref() else {
            return Err(CompanionRejection::UnknownApproval(approval_id));
        };
        if pending.action.approval_id != approval_id {
            return Err(CompanionRejection::UnknownApproval(approval_id));
        }
        if !approved {
            self.pending_approval = None;
            self.state = CompanionState::Listening;
            return Ok(vec![CompanionEffect::EmitApprovalResolved {
                approval_id,
                approved: false,
                reason: "rejected by user".into(),
            }]);
        }

        let Some(proof) = proof else {
            return Err(CompanionRejection::InvalidConfirmProof(
                "missing HumanConfirmProof".into(),
            ));
        };
        if proof.approval_id != approval_id {
            return Err(CompanionRejection::InvalidConfirmProof(
                "proof approval_id mismatch".into(),
            ));
        }
        if proof.origin.is_automated_or_untrusted() {
            return Err(CompanionRejection::AutomatedOriginForbidden(proof.origin));
        }
        if pending.requires_local_physical && !proof.origin.is_local_physical() {
            return Err(CompanionRejection::LocalPhysicalRequired);
        }

        match (&proof.origin, &proof.method) {
            (ActorOrigin::LocalPhysical, ConfirmMethod::LocalPhysicalConfirm) => {}
            (
                ActorOrigin::PairedMobile,
                ConfirmMethod::MobileBiometricSigned {
                    device_id,
                    confirm_nonce,
                    signature_hex,
                },
            ) => {
                if self.local_physical_preempted {
                    return Err(CompanionRejection::LocalPhysicalRequired);
                }
                if self.paired_device_id.as_deref() != Some(device_id.as_str()) {
                    return Err(CompanionRejection::InvalidConfirmProof(
                        "device_id does not match paired mobile session".into(),
                    ));
                }
                if confirm_nonce != &pending.confirm_nonce {
                    return Err(CompanionRejection::InvalidConfirmProof(
                        "confirm_nonce mismatch".into(),
                    ));
                }
                if signature_hex.trim().len() < 16 {
                    return Err(CompanionRejection::InvalidConfirmProof(
                        "empty or truncated biometric signature".into(),
                    ));
                }
            }
            _ => {
                return Err(CompanionRejection::InvalidConfirmProof(
                    "origin and confirmation method mismatch".into(),
                ));
            }
        }

        // Re-validate freshness fence at confirmation time (reject slow approvals on stale UI).
        let pending_fence = pending.action.fence;
        self.validate_envelope(&pending_fence, now_ms)?;

        let pending = self.pending_approval.take().unwrap();
        let frame_rev = pending.action.fence.expected_frame_rev;
        self.state = CompanionState::ExecutingAction {
            approval_id: approval_id.clone(),
            frame_rev,
        };
        Ok(vec![
            CompanionEffect::EmitApprovalResolved {
                approval_id: approval_id.clone(),
                approved: true,
                reason: "confirmed".into(),
            },
            CompanionEffect::ActuateDesktopAction {
                approval_id,
                action_line: pending.action.action_line,
                frame_rev,
                annotation_only: pending.action.is_annotation_only,
            },
        ])
    }

    fn on_action_finished(
        &mut self,
        approval_id: String,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        match &self.state {
            CompanionState::ExecutingAction {
                approval_id: active,
                ..
            } if active == &approval_id => {
                self.state = CompanionState::Listening;
                Ok(Vec::new())
            }
            _ => Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            }),
        }
    }

    fn on_barge_in(
        &mut self,
        origin: ActorOrigin,
        audio_end_ms: Option<u64>,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if matches!(
            self.state,
            CompanionState::Idle
                | CompanionState::Handshaking
                | CompanionState::Closed
                | CompanionState::EmergencyStopped { .. }
        ) {
            return Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            });
        }
        let mut effects = self.cancel_inflight_effects(audio_end_ms);
        effects.push(CompanionEffect::AuditLog {
            code: "companion.barge_in".into(),
            detail: format!("origin={origin:?}"),
        });
        self.state = CompanionState::Interrupted;
        Ok(effects)
    }

    fn on_physical_pointer(
        &mut self,
        pointer_delta_px: u32,
        now_ms: u64,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if matches!(
            self.state,
            CompanionState::Idle
                | CompanionState::Handshaking
                | CompanionState::Closed
                | CompanionState::EmergencyStopped { .. }
        ) {
            return Ok(Vec::new());
        }
        if pointer_delta_px < self.policy.min_pointer_delta_px {
            return Ok(Vec::new());
        }
        if let Some(prev_ms) = self.last_physical_trigger_ms
            && now_ms.saturating_sub(prev_ms) < self.policy.physical_debounce_ms
        {
            return Ok(Vec::new());
        }
        self.last_physical_trigger_ms = Some(now_ms);
        self.local_physical_preempted = true;
        let mut effects = self.cancel_inflight_effects(None);
        if let Some(pending) = self.pending_approval.take() {
            effects.push(CompanionEffect::EmitApprovalResolved {
                approval_id: pending.action.approval_id,
                approved: false,
                reason: "paused by local physical mouse/keyboard takeover".into(),
            });
        }
        self.state = CompanionState::Paused {
            reason: "local physical takeover".into(),
        };
        Ok(effects)
    }

    fn on_physical_esc(&mut self, now_ms: u64) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if matches!(self.state, CompanionState::Idle | CompanionState::Closed) {
            return Ok(Vec::new());
        }
        if let Some(prev_ms) = self.last_esc_press_ms
            && now_ms.saturating_sub(prev_ms) <= self.policy.double_esc_window_ms
        {
            self.last_esc_press_ms = None;
            self.local_physical_preempted = true;
            return self.on_emergency_stop(
                ActorOrigin::LocalPhysical,
                "double-Esc physical emergency stop".into(),
            );
        }
        self.last_esc_press_ms = Some(now_ms);
        Ok(Vec::new())
    }

    fn on_emergency_stop(
        &mut self,
        origin: ActorOrigin,
        reason: String,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        if self.state == CompanionState::Closed {
            return Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            });
        }
        if origin.is_local_physical() {
            self.local_physical_preempted = true;
        }
        let mut effects = self.cancel_inflight_effects(None);
        if let Some(pending) = self.pending_approval.take() {
            effects.push(CompanionEffect::EmitApprovalResolved {
                approval_id: pending.action.approval_id,
                approved: false,
                reason: format!("cancelled by emergency stop: {reason}"),
            });
        }
        effects.push(CompanionEffect::AuditLog {
            code: "companion.emergency_stop".into(),
            detail: format!("origin={origin:?} reason={reason}"),
        });
        self.state = CompanionState::EmergencyStopped { reason };
        Ok(effects)
    }

    fn on_resume(
        &mut self,
        proof: HumanConfirmProof,
    ) -> Result<Vec<CompanionEffect>, CompanionRejection> {
        let is_emergency = matches!(self.state, CompanionState::EmergencyStopped { .. });
        let is_paused = matches!(self.state, CompanionState::Paused { .. });
        if !is_emergency && !is_paused {
            return Err(CompanionRejection::InvalidState {
                state: self.state.clone(),
            });
        }
        if proof.origin.is_automated_or_untrusted() {
            return Err(CompanionRejection::AutomatedOriginForbidden(proof.origin));
        }
        if (is_emergency || self.local_physical_preempted) && !proof.origin.is_local_physical() {
            return Err(CompanionRejection::LocalPhysicalRequired);
        }
        if proof.origin.is_local_physical()
            && !matches!(proof.method, ConfirmMethod::LocalPhysicalConfirm)
        {
            return Err(CompanionRejection::InvalidConfirmProof(
                "local resume requires LocalPhysicalConfirm".into(),
            ));
        }
        self.local_physical_preempted = false;
        self.state = CompanionState::Listening;
        Ok(vec![CompanionEffect::AuditLog {
            code: "companion.resumed".into(),
            detail: format!("origin={:?}", proof.origin),
        }])
    }

    fn on_close(&mut self, reason: String) -> Vec<CompanionEffect> {
        let mut effects = self.cancel_inflight_effects(None);
        self.pending_approval = None;
        self.state = CompanionState::Closed;
        effects.push(CompanionEffect::AuditLog {
            code: "companion.closed".into(),
            detail: reason,
        });
        effects
    }

    fn cancel_inflight_effects(&mut self, audio_end_ms: Option<u64>) -> Vec<CompanionEffect> {
        let mut effects = Vec::new();
        if matches!(
            self.state,
            CompanionState::Thinking | CompanionState::Speaking
        ) {
            effects.push(CompanionEffect::CancelTvTurn { audio_end_ms });
        }
        if let (Some(session_key), Some(run_id)) =
            (self.session_key.clone(), self.active_prx_run_id.take())
        {
            effects.push(CompanionEffect::CancelPrxRun {
                session_key,
                run_id,
            });
        }
        effects
    }

    fn validate_envelope(
        &self,
        fence: &EnvelopeFence,
        now_ms: u64,
    ) -> Result<String, CompanionRejection> {
        let Some(snap) = &self.latest_snapshot else {
            return Err(CompanionRejection::StaleFrameRev {
                expected: fence.expected_frame_rev,
                latest: 0,
            });
        };
        if snap.redacted || snap.secure_input {
            return Err(CompanionRejection::PrivacyRedactedContext);
        }
        if snap.frame_rev != fence.expected_frame_rev {
            return Err(CompanionRejection::StaleFrameRev {
                expected: fence.expected_frame_rev,
                latest: snap.frame_rev,
            });
        }
        let age_ms = now_ms.saturating_sub(self.latest_snapshot_ms.unwrap_or(now_ms));
        if age_ms > fence.max_staleness_ms {
            return Err(CompanionRejection::EnvelopeExpired {
                age_ms,
                max_staleness_ms: fence.max_staleness_ms,
            });
        }
        Ok(snap.app_bundle_id.clone())
    }
}

fn build_rf_message(
    client_message_id: String,
    deliver: DeliverMode,
    message: String,
    reply_target: Option<String>,
) -> RfMessagePayload {
    RfMessagePayload {
        client_message_id,
        agent: None,
        deliver,
        message,
        chat: RfChat {
            id: "ramflux-aura-companion".into(),
            kind: RfChatKind::Dm,
            title: Some("Ramflux Aura Companion".into()),
            member_count: 2,
        },
        sender: RfSender {
            principal_id: "owner".into(),
            display: "Owner".into(),
        },
        mentions: Vec::new(),
        reply_target,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rfa_protocol::companion::{
        COMPANION_PROTOCOL_VERSION, ClientKind, TransportChannel, companion_session_key,
    };

    fn authed_session(mode: ControlSafetyMode, scopes: Vec<CapabilityScope>) -> CompanionSession {
        let mut s = CompanionSession::new(CompanionPolicy {
            safety_mode: mode,
            ..CompanionPolicy::default()
        });
        s.handle(CompanionInput::BeginHandshake(CompanionAuthRequest {
            protocol_version: COMPANION_PROTOCOL_VERSION.into(),
            device_id: "ios-phone-1".into(),
            client_kind: ClientKind::Ios,
            transport: TransportChannel::WebRtc,
            session_token: "tok-ephemeral".into(),
            requested_scopes: scopes.clone(),
            baseline_context_tokens: COMPANION_BASELINE_CONTEXT_TOKENS,
        }))
        .unwrap();
        s.handle(CompanionInput::CompleteAuth {
            session_key: companion_session_key("ios-phone-1", "live42"),
            device_id: "ios-phone-1".into(),
            granted_scopes: scopes,
        })
        .unwrap();
        s
    }

    fn snap(rev: u64, app: &str, secure_input: bool) -> DesktopContextSnapshot {
        DesktopContextSnapshot {
            frame_rev: rev,
            captured_at_us: rev * 100_000,
            app_bundle_id: app.into(),
            window_title: "Editor".into(),
            ax_delta: Some("Button: Save".into()),
            dirty_tiles: Vec::new(),
            secure_input,
            redacted: false,
        }
    }

    #[test]
    fn fast_and_slow_routing_respects_scopes_and_syncs_context_to_prx() {
        let mut s = authed_session(
            ControlSafetyMode::DryRun,
            vec![
                CapabilityScope::Voice,
                CapabilityScope::DesktopContext,
                CapabilityScope::PrxAgent,
            ],
        );
        s.handle(CompanionInput::DesktopTick {
            snapshot: snap(1, "com.apple.Terminal", false),
            now_ms: 1_000,
        })
        .unwrap();

        // Fast track -> local tv, then context sync to PRX (deliver: "context").
        let effects = s
            .handle(CompanionInput::UtteranceReceived {
                client_message_id: "m-1".into(),
                text: "How are you?".into(),
                requires_prx_agent: false,
                reply_target: None,
                now_ms: 1_050,
            })
            .unwrap();
        assert!(matches!(effects[0], CompanionEffect::RouteToLocalTv { .. }));

        let sync = s
            .handle(CompanionInput::LocalFastReplyCompleted {
                client_message_id: "m-1-sync".into(),
                user_text: "How are you?".into(),
                reply_text: "Doing well.".into(),
            })
            .unwrap();
        match &sync[0] {
            CompanionEffect::SyncContextToPrx { payload, .. } => {
                assert_eq!(payload.deliver, DeliverMode::Context);
                assert!(payload.message.contains("frame_rev=1"));
            }
            other => panic!("expected SyncContextToPrx, got {other:?}"),
        }

        // Slow track -> PRX turn (deliver: "turn") + barge-in cancels both tv and prx run.
        let prx_eff = s
            .handle(CompanionInput::UtteranceReceived {
                client_message_id: "m-2".into(),
                text: "Check my build logs".into(),
                requires_prx_agent: true,
                reply_target: Some("m-1".into()),
                now_ms: 1_100,
            })
            .unwrap();
        match &prx_eff[0] {
            CompanionEffect::DispatchPrxTurn { payload, .. } => {
                assert_eq!(payload.deliver, DeliverMode::Turn);
                assert_eq!(payload.reply_target.as_deref(), Some("m-1"));
            }
            other => panic!("expected DispatchPrxTurn, got {other:?}"),
        }

        s.handle(CompanionInput::ReplyStreamStarted {
            run_id: Some("run-99".into()),
        })
        .unwrap();
        let barge = s
            .handle(CompanionInput::BargeIn {
                origin: ActorOrigin::PairedMobile,
                audio_end_ms: Some(240),
            })
            .unwrap();
        assert!(barge.contains(&CompanionEffect::CancelTvTurn {
            audio_end_ms: Some(240)
        }));
        assert!(barge.iter().any(|e| matches!(
            e,
            CompanionEffect::CancelPrxRun { run_id, .. } if run_id == "run-99"
        )));
        assert_eq!(s.state(), &CompanionState::Interrupted);
    }

    #[test]
    fn destructive_action_cannot_be_confirmed_by_model_mcp_or_mobile_under_drive_policy() {
        let mut s = authed_session(
            ControlSafetyMode::Drive,
            vec![
                CapabilityScope::DesktopContext,
                CapabilityScope::SkydiveObserve,
                CapabilityScope::SkydiveAct,
            ],
        );
        s.handle(CompanionInput::DesktopTick {
            snapshot: snap(5, "com.apple.Finder", false),
            now_ms: 5_000,
        })
        .unwrap();

        let eff = s
            .handle(CompanionInput::ProposeAction {
                action: ProposedAction {
                    approval_id: "appr-del-1".into(),
                    action_line: "rm -rf /tmp/scratch".into(),
                    risk_level: RiskLevel::Destructive,
                    origin: ActorOrigin::Model,
                    fence: EnvelopeFence {
                        expected_frame_rev: 5,
                        max_staleness_ms: 1_000,
                    },
                    is_annotation_only: false,
                    exclude_from_capture: true,
                },
                confirm_nonce: "nonce-123".into(),
                now_ms: 5_100,
            })
            .unwrap();
        assert!(matches!(
            eff[0],
            CompanionEffect::EmitApprovalRequest {
                requires_local_physical: true,
                ..
            }
        ));

        // Model / MCP / RemoteClient are strictly forbidden from self-confirming.
        for bad_origin in [
            ActorOrigin::Model,
            ActorOrigin::Mcp,
            ActorOrigin::RemoteClient,
        ] {
            let res = s.handle(CompanionInput::SubmitApprovalDecision {
                approval_id: "appr-del-1".into(),
                approved: true,
                proof: Some(HumanConfirmProof {
                    approval_id: "appr-del-1".into(),
                    origin: bad_origin,
                    method: ConfirmMethod::LocalPhysicalConfirm,
                    confirmed_at_ms: 5_200,
                }),
                now_ms: 5_200,
            });
            assert_eq!(
                res,
                Err(CompanionRejection::AutomatedOriginForbidden(bad_origin))
            );
        }

        // Mobile biometric confirm is rejected for destructive desktop Drive actions by default.
        let mobile_res = s.handle(CompanionInput::SubmitApprovalDecision {
            approval_id: "appr-del-1".into(),
            approved: true,
            proof: Some(HumanConfirmProof {
                approval_id: "appr-del-1".into(),
                origin: ActorOrigin::PairedMobile,
                method: ConfirmMethod::MobileBiometricSigned {
                    device_id: "ios-phone-1".into(),
                    confirm_nonce: "nonce-123".into(),
                    signature_hex: "0123456789abcdef0123456789abcdef".into(),
                },
                confirmed_at_ms: 5_250,
            }),
            now_ms: 5_250,
        });
        assert_eq!(mobile_res, Err(CompanionRejection::LocalPhysicalRequired));

        // Local physical confirmation succeeds while envelope is still fresh.
        let ok = s
            .handle(CompanionInput::SubmitApprovalDecision {
                approval_id: "appr-del-1".into(),
                approved: true,
                proof: Some(HumanConfirmProof {
                    approval_id: "appr-del-1".into(),
                    origin: ActorOrigin::LocalPhysical,
                    method: ConfirmMethod::LocalPhysicalConfirm,
                    confirmed_at_ms: 5_300,
                }),
                now_ms: 5_300,
            })
            .unwrap();
        assert!(ok.iter().any(|e| matches!(
            e,
            CompanionEffect::ActuateDesktopAction { approval_id, frame_rev: 5, .. }
            if approval_id == "appr-del-1"
        )));
    }

    #[test]
    fn stale_envelope_privacy_boundary_and_double_esc_estop_are_enforced() {
        let mut s = authed_session(
            ControlSafetyMode::Drive,
            vec![CapabilityScope::DesktopContext, CapabilityScope::SkydiveAct],
        );

        // Password field is redacted at ingress and blocks actuation.
        s.handle(CompanionInput::DesktopTick {
            snapshot: snap(1, "com.apple.Safari", true),
            now_ms: 1_000,
        })
        .unwrap();
        let redacted_err = s.handle(CompanionInput::ProposeAction {
            action: ProposedAction {
                approval_id: "a1".into(),
                action_line: "click 100 200".into(),
                risk_level: RiskLevel::Low,
                origin: ActorOrigin::Model,
                fence: EnvelopeFence {
                    expected_frame_rev: 1,
                    max_staleness_ms: 500,
                },
                is_annotation_only: false,
                exclude_from_capture: true,
            },
            confirm_nonce: "n1".into(),
            now_ms: 1_050,
        });
        assert_eq!(
            redacted_err,
            Err(CompanionRejection::PrivacyRedactedContext)
        );

        // Fresh normal tick, then stale envelope expired check.
        s.handle(CompanionInput::DesktopTick {
            snapshot: snap(2, "com.apple.Notes", false),
            now_ms: 2_000,
        })
        .unwrap();
        let expired = s.handle(CompanionInput::ProposeAction {
            action: ProposedAction {
                approval_id: "a2".into(),
                action_line: "click 10 20".into(),
                risk_level: RiskLevel::Low,
                origin: ActorOrigin::Model,
                fence: EnvelopeFence {
                    expected_frame_rev: 2,
                    max_staleness_ms: 250,
                },
                is_annotation_only: false,
                exclude_from_capture: true,
            },
            confirm_nonce: "n2".into(),
            now_ms: 2_500,
        });
        assert_eq!(
            expired,
            Err(CompanionRejection::EnvelopeExpired {
                age_ms: 500,
                max_staleness_ms: 250
            })
        );

        // Physical pointer below deadband does nothing; above deadband pauses.
        assert!(
            s.handle(CompanionInput::PhysicalPointerActivity {
                pointer_delta_px: 5,
                now_ms: 2_600,
            })
            .unwrap()
            .is_empty()
        );
        assert_eq!(s.state(), &CompanionState::Listening);
        s.handle(CompanionInput::PhysicalPointerActivity {
            pointer_delta_px: 20,
            now_ms: 2_700,
        })
        .unwrap();
        assert!(matches!(s.state(), CompanionState::Paused { .. }));

        // Double-Esc triggers EmergencyStopped; neither Model nor Mobile can clear it.
        s.handle(CompanionInput::PhysicalEscPressed { now_ms: 2_800 })
            .unwrap();
        s.handle(CompanionInput::PhysicalEscPressed { now_ms: 2_900 })
            .unwrap();
        assert!(matches!(s.state(), CompanionState::EmergencyStopped { .. }));

        assert_eq!(
            s.handle(CompanionInput::Resume {
                proof: HumanConfirmProof {
                    approval_id: "resume".into(),
                    origin: ActorOrigin::Mcp,
                    method: ConfirmMethod::LocalPhysicalConfirm,
                    confirmed_at_ms: 3_000,
                },
            }),
            Err(CompanionRejection::AutomatedOriginForbidden(
                ActorOrigin::Mcp
            ))
        );
        assert_eq!(
            s.handle(CompanionInput::Resume {
                proof: HumanConfirmProof {
                    approval_id: "resume".into(),
                    origin: ActorOrigin::PairedMobile,
                    method: ConfirmMethod::LocalPhysicalConfirm,
                    confirmed_at_ms: 3_010,
                },
            }),
            Err(CompanionRejection::LocalPhysicalRequired)
        );

        // Local physical resume clears EmergencyStopped back to Listening.
        s.handle(CompanionInput::Resume {
            proof: HumanConfirmProof {
                approval_id: "resume".into(),
                origin: ActorOrigin::LocalPhysical,
                method: ConfirmMethod::LocalPhysicalConfirm,
                confirmed_at_ms: 3_020,
            },
        })
        .unwrap();
        assert_eq!(s.state(), &CompanionState::Listening);
    }

    #[test]
    fn guide_mode_allows_annotations_and_blocks_clicks() {
        let mut s = authed_session(
            ControlSafetyMode::Guide,
            vec![
                CapabilityScope::DesktopContext,
                CapabilityScope::SkydiveObserve,
                CapabilityScope::SkydiveAct,
            ],
        );
        s.handle(CompanionInput::DesktopTick {
            snapshot: snap(1, "com.apple.Safari", false),
            now_ms: 1_000,
        })
        .unwrap();

        let blocked = s.handle(CompanionInput::ProposeAction {
            action: ProposedAction {
                approval_id: "g1".into(),
                action_line: "click 100 100".into(),
                risk_level: RiskLevel::Low,
                origin: ActorOrigin::Model,
                fence: EnvelopeFence {
                    expected_frame_rev: 1,
                    max_staleness_ms: 500,
                },
                is_annotation_only: false,
                exclude_from_capture: true,
            },
            confirm_nonce: "gn1".into(),
            now_ms: 1_100,
        });
        assert_eq!(blocked, Err(CompanionRejection::GuideModeAnnotationOnly));

        let ok = s
            .handle(CompanionInput::ProposeAction {
                action: ProposedAction {
                    approval_id: "g2".into(),
                    action_line: "highlight 100 100 80 30".into(),
                    risk_level: RiskLevel::Low,
                    origin: ActorOrigin::Model,
                    fence: EnvelopeFence {
                        expected_frame_rev: 1,
                        max_staleness_ms: 500,
                    },
                    is_annotation_only: true,
                    exclude_from_capture: true,
                },
                confirm_nonce: "gn2".into(),
                now_ms: 1_100,
            })
            .unwrap();
        assert!(matches!(
            ok[0],
            CompanionEffect::ActuateDesktopAction {
                annotation_only: true,
                ..
            }
        ));
    }

    #[test]
    fn elevated_action_accepts_signed_mobile_biometric_confirm_and_rejects_bad_nonce_or_focus_shift()
     {
        let mut s = authed_session(
            ControlSafetyMode::Background,
            vec![CapabilityScope::DesktopContext, CapabilityScope::SkydiveAct],
        );
        s.handle(CompanionInput::DesktopTick {
            snapshot: snap(10, "com.apple.Terminal", false),
            now_ms: 10_000,
        })
        .unwrap();

        let eff = s
            .handle(CompanionInput::ProposeAction {
                action: ProposedAction {
                    approval_id: "elev-1".into(),
                    action_line: "type cargo check".into(),
                    risk_level: RiskLevel::Elevated,
                    origin: ActorOrigin::Model,
                    fence: EnvelopeFence {
                        expected_frame_rev: 10,
                        max_staleness_ms: 2_000,
                    },
                    is_annotation_only: false,
                    exclude_from_capture: true,
                },
                confirm_nonce: "nonce-ok".into(),
                now_ms: 10_100,
            })
            .unwrap();
        assert!(matches!(
            eff[0],
            CompanionEffect::EmitApprovalRequest {
                requires_local_physical: false,
                ..
            }
        ));

        // Wrong nonce is rejected.
        let bad_nonce = s.handle(CompanionInput::SubmitApprovalDecision {
            approval_id: "elev-1".into(),
            approved: true,
            proof: Some(HumanConfirmProof {
                approval_id: "elev-1".into(),
                origin: ActorOrigin::PairedMobile,
                method: ConfirmMethod::MobileBiometricSigned {
                    device_id: "ios-phone-1".into(),
                    confirm_nonce: "wrong-nonce".into(),
                    signature_hex: "0123456789abcdef0123456789abcdef".into(),
                },
                confirmed_at_ms: 10_200,
            }),
            now_ms: 10_200,
        });
        assert!(matches!(
            bad_nonce,
            Err(CompanionRejection::InvalidConfirmProof(_))
        ));

        // Matching device + nonce + signature succeeds while envelope is fresh.
        let ok = s
            .handle(CompanionInput::SubmitApprovalDecision {
                approval_id: "elev-1".into(),
                approved: true,
                proof: Some(HumanConfirmProof {
                    approval_id: "elev-1".into(),
                    origin: ActorOrigin::PairedMobile,
                    method: ConfirmMethod::MobileBiometricSigned {
                        device_id: "ios-phone-1".into(),
                        confirm_nonce: "nonce-ok".into(),
                        signature_hex: "0123456789abcdef0123456789abcdef".into(),
                    },
                    confirmed_at_ms: 10_300,
                }),
                now_ms: 10_300,
            })
            .unwrap();
        assert!(ok.iter().any(|e| matches!(
            e,
            CompanionEffect::ActuateDesktopAction { approval_id, .. } if approval_id == "elev-1"
        )));
        s.handle(CompanionInput::ActionExecutionFinished {
            approval_id: "elev-1".into(),
        })
        .unwrap();

        // Propose another elevated action, then change foreground app -> auto-invalidates pending approval.
        s.handle(CompanionInput::ProposeAction {
            action: ProposedAction {
                approval_id: "elev-2".into(),
                action_line: "click Run".into(),
                risk_level: RiskLevel::Elevated,
                origin: ActorOrigin::Model,
                fence: EnvelopeFence {
                    expected_frame_rev: 10,
                    max_staleness_ms: 2_000,
                },
                is_annotation_only: false,
                exclude_from_capture: true,
            },
            confirm_nonce: "nonce-2".into(),
            now_ms: 10_400,
        })
        .unwrap();

        let focus_shift = s
            .handle(CompanionInput::DesktopTick {
                snapshot: snap(11, "com.apple.Safari", false),
                now_ms: 10_500,
            })
            .unwrap();
        assert!(focus_shift.iter().any(|e| matches!(
            e,
            CompanionEffect::EmitApprovalResolved {
                approval_id,
                approved: false,
                ..
            } if approval_id == "elev-2"
        )));
        assert_eq!(s.state(), &CompanionState::Listening);
    }

    #[test]
    fn missing_scopes_dry_run_and_non_monotonic_frames_are_rejected() {
        let mut s = authed_session(ControlSafetyMode::DryRun, vec![CapabilityScope::Voice]);
        assert_eq!(
            s.handle(CompanionInput::DesktopTick {
                snapshot: snap(1, "com.apple.Terminal", false),
                now_ms: 100,
            }),
            Err(CompanionRejection::MissingScope(
                CapabilityScope::DesktopContext
            ))
        );
        assert_eq!(
            s.handle(CompanionInput::UtteranceReceived {
                client_message_id: "m-unauth".into(),
                text: "Run shell".into(),
                requires_prx_agent: true,
                reply_target: None,
                now_ms: 150,
            }),
            Err(CompanionRejection::MissingScope(CapabilityScope::PrxAgent))
        );

        let mut dry = authed_session(
            ControlSafetyMode::DryRun,
            vec![CapabilityScope::DesktopContext, CapabilityScope::SkydiveAct],
        );
        dry.handle(CompanionInput::DesktopTick {
            snapshot: snap(3, "com.apple.Notes", false),
            now_ms: 300,
        })
        .unwrap();
        assert_eq!(
            dry.handle(CompanionInput::DesktopTick {
                snapshot: snap(3, "com.apple.Notes", false),
                now_ms: 350,
            }),
            Err(CompanionRejection::NonMonotonicFrameRev {
                received: 3,
                latest: 3
            })
        );
        assert_eq!(
            dry.handle(CompanionInput::ProposeAction {
                action: ProposedAction {
                    approval_id: "dry-1".into(),
                    action_line: "click 1 1".into(),
                    risk_level: RiskLevel::Low,
                    origin: ActorOrigin::Model,
                    fence: EnvelopeFence {
                        expected_frame_rev: 3,
                        max_staleness_ms: 500,
                    },
                    is_annotation_only: false,
                    exclude_from_capture: true,
                },
                confirm_nonce: "dn1".into(),
                now_ms: 360,
            }),
            Err(CompanionRejection::DryRunBlocked)
        );

        // Enforce 1M baseline_context_tokens floor at handshake.
        let mut short_ctx = CompanionSession::new(CompanionPolicy::default());
        assert_eq!(
            short_ctx.handle(CompanionInput::BeginHandshake(CompanionAuthRequest {
                protocol_version: COMPANION_PROTOCOL_VERSION.into(),
                device_id: "ios-phone-2".into(),
                client_kind: ClientKind::Ios,
                transport: TransportChannel::WebRtc,
                session_token: "tok".into(),
                requested_scopes: vec![CapabilityScope::Voice],
                baseline_context_tokens: 32_768,
            })),
            Err(CompanionRejection::BaselineContextBelowMinimum {
                actual: 32_768,
                minimum: COMPANION_BASELINE_CONTEXT_TOKENS,
            })
        );

        // HUD annotations must keep exclude_from_capture=true.
        let mut guide = authed_session(
            ControlSafetyMode::Guide,
            vec![
                CapabilityScope::DesktopContext,
                CapabilityScope::SkydiveObserve,
            ],
        );
        guide
            .handle(CompanionInput::DesktopTick {
                snapshot: snap(1, "com.apple.Safari", false),
                now_ms: 100,
            })
            .unwrap();
        assert_eq!(
            guide.handle(CompanionInput::ProposeAction {
                action: ProposedAction {
                    approval_id: "hud-bad".into(),
                    action_line: "highlight 0 0 10 10".into(),
                    risk_level: RiskLevel::Low,
                    origin: ActorOrigin::Model,
                    fence: EnvelopeFence {
                        expected_frame_rev: 1,
                        max_staleness_ms: 500,
                    },
                    is_annotation_only: true,
                    exclude_from_capture: false,
                },
                confirm_nonce: "hn1".into(),
                now_ms: 120,
            }),
            Err(CompanionRejection::OverlayCaptureExclusionRequired)
        );
    }
}
