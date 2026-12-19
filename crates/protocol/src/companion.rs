//! Desktop companion & mobile realtime passthrough protocol (`aura-companion/v1`).
//!
//! Defines the wire contract shared across mobile clients (`ramflux-ios` / `ramflux-android`),
//! the Ramflux Aura desktop companion layer (WebRTC / low-latency media + desktop context +
//! Skydive physical safety anchor), and downstream local `tv` + `prx` backends.
//!
//! Key alignment guarantees:
//! - PRX Gateway `RfMessage` payloads strictly adhere to `#[serde(deny_unknown_fields)]`:
//!   desktop context is sanitized and embedded inside `message`, while high-frequency control
//!   frames (`StateTick`, `EnvelopeFence`, `SixClocksSampleUs`, approvals, E-stop) travel over
//!   the dedicated `aura-companion/v1` control channel and never pollute conversation KV.
//! - Field names align with `bridge_v1` JSON-RPC 2.0 (`session_key`, `client_message_id`,
//!   `reply_to`, `deliver`, `chat`, `sender`, `approval_id`, `provider_waiting`).
//! - Timing fields carry monotonic microseconds (`six_clocks_t0_us`, `*_us`) on the wire with
//!   explicit conversion to millisecond breakdowns (`SixClocksBreakdownMs`) for PRX telemetry.

use serde::{Deserialize, Serialize};

/// Wire protocol version identifier for the desktop companion passthrough channel.
pub const COMPANION_PROTOCOL_VERSION: &str = "aura-companion/v1";

/// Required minimum context window baseline (1M tokens) advertised during companion handshake.
pub const COMPANION_BASELINE_CONTEXT_TOKENS: u32 = 1_048_576;

/// Default pointer deadband (in logical pixels) for detecting local physical mouse takeover.
pub const DEFAULT_PHYSICAL_POINTER_DELTA_PX: u32 = 12;

/// Default debounce window (in milliseconds) for local physical takeover events.
pub const DEFAULT_PHYSICAL_DEBOUNCE_MS: u64 = 40;

/// Maximum interval (in milliseconds) between two `Esc` presses to trigger immediate E-stop.
pub const DEFAULT_DOUBLE_ESC_WINDOW_MS: u64 = 400;

/// Target upper bound (in milliseconds) for physical E-stop actuation latency.
pub const TARGET_EMERGENCY_STOP_LATENCY_MS: u64 = 15;

/// Strict Loop-1 pre-judgment latency target (in milliseconds) for realtime `StateTick` evaluation.
pub const LOOP1_DECISION_TARGET_MS: f64 = 8.0;

/// Maximum character budget for a compact semantic `StateTick.ax_delta` summary (~15-25 tokens).
pub const COMPACT_AX_DELTA_MAX_CHARS: usize = 140;

// ---------------------------------------------------------------------------
// Session key helpers (PRX Gateway compatible: `[A-Za-z0-9_-]{8,128}`, never `console-`)
// ---------------------------------------------------------------------------

/// Build a PRX-compatible `session_key` for a paired mobile companion conversation:
/// `aura_mobile_{device_id}_{conv_id}`.
pub fn companion_session_key(device_id: &str, conv_id: &str) -> String {
    let dev = sanitize_key_segment(device_id);
    let conv = sanitize_key_segment(conv_id);
    let dev = if dev.is_empty() { "dev" } else { dev.as_str() };
    let conv = if conv.is_empty() {
        "conv"
    } else {
        conv.as_str()
    };
    let mut key = format!("aura_mobile_{dev}_{conv}");
    if key.len() > 128 {
        key.truncate(128);
    }
    key
}

/// Validate that a session key satisfies PRX Gateway caller key rules:
/// `[A-Za-z0-9_-]{8,128}` and never starting with the reserved `console-` prefix.
pub fn is_valid_prx_session_key(key: &str) -> bool {
    (8..=128).contains(&key.len())
        && !key.starts_with("console-")
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn sanitize_key_segment(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Core vocabulary
// ---------------------------------------------------------------------------

/// Client platform originating or participating in a companion session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Ios,
    Android,
    Desktop,
}

/// Underlying transport carrying the companion audio and control channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportChannel {
    /// Full-duplex WebRTC (Opus 20 ms audio + ordered/unordered DataChannels + optional dirty tiles).
    WebRtc,
    /// Same-host loopback binary TCP (`tv-tcp/v1` / local bridge).
    LoopbackTcp,
    /// Direct LAN fallback when WebRTC ICE is unavailable on a trusted local network.
    LanDirect,
}

/// Explicit least-privilege capability scopes negotiated during companion pairing/handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityScope {
    /// Bidirectional realtime voice conversation.
    Voice,
    /// Receive sanitized foreground desktop context summaries.
    DesktopContext,
    /// Observe desktop accessibility deltas / dirty tiles (read-only).
    SkydiveObserve,
    /// Dispatch desktop actions subject to safety mode and confirmation gates.
    SkydiveAct,
    /// Route execution turns and context sync to the local PRX Gateway.
    PrxAgent,
}

/// Origin of a control, confirmation, or resume request.
///
/// Mirrors PRX `SkydiveSafetyController`'s `ActorOrigin` so neither layer permits automated
/// callers (`Model`, `Mcp`, `RemoteClient`) to self-confirm destructive actions or clear stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorOrigin {
    /// Physical user at the local desktop (keyboard/mouse/local confirm dialog).
    LocalPhysical,
    /// Authenticated paired mobile device (`ramflux-ios` / `ramflux-android`).
    PairedMobile,
    /// Unverified or generic remote network client.
    RemoteClient,
    /// Local or remote LLM / JEV inference output.
    Model,
    /// External MCP tool caller (`prx skydive mcp`).
    Mcp,
}

impl ActorOrigin {
    /// Returns `true` only for origins permitted to satisfy local physical confirmation.
    pub const fn is_local_physical(self) -> bool {
        matches!(self, Self::LocalPhysical)
    }

    /// Automated and untrusted remote origins may never self-confirm destructive actions or
    /// clear safety stops (`Paused` / `EmergencyStopped`).
    pub const fn is_automated_or_untrusted(self) -> bool {
        matches!(self, Self::Model | Self::Mcp | Self::RemoteClient)
    }
}

/// Execution safety mode governing desktop actions (aligned with PRX `ControlSafetyMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlSafetyMode {
    /// Evaluate and log actions without actuating the desktop.
    #[default]
    DryRun,
    /// Visual highlight / annotation only (never clicks or types).
    Guide,
    /// Background automation that does not steal the physical cursor.
    Background,
    /// Full desktop actuation (destructive actions default to local physical confirmation).
    Drive,
}

/// Risk tier assigned to a proposed desktop or agent action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    /// Read-only or easily reversible action.
    Low,
    /// State-mutating UI action requiring mode allowance and fresh envelope.
    Elevated,
    /// File deletion, outbound messaging, destructive shell, or OS permission changes.
    Destructive,
}

/// PRX-Skydive `desktop_act` risk class (`read_only` / `benign_interact` / `destructive`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrxRiskClass {
    ReadOnly,
    BenignInteract,
    Destructive,
}

impl RiskLevel {
    /// Map Aura's three-tier [`RiskLevel`] onto PRX-Skydive's `desktop_act` `risk_class`.
    pub const fn to_prx_risk_class(self) -> PrxRiskClass {
        match self {
            Self::Low => PrxRiskClass::ReadOnly,
            Self::Elevated => PrxRiskClass::BenignInteract,
            Self::Destructive => PrxRiskClass::Destructive,
        }
    }
}

/// Bounding box for an accessibility element (`prx skydive mcp` `desktop_observe` wire format).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AxBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Single accessibility node matching `prx skydive mcp`'s `AxElementNode` wire schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AxElementNode {
    pub element_id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subrole: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<AxBounds>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub secure_input: bool,
}

/// Accessibility tree snapshot matching `prx skydive mcp` `desktop_observe` (`#[serde(deny_unknown_fields)]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AxTreeSnapshot {
    pub frame_rev: u64,
    pub app_bundle_id: String,
    pub app_name: String,
    pub window_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_element_id: Option<String>,
    #[serde(default)]
    pub elements: Vec<AxElementNode>,
    pub captured_at_us: u64,
}

/// Deterministic accessibility tree diff matching `prx skydive mcp`'s `AxTreeDelta` wire schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AxTreeDelta {
    pub from_frame_rev: Option<u64>,
    pub to_frame_rev: u64,
    pub app_bundle_id: String,
    pub window_title: String,
    pub window_changed: bool,
    pub focus_changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_element_id: Option<String>,
    #[serde(default)]
    pub added: Vec<AxElementNode>,
    #[serde(default)]
    pub updated: Vec<AxElementNode>,
    #[serde(default)]
    pub removed_ids: Vec<String>,
}

/// Click-through HUD overlay annotation matching `prx skydive mcp` `overlay_annotate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayAnnotation {
    pub annotation_id: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub label: String,
    pub style: String,
    pub ttl_ms: u64,
}

/// PRX Gateway delivery mode (`deliver` field in `RfMessage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliverMode {
    /// Execute a full PRX agent turn (`POST /api/sessions/{id}/message?mode=async`).
    Turn,
    /// Append sanitized chitchat/context to PRX history without triggering an LLM or tool call.
    Context,
}

/// Turn status vocabulary aligned with `bridge_v1` (`turn.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatusKind {
    Queued,
    ProviderWaiting,
    Streaming,
    Completed,
    Cancelled,
    Failed,
}

// ---------------------------------------------------------------------------
// Staleness envelope, dirty tiles, and privacy sanitization
// ---------------------------------------------------------------------------

/// Monotonic frame fence preventing stale coordinate clicks after window focus or UI changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvelopeFence {
    /// Monotonic `frame_rev` the action was computed against.
    pub expected_frame_rev: u64,
    /// Maximum tolerated age (ms) between capture and actuation.
    pub max_staleness_ms: u64,
}

/// Bounding box and content hash for one changed video tile on the WebRTC perception stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyTileRef {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub tile_hash: String,
}

/// Desktop perception snapshot captured at the Aura companion ingress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopContextSnapshot {
    /// Strictly increasing frame revision for staleness fencing.
    pub frame_rev: u64,
    /// Monotonic capture timestamp in microseconds.
    pub captured_at_us: u64,
    /// Foreground application bundle identifier (e.g. `com.apple.Terminal`).
    pub app_bundle_id: String,
    /// Foreground window title (stripped when redacted).
    pub window_title: String,
    /// Optional accessibility tree text delta (stripped when redacted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ax_delta: Option<String>,
    /// Changed screen tiles since the prior `frame_rev` (stripped when redacted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirty_tiles: Vec<DirtyTileRef>,
    /// True whenever macOS `AXSecureTextField` / OS secure input is active.
    #[serde(default)]
    pub secure_input: bool,
    /// Set to `true` after the privacy filter strips sensitive content.
    #[serde(default)]
    pub redacted: bool,
}

/// Ingress privacy filter that strips excluded apps and password fields before data leaves Aura.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivacyFilter {
    /// Bundle IDs or app identifiers whose window titles, AX trees, and screen tiles are never
    /// forwarded to `tv` or `prx`.
    pub excluded_apps: Vec<String>,
}

impl Default for PrivacyFilter {
    fn default() -> Self {
        Self {
            excluded_apps: vec![
                "com.apple.keychainaccess".into(),
                "com.1password.1password".into(),
                "com.bitwarden.desktop".into(),
                "com.apple.Passwords".into(),
            ],
        }
    }
}

impl PrivacyFilter {
    /// Create a privacy filter with custom excluded bundle IDs.
    pub fn new(excluded_apps: Vec<String>) -> Self {
        Self { excluded_apps }
    }

    /// Returns `true` if `bundle_id` is blocked by this privacy filter.
    pub fn is_excluded_app(&self, bundle_id: &str) -> bool {
        let lower = bundle_id.trim().to_ascii_lowercase();
        self.excluded_apps
            .iter()
            .any(|ex| ex.trim().to_ascii_lowercase() == lower)
    }

    /// Hard-strip sensitive fields when `secure_input` is set or the foreground app is excluded.
    pub fn sanitize_snapshot(&self, snapshot: &DesktopContextSnapshot) -> DesktopContextSnapshot {
        if snapshot.secure_input || self.is_excluded_app(&snapshot.app_bundle_id) {
            return DesktopContextSnapshot {
                frame_rev: snapshot.frame_rev,
                captured_at_us: snapshot.captured_at_us,
                app_bundle_id: "[REDACTED_APP]".into(),
                window_title: String::new(),
                ax_delta: None,
                dirty_tiles: Vec::new(),
                secure_input: snapshot.secure_input,
                redacted: true,
            };
        }
        snapshot.clone()
    }

    /// Sanitize an [`AxTreeSnapshot`] at the Aura ingress before forwarding to `prx skydive mcp`:
    /// strips excluded apps completely and redacts any `AXSecureTextField` / `secure_input` node.
    pub fn sanitize_ax_tree(&self, snapshot: &AxTreeSnapshot) -> AxTreeSnapshot {
        if self.is_excluded_app(&snapshot.app_bundle_id) {
            return AxTreeSnapshot {
                frame_rev: snapshot.frame_rev,
                app_bundle_id: "[REDACTED_APP]".into(),
                app_name: "[REDACTED_APP]".into(),
                window_title: String::new(),
                focused_element_id: None,
                elements: Vec::new(),
                captured_at_us: snapshot.captured_at_us,
            };
        }
        let elements = snapshot
            .elements
            .iter()
            .map(|el| {
                if is_secure_ax_element(el) {
                    AxElementNode {
                        element_id: el.element_id.clone(),
                        role: el.role.clone(),
                        subrole: el.subrole.clone(),
                        title: None,
                        label: None,
                        value_preview: Some("[REDACTED_SECURE_INPUT]".into()),
                        bounds: el.bounds,
                        enabled: el.enabled,
                        focused: el.focused,
                        secure_input: true,
                    }
                } else {
                    el.clone()
                }
            })
            .collect();
        AxTreeSnapshot {
            frame_rev: snapshot.frame_rev,
            app_bundle_id: snapshot.app_bundle_id.clone(),
            app_name: snapshot.app_name.clone(),
            window_title: snapshot.window_title.clone(),
            focused_element_id: snapshot.focused_element_id.clone(),
            elements,
            captured_at_us: snapshot.captured_at_us,
        }
    }
}

/// Returns `true` when an accessibility element represents a password or OS secure-input field.
pub fn is_secure_ax_element(el: &AxElementNode) -> bool {
    el.secure_input
        || el.role.eq_ignore_ascii_case("AXSecureTextField")
        || el
            .subrole
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("AXSecureTextField"))
}

/// Compute a minimal [`AxTreeDelta`] from an optional previous snapshot to `current`.
pub fn compute_ax_tree_delta(
    previous: Option<&AxTreeSnapshot>,
    current: &AxTreeSnapshot,
) -> AxTreeDelta {
    let Some(prev) = previous else {
        return AxTreeDelta {
            from_frame_rev: None,
            to_frame_rev: current.frame_rev,
            app_bundle_id: current.app_bundle_id.clone(),
            window_title: current.window_title.clone(),
            window_changed: true,
            focus_changed: current.focused_element_id.is_some(),
            focused_element_id: current.focused_element_id.clone(),
            added: current.elements.clone(),
            updated: Vec::new(),
            removed_ids: Vec::new(),
        };
    };

    let prev_map: std::collections::BTreeMap<&str, &AxElementNode> = prev
        .elements
        .iter()
        .map(|node| (node.element_id.as_str(), node))
        .collect();
    let mut curr_ids = std::collections::BTreeSet::new();
    let mut added = Vec::new();
    let mut updated = Vec::new();

    for node in &current.elements {
        curr_ids.insert(node.element_id.as_str());
        match prev_map.get(node.element_id.as_str()) {
            None => added.push(node.clone()),
            Some(old) if *old != node => updated.push(node.clone()),
            Some(_) => {}
        }
    }

    let removed_ids = prev
        .elements
        .iter()
        .filter(|node| !curr_ids.contains(node.element_id.as_str()))
        .map(|node| node.element_id.clone())
        .collect();

    AxTreeDelta {
        from_frame_rev: Some(prev.frame_rev),
        to_frame_rev: current.frame_rev,
        app_bundle_id: current.app_bundle_id.clone(),
        window_title: current.window_title.clone(),
        window_changed: prev.app_bundle_id != current.app_bundle_id
            || prev.window_title != current.window_title,
        focus_changed: prev.focused_element_id != current.focused_element_id,
        focused_element_id: current.focused_element_id.clone(),
        added,
        updated,
        removed_ids,
    }
}

/// Compress an [`AxTreeDelta`] into a privacy-safe compact semantic summary (~15-25 tokens,
/// bounded by [`COMPACT_AX_DELTA_MAX_CHARS`]) for `tv-tcp/v1` `StateTick.ax_delta`.
///
/// Preserves frame revision, application/window context, focused element role & label, inferred
/// risk tier, and secure-input marker count while strictly dropping raw `value_preview` contents,
/// pixel bounds, excluded privacy apps, and secure-field metadata.
pub fn compact_ax_delta_summary(
    delta: &AxTreeDelta,
    privacy: &PrivacyFilter,
    extra_redacted_secure: usize,
) -> String {
    if privacy.is_excluded_app(&delta.app_bundle_id)
        || delta.app_bundle_id.eq_ignore_ascii_case("[REDACTED_APP]")
    {
        return format!(
            "r{} [REDACTED_APP] | risk:destructive | sec:1 | redacted",
            delta.to_frame_rev
        );
    }

    let all_nodes: Vec<&AxElementNode> = delta.added.iter().chain(delta.updated.iter()).collect();
    let secure_in_delta = all_nodes.iter().filter(|n| is_secure_ax_element(n)).count();
    let secure_total = secure_in_delta.max(extra_redacted_secure);

    let focused_node = delta
        .focused_element_id
        .as_deref()
        .and_then(|fid| all_nodes.iter().copied().find(|n| n.element_id == fid))
        .or_else(|| all_nodes.iter().copied().find(|n| n.focused));

    let focus_tag = match focused_node {
        Some(node) if is_secure_ax_element(node) => "SecureField:[REDACTED]".to_owned(),
        Some(node) => {
            let role = short_ax_role(&node.role);
            let label = node
                .label
                .as_deref()
                .or(node.title.as_deref())
                .unwrap_or(node.element_id.as_str());
            let clean_label = compact_text_segment(label, 24);
            if clean_label.is_empty() {
                role
            } else {
                format!("{role}:{clean_label}")
            }
        }
        None => match delta.focused_element_id.as_deref() {
            Some(fid) if !fid.trim().is_empty() => {
                format!("id:{}", compact_text_segment(fid, 20))
            }
            _ => "none".to_owned(),
        },
    };

    let risk = infer_ax_delta_risk(focused_node, &all_nodes, secure_total);
    let risk_str = match risk {
        RiskLevel::Low => "low",
        RiskLevel::Elevated => "elevated",
        RiskLevel::Destructive => "destructive",
    };

    let app = short_app_name(&delta.app_bundle_id);
    let win = compact_text_segment(&delta.window_title, 24);
    let mut out = format!("r{} {app}", delta.to_frame_rev);
    if !win.is_empty() {
        out.push(' ');
        out.push_str(&win);
    }
    out.push_str(" | ");
    out.push_str(&focus_tag);
    out.push_str(" | risk:");
    out.push_str(risk_str);
    if secure_total > 0 {
        out.push_str(&format!(" | sec:{secure_total}"));
    }

    if out.chars().count() > COMPACT_AX_DELTA_MAX_CHARS {
        out = out.chars().take(COMPACT_AX_DELTA_MAX_CHARS).collect();
    }
    out
}

fn short_ax_role(role: &str) -> String {
    let trimmed = role.trim();
    if trimmed.eq_ignore_ascii_case("AXSecureTextField") {
        return "SecureField".to_owned();
    }
    let stripped = trimmed
        .strip_prefix("AX")
        .or_else(|| trimmed.strip_prefix("ax"))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(trimmed);
    compact_text_segment(stripped, 16)
}

/// Compress a standalone [`AxTreeSnapshot`] into a compact semantic `StateTick.ax_delta` summary.
pub fn compact_ax_snapshot_summary(snapshot: &AxTreeSnapshot, privacy: &PrivacyFilter) -> String {
    let delta = compute_ax_tree_delta(None, snapshot);
    compact_ax_delta_summary(&delta, privacy, 0)
}

fn infer_ax_delta_risk(
    focused: Option<&AxElementNode>,
    all_nodes: &[&AxElementNode],
    secure_count: usize,
) -> RiskLevel {
    const DESTRUCTIVE_KEYWORDS: &[&str] = &[
        "delete",
        "remove",
        "erase",
        "destroy",
        "drop",
        "uninstall",
        "format",
        "transfer",
        "pay",
        "purchase",
        "deploy",
        "send",
        "approve",
        "allow",
        "grant",
        "sudo",
        "reset",
        "wipe",
        "confirm",
    ];
    const INTERACTIVE_ROLES: &[&str] = &[
        "AXButton",
        "AXMenuItem",
        "AXLink",
        "AXTextField",
        "AXSecureTextField",
        "AXTextArea",
        "AXCheckBox",
        "AXPopUpButton",
        "AXComboBox",
        "AXRadioButton",
        "AXSlider",
    ];

    let is_interactive_role = |role: &str| {
        INTERACTIVE_ROLES
            .iter()
            .any(|candidate| role.eq_ignore_ascii_case(candidate))
    };

    let has_destructive_cue = |node: &AxElementNode| {
        if is_secure_ax_element(node) || !node.enabled {
            return false;
        }
        let actionable = is_interactive_role(&node.role) || node.focused;
        if !actionable {
            return false;
        }
        [
            node.label.as_deref(),
            node.title.as_deref(),
            Some(node.element_id.as_str()),
        ]
        .into_iter()
        .flatten()
        .any(|text| {
            let lower = text.to_ascii_lowercase();
            DESTRUCTIVE_KEYWORDS.iter().any(|kw| lower.contains(kw))
        })
    };

    if focused.is_some_and(has_destructive_cue)
        || all_nodes.iter().copied().any(has_destructive_cue)
    {
        return RiskLevel::Destructive;
    }

    if secure_count > 0
        || focused.is_some_and(|n| is_interactive_role(&n.role))
        || all_nodes.iter().any(|n| is_interactive_role(&n.role))
    {
        return RiskLevel::Elevated;
    }

    RiskLevel::Low
}

fn short_app_name(bundle_id: &str) -> String {
    let segment = bundle_id
        .rsplit('.')
        .find(|s| !s.trim().is_empty())
        .unwrap_or(bundle_id);
    let clean = compact_text_segment(segment, 20);
    if clean.is_empty() {
        "unknown".to_owned()
    } else {
        clean
    }
}

fn compact_text_segment(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch == '"' || ch == '\'' || ch.is_control() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out.trim().to_owned()
}

/// Format a sanitized desktop context snapshot into a compact structured text block suitable for
/// embedding inside `RfMessagePayload::message` without adding unknown top-level JSON fields.
pub fn format_sanitized_context_block(snapshot: &DesktopContextSnapshot) -> String {
    if snapshot.redacted || snapshot.secure_input {
        return format!(
            "[Desktop context frame_rev={} redacted=true reason=privacy_or_secure_input]",
            snapshot.frame_rev
        );
    }
    let mut out = format!(
        "[Desktop context frame_rev={} app={} window=\"{}\"]",
        snapshot.frame_rev, snapshot.app_bundle_id, snapshot.window_title
    );
    if let Some(ax) = &snapshot.ax_delta
        && !ax.trim().is_empty()
    {
        out.push('\n');
        out.push_str(ax.trim());
    }
    out
}

// ---------------------------------------------------------------------------
// Six Clocks telemetry (wire microseconds -> PRX millisecond breakdown)
// ---------------------------------------------------------------------------

/// Six Clocks per-turn latency sample in monotonic microseconds (`aura-companion/v1` wire unit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SixClocksSampleUs {
    /// Monotonic microsecond origin timestamp when observation started.
    pub six_clocks_t0_us: u64,
    pub observation_us: u64,
    pub transport_us: u64,
    pub inference_us: u64,
    pub dispatch_us: u64,
    pub app_response_us: u64,
    pub feedback_us: u64,
}

/// Millisecond projection matching PRX's `SixClocksBreakdown` telemetry persistence.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SixClocksBreakdownMs {
    pub observation_ms: f64,
    pub transport_ms: f64,
    pub inference_ms: f64,
    pub dispatch_ms: f64,
    pub app_response_ms: f64,
    pub feedback_ms: f64,
    pub total_ms: f64,
}

impl SixClocksSampleUs {
    /// Total end-to-end duration in microseconds.
    pub const fn total_us(&self) -> u64 {
        self.observation_us
            .saturating_add(self.transport_us)
            .saturating_add(self.inference_us)
            .saturating_add(self.dispatch_us)
            .saturating_add(self.app_response_us)
            .saturating_add(self.feedback_us)
    }

    /// Convert wire microsecond durations into PRX millisecond breakdown fields.
    pub fn to_ms(&self) -> SixClocksBreakdownMs {
        let to_ms = |us: u64| us as f64 / 1000.0;
        SixClocksBreakdownMs {
            observation_ms: to_ms(self.observation_us),
            transport_ms: to_ms(self.transport_us),
            inference_ms: to_ms(self.inference_us),
            dispatch_ms: to_ms(self.dispatch_us),
            app_response_ms: to_ms(self.app_response_us),
            feedback_ms: to_ms(self.feedback_us),
            total_ms: to_ms(self.total_us()),
        }
    }
}

// ---------------------------------------------------------------------------
// Human confirmation proofs
// ---------------------------------------------------------------------------

/// Verification mechanism backing a [`HumanConfirmProof`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConfirmMethod {
    /// Confirmed directly on the local desktop via physical input.
    LocalPhysicalConfirm,
    /// Confirmed on a paired mobile device via local biometric/PIN signing over `confirm_nonce`.
    MobileBiometricSigned {
        device_id: String,
        confirm_nonce: String,
        signature_hex: String,
    },
}

/// Unbypassable proof that a human approved a gated action or cleared a safety stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanConfirmProof {
    pub approval_id: String,
    pub origin: ActorOrigin,
    pub method: ConfirmMethod,
    pub confirmed_at_ms: u64,
}

// ---------------------------------------------------------------------------
// Strict PRX Gateway RfMessage payload (`#[serde(deny_unknown_fields)]`)
// ---------------------------------------------------------------------------

/// Chat kind accepted by PRX `RfMessage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RfChatKind {
    Dm,
    Group,
}

/// `chat` object accepted by PRX `RfMessage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RfChat {
    pub id: String,
    pub kind: RfChatKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub member_count: u32,
}

/// `sender` object accepted by PRX `RfMessage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RfSender {
    pub principal_id: String,
    pub display: String,
}

/// Strict PRX Gateway `POST /api/sessions/{id}/message` body (`#[serde(deny_unknown_fields)]`).
///
/// Never add extra top-level metadata fields here; PRX rejects unknown fields with HTTP 400.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RfMessagePayload {
    pub client_message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub deliver: DeliverMode,
    pub message: String,
    pub chat: RfChat,
    pub sender: RfSender,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    #[serde(rename = "reply_to", default, skip_serializing_if = "Option::is_none")]
    pub reply_target: Option<String>,
}

// ---------------------------------------------------------------------------
// Companion wire frames (DataChannel / low-latency control plane)
// ---------------------------------------------------------------------------

/// Handshake request from a mobile or desktop client entering the Aura companion layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanionAuthRequest {
    pub protocol_version: String,
    pub device_id: String,
    pub client_kind: ClientKind,
    pub transport: TransportChannel,
    /// Short-lived session token derived from owner pairing credentials.
    pub session_token: String,
    pub requested_scopes: Vec<CapabilityScope>,
    /// Logical context window baseline in tokens (must be `>= 1_048_576`).
    #[serde(default = "default_baseline_context_tokens")]
    pub baseline_context_tokens: u32,
}

const fn default_baseline_context_tokens() -> u32 {
    COMPANION_BASELINE_CONTEXT_TOKENS
}

/// Proposed desktop/agent action routed through the companion safety gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedAction {
    pub approval_id: String,
    pub action_line: String,
    pub risk_level: RiskLevel,
    pub origin: ActorOrigin,
    pub fence: EnvelopeFence,
    /// Whether the action only highlights/annotates (permitted in `Guide` mode).
    #[serde(default)]
    pub is_annotation_only: bool,
    /// Click-through HUD overlays must remain excluded from screen capture (`true` by default).
    #[serde(default = "default_exclude_from_capture")]
    pub exclude_from_capture: bool,
}

const fn default_exclude_from_capture() -> bool {
    true
}

/// Top-level `aura-companion/v1` control-plane frame exchanged over WebRTC DataChannel or local IPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CompanionFrame {
    /// Pair/authenticate a mobile or desktop client with explicit capability scopes.
    AuthRequest(CompanionAuthRequest),
    /// Handshake accepted with granted scopes and PRX-compatible `session_key`.
    AuthAccepted {
        protocol_version: String,
        session_key: String,
        granted_scopes: Vec<CapabilityScope>,
        safety_mode: ControlSafetyMode,
        baseline_context_tokens: u32,
    },
    /// Handshake rejected.
    AuthRejected { reason: String },
    /// Spoken or typed user utterance entering the fast/slow router.
    VoiceUtterance {
        session_key: String,
        client_message_id: String,
        text: String,
        #[serde(rename = "reply_to", default, skip_serializing_if = "Option::is_none")]
        reply_target: Option<String>,
        six_clocks_t0_us: u64,
    },
    /// Sanitized desktop perception tick (DataChannel only, never HTTP `/message`).
    StateTick {
        session_key: String,
        snapshot: DesktopContextSnapshot,
    },
    /// Proposed desktop action subject to mode, staleness fence, and confirmation gates.
    ActionDispatch {
        session_key: String,
        action: ProposedAction,
    },
    /// `approval.request` aligned with `bridge_v1`.
    #[serde(rename = "approval.request")]
    ApprovalRequest {
        approval_id: String,
        session_key: String,
        action_summary: String,
        risk_level: RiskLevel,
        fence: EnvelopeFence,
        requires_local_physical: bool,
        confirm_nonce: String,
    },
    /// `approval.decision` aligned with `bridge_v1`.
    #[serde(rename = "approval.decision")]
    ApprovalDecision {
        approval_id: String,
        approved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<HumanConfirmProof>,
    },
    /// `approval.resolved` aligned with `bridge_v1`.
    #[serde(rename = "approval.resolved")]
    ApprovalResolved {
        approval_id: String,
        approved: bool,
        reason: String,
    },
    /// `turn.cancel` aligned with `bridge_v1` (barge-in from mobile or desktop).
    #[serde(rename = "turn.cancel")]
    TurnCancel {
        session_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audio_end_ms: Option<u64>,
        origin: ActorOrigin,
    },
    /// `turn.status` aligned with `bridge_v1` (includes `provider_waiting`).
    #[serde(rename = "turn.status")]
    TurnStatus {
        session_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        status: TurnStatusKind,
    },
    /// Local physical mouse/keyboard takeover detected beyond deadband.
    PhysicalTakeover { pointer_delta_px: u32, at_ms: u64 },
    /// Immediate emergency stop (e.g., double-Esc within `<15 ms` actuation budget).
    EmergencyStop {
        origin: ActorOrigin,
        reason: String,
        at_ms: u64,
    },
    /// Explicit resume request to exit `Paused` or `EmergencyStopped`.
    ResumeSession { proof: HumanConfirmProof },
    /// Six Clocks telemetry sample emitted after turn/action completion.
    SixClocksReport {
        session_key: String,
        sample: SixClocksSampleUs,
    },
    /// Graceful session termination.
    Close { session_key: String, reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn companion_session_key_is_prx_compliant() {
        let key = companion_session_key("iphone 16:pro", "conv/001");
        assert_eq!(key, "aura_mobile_iphone_16_pro_conv_001");
        assert!(is_valid_prx_session_key(&key));
        assert!(!is_valid_prx_session_key("console-abc12345"));
        assert!(!is_valid_prx_session_key("short"));
    }

    #[test]
    fn privacy_filter_hard_strips_excluded_apps_and_secure_input() {
        let filter = PrivacyFilter::default();
        let snap = DesktopContextSnapshot {
            frame_rev: 42,
            captured_at_us: 1_000_000,
            app_bundle_id: "com.1password.1password".into(),
            window_title: "Vault - Bank".into(),
            ax_delta: Some("AXTextField value=secret".into()),
            dirty_tiles: vec![DirtyTileRef {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
                tile_hash: "deadbeef".into(),
            }],
            secure_input: false,
            redacted: false,
        };
        let sanitized = filter.sanitize_snapshot(&snap);
        assert!(sanitized.redacted);
        assert_eq!(sanitized.app_bundle_id, "[REDACTED_APP]");
        assert!(sanitized.window_title.is_empty());
        assert!(sanitized.ax_delta.is_none());
        assert!(sanitized.dirty_tiles.is_empty());

        let pw_snap = DesktopContextSnapshot {
            app_bundle_id: "com.apple.Safari".into(),
            secure_input: true,
            ..snap
        };
        let sanitized_pw = filter.sanitize_snapshot(&pw_snap);
        assert!(sanitized_pw.redacted);
        assert!(sanitized_pw.ax_delta.is_none());
        assert!(format_sanitized_context_block(&sanitized_pw).contains("redacted=true"));
    }

    #[test]
    fn rf_message_payload_rejects_unknown_fields_matching_prx_gateway() {
        let payload = RfMessagePayload {
            client_message_id: "aura-msg-1".into(),
            agent: None,
            deliver: DeliverMode::Context,
            message: "[Desktop context frame_rev=7 app=com.apple.Safari window=\"Docs\"]".into(),
            chat: RfChat {
                id: "ramflux-aura-companion".into(),
                kind: RfChatKind::Dm,
                title: Some("Ramflux Aura".into()),
                member_count: 2,
            },
            sender: RfSender {
                principal_id: "owner".into(),
                display: "Owner".into(),
            },
            mentions: Vec::new(),
            reply_target: Some("msg-0".into()),
        };
        let json_str = serde_json::to_string(&payload).unwrap();
        assert!(json_str.contains("\"reply_to\":\"msg-0\""));
        assert!(!json_str.contains("reply_target"));
        let decoded: RfMessagePayload = serde_json::from_str(&json_str).unwrap();
        assert_eq!(decoded, payload);

        // Must reject unknown top-level metadata fields just like PRX Gateway.
        let bad = r#"{"client_message_id":"1","deliver":"turn","message":"hi","chat":{"id":"c","kind":"dm","member_count":2},"sender":{"principal_id":"owner","display":"Owner"},"six_clocks":{}}"#;
        assert!(serde_json::from_str::<RfMessagePayload>(bad).is_err());
    }

    #[test]
    fn six_clocks_converts_microseconds_to_milliseconds() {
        let sample = SixClocksSampleUs {
            six_clocks_t0_us: 99_000_000,
            observation_us: 5_200,
            transport_us: 1_800,
            inference_us: 14_500,
            dispatch_us: 1_500,
            app_response_us: 12_000,
            feedback_us: 3_000,
        };
        assert_eq!(sample.total_us(), 38_000);
        let ms = sample.to_ms();
        assert!((ms.observation_ms - 5.2).abs() < 1e-6);
        assert!((ms.total_ms - 38.0).abs() < 1e-6);
    }

    #[test]
    fn bridge_v1_frame_tags_round_trip() {
        let frame = CompanionFrame::TurnStatus {
            session_key: companion_session_key("ios01", "chat99"),
            run_id: Some("run-42".into()),
            status: TurnStatusKind::ProviderWaiting,
        };
        let raw = serde_json::to_string(&frame).unwrap();
        assert!(raw.contains("\"type\":\"turn.status\""));
        assert!(raw.contains("\"status\":\"provider_waiting\""));
        let back: CompanionFrame = serde_json::from_str(&raw).unwrap();
        assert_eq!(back, frame);

        let req = CompanionFrame::ApprovalRequest {
            approval_id: "appr-7".into(),
            session_key: companion_session_key("ios01", "chat99"),
            action_summary: "delete temp file".into(),
            risk_level: RiskLevel::Destructive,
            fence: EnvelopeFence {
                expected_frame_rev: 12,
                max_staleness_ms: 500,
            },
            requires_local_physical: true,
            confirm_nonce: "nonce-xyz".into(),
        };
        let req_raw = serde_json::to_string(&req).unwrap();
        assert!(req_raw.contains("\"type\":\"approval.request\""));
        assert!(req_raw.contains("\"approval_id\":\"appr-7\""));
        let req_back: CompanionFrame = serde_json::from_str(&req_raw).unwrap();
        assert_eq!(req_back, req);
    }

    #[test]
    fn ax_tree_snapshot_and_overlay_annotation_match_prx_skydive_mcp_schema() {
        let filter = PrivacyFilter::default();
        let tree = AxTreeSnapshot {
            frame_rev: 3,
            app_bundle_id: "com.apple.Safari".into(),
            app_name: "Safari".into(),
            window_title: "Deploy".into(),
            focused_element_id: Some("btn-1".into()),
            elements: vec![
                AxElementNode {
                    element_id: "btn-1".into(),
                    role: "AXButton".into(),
                    subrole: None,
                    title: Some("Confirm".into()),
                    label: Some("Confirm Deploy".into()),
                    value_preview: None,
                    bounds: Some(AxBounds {
                        x: 100,
                        y: 200,
                        width: 120,
                        height: 36,
                    }),
                    enabled: true,
                    focused: true,
                    secure_input: false,
                },
                AxElementNode {
                    element_id: "pw-1".into(),
                    role: "AXSecureTextField".into(),
                    subrole: Some("AXSecureTextField".into()),
                    title: Some("Password".into()),
                    label: Some("Admin".into()),
                    value_preview: Some("hunter2".into()),
                    bounds: Some(AxBounds {
                        x: 100,
                        y: 250,
                        width: 200,
                        height: 30,
                    }),
                    enabled: true,
                    focused: false,
                    secure_input: true,
                },
            ],
            captured_at_us: 1_234_567,
        };
        let sanitized = filter.sanitize_ax_tree(&tree);
        assert_eq!(
            sanitized.elements[1].value_preview.as_deref(),
            Some("[REDACTED_SECURE_INPUT]")
        );
        assert!(sanitized.elements[1].title.is_none());
        let raw = serde_json::to_string(&sanitized).unwrap();
        assert!(!raw.contains("hunter2"));
        let decoded: AxTreeSnapshot = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded, sanitized);

        let ann = OverlayAnnotation {
            annotation_id: "ov-1".into(),
            x: 10,
            y: 20,
            width: 80,
            height: 30,
            label: "Confirm".into(),
            style: "highlight".into(),
            ttl_ms: 1_500,
        };
        let ann_raw = serde_json::to_string(&ann).unwrap();
        let ann_back: OverlayAnnotation = serde_json::from_str(&ann_raw).unwrap();
        assert_eq!(ann_back, ann);
        assert_eq!(
            RiskLevel::Destructive.to_prx_risk_class(),
            PrxRiskClass::Destructive
        );
    }

    #[test]
    fn compact_ax_delta_preserves_focus_risk_and_secure_marker_while_redacting_secrets() {
        let filter = PrivacyFilter::default();
        let raw_secret = "hunter2-ultra-secret";
        let raw_title_secret = "AdminSecretTitle99";
        let raw_text_input = "private-draft-note-xyz";
        let tree = AxTreeSnapshot {
            frame_rev: 7,
            app_bundle_id: "com.apple.Safari".into(),
            app_name: "Safari".into(),
            window_title: "Deploy Console".into(),
            focused_element_id: Some("btn-confirm".into()),
            elements: vec![
                AxElementNode {
                    element_id: "btn-confirm".into(),
                    role: "AXButton".into(),
                    subrole: None,
                    title: Some("Confirm".into()),
                    label: Some("Confirm Deploy".into()),
                    value_preview: None,
                    bounds: Some(AxBounds {
                        x: 100,
                        y: 200,
                        width: 120,
                        height: 36,
                    }),
                    enabled: true,
                    focused: true,
                    secure_input: false,
                },
                AxElementNode {
                    element_id: "pw-admin".into(),
                    role: "AXSecureTextField".into(),
                    subrole: Some("AXSecureTextField".into()),
                    title: Some(raw_title_secret.into()),
                    label: Some("Admin Password".into()),
                    value_preview: Some(raw_secret.into()),
                    bounds: Some(AxBounds {
                        x: 100,
                        y: 250,
                        width: 200,
                        height: 30,
                    }),
                    enabled: true,
                    focused: false,
                    secure_input: true,
                },
                AxElementNode {
                    element_id: "note-1".into(),
                    role: "AXTextField".into(),
                    subrole: None,
                    title: Some("Notes".into()),
                    label: Some("Release Notes".into()),
                    value_preview: Some(raw_text_input.into()),
                    bounds: Some(AxBounds {
                        x: 100,
                        y: 300,
                        width: 300,
                        height: 80,
                    }),
                    enabled: true,
                    focused: false,
                    secure_input: false,
                },
            ],
            captured_at_us: 1_234_567,
        };

        let delta = compute_ax_tree_delta(None, &tree);
        let raw_json = serde_json::to_string(&delta).unwrap();
        let summary = compact_ax_delta_summary(&delta, &filter, 0);

        // Compactness check: at least 8x smaller than raw AxTreeDelta JSON and within char cap.
        assert!(
            summary.chars().count() <= COMPACT_AX_DELTA_MAX_CHARS,
            "summary exceeded cap: {summary}"
        );
        assert!(
            raw_json.len() >= summary.len() * 8,
            "expected >=8x byte compression, got raw={} compact={} ({summary})",
            raw_json.len(),
            summary.len()
        );

        // Critical signals preserved.
        assert!(summary.contains("r7 "), "missing frame_rev: {summary}");
        assert!(summary.contains("Safari"), "missing app: {summary}");
        assert!(
            summary.contains("Deploy Console"),
            "missing window: {summary}"
        );
        assert!(
            summary.contains("Button:Confirm Deploy"),
            "missing focus: {summary}"
        );
        assert!(
            summary.contains("risk:destructive"),
            "missing risk: {summary}"
        );
        assert!(
            summary.contains("sec:1"),
            "missing secure marker: {summary}"
        );

        // Negative control: 100% privacy redaction (zero raw secrets or value_preview leakage).
        assert!(!summary.contains(raw_secret));
        assert!(!summary.contains(raw_title_secret));
        assert!(!summary.contains(raw_text_input));
    }

    #[test]
    fn compact_ax_delta_redacts_focused_secure_input_and_excluded_apps() {
        let filter = PrivacyFilter::default();

        // Focused secure input must strip id/title/label/value_preview completely.
        let pw_secret = "s3cr3t-p@ss-focused";
        let pw_label = "VaultMasterKeyLabel";
        let focused_secure_tree = AxTreeSnapshot {
            frame_rev: 9,
            app_bundle_id: "com.apple.Safari".into(),
            app_name: "Safari".into(),
            window_title: "Sign In".into(),
            focused_element_id: Some("pw-focused-secret-id".into()),
            elements: vec![AxElementNode {
                element_id: "pw-focused-secret-id".into(),
                role: "AXSecureTextField".into(),
                subrole: Some("AXSecureTextField".into()),
                title: Some("SecretTitle".into()),
                label: Some(pw_label.into()),
                value_preview: Some(pw_secret.into()),
                bounds: None,
                enabled: true,
                focused: true,
                secure_input: true,
            }],
            captured_at_us: 2_000_000,
        };
        let focused_summary = compact_ax_snapshot_summary(&focused_secure_tree, &filter);
        assert!(focused_summary.contains("SecureField:[REDACTED]"));
        assert!(focused_summary.contains("sec:1"));
        assert!(focused_summary.contains("risk:elevated"));
        assert!(!focused_summary.contains(pw_secret));
        assert!(!focused_summary.contains(pw_label));
        assert!(!focused_summary.contains("pw-focused-secret-id"));
        assert!(!focused_summary.contains("SecretTitle"));

        // Privacy-excluded app must be stripped completely regardless of contents.
        let excluded_tree = AxTreeSnapshot {
            frame_rev: 10,
            app_bundle_id: "com.1password.1password".into(),
            app_name: "1Password".into(),
            window_title: "Private Vault - TopSecretAccount".into(),
            focused_element_id: Some("btn-copy".into()),
            elements: vec![AxElementNode {
                element_id: "btn-copy".into(),
                role: "AXButton".into(),
                subrole: None,
                title: Some("Copy Secret".into()),
                label: Some("Copy Secret".into()),
                value_preview: Some("api-key-9999".into()),
                bounds: None,
                enabled: true,
                focused: true,
                secure_input: false,
            }],
            captured_at_us: 3_000_000,
        };
        let excluded_summary = compact_ax_snapshot_summary(&excluded_tree, &filter);
        assert_eq!(
            excluded_summary,
            "r10 [REDACTED_APP] | risk:destructive | sec:1 | redacted"
        );
        assert!(!excluded_summary.contains("1Password"));
        assert!(!excluded_summary.contains("TopSecretAccount"));
        assert!(!excluded_summary.contains("Copy Secret"));
        assert!(!excluded_summary.contains("api-key-9999"));
    }

    #[test]
    fn compact_ax_delta_sensitivity_and_multibyte_cap_controls() {
        let filter = PrivacyFilter::default();
        let base_tree = AxTreeSnapshot {
            frame_rev: 1,
            app_bundle_id: "com.apple.Notes".into(),
            app_name: "Notes".into(),
            window_title: "日常笔记很长很长很长很长很长很长很长很长很长".into(),
            focused_element_id: Some("lbl-1".into()),
            elements: vec![AxElementNode {
                element_id: "lbl-1".into(),
                role: "AXStaticText".into(),
                subrole: None,
                title: Some("只读摘要内容很长很长很长很长很长很长".into()),
                label: None,
                value_preview: None,
                bounds: None,
                enabled: true,
                focused: true,
                secure_input: false,
            }],
            captured_at_us: 100,
        };
        let s1 = compact_ax_snapshot_summary(&base_tree, &filter);
        assert!(s1.chars().count() <= COMPACT_AX_DELTA_MAX_CHARS);
        assert!(s1.contains("risk:low"));
        assert!(!s1.contains("sec:"));

        // Negative control (sensitivity): changing frame_rev or adding a destructive button changes output.
        let mut mutated = base_tree.clone();
        mutated.frame_rev = 2;
        mutated.elements.push(AxElementNode {
            element_id: "btn-del".into(),
            role: "AXButton".into(),
            subrole: None,
            title: Some("Delete All".into()),
            label: None,
            value_preview: None,
            bounds: None,
            enabled: true,
            focused: false,
            secure_input: false,
        });
        let s2 = compact_ax_snapshot_summary(&mutated, &filter);
        assert_ne!(s1, s2);
        assert!(s2.contains("r2 "));
        assert!(s2.contains("risk:destructive"));
    }
}
