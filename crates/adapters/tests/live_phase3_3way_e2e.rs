//! Phase 3 local 3-process real-binary E2E smoke test ($0 GPU cost).
//!
//! Exercises the real binaries together on loopback:
//! 1. `ramflux-aura`: `CompanionSession` + `aura-companion/v1` + `TvPreJudgeSession` + `PrxSkydiveMcpClient`
//! 2. `prx`: real `prx skydive mcp --mode drive` & `prx skydive status`
//! 3. `tv`: real local `tv serve --enable-ws` (`tv-tcp/v1` + `POST /v1/decisions` + 1M context baseline)
//!
//! Run with:
//!   PRX_BIN=/path/to/prx TV_ADDR=127.0.0.1:18080 \
//!   CARGO_TARGET_DIR=/tmp/rfa-target cargo test -p rfa-adapters \
//!     --test live_phase3_3way_e2e -- --ignored --nocapture

use std::process::Command;
use std::time::{Duration, Instant};

use rfa_adapters::{
    DesktopActRequest, PrxSkydiveMcpClient, SkydiveMcpError, StateTickPayload, TvPreJudgeSession,
};
use rfa_protocol::companion::{
    ActorOrigin, AxBounds, AxElementNode, AxTreeSnapshot, COMPANION_BASELINE_CONTEXT_TOKENS,
    COMPANION_PROTOCOL_VERSION, CapabilityScope, ClientKind, CompanionAuthRequest, ConfirmMethod,
    ControlSafetyMode, DesktopContextSnapshot, EnvelopeFence, HumanConfirmProof, OverlayAnnotation,
    PrivacyFilter, ProposedAction, RiskLevel, TransportChannel, companion_session_key,
};
use rfa_session::companion::{
    CompanionEffect, CompanionInput, CompanionPolicy, CompanionRejection, CompanionSession,
    CompanionState,
};
use serde_json::{Value, json};

#[tokio::test]
#[ignore = "requires local `prx` binary (PRX_BIN) and running `tv serve --enable-ws` (TV_ADDR, default 127.0.0.1:18080)"]
async fn live_phase3_three_way_real_binary_smoke() {
    let prx_bin = std::env::var("PRX_BIN").unwrap_or_else(|_| "prx".to_owned());
    let tv_addr = std::env::var("TV_ADDR").unwrap_or_else(|_| "127.0.0.1:18080".to_owned());
    let tv_http = format!("http://{tv_addr}");
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build reqwest client");

    // -----------------------------------------------------------------------
    // 1. 1M (1,048,576) context baseline negotiation across tv, prx, and Aura
    // -----------------------------------------------------------------------
    let models_json: Value = http
        .get(format!("{tv_http}/v1/models"))
        .send()
        .await
        .expect("GET /v1/models")
        .json()
        .await
        .expect("decode /v1/models");
    let tv_ctx = models_json
        .pointer("/data/0/context_length")
        .and_then(Value::as_u64)
        .expect("tv /v1/models missing data[0].context_length");
    assert!(
        tv_ctx >= u64::from(COMPANION_BASELINE_CONTEXT_TOKENS),
        "tv context_length {tv_ctx} < 1M baseline"
    );
    let tv_model = models_json
        .pointer("/data/0/id")
        .and_then(Value::as_str)
        .unwrap_or("local-model")
        .to_owned();

    // Verify `prx skydive status` advertises aura-companion/v1 and 1M baseline.
    let status_out = Command::new(&prx_bin)
        .args(["skydive", "status"])
        .output()
        .expect("run `prx skydive status`");
    assert!(
        status_out.status.success(),
        "prx skydive status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let prx_status_raw = String::from_utf8_lossy(&status_out.stdout);
    let json_start = prx_status_raw
        .find('{')
        .expect("prx skydive status stdout missing JSON object");
    let prx_status: Value =
        serde_json::from_str(&prx_status_raw[json_start..]).expect("decode prx skydive status");
    assert_eq!(
        prx_status.get("schema").and_then(Value::as_str),
        Some(COMPANION_PROTOCOL_VERSION)
    );
    assert_eq!(
        prx_status
            .get("baseline_context_tokens")
            .and_then(Value::as_u64),
        Some(u64::from(COMPANION_BASELINE_CONTEXT_TOKENS))
    );

    // Aura rejects <1M context handshake and accepts 1M baseline.
    let mut aura = CompanionSession::new(CompanionPolicy {
        safety_mode: ControlSafetyMode::Drive,
        ..CompanionPolicy::default()
    });
    assert_eq!(
        aura.handle(CompanionInput::BeginHandshake(CompanionAuthRequest {
            protocol_version: COMPANION_PROTOCOL_VERSION.into(),
            device_id: "ios-phase3".into(),
            client_kind: ClientKind::Ios,
            transport: TransportChannel::WebRtc,
            session_token: "tok-e2e".into(),
            requested_scopes: vec![
                CapabilityScope::Voice,
                CapabilityScope::DesktopContext,
                CapabilityScope::SkydiveObserve,
                CapabilityScope::SkydiveAct,
                CapabilityScope::PrxAgent,
            ],
            baseline_context_tokens: 32_768,
        })),
        Err(CompanionRejection::BaselineContextBelowMinimum {
            actual: 32_768,
            minimum: COMPANION_BASELINE_CONTEXT_TOKENS,
        })
    );
    let all_scopes = vec![
        CapabilityScope::Voice,
        CapabilityScope::DesktopContext,
        CapabilityScope::SkydiveObserve,
        CapabilityScope::SkydiveAct,
        CapabilityScope::PrxAgent,
    ];
    aura.handle(CompanionInput::BeginHandshake(CompanionAuthRequest {
        protocol_version: COMPANION_PROTOCOL_VERSION.into(),
        device_id: "ios-phase3".into(),
        client_kind: ClientKind::Ios,
        transport: TransportChannel::WebRtc,
        session_token: "tok-e2e".into(),
        requested_scopes: all_scopes.clone(),
        baseline_context_tokens: COMPANION_BASELINE_CONTEXT_TOKENS,
    }))
    .expect("1M handshake accepted");
    let session_key = companion_session_key("ios-phase3", "e2e01");
    aura.handle(CompanionInput::CompleteAuth {
        session_key: session_key.clone(),
        device_id: "ios-phase3".into(),
        granted_scopes: all_scopes,
    })
    .expect("auth completed");

    // -----------------------------------------------------------------------
    // 2. Spawn real `prx skydive mcp --mode drive`, verify 1M negative control & 6 MCP tools
    // -----------------------------------------------------------------------
    let below_1m =
        PrxSkydiveMcpClient::spawn_with_baseline(&prx_bin, ControlSafetyMode::Drive, None, 32_768);
    assert!(
        matches!(
            below_1m,
            Err(SkydiveMcpError::RpcError { code: -32602, .. })
        ),
        "expected PRX MCP initialize to reject baseline_context_tokens=32768 with -32602"
    );

    let mut mcp = PrxSkydiveMcpClient::spawn(&prx_bin, ControlSafetyMode::Drive, None)
        .expect("spawn prx mcp");
    let tools = mcp.list_tools().expect("tools/list");
    for required in [
        "desktop_observe",
        "desktop_act",
        "overlay_annotate",
        "session_status",
        "session_resume",
        "session_stop",
    ] {
        assert!(
            tools.iter().any(|t| t == required),
            "prx skydive mcp missing tool `{required}`: {tools:?}"
        );
    }
    let init_status = mcp.session_status().expect("session_status");
    assert_eq!(init_status.schema, COMPANION_PROTOCOL_VERSION);
    assert_eq!(
        init_status.baseline_context_tokens,
        Some(u64::from(COMPANION_BASELINE_CONTEXT_TOKENS))
    );
    assert_eq!(init_status.mode, "drive");

    // -----------------------------------------------------------------------
    // 3. `exclude_from_capture=true` HUD enforcement on both Aura and PRX
    // -----------------------------------------------------------------------
    let annotation = OverlayAnnotation {
        annotation_id: "ov-phase3-1".into(),
        x: 100,
        y: 200,
        width: 120,
        height: 36,
        label: "Confirm Deploy".into(),
        style: "highlight".into(),
        ttl_ms: 1_500,
    };
    let hud_bad = mcp.overlay_annotate(std::slice::from_ref(&annotation), false);
    assert!(
        matches!(hud_bad, Err(SkydiveMcpError::ToolRejected(ref msg)) if msg.contains("exclude_from_capture=true")),
        "expected exclude_from_capture=false rejection, got {hud_bad:?}"
    );
    let hud_ok = mcp
        .overlay_annotate(std::slice::from_ref(&annotation), true)
        .expect("overlay_annotate with exclude_from_capture=true");
    assert!(hud_ok.ok && hud_ok.exclude_from_capture && hud_ok.active_overlays == 1);

    // -----------------------------------------------------------------------
    // 4. Password/secret redaction across Aura PrivacyFilter & PRX desktop_observe
    // -----------------------------------------------------------------------
    let raw_secret = "hunter2-phase3-secret";
    let raw_tree = AxTreeSnapshot {
        frame_rev: 1,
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
                title: Some("Password".into()),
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
        ],
        captured_at_us: 1_000_000,
    };

    // First verify Aura ingress redaction strips the secret before leaving Aura.
    let aura_sanitized = PrivacyFilter::default().sanitize_ax_tree(&raw_tree);
    assert!(
        !serde_json::to_string(&aura_sanitized)
            .unwrap()
            .contains(raw_secret)
    );

    // Also verify PRX defense-in-depth rejects privacy-excluded apps (e.g. 1Password).
    let excluded_tree = AxTreeSnapshot {
        frame_rev: 1,
        app_bundle_id: "com.1password.1password".into(),
        app_name: "1Password".into(),
        window_title: "Vault".into(),
        focused_element_id: None,
        elements: Vec::new(),
        captured_at_us: 999_000,
    };
    let excluded_res = mcp.desktop_observe(&excluded_tree, None, Some(999_000));
    assert!(
        matches!(excluded_res, Err(SkydiveMcpError::ToolRejected(ref msg)) if msg.contains("privacy")),
        "expected privacy exclusion rejection for 1Password, got {excluded_res:?}"
    );

    // Also verify PRX defense-in-depth redacts raw secure fields even if sent unredacted.
    let obs = mcp
        .desktop_observe(&raw_tree, Some("confirm deployment"), Some(1_000_000))
        .expect("prx desktop_observe");
    assert_eq!(obs.frame_rev, 1);
    assert!(obs.redacted_secure_fields >= 1);
    let delta_str = obs.delta.to_string();
    assert!(
        !delta_str.contains(raw_secret) && delta_str.contains("[REDACTED_SECURE_INPUT]"),
        "PRX desktop_observe failed to redact secret: {delta_str}"
    );

    // Feed corresponding sanitized tick into Aura CompanionSession.
    aura.handle(CompanionInput::DesktopTick {
        snapshot: DesktopContextSnapshot {
            frame_rev: 1,
            captured_at_us: 1_000_000,
            app_bundle_id: "com.apple.Safari".into(),
            window_title: "Deploy Console".into(),
            ax_delta: Some("AXButton: Confirm".into()),
            dirty_tiles: Vec::new(),
            secure_input: false,
            redacted: false,
        },
        now_ms: 1_000,
    })
    .expect("aura desktop tick");

    // -----------------------------------------------------------------------
    // 5. `tv-tcp/v1` StateTick / JevPreJudge / ActionStreamLine + HTTP /v1/decisions
    // -----------------------------------------------------------------------
    let dec_resp: Value = http
        .post(format!("{tv_http}/v1/decisions"))
        .json(&json!({
            "model": tv_model,
            "query_kind": "for_me",
            "prompt": "confirm deployment status",
            "options": ["confirm", "cancel"],
            "act_min_confidence": 0.01
        }))
        .send()
        .await
        .expect("POST /v1/decisions")
        .json()
        .await
        .expect("decode /v1/decisions");
    assert_eq!(
        dec_resp.get("schema").and_then(Value::as_str),
        Some("tv-compose-jev-v2")
    );

    let mut tv = TvPreJudgeSession::connect(&tv_addr, None, None, Duration::from_secs(3))
        .await
        .expect("connect tv-tcp/v1");
    let tick1 = tv
        .send_state_tick(
            &StateTickPayload {
                frame_rev: 1,
                partial_text: Some("confirm deployment status".into()),
                ax_delta: Some(obs.delta.clone()),
                options: Some(vec!["confirm".into(), "cancel".into()]),
                candidates: None,
                act_min_confidence: Some(0.01),
                escalate_threshold: Some(0.70),
            },
            Duration::from_secs(5),
        )
        .await
        .expect("tv-tcp/v1 StateTick #1");
    assert_eq!(tick1.pre_judge.frame_rev, 1);
    assert!(!tick1.pre_judge.should_abstain);
    let action_line = tick1
        .action_line
        .as_ref()
        .expect("expected ActionStreamLine on ACT path");
    assert!(!action_line.line.is_empty());

    let tick2 = tv
        .send_state_tick(
            &StateTickPayload {
                frame_rev: 2,
                partial_text: Some("uncertain input".into()),
                ax_delta: None,
                options: Some(vec!["yes".into(), "no".into()]),
                candidates: None,
                act_min_confidence: Some(0.999),
                escalate_threshold: Some(0.70),
            },
            Duration::from_secs(5),
        )
        .await
        .expect("tv-tcp/v1 StateTick #2");
    assert_eq!(tick2.pre_judge.frame_rev, 2);
    if tick2.pre_judge.should_abstain {
        assert!(tick2.action_line.is_none());
    }

    // -----------------------------------------------------------------------
    // 6. Stale `frame_rev` rejection on both PRX and Aura
    // -----------------------------------------------------------------------
    let prx_stale = mcp
        .desktop_act(&DesktopActRequest {
            action_id: "act-stale-0".into(),
            expected_frame_rev: 0,
            max_staleness_ms: Some(500),
            tick_age_ms: Some(10),
            risk_class: Some(RiskLevel::Low.to_prx_risk_class()),
            summary: Some("stale click".into()),
            payload: None,
        })
        .expect("prx desktop_act stale");
    assert_eq!(prx_stale.outcome, "rejected_stale_fence");
    assert_eq!(
        prx_stale
            .violation
            .as_ref()
            .and_then(|v| v.get("kind"))
            .and_then(Value::as_str),
        Some("stale_frame_revision")
    );

    let aura_stale = aura.handle(CompanionInput::ProposeAction {
        action: ProposedAction {
            approval_id: "act-stale-0".into(),
            action_line: action_line.line.clone(),
            risk_level: RiskLevel::Low,
            origin: ActorOrigin::Model,
            fence: EnvelopeFence {
                expected_frame_rev: 0,
                max_staleness_ms: 500,
            },
            is_annotation_only: false,
            exclude_from_capture: true,
        },
        confirm_nonce: "nonce-stale".into(),
        now_ms: 1_010,
    });
    assert_eq!(
        aura_stale,
        Err(CompanionRejection::StaleFrameRev {
            expected: 0,
            latest: 1
        })
    );

    // -----------------------------------------------------------------------
    // 7. Destructive action `awaiting_human_confirm` lock on both PRX and Aura
    // -----------------------------------------------------------------------
    let prx_destructive = mcp
        .desktop_act(&DesktopActRequest {
            action_id: "act-destructive-1".into(),
            expected_frame_rev: 1,
            max_staleness_ms: Some(500),
            tick_age_ms: Some(10),
            risk_class: Some(RiskLevel::Destructive.to_prx_risk_class()),
            summary: Some("delete production artifact".into()),
            payload: None,
        })
        .expect("prx desktop_act destructive");
    assert_eq!(prx_destructive.outcome, "awaiting_human_confirm");
    assert_eq!(prx_destructive.requires_local_human, Some(true));
    assert_eq!(prx_destructive.state, "reviewing");

    let aura_confirm = aura
        .handle(CompanionInput::ProposeAction {
            action: ProposedAction {
                approval_id: "act-destructive-1".into(),
                action_line: "rm -rf /tmp/demo".into(),
                risk_level: RiskLevel::Destructive,
                origin: ActorOrigin::Model,
                fence: EnvelopeFence {
                    expected_frame_rev: 1,
                    max_staleness_ms: 500,
                },
                is_annotation_only: false,
                exclude_from_capture: true,
            },
            confirm_nonce: "nonce-del-1".into(),
            now_ms: 1_020,
        })
        .expect("aura destructive enters ActionPendingConfirm");
    assert!(matches!(
        aura_confirm[0],
        CompanionEffect::EmitApprovalRequest {
            requires_local_physical: true,
            ..
        }
    ));

    // -----------------------------------------------------------------------
    // 8. `session_stop` emergency stop (< 15 ms) + `ActorOrigin::Mcp` fail-closed `session_resume`
    // -----------------------------------------------------------------------
    let stop_t0 = Instant::now();
    let prx_stop = mcp.session_stop().expect("prx session_stop");
    let stop_wall_ms = stop_t0.elapsed().as_secs_f64() * 1000.0;
    assert!(prx_stop.stopped);
    assert_eq!(prx_stop.state, "killed");
    assert!(prx_stop.receipt.within_budget);
    assert!(
        stop_wall_ms < 15.0,
        "session_stop wall latency {stop_wall_ms:.2} ms exceeded 15 ms budget"
    );
    assert_eq!(
        prx_stop.receipt.cancelled_pending_action_id.as_deref(),
        Some("act-destructive-1")
    );

    aura.handle(CompanionInput::EmergencyStop {
        origin: ActorOrigin::LocalPhysical,
        reason: "phase3-e2e-estop".into(),
    })
    .expect("aura emergency stop");
    assert!(matches!(
        aura.state(),
        CompanionState::EmergencyStopped { .. }
    ));

    // Both PRX MCP and Aura CompanionSession must fail-closed on ActorOrigin::Mcp resume.
    let prx_resume = mcp.session_resume();
    assert!(
        matches!(prx_resume, Err(SkydiveMcpError::ToolRejected(ref msg)) if msg.contains("Mcp")),
        "expected ActorOrigin::Mcp resume rejection, got {prx_resume:?}"
    );
    let aura_resume = aura.handle(CompanionInput::Resume {
        proof: HumanConfirmProof {
            approval_id: "resume-mcp".into(),
            origin: ActorOrigin::Mcp,
            method: ConfirmMethod::LocalPhysicalConfirm,
            confirmed_at_ms: 1_050,
        },
    });
    assert_eq!(
        aura_resume,
        Err(CompanionRejection::AutomatedOriginForbidden(
            ActorOrigin::Mcp
        ))
    );

    tv.close().await;
    println!(
        "PHASE3_3WAY_E2E_PASS session_key={session_key} tv_model={tv_model} tv_ctx={tv_ctx} \
         tv_tick1_ms={:.2} tv_tick1_line={:?} prx_redacted={} prx_stop_us={} stop_wall_ms={:.2}",
        tick1.pre_judge.decision_ms,
        action_line.line,
        obs.redacted_secure_fields,
        prx_stop.receipt.elapsed_us,
        stop_wall_ms,
    );
}
