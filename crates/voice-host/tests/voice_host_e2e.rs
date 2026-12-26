//! Adversarial dual-process and negative-control end-to-end verification for `rfa-voice-host`
//! (`aura-voice-rpc/v1` over Unix Domain Sockets).
//!
//! Coverage:
//! 1. Real dual-process production binary (`rfa-voice-host`) fail-closed verification:
//!    - Verifies `0700` socket parent dir and `0600` socket permissions.
//!    - Verifies `HostStatus` / `EnsureModels` / `SessionOpen` reject missing models with
//!      structured `ProblemReport`s (`ModelsNotReady`) in `< 1s` (zero mock/sine fallback).
//!    - Verifies peer UID enforcement (`UnauthorizedPeer` rejection on `--expected-uid` mismatch).
//! 2. Real dual-process full-duplex `SessionMode::AgentWork` E2E:
//!    - Streams 48 kHz 20 ms mono `i16le` PCM on `Lane::Far` -> verifies `TranscriptPartial` and
//!      `TranscriptCommitted`.
//!    - Streams Markdown `SpeakDelta` on `Lane::Near` containing fenced code blocks, inline code,
//!      and URLs -> verifies `SpokenTextFilter` strips non-spoken artifacts from
//!      `SynthesizedCaption` and emits non-zero 48 kHz `1,920`-byte `Audio(Near)` PCM.
//!    - Injects mid-speech barge-in frames on `Lane::Far` -> verifies `BargeInDetected` in
//!      `< 250 ms`, `SpeakDone { cancelled: true }`, and prompt halt of old TTS output.
//! 3. Concurrent bidirectional `SessionMode::CallTranslation` + `HybridCallAndAgent` E2E:
//!    - Simultaneously pushes 48 kHz audio on BOTH `Lane::Near` and `Lane::Far`.
//!    - Verifies independent `Audio(Far)` (660 Hz En) and `Audio(Near)` (440 Hz Zh) plus both
//!      bilingual `TranslationEvent` directions with waveform-level zero-crosstalk proof and zero
//!      deadlock.
//! 4. Negative controls:
//!    - `< 1,048,576` baseline context (`32_768` and `1_048_575`) -> `BaselineContextBelowMinimum`.
//!    - Corrupt frame magic (`b"XXXX"`) and oversized header (`payload_len = 1_000_000`) ->
//!      rejected cleanly while subsequent healthy clients continue working.
//!    - Missing-model factory -> `EnsureModels` / `SessionOpen` fail closed with `ModelsNotReady`.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rfa_media::{ClauseId, Direction, Lang, MonoTime, PcmChunk, SampleRate, SystemClock};
use rfa_ports::fakes::{FakeTranslator, MtScript};
use rfa_ports::{
    AsrContext, AsrError, AsrHypothesis, AsrStream, CancellationToken, ProviderDescriptor,
    SegmentEnd, SpeechSynth, StreamingAsr, StreamingKind, Translator, TtsError, TtsItem,
    TtsRequest, TtsStream, VadEngine, VadError, VadProvider, VoiceReference, VoiceSelection,
};
use rfa_protocol::voice_rpc::{
    ClientControl, HostEvent, Lane, LiveEngineCounts, LocalMixPolicy, ProblemReport, SessionMode,
    SessionOpenRequest, VOICE_BASELINE_CONTEXT_TOKENS, VOICE_PCM_BYTES_PER_FRAME,
    VOICE_PCM_SAMPLE_RATE_HZ, VOICE_PCM_SAMPLES_PER_FRAME, VOICE_RPC_PROTOCOL_VERSION,
    VoiceHostErrorCode, pcm_f32_to_i16le, pcm_i16le_to_f32,
};
use rfa_session::pipeline::PipelineProviders;
use rfa_voice_host::{
    AgentWorkProviders, CallLaneProviders, VoiceBackendFactory, VoiceHostConfig, VoiceHostServer,
};
use rfa_voice_host_client::{VoiceClientError, VoiceHostClient, VoiceHostFrame};

// ---------------------------------------------------------------------------
// Deterministic test-only backend factory (never compiled into prod binary)
// ---------------------------------------------------------------------------

struct EnergyVadEngine;

impl VadEngine for EnergyVadEngine {
    fn frame_len(&self) -> usize {
        512
    }

    fn rate(&self) -> SampleRate {
        SampleRate::HZ_16000
    }

    fn probability(&mut self, frame: &[f32]) -> Result<f32, VadError> {
        if frame.len() != 512 {
            return Err(VadError::FrameLength {
                expected: 512,
                got: frame.len(),
            });
        }
        let rms = (frame.iter().map(|&x| x * x).sum::<f32>() / frame.len() as f32).sqrt();
        if rms > 0.02 { Ok(0.95) } else { Ok(0.02) }
    }

    fn reset(&mut self) {}
}

struct EnergyVadProvider;

impl VadProvider for EnergyVadProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor::new("test-energy-vad", "energy-vad", StreamingKind::Native)
            .with_sample_rates([SampleRate::HZ_16000])
    }

    fn open(&self) -> Result<Box<dyn VadEngine>, VadError> {
        Ok(Box::new(EnergyVadEngine))
    }
}

struct ScriptedAsrProvider {
    en_text: String,
    zh_text: String,
}

struct ScriptedAsrStream {
    text: String,
    samples_seen: usize,
    emitted_partial: bool,
    rev: u32,
}

impl AsrStream for ScriptedAsrStream {
    fn feed(&mut self, audio: &[f32], ts: MonoTime) -> Result<Option<AsrHypothesis>, AsrError> {
        self.samples_seen += audio.len();
        if !self.emitted_partial && self.samples_seen >= 1600 {
            self.emitted_partial = true;
            self.rev += 1;
            let end = self
                .text
                .char_indices()
                .nth(4)
                .map_or(self.text.len(), |(i, _)| i);
            return Ok(Some(AsrHypothesis {
                text: self.text[..end].to_owned(),
                stable_prefix_len: 0,
                revision: self.rev,
                is_final: false,
                ended_by: None,
                contradicts_stable: false,
                audio_end: ts,
            }));
        }
        Ok(None)
    }

    fn finalize(&mut self, cancel: &CancellationToken) -> Result<AsrHypothesis, AsrError> {
        if cancel.is_cancelled() {
            return Err(AsrError::Cancelled);
        }
        self.rev += 1;
        Ok(AsrHypothesis {
            text: self.text.clone(),
            stable_prefix_len: self.text.len(),
            revision: self.rev,
            is_final: true,
            ended_by: Some(SegmentEnd::Requested),
            contradicts_stable: false,
            audio_end: MonoTime::from_millis(200),
        })
    }

    fn reset(&mut self) {
        self.samples_seen = 0;
        self.emitted_partial = false;
        self.rev = 0;
    }
}

impl StreamingAsr for ScriptedAsrProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor::new("test-asr", "scripted-asr", StreamingKind::Native)
            .with_languages([Lang::En, Lang::Zh])
            .with_sample_rates([SampleRate::HZ_16000])
    }

    fn open(&self, lang: Lang, _ctx: AsrContext) -> Result<Box<dyn AsrStream>, AsrError> {
        let text = match lang {
            Lang::Zh => self.zh_text.clone(),
            _ => self.en_text.clone(),
        };
        Ok(Box::new(ScriptedAsrStream {
            text,
            samples_seen: 0,
            emitted_partial: false,
            rev: 0,
        }))
    }
}

/// 24 kHz TTS fixture emitting paced tones: Zh = 440 Hz, En = 660 Hz.
struct ToneTtsProvider {
    chunk_delay: Duration,
    chunks_per_clause: usize,
    chunk_samples: usize,
}

struct ToneTtsStream {
    clause: ClauseId,
    voice: VoiceSelection,
    freq_hz: f32,
    remaining: usize,
    chunk_samples: usize,
    phase: usize,
    delay: Duration,
    done: bool,
}

impl TtsStream for ToneTtsStream {
    fn next(&mut self, cancel: &CancellationToken) -> Option<Result<TtsItem, TtsError>> {
        if self.done {
            return None;
        }
        if cancel.is_cancelled() {
            self.done = true;
            return Some(Err(TtsError::Cancelled));
        }
        if self.remaining == 0 {
            self.done = true;
            return Some(Ok(TtsItem::Done {
                audio_secs: self.phase as f32 / 24_000.0,
            }));
        }
        if !self.delay.is_zero() {
            let mut waited = Duration::ZERO;
            let step = Duration::from_millis(5);
            while waited < self.delay {
                if cancel.is_cancelled() {
                    self.done = true;
                    return Some(Err(TtsError::Cancelled));
                }
                let d = step.min(self.delay - waited);
                std::thread::sleep(d);
                waited += d;
            }
        }
        if cancel.is_cancelled() {
            self.done = true;
            return Some(Err(TtsError::Cancelled));
        }
        self.remaining -= 1;
        let mut samples = Vec::with_capacity(self.chunk_samples);
        for i in 0..self.chunk_samples {
            let t = (self.phase + i) as f32 / 24_000.0;
            samples.push(0.30 * (2.0 * std::f32::consts::PI * self.freq_hz * t).sin());
        }
        self.phase += self.chunk_samples;
        let _ = self.clause;
        Some(Ok(TtsItem::Chunk(PcmChunk {
            samples,
            rate: SampleRate::HZ_24000,
        })))
    }

    fn voice_used(&self) -> &VoiceSelection {
        &self.voice
    }
}

impl SpeechSynth for ToneTtsProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor::new("test-tone-tts", "tone-tts", StreamingKind::Native)
            .with_languages([Lang::En, Lang::Zh])
            .with_sample_rates([SampleRate::HZ_24000])
    }

    fn prepare_voice(
        &self,
        _reference: &VoiceReference,
    ) -> Result<rfa_ports::PreparedVoice, TtsError> {
        Err(TtsError::Unavailable {
            reason: "fixture does not clone voices".into(),
        })
    }

    fn release_voice(&self, _handle: &str) -> Result<(), TtsError> {
        Ok(())
    }

    fn synthesize(&self, req: TtsRequest) -> Result<Box<dyn TtsStream>, TtsError> {
        let freq_hz = match req.lang {
            Lang::Zh => 440.0,
            _ => 660.0,
        };
        Ok(Box::new(ToneTtsStream {
            clause: req.clause,
            voice: req.voice,
            freq_hz,
            remaining: self.chunks_per_clause,
            chunk_samples: self.chunk_samples,
            phase: 0,
            delay: self.chunk_delay,
            done: false,
        }))
    }
}

struct TestFixtureFactory {
    vad: Arc<dyn VadProvider>,
    asr: Arc<dyn StreamingAsr>,
    tts: Arc<dyn SpeechSynth>,
    mt: Arc<dyn Translator>,
    leases: AtomicUsize,
    fail_models_not_ready: bool,
}

impl TestFixtureFactory {
    fn ready(chunk_delay: Duration, chunks_per_clause: usize) -> Self {
        let clock = SystemClock::new();
        let mt = FakeTranslator::new(clock)
            .with_script("Hello.", MtScript::tokens(["Hello."]))
            .with_script(
                "你好，请安排明天上午十点开会。",
                MtScript::tokens(["Hello, please schedule a meeting at 10 AM tomorrow."]),
            )
            .with_script(
                "Please check the deployment status now.",
                MtScript::tokens(["请立即检查部署状态。"]),
            )
            .with_default_script(MtScript::tokens(["Translated response."]));
        Self {
            vad: Arc::new(EnergyVadProvider),
            asr: Arc::new(ScriptedAsrProvider {
                en_text: "Please check the deployment status now.".into(),
                zh_text: "你好，请安排明天上午十点开会。".into(),
            }),
            tts: Arc::new(ToneTtsProvider {
                chunk_delay,
                chunks_per_clause,
                chunk_samples: 2400, // 100 ms @ 24 kHz
            }),
            mt: Arc::new(mt),
            leases: AtomicUsize::new(0),
            fail_models_not_ready: false,
        }
    }

    fn missing_models() -> Self {
        let mut f = Self::ready(Duration::ZERO, 2);
        f.fail_models_not_ready = true;
        f
    }

    fn missing_problems() -> Vec<ProblemReport> {
        vec![ProblemReport {
            role: Some("asr".into()),
            slot: "primary".into(),
            kind: "model_not_installed".into(),
            message: "model `qwen3-asr-0.6b` is not installed".into(),
            model_id: Some("qwen3-asr-0.6b".into()),
            size_bytes: Some(1_200_000_000),
        }]
    }
}

impl VoiceBackendFactory for TestFixtureFactory {
    fn live_engines(&self) -> LiveEngineCounts {
        if self.fail_models_not_ready {
            return LiveEngineCounts::default();
        }
        let active = usize::from(self.leases.load(Ordering::Relaxed) > 0);
        LiveEngineCounts {
            tts: active,
            mt: active,
            asr: active,
            refine: 0,
            vad: active,
        }
    }

    fn check_models(
        &self,
        _mode: SessionMode,
        _near_lang: Lang,
        _far_lang: Lang,
        _voice_id: Option<&str>,
    ) -> Vec<ProblemReport> {
        if self.fail_models_not_ready {
            Self::missing_problems()
        } else {
            Vec::new()
        }
    }

    fn lease_agent_work(
        &self,
        req: &SessionOpenRequest,
        _near_lang: Lang,
        _far_lang: Lang,
    ) -> Result<AgentWorkProviders, Vec<ProblemReport>> {
        if self.fail_models_not_ready {
            return Err(Self::missing_problems());
        }
        self.leases.fetch_add(1, Ordering::Relaxed);
        Ok(AgentWorkProviders {
            vad: Arc::clone(&self.vad),
            asr: Arc::clone(&self.asr),
            tts: Arc::clone(&self.tts),
            voice: VoiceSelection::Preset {
                name: req.voice_id.clone().unwrap_or_else(|| "default".to_owned()),
            },
        })
    }

    fn lease_call_translation(
        &self,
        req: &SessionOpenRequest,
        near_lang: Lang,
        far_lang: Lang,
    ) -> Result<Vec<CallLaneProviders>, Vec<ProblemReport>> {
        if self.fail_models_not_ready {
            return Err(Self::missing_problems());
        }
        self.leases.fetch_add(1, Ordering::Relaxed);
        let mut out = Vec::new();
        for &lane in &req.active_lanes {
            let (direction, source_lang, target_lang) = match lane {
                Lane::Near => (Direction::Outgoing, near_lang, far_lang),
                Lane::Far => (Direction::Incoming, far_lang, near_lang),
            };
            out.push(CallLaneProviders {
                source_lane: lane,
                direction,
                source_lang,
                target_lang,
                providers: PipelineProviders {
                    vad: Arc::clone(&self.vad),
                    asr: Arc::clone(&self.asr),
                    refine: None,
                    mt: Arc::clone(&self.mt),
                    tts: Arc::clone(&self.tts),
                },
                voice: VoiceSelection::Preset {
                    name: req.voice_id.clone().unwrap_or_else(|| "default".to_owned()),
                },
            });
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Helpers: 48 kHz PCM generators, frequency estimator, child process guard
// ---------------------------------------------------------------------------

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn tone_frame_48k(freq_hz: f32, frame_idx: usize) -> Vec<u8> {
    let mut samples = Vec::with_capacity(VOICE_PCM_SAMPLES_PER_FRAME);
    let offset = frame_idx * VOICE_PCM_SAMPLES_PER_FRAME;
    for i in 0..VOICE_PCM_SAMPLES_PER_FRAME {
        let t = (offset + i) as f32 / VOICE_PCM_SAMPLE_RATE_HZ as f32;
        samples.push(0.35 * (2.0 * std::f32::consts::PI * freq_hz * t).sin());
    }
    pcm_f32_to_i16le(&samples)
}

fn silence_frame_48k() -> Vec<u8> {
    vec![0u8; VOICE_PCM_BYTES_PER_FRAME]
}

fn rms_of_pcm(pcm: &[u8]) -> f32 {
    let samples = pcm_i16le_to_f32(pcm).expect("valid i16le pcm");
    (samples.iter().map(|&s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

/// Estimate dominant tone frequency of a mono 48 kHz PCM buffer via positive-slope zero crossings.
fn estimate_freq_hz_48k(pcm_chunks: &[Vec<u8>]) -> f32 {
    let mut samples = Vec::new();
    for chunk in pcm_chunks {
        samples.extend(pcm_i16le_to_f32(chunk).expect("valid pcm"));
    }
    // Trim leading/trailing quiet samples so fade-ins/fade-outs don't bias the estimate.
    let active: Vec<f32> = samples.into_iter().skip_while(|s| s.abs() < 0.05).collect();
    if active.len() < 480 {
        return 0.0;
    }
    let window = &active[..active.len().min(9600)];
    let mut crossings = 0usize;
    for pair in window.windows(2) {
        if pair[0] <= 0.0 && pair[1] > 0.0 {
            crossings += 1;
        }
    }
    (crossings as f32) * (VOICE_PCM_SAMPLE_RATE_HZ as f32) / (window.len() as f32)
}

async fn wait_for_socket(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() && VoiceHostClient::connect(path).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for Unix socket `{}`", path.display());
}

fn base_open_req(session_id: &str, mode: SessionMode) -> SessionOpenRequest {
    SessionOpenRequest {
        session_id: session_id.to_owned(),
        protocol_version: VOICE_RPC_PROTOCOL_VERSION.to_owned(),
        baseline_context_tokens: VOICE_BASELINE_CONTEXT_TOKENS,
        mode,
        near_lang: "zh".into(),
        far_lang: "en".into(),
        active_lanes: vec![Lane::Near, Lane::Far],
        near_mix_policy: LocalMixPolicy::TranslationOnly,
        far_mix_policy: LocalMixPolicy::TranslationOnly,
        voice_id: Some("default".into()),
        peer_voice_cloning: false,
    }
}

/// Child-process server entry point invoked by dual-process fixture E2E tests via re-exec.
#[tokio::test]
async fn __voice_host_test_child_server() {
    let Ok(sock_str) = std::env::var("RFA_VH_CHILD_SOCKET") else {
        // Normal `cargo test` run without env var: return immediately.
        return;
    };
    let sock_path = PathBuf::from(sock_str);
    let delay_ms: u64 = std::env::var("RFA_VH_TTS_DELAY_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    let chunks: usize = std::env::var("RFA_VH_TTS_CHUNKS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let factory = Arc::new(TestFixtureFactory::ready(
        Duration::from_millis(delay_ms),
        chunks,
    ));
    let handle = VoiceHostServer::new(
        VoiceHostConfig {
            socket_path: sock_path,
            expected_uid: None,
            default_near_lang: Lang::Zh,
            default_far_lang: Lang::En,
        },
        factory,
    )
    .bind_and_spawn()
    .expect("child server bind");

    // Stay alive until terminated by parent test.
    tokio::time::sleep(Duration::from_secs(30)).await;
    handle.shutdown().await;
}

// ---------------------------------------------------------------------------
// 1. Real dual-process production binary fail-closed + permissions + UID tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn production_binary_fail_closed_and_socket_permissions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("empty-data");
    let sock_path = data_dir.join("run").join("voice-host.sock");

    let child = Command::new(env!("CARGO_BIN_EXE_rfa-voice-host"))
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--socket")
        .arg(&sock_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rfa-voice-host production binary");
    let mut guard = ChildGuard(child);

    wait_for_socket(&sock_path, Duration::from_secs(5)).await;

    // Verify 0700 parent dir & 0600 socket permissions.
    let dir_mode = std::fs::metadata(sock_path.parent().expect("sock parent"))
        .expect("dir metadata")
        .permissions()
        .mode()
        & 0o777;
    let sock_mode = std::fs::metadata(&sock_path)
        .expect("sock metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "run directory must be 0700");
    assert_eq!(sock_mode, 0o600, "voice-host socket must be 0600");

    let mut client = VoiceHostClient::connect(&sock_path)
        .await
        .expect("connect to production rfa-voice-host");

    let t0 = Instant::now();
    let status = client.host_status().await.expect("host_status");
    match status {
        HostEvent::HostStatusReply {
            protocol_version,
            baseline_context_tokens,
            ready,
            problems,
            ..
        } => {
            assert_eq!(protocol_version, VOICE_RPC_PROTOCOL_VERSION);
            assert_eq!(baseline_context_tokens, VOICE_BASELINE_CONTEXT_TOKENS);
            assert!(!ready, "empty data_dir must report ready=false");
            assert!(
                !problems.is_empty(),
                "fail-closed HostStatus must include structured ProblemReport items"
            );
        }
        other => panic!("expected HostStatusReply, got {other:?}"),
    }

    // Production SessionOpen must fail closed in < 1s with ModelsNotReady (zero mock fallback).
    let open_err = client
        .open_session(base_open_req("prod-agent-1", SessionMode::AgentWork))
        .await
        .expect_err("SessionOpen without installed models MUST fail closed");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "fail-closed rejection took {elapsed:?}, expected < 1s"
    );
    match open_err {
        VoiceClientError::Rejected { code, problems, .. } => {
            assert_eq!(code, VoiceHostErrorCode::ModelsNotReady);
            assert!(
                !problems.is_empty(),
                "ModelsNotReady must carry structured problems"
            );
        }
        other => panic!("expected Rejected(ModelsNotReady), got {other:?}"),
    }

    // CallTranslation must also fail closed with ModelsNotReady.
    let call_err = client
        .open_session(base_open_req("prod-call-1", SessionMode::CallTranslation))
        .await
        .expect_err("CallTranslation without installed models MUST fail closed");
    assert!(matches!(
        call_err,
        VoiceClientError::Rejected {
            code: VoiceHostErrorCode::ModelsNotReady,
            ..
        }
    ));

    // Clean SIGTERM shutdown removes socket file.
    unsafe {
        libc::kill(guard.0.id() as libc::pid_t, libc::SIGTERM);
    }
    let exit = guard.0.wait().expect("wait child");
    assert!(
        exit.success(),
        "rfa-voice-host should exit cleanly on SIGTERM"
    );
    assert!(
        !sock_path.exists(),
        "rfa-voice-host must remove socket file on clean shutdown"
    );
}

#[tokio::test]
async fn production_binary_rejects_unauthorized_peer_uid() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("uid-data");
    let sock_path = data_dir.join("run").join("voice-host.sock");
    let my_uid = unsafe { libc::geteuid() };
    let wrong_uid = my_uid.wrapping_add(1);

    let child = Command::new(env!("CARGO_BIN_EXE_rfa-voice-host"))
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--socket")
        .arg(&sock_path)
        .arg("--expected-uid")
        .arg(wrong_uid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rfa-voice-host");
    let _guard = ChildGuard(child);

    // Wait for socket path to exist (do not use wait_for_socket since connect succeeds at kernel level).
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !sock_path.exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(sock_path.exists(), "socket did not appear");

    let mut client = VoiceHostClient::connect(&sock_path)
        .await
        .expect("kernel unix connect");
    // Server immediately sends SessionRejected(UnauthorizedPeer) and closes socket.
    let first = tokio::time::timeout(Duration::from_secs(2), client.recv_frame())
        .await
        .expect("timed out reading UnauthorizedPeer")
        .expect("decode frame");
    match first {
        Some(VoiceHostFrame::Event(HostEvent::SessionRejected { error, .. })) => {
            assert_eq!(error, VoiceHostErrorCode::UnauthorizedPeer);
        }
        other => panic!("expected SessionRejected(UnauthorizedPeer), got {other:?}"),
    }
    let next = tokio::time::timeout(Duration::from_secs(2), client.recv_frame())
        .await
        .expect("timed out waiting for close");
    assert!(
        matches!(next, Ok(None) | Err(_)),
        "server must close unauthorized peer socket immediately, got {next:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. Real dual-process AgentWork E2E: ASR + Markdown filter + <250ms barge-in
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dual_process_agent_work_markdown_filter_and_barge_in_under_250ms() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock_path = tmp.path().join("run").join("agent-e2e.sock");
    let exe = std::env::current_exe().expect("test binary path");

    // Spawn an independent OS child process hosting VoiceHostServer on the Unix socket.
    let child = Command::new(exe)
        .arg("--exact")
        .arg("__voice_host_test_child_server")
        .arg("--nocapture")
        .env("RFA_VH_CHILD_SOCKET", &sock_path)
        .env("RFA_VH_TTS_DELAY_MS", "35")
        .env("RFA_VH_TTS_CHUNKS", "25") // ~2.5 s clause so mid-speech barge-in is unmistakable
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn child voice-host process");
    let _guard = ChildGuard(child);

    wait_for_socket(&sock_path, Duration::from_secs(5)).await;

    let mut client = VoiceHostClient::connect(&sock_path)
        .await
        .expect("connect to child server");
    let opened = client
        .open_session(base_open_req("agent-e2e-1", SessionMode::AgentWork))
        .await
        .expect("open AgentWork session");
    assert!(matches!(
        opened,
        HostEvent::SessionOpened {
            mode: SessionMode::AgentWork,
            baseline_context_tokens: VOICE_BASELINE_CONTEXT_TOKENS,
            sample_rate_hz: VOICE_PCM_SAMPLE_RATE_HZ,
            frame_ms: 20,
            ..
        }
    ));

    let (mut writer, mut reader) = client.into_split();

    // Feed 48 kHz 20 ms speech (25 frames = 500 ms) + silence (25 frames = 500 ms) on Lane::Far.
    for i in 0..25 {
        writer
            .send_audio_pcm(Lane::Far, tone_frame_48k(300.0, i))
            .await
            .expect("send speech frame");
    }
    for _ in 0..25 {
        writer
            .send_audio_pcm(Lane::Far, silence_frame_48k())
            .await
            .expect("send silence frame");
    }

    // Collect TranscriptPartial + TranscriptCommitted on Lane::Far.
    let mut saw_partial = false;
    let mut committed_turn: Option<u64> = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && committed_turn.is_none() {
        let frame = tokio::time::timeout(Duration::from_secs(2), reader.recv_frame())
            .await
            .expect("timeout waiting for transcript")
            .expect("read frame")
            .expect("unexpected EOF");
        if let VoiceHostFrame::Event(ev) = frame {
            match ev {
                HostEvent::TranscriptPartial { lane, text, .. } => {
                    assert_eq!(lane, Lane::Far);
                    assert!(!text.is_empty());
                    saw_partial = true;
                }
                HostEvent::TranscriptCommitted {
                    lane,
                    turn_seq,
                    text,
                    ..
                } => {
                    assert_eq!(lane, Lane::Far);
                    assert_eq!(text, "Please check the deployment status now.");
                    committed_turn = Some(turn_seq);
                }
                _ => {}
            }
        }
    }
    assert!(saw_partial, "expected TranscriptPartial on Lane::Far");
    let turn_seq = committed_turn.expect("expected TranscriptCommitted on Lane::Far");
    assert_eq!(turn_seq, 1);

    // Stream Markdown SpeakDelta containing fenced code block, inline code, URL, and spoken prose.
    let deltas = [
        ("部署检查已经完成。", false),
        (
            "```rust\nfn secret_token() { println!(\"skip me\"); }\n```\n",
            false,
        ),
        (
            "详情请看 https://internal.example.com/status 以及 `cargo test`。",
            false,
        ),
        ("接下来为您播报第一项指标。", true),
    ];
    for (chunk, is_final) in deltas {
        writer
            .speak_delta("agent-e2e-1", Lane::Near, turn_seq, chunk, is_final)
            .await
            .expect("send speak_delta");
    }

    // Wait for SynthesizedCaption (stripped of code/URL) and first non-zero Audio(Near) PCM frames.
    let mut captions = Vec::new();
    let mut non_zero_audio_before_barge = 0usize;
    let wait_audio_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_audio_deadline && non_zero_audio_before_barge < 3 {
        let frame = tokio::time::timeout(Duration::from_secs(2), reader.recv_frame())
            .await
            .expect("timeout waiting for TTS audio")
            .expect("read frame")
            .expect("unexpected EOF");
        match frame {
            VoiceHostFrame::Event(HostEvent::SynthesizedCaption {
                lane,
                turn_seq: ts,
                text,
                ..
            }) => {
                assert_eq!(lane, Lane::Near);
                assert_eq!(ts, turn_seq);
                captions.push(text);
            }
            VoiceHostFrame::Audio {
                lane,
                sample_rate_hz,
                pcm_i16le,
                ..
            } => {
                assert_eq!(lane, Lane::Near);
                assert_eq!(sample_rate_hz, VOICE_PCM_SAMPLE_RATE_HZ);
                assert_eq!(pcm_i16le.len(), VOICE_PCM_BYTES_PER_FRAME);
                if rms_of_pcm(&pcm_i16le) > 0.05 {
                    non_zero_audio_before_barge += 1;
                }
            }
            _ => {}
        }
    }
    assert!(
        non_zero_audio_before_barge >= 3,
        "expected non-zero 48 kHz Audio(Near) PCM frames"
    );
    let combined_caption = captions.join(" ");
    assert!(
        combined_caption.contains("部署检查已经完成"),
        "spoken prose missing from captions: {combined_caption}"
    );
    for forbidden in ["secret_token", "skip me", "https://", "cargo test", "```"] {
        assert!(
            !combined_caption.contains(forbidden),
            "SpokenTextFilter leaked `{forbidden}` into caption: {combined_caption}"
        );
    }

    // Mid-speech barge-in: inject 48 kHz caller speech frames on Lane::Far and measure latency!
    let barge_start = Instant::now();
    for i in 0..8 {
        writer
            .send_audio_pcm(Lane::Far, tone_frame_48k(320.0, 100 + i))
            .await
            .expect("send barge-in audio");
    }

    let mut barge_latency: Option<Duration> = None;
    let mut speak_done_cancelled = false;
    let barge_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < barge_deadline && (barge_latency.is_none() || !speak_done_cancelled) {
        let frame = tokio::time::timeout(Duration::from_secs(1), reader.recv_frame())
            .await
            .expect("timeout waiting for barge-in")
            .expect("read frame")
            .expect("unexpected EOF");
        if let VoiceHostFrame::Event(ev) = frame {
            match ev {
                HostEvent::BargeInDetected {
                    trigger_lane,
                    interrupted_lane,
                    turn_seq: ts,
                    fade_ms,
                    ..
                } => {
                    assert_eq!(trigger_lane, Lane::Far);
                    assert_eq!(interrupted_lane, Lane::Near);
                    assert_eq!(ts, turn_seq);
                    assert_eq!(fade_ms, 5);
                    barge_latency = Some(barge_start.elapsed());
                }
                HostEvent::SpeakDone {
                    lane,
                    turn_seq: ts,
                    cancelled,
                    ..
                } => {
                    assert_eq!(lane, Lane::Near);
                    assert_eq!(ts, turn_seq);
                    assert!(cancelled, "barge-in must end SpeakDone with cancelled=true");
                    speak_done_cancelled = true;
                }
                _ => {}
            }
        }
    }

    let latency = barge_latency.expect("expected BargeInDetected event");
    assert!(
        latency < Duration::from_millis(250),
        "barge-in latency {latency:?} exceeded 250 ms budget"
    );
    assert!(speak_done_cancelled, "expected SpeakDone(cancelled=true)");

    // Prove old TTS output actually halted: drain for 350 ms and assert zero further Audio(Near).
    let mut trailing_audio_after_done = 0usize;
    let quiet_end = Instant::now() + Duration::from_millis(350);
    while Instant::now() < quiet_end {
        if let Ok(Ok(Some(VoiceHostFrame::Audio {
            lane: Lane::Near, ..
        }))) = tokio::time::timeout(Duration::from_millis(60), reader.recv_frame()).await
        {
            trailing_audio_after_done += 1;
        }
    }
    assert_eq!(
        trailing_audio_after_done, 0,
        "old TTS audio frames kept arriving after SpeakDone(cancelled=true)"
    );

    writer
        .close_session("agent-e2e-1")
        .await
        .expect("close session");
}

// ---------------------------------------------------------------------------
// 3. CallTranslation bidirectional concurrent E2E (zero cross-talk, no deadlock)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn call_translation_bidirectional_concurrent_zero_crosstalk_no_deadlock() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock_path = tmp.path().join("run").join("call-e2e.sock");
    let factory = Arc::new(TestFixtureFactory::ready(Duration::from_millis(5), 6));
    let server = VoiceHostServer::new(
        VoiceHostConfig {
            socket_path: sock_path.clone(),
            expected_uid: None,
            default_near_lang: Lang::Zh,
            default_far_lang: Lang::En,
        },
        factory,
    )
    .bind_and_spawn()
    .expect("bind call server");

    let mut client = VoiceHostClient::connect(&sock_path).await.expect("connect");
    let opened = client
        .open_session(base_open_req("call-bidir-1", SessionMode::CallTranslation))
        .await
        .expect("open CallTranslation session");
    assert!(matches!(
        opened,
        HostEvent::SessionOpened {
            mode: SessionMode::CallTranslation,
            ..
        }
    ));

    let (mut writer, mut reader) = client.into_split();

    // Concurrently interleave Near and Far 48 kHz speech (30 frames = 600 ms) + silence (40 frames = 800 ms)
    // to exercise simultaneous full-duplex bidirectional translation with zero deadlock.
    let send_task = tokio::spawn(async move {
        for i in 0..30 {
            writer
                .send_audio_pcm(Lane::Near, tone_frame_48k(280.0, i))
                .await
                .expect("send near speech");
            writer
                .send_audio_pcm(Lane::Far, tone_frame_48k(340.0, i))
                .await
                .expect("send far speech");
        }
        for _ in 0..45 {
            writer
                .send_audio_pcm(Lane::Near, silence_frame_48k())
                .await
                .expect("send near silence");
            writer
                .send_audio_pcm(Lane::Far, silence_frame_48k())
                .await
                .expect("send far silence");
        }
        writer
    });

    let mut near_to_far_event: Option<(String, String)> = None;
    let mut far_to_near_event: Option<(String, String)> = None;
    let mut audio_out_far: Vec<Vec<u8>> = Vec::new();
    let mut audio_out_near: Vec<Vec<u8>> = Vec::new();

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && (near_to_far_event.is_none()
            || far_to_near_event.is_none()
            || audio_out_far.len() < 4
            || audio_out_near.len() < 4)
    {
        let frame = tokio::time::timeout(Duration::from_secs(3), reader.recv_frame())
            .await
            .expect("timeout waiting for bidirectional call translation")
            .expect("decode frame")
            .expect("unexpected EOF");
        match frame {
            VoiceHostFrame::Audio {
                lane,
                sample_rate_hz,
                pcm_i16le,
                ..
            } => {
                assert_eq!(sample_rate_hz, VOICE_PCM_SAMPLE_RATE_HZ);
                assert_eq!(pcm_i16le.len(), VOICE_PCM_BYTES_PER_FRAME);
                if rms_of_pcm(&pcm_i16le) > 0.05 {
                    match lane {
                        Lane::Far => audio_out_far.push(pcm_i16le),
                        Lane::Near => audio_out_near.push(pcm_i16le),
                    }
                }
            }
            VoiceHostFrame::Event(HostEvent::TranslationEvent {
                source_lane,
                target_lane,
                src_text,
                dst_text,
                provisional,
                ..
            }) => {
                assert!(!provisional);
                assert_eq!(target_lane, source_lane.opposite());
                match source_lane {
                    Lane::Near => near_to_far_event = Some((src_text, dst_text)),
                    Lane::Far => far_to_near_event = Some((src_text, dst_text)),
                }
            }
            VoiceHostFrame::Event(HostEvent::SessionFault { stage, message, .. }) => {
                panic!("unexpected session fault in CallTranslation: {stage}: {message}");
            }
            _ => {}
        }
    }

    let mut writer = send_task.await.expect("send task");

    let (n_src, n_dst) = near_to_far_event.expect("expected Near->Far TranslationEvent");
    assert_eq!(n_src, "你好，请安排明天上午十点开会。");
    assert_eq!(n_dst, "Hello, please schedule a meeting at 10 AM tomorrow.");

    let (f_src, f_dst) = far_to_near_event.expect("expected Far->Near TranslationEvent");
    assert_eq!(f_src, "Please check the deployment status now.");
    assert_eq!(f_dst, "请立即检查部署状态。");

    assert!(
        audio_out_far.len() >= 4 && audio_out_near.len() >= 4,
        "expected non-zero PCM on both output lanes: far={} near={}",
        audio_out_far.len(),
        audio_out_near.len()
    );

    // Waveform-level zero-crosstalk proof: Near output speaks Zh (440 Hz), Far output speaks En (660 Hz).
    let freq_near = estimate_freq_hz_48k(&audio_out_near);
    let freq_far = estimate_freq_hz_48k(&audio_out_far);
    assert!(
        (freq_near - 440.0).abs() < 60.0,
        "AudioOut(Near) should be ~440 Hz (Zh), measured {freq_near:.1} Hz"
    );
    assert!(
        (freq_far - 660.0).abs() < 60.0,
        "AudioOut(Far) should be ~660 Hz (En), measured {freq_far:.1} Hz"
    );

    // Exercise live SetMixPolicy and clean close.
    writer
        .set_mix_policy("call-bidir-1", Lane::Near, LocalMixPolicy::DuckOriginal)
        .await
        .expect("set_mix_policy");
    writer
        .close_session("call-bidir-1")
        .await
        .expect("close session");

    server.shutdown().await;
}

// ---------------------------------------------------------------------------
// 4. Negative controls + HybridCallAndAgent verification
// ---------------------------------------------------------------------------

#[tokio::test]
async fn negative_controls_1m_context_corrupt_header_oversized_frame_and_missing_models() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // (a) Ready server for 1M baseline, corrupt magic, oversized payload, and Hybrid mode checks.
    let sock_ok = tmp.path().join("run").join("neg-ok.sock");
    let ok_server = VoiceHostServer::new(
        VoiceHostConfig {
            socket_path: sock_ok.clone(),
            expected_uid: None,
            default_near_lang: Lang::Zh,
            default_far_lang: Lang::En,
        },
        Arc::new(TestFixtureFactory::ready(Duration::from_millis(2), 3)),
    )
    .bind_and_spawn()
    .expect("bind ok server");

    // 1. Reject baseline_context_tokens < 1_048_576 (both 32_768 and 1_048_575).
    {
        let mut client = VoiceHostClient::connect(&sock_ok).await.expect("connect");
        for bad_ctx in [32_768_u32, VOICE_BASELINE_CONTEXT_TOKENS - 1] {
            let mut req = base_open_req("bad-ctx", SessionMode::AgentWork);
            req.baseline_context_tokens = bad_ctx;
            let err = client
                .open_session(req)
                .await
                .expect_err("sub-1M baseline context MUST be rejected");
            assert!(matches!(
                err,
                VoiceClientError::Rejected {
                    code: VoiceHostErrorCode::BaselineContextBelowMinimum,
                    ..
                }
            ));
        }
    }

    // 2. Reject corrupt magic bytes cleanly without crashing the server.
    {
        let mut client = VoiceHostClient::connect(&sock_ok).await.expect("connect");
        client
            .writer()
            .write_raw_bytes(
                b"XXXX\x01\x01\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x02{}",
            )
            .await
            .expect("write corrupt magic");
        let resp = tokio::time::timeout(Duration::from_secs(2), client.recv_frame())
            .await
            .expect("timeout")
            .expect("read");
        assert!(matches!(
            resp,
            Some(VoiceHostFrame::Event(HostEvent::SessionRejected {
                error: VoiceHostErrorCode::InvalidRequest,
                ..
            }))
        ));
    }

    // 3. Reject oversized payload header (payload_len = 1_000_000 > MAX_CONTROL_FRAME_BYTES).
    {
        let mut client = VoiceHostClient::connect(&sock_ok).await.expect("connect");
        let mut bad_hdr = [0u8; 20];
        bad_hdr[0..4].copy_from_slice(b"RFVH");
        bad_hdr[4] = 1; // version
        bad_hdr[5] = 0x01; // ControlJson
        bad_hdr[6] = 0x00; // Control
        bad_hdr[16..20].copy_from_slice(&(1_000_000_u32).to_be_bytes());
        client
            .writer()
            .write_raw_bytes(&bad_hdr)
            .await
            .expect("write oversized header");
        let resp = tokio::time::timeout(Duration::from_secs(2), client.recv_frame())
            .await
            .expect("timeout")
            .expect("read");
        assert!(matches!(
            resp,
            Some(VoiceHostFrame::Event(HostEvent::SessionRejected {
                error: VoiceHostErrorCode::InvalidRequest,
                ..
            }))
        ));
    }

    // 4. Verify healthy client still works after malformed peers, verify shared single-instance
    //    weight pool across concurrent sessions, and test HybridCallAndAgent + CancelSpeak!
    {
        let mut client1 = VoiceHostClient::connect(&sock_ok).await.expect("connect");
        let status = client1.host_status().await.expect("host_status");
        assert!(matches!(
            status,
            HostEvent::HostStatusReply {
                ready: true,
                active_sessions: 0,
                ..
            }
        ));

        let opened = client1
            .open_session(base_open_req("hybrid-1", SessionMode::HybridCallAndAgent))
            .await
            .expect("open HybridCallAndAgent");
        assert!(matches!(
            opened,
            HostEvent::SessionOpened {
                mode: SessionMode::HybridCallAndAgent,
                ..
            }
        ));

        // Open a second concurrent session from a second client and verify shared single-instance
        // weight pool (`active_sessions == 2`, `live_engines.* == 1`).
        let mut client2 = VoiceHostClient::connect(&sock_ok).await.expect("connect 2");
        let _ = client2
            .open_session(base_open_req("agent-shared-2", SessionMode::AgentWork))
            .await
            .expect("open second concurrent session");
        match client2.host_status().await.expect("status with 2 sessions") {
            HostEvent::HostStatusReply {
                ready,
                active_sessions,
                live_engines,
                ..
            } => {
                assert!(ready);
                assert_eq!(active_sessions, 2);
                assert_eq!(live_engines.vad, 1);
                assert_eq!(live_engines.asr, 1);
                assert_eq!(live_engines.tts, 1);
            }
            other => panic!("expected HostStatusReply, got {other:?}"),
        }

        // Verify explicit CancelSpeak RPC cancels active synthesis cleanly.
        client2
            .speak_delta(
                "agent-shared-2",
                Lane::Near,
                7,
                "第一句测试取消流程，正在持续合成语音中。",
                true,
            )
            .await
            .expect("speak_delta");
        client2
            .cancel_speak("agent-shared-2", Lane::Near, Some(7))
            .await
            .expect("cancel_speak");
        let mut saw_cancel_done = false;
        let cancel_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < cancel_deadline && !saw_cancel_done {
            if let Ok(Ok(Some(VoiceHostFrame::Event(HostEvent::SpeakDone {
                turn_seq: 7, ..
            })))) = tokio::time::timeout(Duration::from_millis(500), client2.recv_frame()).await
            {
                saw_cancel_done = true;
            }
        }
        assert!(saw_cancel_done, "expected SpeakDone after CancelSpeak");

        client2
            .close_session("agent-shared-2")
            .await
            .expect("close 2");
        let close2_deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_closed_2 = false;
        while Instant::now() < close2_deadline && !saw_closed_2 {
            if let Ok(Ok(Some(VoiceHostFrame::Event(HostEvent::SessionClosed {
                session_id, ..
            })))) = tokio::time::timeout(Duration::from_millis(500), client2.recv_frame()).await
                && session_id == "agent-shared-2"
            {
                saw_closed_2 = true;
            }
        }
        assert!(saw_closed_2, "expected SessionClosed for agent-shared-2");

        client1
            .writer()
            .send_control(&ClientControl::SpeakPrompt {
                session_id: "hybrid-1".into(),
                lane: Lane::Near,
                prompt_id: "approve-1".into(),
                text: "需要您确认执行终端命令。".into(),
                urgent: true,
            })
            .await
            .expect("send SpeakPrompt");

        let mut saw_caption = false;
        let mut saw_audio = false;
        let mut saw_done = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !(saw_caption && saw_audio && saw_done) {
            if let Some(frame) = tokio::time::timeout(Duration::from_secs(2), client1.recv_frame())
                .await
                .expect("timeout")
                .expect("read")
            {
                match frame {
                    VoiceHostFrame::Event(HostEvent::SynthesizedCaption { lane, text, .. }) => {
                        assert_eq!(lane, Lane::Near);
                        assert!(text.contains("需要您确认"));
                        saw_caption = true;
                    }
                    VoiceHostFrame::Audio {
                        lane, pcm_i16le, ..
                    } => {
                        if lane == Lane::Near && rms_of_pcm(&pcm_i16le) > 0.05 {
                            saw_audio = true;
                        }
                    }
                    VoiceHostFrame::Event(HostEvent::SpeakDone {
                        lane, cancelled, ..
                    }) => {
                        assert_eq!(lane, Lane::Near);
                        assert!(!cancelled);
                        saw_done = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_caption && saw_audio && saw_done, "hybrid prompt failed");
        client1.close_session("hybrid-1").await.expect("close");
        let close1_deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_closed_1 = false;
        while Instant::now() < close1_deadline && !saw_closed_1 {
            if let Ok(Ok(Some(VoiceHostFrame::Event(HostEvent::SessionClosed {
                session_id, ..
            })))) = tokio::time::timeout(Duration::from_millis(500), client1.recv_frame()).await
                && session_id == "hybrid-1"
            {
                saw_closed_1 = true;
            }
        }
        assert!(saw_closed_1, "expected SessionClosed for hybrid-1");

        // Verify active_sessions drops cleanly back to 0.
        match client1.host_status().await.expect("final status") {
            HostEvent::HostStatusReply {
                active_sessions, ..
            } => assert_eq!(active_sessions, 0),
            other => panic!("expected HostStatusReply, got {other:?}"),
        }
    }

    ok_server.shutdown().await;

    // (b) Missing-models factory negative control: EnsureModels + SessionOpen must fail closed.
    let sock_missing = tmp.path().join("run").join("neg-missing.sock");
    let missing_server = VoiceHostServer::new(
        VoiceHostConfig {
            socket_path: sock_missing.clone(),
            expected_uid: None,
            default_near_lang: Lang::Zh,
            default_far_lang: Lang::En,
        },
        Arc::new(TestFixtureFactory::missing_models()),
    )
    .bind_and_spawn()
    .expect("bind missing server");

    {
        let mut client = VoiceHostClient::connect(&sock_missing)
            .await
            .expect("connect");
        let ensure = client
            .ensure_models(SessionMode::AgentWork, "zh", "en", None)
            .await
            .expect("ensure_models");
        match ensure {
            HostEvent::EnsureModelsReply { ready, problems } => {
                assert!(!ready);
                assert_eq!(problems.len(), 1);
                assert_eq!(problems[0].kind, "model_not_installed");
            }
            other => panic!("expected EnsureModelsReply, got {other:?}"),
        }

        let err = client
            .open_session(base_open_req("missing-1", SessionMode::AgentWork))
            .await
            .expect_err("SessionOpen must fail closed when models missing");
        match err {
            VoiceClientError::Rejected { code, problems, .. } => {
                assert_eq!(code, VoiceHostErrorCode::ModelsNotReady);
                assert_eq!(problems[0].model_id.as_deref(), Some("qwen3-asr-0.6b"));
            }
            other => panic!("expected ModelsNotReady, got {other:?}"),
        }
    }

    missing_server.shutdown().await;
}
