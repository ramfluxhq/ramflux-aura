//! Full-duplex `SessionMode::AgentWork` session engine.
//!
//! Connects remote caller `AudioIn(Far)` (48 kHz mono `i16le`) through:
//! `48k->16k MonoResampler -> OpenGate (full-duplex) -> VadEngine + StreamingAsr`
//! emitting `TranscriptPartial(Far)` and `TranscriptCommitted(Far)` for an external bridge
//! (`ramflux-agent-host -> BridgeEngine -> prx`) while streaming agent text replies from
//! `SpeakDelta`/`SpeakPrompt(Near)` through:
//! `SpokenTextFilter -> ClauseSplitter -> has_speakable_content -> SpeechSynth (24k) -> Mixer (48k, 5ms fade)`
//! emitting `SynthesizedCaption(Near)` and 20 ms 48 kHz `AudioPcm(Near)` frames.
//!
//! Full-duplex barge-in: whenever `AudioIn(Far)` triggers `VadEvent::SpeechStarted` while
//! `AudioOut(Near)` is speaking (or `CancelSpeak` arrives), the active TTS `CancellationToken` is
//! cancelled immediately, `Mixer::flush_translated()` applies a 5 ms fade-out, queued output audio
//! is discarded, and `BargeInDetected` + `SpeakDone { cancelled: true }` are emitted promptly.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::Mutex;
use rfa_audio::mix::{MixMode, Mixer, MixerConfig};
use rfa_audio::resample::MonoResampler;
use rfa_media::{
    AudioFrame, ClauseId, ClauseSplitter, Direction, Lang, MonoTime, PcmChunk, SampleRate,
    SegmentId, SpokenTextFilter, has_speakable_content,
};
use rfa_ports::{AsrContext, CancellationToken, SpeechSynth, TtsItem, TtsRequest, VoiceSelection};
use rfa_protocol::voice_rpc::{
    FLAG_END_OF_TURN, FLAG_URGENT, HostEvent, Lane, LocalMixPolicy, VOICE_PCM_SAMPLE_RATE_HZ,
    VOICE_PCM_SAMPLES_PER_FRAME, VoiceFrame, pcm_f32_to_i16le, pcm_i16le_to_f32,
};
use rfa_session::assistant::{MicGate, MicState, OpenGate};
use tokio::sync::mpsc::UnboundedSender;

use crate::runtime::AgentWorkProviders;

/// Speech probability threshold for onset / barge-in detection.
const VAD_SPEECH_THRESHOLD: f32 = 0.5;
/// Hysteresis release threshold for ending a speech segment.
const VAD_RELEASE_THRESHOLD: f32 = 0.35;
/// Consecutive silence VAD frames (~32 ms each at 512 samples / 16 kHz -> ~256 ms) to commit turn.
const SILENCE_HANGOVER_FRAMES: usize = 8;
/// Fade-out duration (ms) applied by `Mixer` on barge-in or `CancelSpeak`.
const BARGE_IN_FADE_MS: u32 = 5;

enum IngestMsg {
    Pcm48k(Vec<u8>),
    Stop,
}

enum SpeakCmd {
    Delta {
        turn_seq: u64,
        text: String,
        is_final: bool,
    },
    Prompt {
        turn_seq: u64,
        text: String,
        urgent: bool,
    },
    Cancel {
        turn_seq: Option<u64>,
    },
    SetMix(LocalMixPolicy),
    Stop,
}

struct ActiveSpeakState {
    speaking: AtomicBool,
    active_turn: AtomicU64,
    cancel: Mutex<CancellationToken>,
}

impl ActiveSpeakState {
    fn new() -> Self {
        Self {
            speaking: AtomicBool::new(false),
            active_turn: AtomicU64::new(0),
            cancel: Mutex::new(CancellationToken::new()),
        }
    }

    fn begin_turn(&self, turn_seq: u64) -> CancellationToken {
        let mut guard = self.cancel.lock();
        guard.cancel();
        let next = CancellationToken::new();
        *guard = next.clone();
        self.active_turn.store(turn_seq, Ordering::SeqCst);
        self.speaking.store(true, Ordering::SeqCst);
        next
    }

    fn cancel_active(&self) -> Option<u64> {
        let was_speaking = self.speaking.swap(false, Ordering::SeqCst);
        let guard = self.cancel.lock();
        guard.cancel();
        if was_speaking {
            Some(self.active_turn.load(Ordering::SeqCst))
        } else {
            None
        }
    }

    fn finish_turn(&self, turn_seq: u64) {
        if self.active_turn.load(Ordering::SeqCst) == turn_seq {
            self.speaking.store(false, Ordering::SeqCst);
        }
    }

    fn is_speaking(&self) -> bool {
        self.speaking.load(Ordering::SeqCst)
    }
}

/// Running full-duplex `AgentWork` session.
pub struct AgentWorkSession {
    session_id: String,
    ingest_tx: SyncSender<IngestMsg>,
    speak_tx: SyncSender<SpeakCmd>,
    active_speak: Arc<ActiveSpeakState>,
    prompt_turn_counter: AtomicU64,
    threads: Vec<JoinHandle<()>>,
}

impl AgentWorkSession {
    /// Spawn the upstream recognition thread and downstream streaming TTS/mixer thread.
    pub fn start(
        session_id: String,
        near_lang: Lang,
        far_lang: Lang,
        near_mix_policy: LocalMixPolicy,
        providers: AgentWorkProviders,
        outbound: UnboundedSender<VoiceFrame>,
    ) -> Result<Self, String> {
        let active_speak = Arc::new(ActiveSpeakState::new());
        let (ingest_tx, ingest_rx) = sync_channel::<IngestMsg>(128);
        let (speak_tx, speak_rx) = sync_channel::<SpeakCmd>(128);

        let ingest_handle = {
            let session_id = session_id.clone();
            let active_speak = Arc::clone(&active_speak);
            let speak_tx = speak_tx.clone();
            let outbound = outbound.clone();
            let vad_provider = Arc::clone(&providers.vad);
            let asr_provider = Arc::clone(&providers.asr);
            std::thread::Builder::new()
                .name(format!("rfa-vh-ingest-{session_id}"))
                .spawn(move || {
                    run_ingest(
                        &session_id,
                        far_lang,
                        vad_provider.as_ref(),
                        asr_provider.as_ref(),
                        ingest_rx,
                        &active_speak,
                        &speak_tx,
                        &outbound,
                    );
                })
                .map_err(|e| format!("failed to spawn ingest thread: {e}"))?
        };

        let speak_handle = {
            let session_id = session_id.clone();
            let active_speak = Arc::clone(&active_speak);
            let tts = Arc::clone(&providers.tts);
            let voice = providers.voice.clone();
            std::thread::Builder::new()
                .name(format!("rfa-vh-speak-{session_id}"))
                .spawn(move || {
                    run_speaker(
                        &session_id,
                        near_lang,
                        near_mix_policy,
                        tts,
                        voice,
                        speak_rx,
                        &active_speak,
                        &outbound,
                    );
                })
                .map_err(|e| format!("failed to spawn speak thread: {e}"))?
        };

        Ok(Self {
            session_id,
            ingest_tx,
            speak_tx,
            active_speak,
            prompt_turn_counter: AtomicU64::new(1_000_000),
            threads: vec![ingest_handle, speak_handle],
        })
    }

    /// Push one 48 kHz mono `i16le` audio frame received from the remote caller (`Lane::Far`).
    pub fn push_audio_in(&self, lane: Lane, pcm_i16le: Vec<u8>) {
        if lane != Lane::Far {
            // In AgentWork mode, remote caller speech arrives on Lane::Far.
            return;
        }
        let _ = self.ingest_tx.try_send(IngestMsg::Pcm48k(pcm_i16le));
    }

    /// Push a streaming text delta to synthesize onto `Lane::Near`.
    pub fn speak_delta(&self, turn_seq: u64, text_delta: String, is_final: bool) {
        let _ = self.speak_tx.send(SpeakCmd::Delta {
            turn_seq,
            text: text_delta,
            is_final,
        });
    }

    /// Speak a prompt immediately (e.g. tool approval spoken alert).
    pub fn speak_prompt(&self, text: String, urgent: bool) {
        let turn_seq = self.prompt_turn_counter.fetch_add(1, Ordering::Relaxed);
        if urgent {
            let _ = self.active_speak.cancel_active();
        }
        let _ = self.speak_tx.send(SpeakCmd::Prompt {
            turn_seq,
            text,
            urgent,
        });
    }

    /// Cancel active synthesis and flush queued output audio with a 5 ms fade-out.
    pub fn cancel_speak(&self, turn_seq: Option<u64>) {
        let _ = self.active_speak.cancel_active();
        let _ = self.speak_tx.send(SpeakCmd::Cancel { turn_seq });
    }

    /// Update mixing policy on `Lane::Near`.
    pub fn set_mix_policy(&self, policy: LocalMixPolicy) {
        let _ = self.speak_tx.send(SpeakCmd::SetMix(policy));
    }

    /// Stop worker threads cleanly.
    pub fn stop(self) {
        let _ = self.active_speak.cancel_active();
        let _ = self.ingest_tx.send(IngestMsg::Stop);
        let _ = self.speak_tx.send(SpeakCmd::Stop);
        for handle in self.threads {
            let _ = handle.join();
        }
        tracing::debug!(session_id = %self.session_id, "agent-work session stopped");
    }
}

#[allow(clippy::too_many_arguments)]
fn run_ingest(
    session_id: &str,
    far_lang: Lang,
    vad_provider: &dyn rfa_ports::VadProvider,
    asr_provider: &dyn rfa_ports::StreamingAsr,
    rx: Receiver<IngestMsg>,
    active_speak: &ActiveSpeakState,
    speak_tx: &SyncSender<SpeakCmd>,
    outbound: &UnboundedSender<VoiceFrame>,
) {
    let mut vad = match vad_provider.open() {
        Ok(v) => v,
        Err(e) => {
            emit_fault(outbound, session_id, Lane::Far, "vad", &e.to_string());
            return;
        }
    };
    let mut asr = match asr_provider.open(far_lang, AsrContext::default()) {
        Ok(a) => a,
        Err(e) => {
            emit_fault(outbound, session_id, Lane::Far, "asr", &e.to_string());
            return;
        }
    };
    let mut resampler = match MonoResampler::new(VOICE_PCM_SAMPLE_RATE_HZ, vad.rate().hz()) {
        Ok(r) => r,
        Err(e) => {
            emit_fault(outbound, session_id, Lane::Far, "resampler", &e.to_string());
            return;
        }
    };

    let mut gate = OpenGate;
    let vad_frame_len = vad.frame_len().max(1);
    let mut pcm_16k_buf: Vec<f32> = Vec::with_capacity(vad_frame_len * 4);
    let mut in_speech = false;
    let mut silence_frames: usize = 0;
    let mut segment_id: u64 = 0;
    let mut turn_seq: u64 = 0;
    let mut total_16k_samples: u64 = 0;
    let finalize_cancel = CancellationToken::new();

    while let Ok(msg) = rx.recv() {
        let raw_pcm = match msg {
            IngestMsg::Pcm48k(b) => b,
            IngestMsg::Stop => break,
        };
        let samples_48k = match pcm_i16le_to_f32(&raw_pcm) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let ts = MonoTime::from_millis(total_16k_samples * 1000 / u64::from(vad.rate().hz()));
        gate.update(!active_speak.is_speaking(), ts);
        if matches!(gate.poll(ts), MicState::Closed) {
            continue;
        }
        let resampled = match resampler.convert_block(&samples_48k) {
            Ok(r) => r,
            Err(e) => {
                emit_fault(outbound, session_id, Lane::Far, "resampler", &e.to_string());
                continue;
            }
        };
        pcm_16k_buf.extend_from_slice(&resampled);

        while pcm_16k_buf.len() >= vad_frame_len {
            let chunk: Vec<f32> = pcm_16k_buf.drain(..vad_frame_len).collect();
            total_16k_samples += chunk.len() as u64;
            let frame_ts =
                MonoTime::from_millis(total_16k_samples * 1000 / u64::from(vad.rate().hz()));
            let prob = match vad.probability(&chunk) {
                Ok(p) => p,
                Err(e) => {
                    emit_fault(outbound, session_id, Lane::Far, "vad", &e.to_string());
                    continue;
                }
            };

            if !in_speech {
                if prob >= VAD_SPEECH_THRESHOLD {
                    in_speech = true;
                    silence_frames = 0;
                    segment_id += 1;
                    // Full-duplex barge-in: immediately interrupt active Agent speech on Lane::Near.
                    if let Some(interrupted_turn) = active_speak.cancel_active() {
                        let _ = speak_tx.try_send(SpeakCmd::Cancel {
                            turn_seq: Some(interrupted_turn),
                        });
                        emit_event(
                            outbound,
                            HostEvent::BargeInDetected {
                                session_id: session_id.to_owned(),
                                trigger_lane: Lane::Far,
                                interrupted_lane: Lane::Near,
                                turn_seq: interrupted_turn,
                                fade_ms: BARGE_IN_FADE_MS,
                            },
                        );
                    }
                    if let Ok(Some(hyp)) = asr.feed(&chunk, frame_ts)
                        && !hyp.text.trim().is_empty()
                    {
                        emit_event(
                            outbound,
                            HostEvent::TranscriptPartial {
                                session_id: session_id.to_owned(),
                                lane: Lane::Far,
                                segment_id,
                                text: hyp.text,
                                lang: far_lang.to_string(),
                            },
                        );
                    }
                }
            } else {
                if let Ok(Some(hyp)) = asr.feed(&chunk, frame_ts)
                    && !hyp.text.trim().is_empty()
                {
                    emit_event(
                        outbound,
                        HostEvent::TranscriptPartial {
                            session_id: session_id.to_owned(),
                            lane: Lane::Far,
                            segment_id,
                            text: hyp.text,
                            lang: far_lang.to_string(),
                        },
                    );
                }
                if prob < VAD_RELEASE_THRESHOLD {
                    silence_frames += 1;
                    if silence_frames >= SILENCE_HANGOVER_FRAMES {
                        in_speech = false;
                        silence_frames = 0;
                        match asr.finalize(&finalize_cancel) {
                            Ok(final_hyp) => {
                                let trimmed = final_hyp.text.trim();
                                if !trimmed.is_empty() {
                                    turn_seq += 1;
                                    emit_event(
                                        outbound,
                                        HostEvent::TranscriptCommitted {
                                            session_id: session_id.to_owned(),
                                            lane: Lane::Far,
                                            turn_seq,
                                            segment_id,
                                            text: trimmed.to_owned(),
                                            lang: far_lang.to_string(),
                                        },
                                    );
                                }
                            }
                            Err(e) if !e.is_cancelled() => {
                                emit_fault(outbound, session_id, Lane::Far, "asr", &e.to_string());
                            }
                            Err(_) => {}
                        }
                        asr.reset();
                    }
                } else {
                    silence_frames = 0;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_speaker(
    session_id: &str,
    near_lang: Lang,
    initial_mix: LocalMixPolicy,
    tts: Arc<dyn SpeechSynth>,
    voice: VoiceSelection,
    rx: Receiver<SpeakCmd>,
    active_speak: &ActiveSpeakState,
    outbound: &UnboundedSender<VoiceFrame>,
) {
    let mut mixer = Mixer::new(MixerConfig {
        output_rate: SampleRate::HZ_48000,
        mode: to_mix_mode(initial_mix),
        jitter_buffer: Duration::from_millis(20),
        fade: Duration::from_millis(u64::from(BARGE_IN_FADE_MS)),
        adaptive_preroll: false,
        trim_silence: false,
        ..MixerConfig::default()
    });

    let mut current_turn: Option<u64> = None;
    let mut last_done_turn: Option<u64> = None;
    let mut filter = SpokenTextFilter::new();
    let mut splitter = ClauseSplitter::new(near_lang);
    let mut clause_index: u16 = 0;
    let mut out_seq: u32 = 0;
    let mut active_cancel = CancellationToken::new();

    while let Ok(cmd) = rx.recv() {
        match cmd {
            SpeakCmd::Stop => break,
            SpeakCmd::SetMix(policy) => {
                mixer.set_mode(to_mix_mode(policy));
            }
            SpeakCmd::Cancel { turn_seq } => {
                let target_turn = turn_seq.or(current_turn);
                active_cancel.cancel();
                mixer.flush_translated();
                // Emit one short 20 ms frame carrying the 5 ms fade-out tail so playback ends click-free.
                drain_mixer_frames(
                    &mut mixer,
                    1,
                    Lane::Near,
                    FLAG_URGENT,
                    &mut out_seq,
                    outbound,
                );
                if let Some(t) = target_turn
                    && last_done_turn != Some(t)
                {
                    last_done_turn = Some(t);
                    active_speak.finish_turn(t);
                    emit_event(
                        outbound,
                        HostEvent::SpeakDone {
                            session_id: session_id.to_owned(),
                            lane: Lane::Near,
                            turn_seq: t,
                            cancelled: true,
                        },
                    );
                }
                current_turn = None;
                filter = SpokenTextFilter::new();
                splitter = ClauseSplitter::new(near_lang);
                clause_index = 0;
            }
            SpeakCmd::Prompt {
                turn_seq,
                text,
                urgent,
            } => {
                if urgent {
                    active_cancel.cancel();
                    mixer.flush_translated();
                }
                active_cancel = active_speak.begin_turn(turn_seq);
                let mut local_filter = SpokenTextFilter::new();
                let mut clean = local_filter.push(&text);
                clean.push_str(&local_filter.finish());
                let mut local_splitter = ClauseSplitter::new(near_lang);
                let mut clauses = local_splitter.push(&clean);
                clauses.extend(local_splitter.finish());
                let mut cancelled = false;
                for (idx, clause) in clauses.into_iter().enumerate() {
                    if !has_speakable_content(&clause) {
                        continue;
                    }
                    if synthesize_and_emit_clause(
                        session_id,
                        near_lang,
                        turn_seq,
                        idx as u16,
                        &clause,
                        tts.as_ref(),
                        &voice,
                        &mut mixer,
                        &active_cancel,
                        &mut out_seq,
                        outbound,
                    ) {
                        cancelled = true;
                        break;
                    }
                }
                active_speak.finish_turn(turn_seq);
                if last_done_turn != Some(turn_seq) {
                    last_done_turn = Some(turn_seq);
                    emit_event(
                        outbound,
                        HostEvent::SpeakDone {
                            session_id: session_id.to_owned(),
                            lane: Lane::Near,
                            turn_seq,
                            cancelled,
                        },
                    );
                }
            }
            SpeakCmd::Delta {
                turn_seq,
                text,
                is_final,
            } => {
                if last_done_turn == Some(turn_seq) {
                    continue;
                }
                if current_turn != Some(turn_seq) {
                    current_turn = Some(turn_seq);
                    filter = SpokenTextFilter::new();
                    splitter = ClauseSplitter::new(near_lang);
                    clause_index = 0;
                    active_cancel = active_speak.begin_turn(turn_seq);
                }
                if active_cancel.is_cancelled() {
                    continue;
                }
                let mut filtered = filter.push(&text);
                if is_final {
                    filtered.push_str(&filter.finish());
                }
                let mut clauses = splitter.push(&filtered);
                if is_final {
                    clauses.extend(splitter.finish());
                }

                let mut cancelled = false;
                for clause in clauses {
                    if !has_speakable_content(&clause) {
                        continue;
                    }
                    let idx = clause_index;
                    clause_index = clause_index.saturating_add(1);
                    if synthesize_and_emit_clause(
                        session_id,
                        near_lang,
                        turn_seq,
                        idx,
                        &clause,
                        tts.as_ref(),
                        &voice,
                        &mut mixer,
                        &active_cancel,
                        &mut out_seq,
                        outbound,
                    ) {
                        cancelled = true;
                        break;
                    }
                }

                if is_final || cancelled {
                    active_speak.finish_turn(turn_seq);
                    current_turn = None;
                    if last_done_turn != Some(turn_seq) {
                        last_done_turn = Some(turn_seq);
                        emit_event(
                            outbound,
                            HostEvent::SpeakDone {
                                session_id: session_id.to_owned(),
                                lane: Lane::Near,
                                turn_seq,
                                cancelled,
                            },
                        );
                    }
                }
            }
        }
    }
}

/// Synthesize one clause through `SpeechSynth -> Mixer(48 kHz) -> AudioPcm(Near)`.
/// Returns `true` if cancelled by barge-in or `CancelSpeak`.
#[allow(clippy::too_many_arguments)]
fn synthesize_and_emit_clause(
    session_id: &str,
    lang: Lang,
    turn_seq: u64,
    clause_index: u16,
    clause_text: &str,
    tts: &dyn SpeechSynth,
    voice: &VoiceSelection,
    mixer: &mut Mixer,
    cancel: &CancellationToken,
    out_seq: &mut u32,
    outbound: &UnboundedSender<VoiceFrame>,
) -> bool {
    if cancel.is_cancelled() {
        return true;
    }
    emit_event(
        outbound,
        HostEvent::SynthesizedCaption {
            session_id: session_id.to_owned(),
            lane: Lane::Near,
            turn_seq,
            clause_index,
            text: clause_text.to_owned(),
        },
    );

    let segment = SegmentId::new(Direction::Outgoing, turn_seq.max(1))
        .unwrap_or_else(|| SegmentId::first(Direction::Outgoing));
    let req = TtsRequest {
        clause: ClauseId::new(segment, clause_index),
        text: clause_text.to_owned(),
        lang,
        voice: voice.clone(),
    };
    let mut stream = match tts.synthesize(req) {
        Ok(s) => s,
        Err(e) if e.is_cancelled() => return true,
        Err(e) => {
            emit_fault(outbound, session_id, Lane::Near, "tts", &e.to_string());
            return false;
        }
    };

    let mut chunk_seq: u64 = 0;
    while let Some(item) = stream.next(cancel) {
        if cancel.is_cancelled() {
            mixer.flush_translated();
            drain_mixer_frames(mixer, 1, Lane::Near, FLAG_URGENT, out_seq, outbound);
            return true;
        }
        match item {
            Ok(TtsItem::Chunk(chunk)) => {
                if push_chunk_and_emit(mixer, chunk, chunk_seq, cancel, out_seq, outbound) {
                    return true;
                }
                chunk_seq += 1;
            }
            Ok(TtsItem::Done { .. }) => {
                let _ = mixer.end_translated();
                drain_mixer_frames(mixer, 4, Lane::Near, FLAG_END_OF_TURN, out_seq, outbound);
                break;
            }
            Err(e) if e.is_cancelled() => {
                mixer.flush_translated();
                drain_mixer_frames(mixer, 1, Lane::Near, FLAG_URGENT, out_seq, outbound);
                return true;
            }
            Err(e) => {
                emit_fault(outbound, session_id, Lane::Near, "tts", &e.to_string());
                break;
            }
        }
    }
    cancel.is_cancelled()
}

fn push_chunk_and_emit(
    mixer: &mut Mixer,
    chunk: PcmChunk,
    chunk_seq: u64,
    cancel: &CancellationToken,
    out_seq: &mut u32,
    outbound: &UnboundedSender<VoiceFrame>,
) -> bool {
    let expected_48k = ((chunk.samples.len() as u64) * u64::from(VOICE_PCM_SAMPLE_RATE_HZ))
        .div_ceil(u64::from(chunk.rate.hz())) as usize;
    let frame = match AudioFrame::new(chunk.samples, chunk.rate, MonoTime::ZERO, chunk_seq) {
        Ok(f) => f,
        Err(_) => return false,
    };
    if mixer.push_translated(&frame).is_err() {
        return false;
    }
    let frames_to_emit = expected_48k.div_ceil(VOICE_PCM_SAMPLES_PER_FRAME).max(1);
    for _ in 0..frames_to_emit {
        if cancel.is_cancelled() {
            mixer.flush_translated();
            drain_mixer_frames(mixer, 1, Lane::Near, FLAG_URGENT, out_seq, outbound);
            return true;
        }
        let mut buf = [0.0_f32; VOICE_PCM_SAMPLES_PER_FRAME];
        mixer.render(&mut buf);
        let bytes = pcm_f32_to_i16le(&buf);
        *out_seq = out_seq.wrapping_add(1);
        if let Ok(vf) =
            VoiceFrame::audio_pcm(Lane::Near, *out_seq, VOICE_PCM_SAMPLE_RATE_HZ, 0, bytes)
        {
            let _ = outbound.send(vf);
        }
    }
    false
}

fn drain_mixer_frames(
    mixer: &mut Mixer,
    count: usize,
    lane: Lane,
    flags: u8,
    out_seq: &mut u32,
    outbound: &UnboundedSender<VoiceFrame>,
) {
    for _ in 0..count {
        let mut buf = [0.0_f32; VOICE_PCM_SAMPLES_PER_FRAME];
        mixer.render(&mut buf);
        if buf.iter().all(|&s| s.abs() < 1e-6) {
            break;
        }
        let bytes = pcm_f32_to_i16le(&buf);
        *out_seq = out_seq.wrapping_add(1);
        if let Ok(vf) =
            VoiceFrame::audio_pcm(lane, *out_seq, VOICE_PCM_SAMPLE_RATE_HZ, flags, bytes)
        {
            let _ = outbound.send(vf);
        }
    }
}

pub(crate) fn to_mix_mode(policy: LocalMixPolicy) -> MixMode {
    match policy {
        LocalMixPolicy::TranslationOnly => MixMode::Translation,
        LocalMixPolicy::DuckOriginal => MixMode::Both,
        LocalMixPolicy::PassthroughOriginal => MixMode::Original,
    }
}

pub(crate) fn emit_event(outbound: &UnboundedSender<VoiceFrame>, event: HostEvent) {
    if let Ok(frame) = VoiceFrame::control_json(0, &event) {
        let _ = outbound.send(frame);
    }
}

pub(crate) fn emit_fault(
    outbound: &UnboundedSender<VoiceFrame>,
    session_id: &str,
    lane: Lane,
    stage: &str,
    message: &str,
) {
    emit_event(
        outbound,
        HostEvent::SessionFault {
            session_id: session_id.to_owned(),
            lane,
            stage: stage.to_owned(),
            message: message.to_owned(),
        },
    );
}
