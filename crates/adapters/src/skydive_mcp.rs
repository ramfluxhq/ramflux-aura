//! Stdio JSON-RPC 2.0 client for the local `prx skydive mcp` safety bridge.
//!
//! Connects Ramflux Aura's desktop companion layer to `openprx/prx` (`prx skydive mcp --mode ...`)
//! over stdout-clean newline-delimited JSON-RPC 2.0. Every MCP tool call is stamped by PRX as
//! `ActorOrigin::Mcp`, preserving defense-in-depth fail-closed safety gates on top of Aura's local
//! physical takeover and privacy redaction checks.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use rfa_protocol::companion::{
    AxTreeDelta, AxTreeSnapshot, COMPANION_BASELINE_CONTEXT_TOKENS, COMPANION_PROTOCOL_VERSION,
    ControlSafetyMode, OverlayAnnotation, PrivacyFilter, PrxRiskClass, compact_ax_delta_summary,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Errors produced by [`PrxSkydiveMcpClient`].
#[derive(Debug, thiserror::Error)]
pub enum SkydiveMcpError {
    #[error("failed to spawn prx skydive mcp: {0}")]
    Spawn(String),
    #[error("stdio I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid JSON-RPC response: {0}")]
    Decode(String),
    #[error("JSON-RPC protocol error {code}: {message}")]
    RpcError { code: i64, message: String },
    #[error("MCP tool rejected request: {0}")]
    ToolRejected(String),
    #[error("unexpected EOF from prx skydive mcp")]
    Eof,
}

/// Request payload for `prx skydive mcp` tool `desktop_act`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesktopActRequest {
    pub action_id: String,
    pub expected_frame_rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_staleness_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_class: Option<PrxRiskClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
}

/// Parsed response from `session_status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionStatusResponse {
    pub schema: String,
    #[serde(default)]
    pub baseline_context_tokens: Option<u64>,
    pub state: String,
    pub mode: String,
    pub current_frame_rev: u64,
    pub active_overlays: usize,
    pub pending_review_action_id: Option<String>,
    #[serde(default)]
    pub six_clocks_summary: Option<Value>,
}

/// Parsed response from `desktop_observe`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesktopObserveResponse {
    pub frame_rev: u64,
    pub redacted_secure_fields: usize,
    pub state: String,
    pub delta: Value,
}

impl DesktopObserveResponse {
    /// Strictly decode `self.delta` as a PRX [`AxTreeDelta`] and compress it into a privacy-safe
    /// compact semantic summary (~20-30 tokens) suitable for `tv-tcp/v1` `StateTick.ax_delta`.
    pub fn compact_ax_delta(&self, privacy: &PrivacyFilter) -> Result<String, SkydiveMcpError> {
        let parsed: AxTreeDelta = serde_json::from_value(self.delta.clone()).map_err(|e| {
            SkydiveMcpError::Decode(format!("invalid desktop_observe AxTreeDelta payload: {e}"))
        })?;
        Ok(compact_ax_delta_summary(
            &parsed,
            privacy,
            self.redacted_secure_fields,
        ))
    }
}

/// Parsed response from `overlay_annotate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayAnnotateResponse {
    pub active_overlays: usize,
    pub exclude_from_capture: bool,
    pub ok: bool,
}

/// Parsed response from `desktop_act`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesktopActResponse {
    pub outcome: String,
    pub state: String,
    #[serde(default)]
    pub action_id: Option<String>,
    #[serde(default)]
    pub requires_local_human: Option<bool>,
    #[serde(default)]
    pub receipt: Option<Value>,
    #[serde(default)]
    pub violation: Option<Value>,
}

/// Kill-switch receipt returned inside [`SessionStopResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStopReceipt {
    pub cancelled_pending_action_id: Option<String>,
    pub elapsed_us: u64,
    pub previous_state: String,
    pub triggered_by: String,
    pub within_budget: bool,
}

/// Parsed response from `session_stop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStopResponse {
    pub receipt: SessionStopReceipt,
    pub state: String,
    pub stopped: bool,
}

/// CLI `--mode` flag value for `prx skydive mcp`.
pub const fn cli_mode_arg(mode: ControlSafetyMode) -> &'static str {
    match mode {
        ControlSafetyMode::DryRun => "dry-run",
        ControlSafetyMode::Guide => "guide",
        ControlSafetyMode::Background => "background",
        ControlSafetyMode::Drive => "drive",
    }
}

/// Live stdio JSON-RPC 2.0 client connected to a child `prx skydive mcp` process (or any test
/// reader/writer pair implementing [`BufRead`] + [`Write`]).
pub struct PrxSkydiveMcpClient<R = BufReader<ChildStdout>, W = ChildStdin> {
    reader: R,
    writer: W,
    child: Option<Child>,
    next_id: u64,
}

impl PrxSkydiveMcpClient<BufReader<ChildStdout>, ChildStdin> {
    /// Spawn `prx skydive mcp --mode <mode>` and complete the MCP `initialize` handshake with the
    /// required 1M context baseline.
    pub fn spawn(
        prx_binary: impl AsRef<Path>,
        mode: ControlSafetyMode,
        telemetry_path: Option<&Path>,
    ) -> Result<Self, SkydiveMcpError> {
        Self::spawn_with_baseline(
            prx_binary,
            mode,
            telemetry_path,
            COMPANION_BASELINE_CONTEXT_TOKENS,
        )
    }

    /// Spawn `prx skydive mcp --mode <mode>` and run `initialize` with an explicit
    /// `baseline_context_tokens` value (for negative-control testing of the 1M baseline gate).
    pub fn spawn_with_baseline(
        prx_binary: impl AsRef<Path>,
        mode: ControlSafetyMode,
        telemetry_path: Option<&Path>,
        baseline_context_tokens: u32,
    ) -> Result<Self, SkydiveMcpError> {
        let mut cmd = Command::new(prx_binary.as_ref());
        cmd.args(["skydive", "mcp", "--mode", cli_mode_arg(mode)]);
        if let Some(path) = telemetry_path {
            cmd.arg("--telemetry-path").arg(path);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| SkydiveMcpError::Spawn(e.to_string()))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| SkydiveMcpError::Spawn("child stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SkydiveMcpError::Spawn("child stdout unavailable".into()))?;

        let mut client = Self {
            reader: BufReader::new(stdout),
            writer: stdin,
            child: Some(child),
            next_id: 0,
        };
        let _ = client.initialize_with_baseline(baseline_context_tokens)?;
        Ok(client)
    }
}

impl<R: BufRead, W: Write> PrxSkydiveMcpClient<R, W> {
    /// Construct a client around arbitrary stdio streams (used for unit tests).
    pub fn from_streams(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            child: None,
            next_id: 0,
        }
    }

    /// Perform the MCP `initialize` handshake advertising the 1M context baseline and return the
    /// `result` object.
    pub fn initialize(&mut self) -> Result<Value, SkydiveMcpError> {
        self.initialize_with_baseline(COMPANION_BASELINE_CONTEXT_TOKENS)
    }

    /// Perform the MCP `initialize` handshake with an explicit `baseline_context_tokens` value
    /// (useful for negative-control testing of the 1M minimum floor).
    pub fn initialize_with_baseline(
        &mut self,
        baseline_context_tokens: u32,
    ) -> Result<Value, SkydiveMcpError> {
        self.rpc_call(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "baseline_context_tokens": baseline_context_tokens,
                "capabilities": {
                    "experimental": {
                        COMPANION_PROTOCOL_VERSION: {
                            "baseline_context_tokens": baseline_context_tokens,
                        }
                    }
                },
                "clientInfo": {
                    "name": "ramflux-aura",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )
    }

    /// List tool names exposed by `prx skydive mcp`.
    pub fn list_tools(&mut self) -> Result<Vec<String>, SkydiveMcpError> {
        let res = self.rpc_call("tools/list", json!({}))?;
        let tools = res
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| SkydiveMcpError::Decode("tools/list missing `tools` array".into()))?;
        Ok(tools
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(ToOwned::to_owned))
            .collect())
    }

    /// Query `session_status`.
    pub fn session_status(&mut self) -> Result<SessionStatusResponse, SkydiveMcpError> {
        self.call_tool_typed("session_status", json!({}))
    }

    /// Forward an [`AxTreeSnapshot`] through `desktop_observe`.
    pub fn desktop_observe(
        &mut self,
        snapshot: &AxTreeSnapshot,
        audio_partial: Option<&str>,
        six_clocks_t0_us: Option<u64>,
    ) -> Result<DesktopObserveResponse, SkydiveMcpError> {
        let mut args = serde_json::Map::new();
        args.insert(
            "snapshot".into(),
            serde_json::to_value(snapshot).map_err(|e| SkydiveMcpError::Decode(e.to_string()))?,
        );
        if let Some(partial) = audio_partial {
            args.insert("audio_partial".into(), json!(partial));
        }
        if let Some(t0) = six_clocks_t0_us {
            args.insert("six_clocks_t0_us".into(), json!(t0));
        }
        self.call_tool_typed("desktop_observe", Value::Object(args))
    }

    /// Update click-through HUD annotations via `overlay_annotate`.
    pub fn overlay_annotate(
        &mut self,
        annotations: &[OverlayAnnotation],
        exclude_from_capture: bool,
    ) -> Result<OverlayAnnotateResponse, SkydiveMcpError> {
        let args = json!({
            "annotations": annotations,
            "exclude_from_capture": exclude_from_capture,
        });
        self.call_tool_typed("overlay_annotate", args)
    }

    /// Submit a fenced action through `desktop_act`.
    pub fn desktop_act(
        &mut self,
        req: &DesktopActRequest,
    ) -> Result<DesktopActResponse, SkydiveMcpError> {
        let args = serde_json::to_value(req).map_err(|e| SkydiveMcpError::Decode(e.to_string()))?;
        self.call_tool_typed("desktop_act", args)
    }

    /// Engage the `<15 ms` instant kill switch via `session_stop`.
    pub fn session_stop(&mut self) -> Result<SessionStopResponse, SkydiveMcpError> {
        self.call_tool_typed("session_stop", json!({}))
    }

    /// Attempt `session_resume` over MCP (expected to fail-closed under `ActorOrigin::Mcp`).
    pub fn session_resume(&mut self) -> Result<Value, SkydiveMcpError> {
        self.call_tool_typed("session_resume", json!({}))
    }

    fn call_tool_typed<T: for<'de> Deserialize<'de>>(
        &mut self,
        name: &str,
        arguments: Value,
    ) -> Result<T, SkydiveMcpError> {
        let res = self.rpc_call(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        )?;
        let is_error = res.get("isError").and_then(Value::as_bool).unwrap_or(false);
        let text = res
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                SkydiveMcpError::Decode(format!("tool `{name}` missing content[0].text"))
            })?;
        if is_error {
            return Err(SkydiveMcpError::ToolRejected(text.to_owned()));
        }
        serde_json::from_str(text).map_err(|e| {
            SkydiveMcpError::Decode(format!("tool `{name}` returned invalid JSON ({e}): {text}"))
        })
    }

    fn rpc_call(&mut self, method: &str, params: Value) -> Result<Value, SkydiveMcpError> {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut encoded =
            serde_json::to_string(&req).map_err(|e| SkydiveMcpError::Decode(e.to_string()))?;
        encoded.push('\n');
        self.writer.write_all(encoded.as_bytes())?;
        self.writer.flush()?;

        let mut line = String::new();
        let n = self.reader.read_line(&mut line)?;
        if n == 0 {
            return Err(SkydiveMcpError::Eof);
        }
        let resp: Value = serde_json::from_str(line.trim())
            .map_err(|e| SkydiveMcpError::Decode(format!("{e}: {}", line.trim())))?;
        if let Some(err) = resp.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown JSON-RPC error")
                .to_owned();
            return Err(SkydiveMcpError::RpcError { code, message });
        }
        resp.get("result")
            .cloned()
            .ok_or_else(|| SkydiveMcpError::Decode("JSON-RPC response missing `result`".into()))
    }
}

impl<R, W> Drop for PrxSkydiveMcpClient<R, W> {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn mcp_client_decodes_status_stop_and_fail_closed_resume() {
        let scripted = concat!(
            "{\"id\":1,\"jsonrpc\":\"2.0\",\"result\":{\"content\":[{\"text\":\"{\\\"active_overlays\\\":0,\\\"current_frame_rev\\\":1,\\\"mode\\\":\\\"drive\\\",\\\"pending_review_action_id\\\":null,\\\"schema\\\":\\\"aura-companion/v1\\\",\\\"six_clocks_summary\\\":null,\\\"state\\\":\\\"observing\\\"}\",\"type\":\"text\"}],\"isError\":false}}\n",
            "{\"id\":2,\"jsonrpc\":\"2.0\",\"result\":{\"content\":[{\"text\":\"{\\\"receipt\\\":{\\\"cancelled_pending_action_id\\\":\\\"act-1\\\",\\\"elapsed_us\\\":14,\\\"previous_state\\\":\\\"reviewing\\\",\\\"triggered_by\\\":\\\"mcp\\\",\\\"within_budget\\\":true},\\\"state\\\":\\\"killed\\\",\\\"stopped\\\":true}\",\"type\":\"text\"}],\"isError\":false}}\n",
            "{\"id\":3,\"jsonrpc\":\"2.0\",\"result\":{\"content\":[{\"text\":\"self-confirm forbidden: actor `Mcp` cannot confirm destructive actions; local human required\",\"type\":\"text\"}],\"isError\":true}}\n"
        );
        let mut sink = Vec::new();
        let mut client =
            PrxSkydiveMcpClient::from_streams(Cursor::new(scripted.as_bytes()), &mut sink);

        let status = client.session_status().unwrap();
        assert_eq!(status.schema, "aura-companion/v1");
        assert_eq!(status.current_frame_rev, 1);

        let stop = client.session_stop().unwrap();
        assert!(stop.stopped);
        assert!(stop.receipt.within_budget);
        assert_eq!(stop.receipt.elapsed_us, 14);
        assert_eq!(
            stop.receipt.cancelled_pending_action_id.as_deref(),
            Some("act-1")
        );

        let resume_err = client.session_resume().unwrap_err();
        assert!(matches!(
            resume_err,
            SkydiveMcpError::ToolRejected(msg) if msg.contains("Mcp")
        ));
    }

    #[test]
    fn cli_mode_arg_maps_every_control_safety_mode() {
        assert_eq!(cli_mode_arg(ControlSafetyMode::DryRun), "dry-run");
        assert_eq!(cli_mode_arg(ControlSafetyMode::Guide), "guide");
        assert_eq!(cli_mode_arg(ControlSafetyMode::Background), "background");
        assert_eq!(cli_mode_arg(ControlSafetyMode::Drive), "drive");
    }

    #[test]
    fn initialize_advertises_1m_baseline_and_maps_rpc_errors() {
        let scripted = concat!(
            "{\"id\":1,\"jsonrpc\":\"2.0\",\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"experimental\":{\"aura-companion/v1\":{\"baseline_context_tokens\":1048576}}},\"serverInfo\":{\"name\":\"prx-skydive-mcp\"}}}\n",
            "{\"id\":2,\"jsonrpc\":\"2.0\",\"error\":{\"code\":-32602,\"message\":\"baseline_context_tokens=32768 is below required 1M baseline (1048576)\"}}\n"
        );
        let mut sink = Vec::new();
        let mut client =
            PrxSkydiveMcpClient::from_streams(Cursor::new(scripted.as_bytes()), &mut sink);

        let init = client.initialize().unwrap();
        assert_eq!(
            init.pointer("/capabilities/experimental/aura-companion~1v1/baseline_context_tokens")
                .and_then(Value::as_u64),
            Some(u64::from(COMPANION_BASELINE_CONTEXT_TOKENS))
        );
        let err = client.initialize_with_baseline(32_768).unwrap_err();
        assert!(matches!(
            err,
            SkydiveMcpError::RpcError { code: -32602, .. }
        ));
        drop(client);
        let sent = String::from_utf8(sink).unwrap();
        assert!(sent.contains("\"baseline_context_tokens\":1048576"));
        assert!(sent.contains("\"aura-companion/v1\""));
    }

    #[test]
    fn desktop_observe_compact_ax_delta_compresses_and_rejects_invalid_schema() {
        let obs = DesktopObserveResponse {
            frame_rev: 1,
            redacted_secure_fields: 1,
            state: "observing".into(),
            delta: json!({
                "from_frame_rev": null,
                "to_frame_rev": 1,
                "app_bundle_id": "com.apple.Safari",
                "window_title": "Deploy Console",
                "window_changed": true,
                "focus_changed": true,
                "focused_element_id": "btn-confirm",
                "added": [
                    {
                        "element_id": "btn-confirm",
                        "role": "AXButton",
                        "title": "Confirm",
                        "label": "Confirm Deploy",
                        "enabled": true,
                        "focused": true,
                        "secure_input": false
                    },
                    {
                        "element_id": "pw-admin",
                        "role": "AXSecureTextField",
                        "subrole": "AXSecureTextField",
                        "value_preview": "[REDACTED_SECURE_INPUT]",
                        "enabled": true,
                        "focused": false,
                        "secure_input": true
                    }
                ],
                "updated": [],
                "removed_ids": []
            }),
        };

        let compact = obs.compact_ax_delta(&PrivacyFilter::default()).unwrap();
        assert!(compact.contains("r1 "));
        assert!(compact.contains("Button:Confirm Deploy"));
        assert!(compact.contains("risk:destructive"));
        assert!(compact.contains("sec:1"));
        assert!(compact.len() < obs.delta.to_string().len() / 5);

        // Negative control: unknown/malformed schema must fail closed (zero silent fallback).
        let malformed = DesktopObserveResponse {
            delta: json!({"unexpected_field": 123}),
            ..obs
        };
        assert!(matches!(
            malformed.compact_ax_delta(&PrivacyFilter::default()),
            Err(SkydiveMcpError::Decode(_))
        ));
    }
}
