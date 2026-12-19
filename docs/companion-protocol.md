# Desktop Companion and Mobile Realtime Protocol (`aura-companion/v1`)

This document specifies the `aura-companion/v1` protocol implemented in `rfa-protocol::companion` and `rfa-session::companion`. It connects mobile clients (`ramflux-ios` and `ramflux-android`) to local Tensvode (`tv`) and OpenPRX (`prx`) runtimes through the Ramflux Aura desktop companion layer.

## Architecture Overview

```mermaid
flowchart LR
    Mobile["ramflux-ios / ramflux-android"] -->|"WebRTC (Opus 20 ms + DataChannel)<br/>or LAN / Loopback Fallback"| Aura["Ramflux Aura Companion Layer<br/>(Privacy Filter + Safety Gate)"]
    Aura -->|"Fast Track: tv-tcp/v1<br/>(Text / StateTick / JevPreJudge)"| TV["Local Tensvode (tv)"]
    Aura -->|"Slow Track: /api/sessions<br/>(deliver: turn | context)"| PRX["Local OpenPRX Gateway (prx)"]
```

Responsibilities are split across two layers:

- **Ramflux Aura (Edge Media and Physical Anchor)**: terminates WebRTC/LAN media, strips excluded apps and OS secure-input fields before any context leaves the host, monitors physical mouse/keyboard deadband takeover (`12 px`, `40 ms` debounce) and double-`Esc` emergency stop (`<15 ms` target), and enforces local physical confirmation locks.
- **OpenPRX Gateway and Skydive Controller**: handles agent tool execution, long-term session history, `decision_endpoint` routing, secondary safety-fence enforcement, and telemetry persistence.

## Session Naming and Authentication

1. Clients begin with `AuthRequest` carrying `protocol_version: "aura-companion/v1"`, `device_id`, `client_kind` (`ios`, `android`, `desktop`), `transport` (`web_rtc`, `loopback_tcp`, `lan_direct`), an ephemeral `session_token`, least-privilege `requested_scopes`, and `baseline_context_tokens` (enforced `>= 1_048_576`).
2. Accepted mobile sessions receive a PRX-compatible `session_key` formatted as `aura_mobile_{device_id}_{conv_id}`, sanitized to `[A-Za-z0-9_-]{8,128}` and never starting with `console-`.
3. Capability scopes are explicit and enforced on every transition:
   - `voice`: realtime speech turns.
   - `desktop_context`: sanitized foreground window summaries.
   - `skydive_observe`: read-only accessibility deltas, dirty tiles, and `Guide` annotations.
   - `skydive_act`: desktop actuation under active safety mode and confirmation gates.
   - `prx_agent`: routing turns and context sync to the local OpenPRX Gateway.

## PRX Gateway Message Compatibility

OpenPRX `POST /api/sessions/{id}/message` rejects unknown top-level JSON fields (`#[serde(deny_unknown_fields)]`). `RfMessagePayload` mirrors the exact accepted schema:

- `client_message_id`
- `agent` (optional)
- `deliver`: `"turn"` (agent execution) or `"context"` (fast-track chitchat sync without triggering an LLM call)
- `message`: utterance or sanitized context block
- `chat`: `{ id, kind, title?, member_count }`
- `sender`: `{ principal_id, display }`
- `mentions` (optional)
- `reply_to` (optional)

High-frequency perception and control frames (`state_tick`, `action_dispatch`, `approval.request`, `approval.decision`, `approval.resolved`, `turn.cancel`, `turn.status`, `physical_takeover`, `emergency_stop`, `six_clocks_report`) travel exclusively on the `aura-companion/v1` control channel so they never pollute conversation history or KV caches.

## Safety Modes and Invariants

| Mode | Behaviour |
|------|-----------|
| `dry_run` | Evaluates policies and logs audits; blocks all desktop actuation. |
| `guide` | Permits `is_annotation_only = true` highlights; blocks clicks and typing. |
| `background` | Permits non-intrusive actions subject to freshness fences and risk confirmation. |
| `drive` | Full desktop actuation; destructive actions default to local physical confirmation. |

Core safety invariants enforced by `CompanionSession`:

1. **Ingress Privacy Redaction**: Snapshots with `secure_input = true` or a foreground `app_bundle_id` in `PrivacyFilter::excluded_apps` are stripped (`window_title`, `ax_delta`, `dirty_tiles` cleared; `redacted = true`) and block actuation.
2. **Monotonic Staleness Envelope**: Every action carries `EnvelopeFence { expected_frame_rev, max_staleness_ms }`. Actions fail if `frame_rev` does not match the latest tick, if age exceeds `max_staleness_ms`, or if foreground focus changes while confirmation is pending.
3. **Unbypassable `HumanConfirmProof`**: Automated or untrusted origins (`model`, `mcp`, `remote_client`) can never confirm gated actions or clear `Paused` / `EmergencyStopped`. Under default policy, destructive actions in `drive` mode and any resume from `EmergencyStopped` or local physical preemption require `LocalPhysical` confirmation.
4. **Dual-End Barge-In**: Interruption from either mobile or desktop emits both `CancelTvTurn` (`tv-tcp/v1 ControlInterrupt`) and `CancelPrxRun` (`POST /api/sessions/{id}/runs/{run_id}/cancel`).

## Compact `StateTick.ax_delta` Encoding

On the `tv-tcp/v1` pre-judgment fast track (Loop-1 target `8.0 ms`), Aura compresses verbose `AxTreeDelta` payloads into a bounded single-line semantic summary (`compact_ax_delta_summary`, capped at 140 characters / ~15–25 tokens):

```text
r1 Safari Deploy Console | Button:Confirm Deploy | risk:destructive | sec:1
```

The summary preserves frame revision (`r<rev>`), short application and window context, focused control role/label, inferred risk tier (`low` / `elevated` / `destructive`), and secure-input presence (`sec:<count>`), while dropping pixel bounds, raw `value_preview` fields, secure-input metadata (`SecureField:[REDACTED]`), and privacy-excluded applications (`[REDACTED_APP]`).

## Six Clocks Telemetry

Latency samples travel on the wire in monotonic microseconds (`SixClocksSampleUs`: `six_clocks_t0_us`, `observation_us`, `transport_us`, `inference_us`, `dispatch_us`, `app_response_us`, `feedback_us`) and convert cleanly via `.to_ms()` into millisecond breakdowns (`SixClocksBreakdownMs`) for OpenPRX telemetry logs.
