//! Full-duplex Unix Domain Socket server for `aura-voice-rpc/v1`.
//!
//! Security and fail-closed guarantees:
//! - Creates the socket parent directory with mode `0700` and sets socket permissions to `0600`.
//! - Verifies `peer_cred().uid() == expected_uid` (default: `geteuid()`) on every accepted
//!   connection before reading a single frame; mismatches receive `UnauthorizedPeer` and are
//!   dropped immediately.
//! - Rejects `SessionOpen` with `BaselineContextBelowMinimum` when `baseline_context_tokens <
//!   1_048_576`.
//! - Rejects `SessionOpen` with `ModelsNotReady` + structured `ProblemReport`s when any required
//!   model or runtime is missing (zero mock/silent fallback).
//! - Rejects corrupt headers, unknown frame kinds, or oversized payloads cleanly without panicking
//!   or impacting other clients.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rfa_media::Lang;
use rfa_protocol::voice_rpc::{
    ClientControl, HostEvent, Lane, ProblemReport, SessionMode, VOICE_BASELINE_CONTEXT_TOKENS,
    VOICE_PCM_SAMPLE_RATE_HZ, VOICE_RPC_PROTOCOL_VERSION, VoiceFrame, VoiceFrameHeader,
    VoiceFrameKind, VoiceHostErrorCode, WireLane, validate_session_open,
};
use rfa_voice_host_client::{default_socket_path, read_voice_frame, write_voice_frame};
use tokio::sync::{mpsc, watch};

use crate::runtime::{VoiceBackendFactory, parse_lang_tag};
use crate::session_agent::AgentWorkSession;
use crate::session_call::CallTranslationSession;

/// Configuration for [`VoiceHostServer`].
#[derive(Clone, Debug)]
pub struct VoiceHostConfig {
    /// Unix Domain Socket path (default `<aura_data_dir>/run/voice-host.sock`).
    pub socket_path: PathBuf,
    /// Required peer UID. `None` defaults to the current process's effective UID (`geteuid()`).
    /// Setting an explicit UID allows negative-control tests to verify peer-credential rejection.
    pub expected_uid: Option<u32>,
    /// Default near-end language used for `HostStatus` readiness checks.
    pub default_near_lang: Lang,
    /// Default far-end language used for `HostStatus` readiness checks.
    pub default_far_lang: Lang,
}

impl Default for VoiceHostConfig {
    fn default() -> Self {
        Self {
            socket_path: default_socket_path().unwrap_or_else(|_| PathBuf::from("voice-host.sock")),
            expected_uid: None,
            default_near_lang: Lang::Zh,
            default_far_lang: Lang::En,
        }
    }
}

/// Handle to a running [`VoiceHostServer`].
pub struct VoiceHostHandle {
    socket_path: PathBuf,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl VoiceHostHandle {
    /// Bound Unix Domain Socket path.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Trigger graceful shutdown and wait for the accept loop to exit and clean up the socket.
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task.await;
    }
}

enum ActiveSession {
    AgentWork(AgentWorkSession),
    CallTranslation(CallTranslationSession),
}

impl ActiveSession {
    fn push_audio_in(&self, lane: Lane, pcm: Vec<u8>) {
        match self {
            Self::AgentWork(s) => s.push_audio_in(lane, pcm),
            Self::CallTranslation(s) => s.push_audio_in(lane, pcm),
        }
    }

    fn stop(self) {
        match self {
            Self::AgentWork(s) => s.stop(),
            Self::CallTranslation(s) => s.stop(),
        }
    }
}

/// Headless bidirectional full-duplex voice host server.
pub struct VoiceHostServer {
    config: VoiceHostConfig,
    factory: Arc<dyn VoiceBackendFactory>,
}

impl VoiceHostServer {
    /// Construct a new server with the given configuration and shared model/provider factory.
    pub fn new(config: VoiceHostConfig, factory: Arc<dyn VoiceBackendFactory>) -> Self {
        Self { config, factory }
    }

    /// Bind the Unix Domain Socket (`0700` dir, `0600` socket) and spawn the accept loop.
    #[cfg(unix)]
    pub fn bind_and_spawn(self) -> Result<VoiceHostHandle, String> {
        use std::os::unix::fs::PermissionsExt;

        let socket_path = self.config.socket_path.clone();
        if let Some(parent) = socket_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create socket dir `{}`: {e}", parent.display()))?;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("failed to chmod 0700 `{}`: {e}", parent.display()))?;
        }
        if socket_path.exists() {
            std::fs::remove_file(&socket_path).map_err(|e| {
                format!(
                    "failed to remove stale socket `{}`: {e}",
                    socket_path.display()
                )
            })?;
        }

        let listener = tokio::net::UnixListener::bind(&socket_path).map_err(|e| {
            format!(
                "failed to bind Unix socket `{}`: {e}",
                socket_path.display()
            )
        })?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("failed to chmod 0600 `{}`: {e}", socket_path.display()))?;

        let expected_uid = self
            .config
            .expected_uid
            .unwrap_or_else(|| unsafe { libc::geteuid() });
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let active_sessions = Arc::new(AtomicUsize::new(0));
        let factory = self.factory;
        let default_near_lang = self.config.default_near_lang;
        let default_far_lang = self.config.default_far_lang;
        let cleanup_path = socket_path.clone();

        let task = tokio::spawn(async move {
            tracing::info!(
                socket = %cleanup_path.display(),
                expected_uid,
                protocol = VOICE_RPC_PROTOCOL_VERSION,
                "rfa-voice-host listening"
            );
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, _addr)) => {
                                let factory = Arc::clone(&factory);
                                let active_sessions = Arc::clone(&active_sessions);
                                let mut conn_shutdown = shutdown_rx.clone();
                                tokio::spawn(async move {
                                    handle_connection(
                                        stream,
                                        expected_uid,
                                        default_near_lang,
                                        default_far_lang,
                                        factory,
                                        active_sessions,
                                        &mut conn_shutdown,
                                    )
                                    .await;
                                });
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "voice-host accept failed");
                            }
                        }
                    }
                }
            }
            let _ = std::fs::remove_file(&cleanup_path);
            tracing::info!(socket = %cleanup_path.display(), "rfa-voice-host stopped");
        });

        Ok(VoiceHostHandle {
            socket_path,
            shutdown_tx,
            task,
        })
    }

    /// Non-Unix targets do not support Unix Domain Sockets.
    #[cfg(not(unix))]
    pub fn bind_and_spawn(self) -> Result<VoiceHostHandle, String> {
        let _ = (self.config, self.factory);
        Err("Unix Domain Socket voice host is only supported on Unix platforms".to_owned())
    }
}

#[cfg(unix)]
async fn handle_connection(
    mut stream: tokio::net::UnixStream,
    expected_uid: u32,
    default_near_lang: Lang,
    default_far_lang: Lang,
    factory: Arc<dyn VoiceBackendFactory>,
    active_sessions_counter: Arc<AtomicUsize>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    // 1. Mandatory OS peer-credential UID check before reading a single byte.
    match stream.peer_cred() {
        Ok(cred) if cred.uid() == expected_uid => {}
        Ok(cred) => {
            tracing::warn!(
                peer_uid = cred.uid(),
                expected_uid,
                "rejected unauthorized Unix socket peer"
            );
            if let Ok(frame) = VoiceFrame::control_json(
                0,
                &HostEvent::SessionRejected {
                    session_id: None,
                    error: VoiceHostErrorCode::UnauthorizedPeer,
                    message: format!(
                        "peer uid {} does not match expected uid {}",
                        cred.uid(),
                        expected_uid
                    ),
                    problems: Vec::new(),
                },
            ) {
                let _ = write_voice_frame(&mut stream, &frame).await;
            }
            return;
        }
        Err(e) => {
            tracing::warn!(error = %e, "failed to read peer credentials; dropping connection");
            return;
        }
    }

    let (mut reader, mut writer) = stream.into_split();
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<VoiceFrame>();

    let writer_task = tokio::spawn(async move {
        while let Some(frame) = outbound_rx.recv().await {
            if write_voice_frame(&mut writer, &frame).await.is_err() {
                break;
            }
        }
    });

    let mut sessions: HashMap<String, ActiveSession> = HashMap::new();
    let mut active_session_id: Option<String> = None;

    loop {
        let frame_res = tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = read_voice_frame(&mut reader) => res,
        };

        let frame = match frame_res {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(err) => {
                tracing::warn!(error = %err, "rejected malformed voice frame");
                send_event(
                    &outbound_tx,
                    HostEvent::SessionRejected {
                        session_id: active_session_id.clone(),
                        error: VoiceHostErrorCode::InvalidRequest,
                        message: err.to_string(),
                        problems: Vec::new(),
                    },
                );
                break;
            }
        };

        match frame.header.kind {
            VoiceFrameKind::Ping => {
                let pong = VoiceFrame {
                    header: VoiceFrameHeader {
                        kind: VoiceFrameKind::Pong,
                        lane: WireLane::Control,
                        flags: 0,
                        seq: frame.header.seq,
                        sample_rate: 0,
                        payload_len: frame.payload.len() as u32,
                    },
                    payload: frame.payload,
                };
                let _ = outbound_tx.send(pong);
            }
            VoiceFrameKind::Pong => {}
            VoiceFrameKind::AudioPcm => {
                if frame.header.sample_rate != VOICE_PCM_SAMPLE_RATE_HZ
                    || frame.payload.is_empty()
                    || !frame.payload.len().is_multiple_of(2)
                {
                    send_event(
                        &outbound_tx,
                        HostEvent::SessionRejected {
                            session_id: active_session_id.clone(),
                            error: VoiceHostErrorCode::InvalidRequest,
                            message: format!(
                                "invalid audio frame: sample_rate={} payload_len={}",
                                frame.header.sample_rate,
                                frame.payload.len()
                            ),
                            problems: Vec::new(),
                        },
                    );
                    continue;
                }
                let lane = match frame.header.lane {
                    WireLane::Near => Lane::Near,
                    WireLane::Far => Lane::Far,
                    WireLane::Control => {
                        send_event(
                            &outbound_tx,
                            HostEvent::SessionRejected {
                                session_id: active_session_id.clone(),
                                error: VoiceHostErrorCode::InvalidRequest,
                                message: "audio frame requires Near or Far lane".into(),
                                problems: Vec::new(),
                            },
                        );
                        continue;
                    }
                };
                if let Some(id) = &active_session_id
                    && let Some(session) = sessions.get(id)
                {
                    session.push_audio_in(lane, frame.payload);
                }
            }
            VoiceFrameKind::ControlJson => {
                let ctrl: ClientControl = match frame.decode_json() {
                    Ok(c) => c,
                    Err(e) => {
                        send_event(
                            &outbound_tx,
                            HostEvent::SessionRejected {
                                session_id: active_session_id.clone(),
                                error: VoiceHostErrorCode::InvalidRequest,
                                message: format!("invalid control JSON: {e}"),
                                problems: Vec::new(),
                            },
                        );
                        break;
                    }
                };

                handle_control_command(
                    ctrl,
                    default_near_lang,
                    default_far_lang,
                    factory.as_ref(),
                    &active_sessions_counter,
                    &mut sessions,
                    &mut active_session_id,
                    &outbound_tx,
                );
            }
        }
    }

    // Stop all sessions owned by this connection cleanly.
    let owned_count = sessions.len();
    for (_, session) in sessions.drain() {
        session.stop();
    }
    if owned_count > 0 {
        active_sessions_counter.fetch_sub(owned_count, Ordering::Relaxed);
    }
    drop(outbound_tx);
    let _ = writer_task.await;
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn handle_control_command(
    ctrl: ClientControl,
    default_near_lang: Lang,
    default_far_lang: Lang,
    factory: &dyn VoiceBackendFactory,
    active_sessions_counter: &AtomicUsize,
    sessions: &mut HashMap<String, ActiveSession>,
    active_session_id: &mut Option<String>,
    outbound: &mpsc::UnboundedSender<VoiceFrame>,
) {
    match ctrl {
        ClientControl::HostStatus => {
            let problems = factory.check_models(
                SessionMode::AgentWork,
                default_near_lang,
                default_far_lang,
                None,
            );
            send_event(
                outbound,
                HostEvent::HostStatusReply {
                    protocol_version: VOICE_RPC_PROTOCOL_VERSION.to_owned(),
                    baseline_context_tokens: VOICE_BASELINE_CONTEXT_TOKENS,
                    ready: problems.is_empty(),
                    live_engines: factory.live_engines(),
                    active_sessions: active_sessions_counter.load(Ordering::Relaxed),
                    problems,
                },
            );
        }
        ClientControl::EnsureModels {
            mode,
            near_lang,
            far_lang,
            voice_id,
        } => {
            let near = match parse_lang_tag(&near_lang) {
                Ok(l) => l,
                Err(p) => {
                    send_event(
                        outbound,
                        HostEvent::EnsureModelsReply {
                            ready: false,
                            problems: vec![*p],
                        },
                    );
                    return;
                }
            };
            let far = match parse_lang_tag(&far_lang) {
                Ok(l) => l,
                Err(p) => {
                    send_event(
                        outbound,
                        HostEvent::EnsureModelsReply {
                            ready: false,
                            problems: vec![*p],
                        },
                    );
                    return;
                }
            };
            let problems = factory.check_models(mode, near, far, voice_id.as_deref());
            send_event(
                outbound,
                HostEvent::EnsureModelsReply {
                    ready: problems.is_empty(),
                    problems,
                },
            );
        }
        ClientControl::SessionOpen(req) => {
            // 1. Validate protocol contract (including 1M baseline_context_tokens >= 1_048_576).
            if let Err((code, message)) = validate_session_open(&req) {
                send_event(
                    outbound,
                    HostEvent::SessionRejected {
                        session_id: Some(req.session_id),
                        error: code,
                        message,
                        problems: Vec::new(),
                    },
                );
                return;
            }
            if sessions.contains_key(&req.session_id) {
                send_event(
                    outbound,
                    HostEvent::SessionRejected {
                        session_id: Some(req.session_id),
                        error: VoiceHostErrorCode::SessionAlreadyExists,
                        message: "session id already open on this connection".into(),
                        problems: Vec::new(),
                    },
                );
                return;
            }

            let near_lang = match parse_lang_tag(&req.near_lang) {
                Ok(l) => l,
                Err(p) => {
                    send_event(
                        outbound,
                        HostEvent::SessionRejected {
                            session_id: Some(req.session_id),
                            error: VoiceHostErrorCode::InvalidRequest,
                            message: p.message.clone(),
                            problems: vec![*p],
                        },
                    );
                    return;
                }
            };
            let far_lang = match parse_lang_tag(&req.far_lang) {
                Ok(l) => l,
                Err(p) => {
                    send_event(
                        outbound,
                        HostEvent::SessionRejected {
                            session_id: Some(req.session_id),
                            error: VoiceHostErrorCode::InvalidRequest,
                            message: p.message.clone(),
                            problems: vec![*p],
                        },
                    );
                    return;
                }
            };

            // 2. Lease shared providers fail-closed (never mock/sine fallback).
            let session_res: Result<
                ActiveSession,
                (VoiceHostErrorCode, String, Vec<ProblemReport>),
            > = match req.mode {
                SessionMode::AgentWork => match factory.lease_agent_work(&req, near_lang, far_lang)
                {
                    Ok(providers) => AgentWorkSession::start(
                        req.session_id.clone(),
                        near_lang,
                        far_lang,
                        req.near_mix_policy,
                        providers,
                        outbound.clone(),
                    )
                    .map(ActiveSession::AgentWork)
                    .map_err(|e| (VoiceHostErrorCode::InternalError, e, Vec::new())),
                    Err(problems) => Err((
                        VoiceHostErrorCode::ModelsNotReady,
                        "required voice models or runtimes are not ready".into(),
                        problems,
                    )),
                },
                SessionMode::CallTranslation | SessionMode::HybridCallAndAgent => {
                    match factory.lease_call_translation(&req, near_lang, far_lang) {
                        Ok(lane_providers) => CallTranslationSession::start(
                            req.session_id.clone(),
                            req.mode == SessionMode::HybridCallAndAgent,
                            req.near_mix_policy,
                            req.far_mix_policy,
                            lane_providers,
                            outbound.clone(),
                        )
                        .map(ActiveSession::CallTranslation)
                        .map_err(|e| (VoiceHostErrorCode::InternalError, e, Vec::new())),
                        Err(problems) => Err((
                            VoiceHostErrorCode::ModelsNotReady,
                            "required call translation models or runtimes are not ready".into(),
                            problems,
                        )),
                    }
                }
            };

            match session_res {
                Ok(session) => {
                    let id = req.session_id.clone();
                    sessions.insert(id.clone(), session);
                    *active_session_id = Some(id.clone());
                    active_sessions_counter.fetch_add(1, Ordering::Relaxed);
                    send_event(
                        outbound,
                        HostEvent::SessionOpened {
                            session_id: id,
                            protocol_version: VOICE_RPC_PROTOCOL_VERSION.to_owned(),
                            baseline_context_tokens: req.baseline_context_tokens,
                            mode: req.mode,
                            sample_rate_hz: VOICE_PCM_SAMPLE_RATE_HZ,
                            frame_ms: 20,
                        },
                    );
                }
                Err((error, message, problems)) => {
                    send_event(
                        outbound,
                        HostEvent::SessionRejected {
                            session_id: Some(req.session_id),
                            error,
                            message,
                            problems,
                        },
                    );
                }
            }
        }
        ClientControl::SessionClose { session_id } => {
            if let Some(session) = sessions.remove(&session_id) {
                session.stop();
                active_sessions_counter.fetch_sub(1, Ordering::Relaxed);
                if active_session_id.as_deref() == Some(session_id.as_str()) {
                    *active_session_id = sessions.keys().next().cloned();
                }
                send_event(
                    outbound,
                    HostEvent::SessionClosed {
                        session_id,
                        reason: "client_closed".into(),
                    },
                );
            } else {
                send_event(
                    outbound,
                    HostEvent::SessionRejected {
                        session_id: Some(session_id),
                        error: VoiceHostErrorCode::SessionNotFound,
                        message: "session not found".into(),
                        problems: Vec::new(),
                    },
                );
            }
        }
        ClientControl::SpeakDelta {
            session_id,
            lane,
            turn_seq,
            text_delta,
            is_final,
        } => {
            if let Some(session) = sessions.get(&session_id) {
                match session {
                    ActiveSession::AgentWork(s) => s.speak_delta(turn_seq, text_delta, is_final),
                    ActiveSession::CallTranslation(s) => {
                        s.speak_hybrid(lane, Some(turn_seq), text_delta, false);
                    }
                }
            } else {
                send_event(
                    outbound,
                    HostEvent::SessionRejected {
                        session_id: Some(session_id),
                        error: VoiceHostErrorCode::SessionNotFound,
                        message: "session not found".into(),
                        problems: Vec::new(),
                    },
                );
            }
        }
        ClientControl::SpeakPrompt {
            session_id,
            lane,
            prompt_id: _,
            text,
            urgent,
        } => {
            if let Some(session) = sessions.get(&session_id) {
                match session {
                    ActiveSession::AgentWork(s) => s.speak_prompt(text, urgent),
                    ActiveSession::CallTranslation(s) => {
                        s.speak_hybrid(lane, None, text, urgent);
                    }
                }
            } else {
                send_event(
                    outbound,
                    HostEvent::SessionRejected {
                        session_id: Some(session_id),
                        error: VoiceHostErrorCode::SessionNotFound,
                        message: "session not found".into(),
                        problems: Vec::new(),
                    },
                );
            }
        }
        ClientControl::CancelSpeak {
            session_id,
            lane,
            turn_seq,
        } => {
            if let Some(session) = sessions.get(&session_id) {
                match session {
                    ActiveSession::AgentWork(s) => s.cancel_speak(turn_seq),
                    ActiveSession::CallTranslation(s) => s.cancel_hybrid(Some(lane), turn_seq),
                }
            } else {
                send_event(
                    outbound,
                    HostEvent::SessionRejected {
                        session_id: Some(session_id),
                        error: VoiceHostErrorCode::SessionNotFound,
                        message: "session not found".into(),
                        problems: Vec::new(),
                    },
                );
            }
        }
        ClientControl::SetMixPolicy {
            session_id,
            lane,
            policy,
        } => {
            if let Some(session) = sessions.get(&session_id) {
                match session {
                    ActiveSession::AgentWork(s) => s.set_mix_policy(policy),
                    ActiveSession::CallTranslation(s) => s.set_mix_policy(lane, policy),
                }
            } else {
                send_event(
                    outbound,
                    HostEvent::SessionRejected {
                        session_id: Some(session_id),
                        error: VoiceHostErrorCode::SessionNotFound,
                        message: "session not found".into(),
                        problems: Vec::new(),
                    },
                );
            }
        }
    }
}

#[cfg(unix)]
fn send_event(outbound: &mpsc::UnboundedSender<VoiceFrame>, event: HostEvent) {
    if let Ok(frame) = VoiceFrame::control_json(0, &event) {
        let _ = outbound.send(frame);
    }
}
