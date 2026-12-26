//! Bidirectional `SessionMode::CallTranslation` and `SessionMode::HybridCallAndAgent` session engine.
//!
//! Runs an independent `rfa_session::pipeline::DirectionPipeline` per active lane (`Lane::Near`
//! translating `near_lang -> far_lang` into `AudioOut(Far)`, and `Lane::Far` translating
//! `far_lang -> near_lang` into `AudioOut(Near)`) with per-lane `MonoResampler` and `Mixer`.
//!
//! Both directions operate concurrently without cross-talk or shared locks on the hot audio path.
//! In `HybridCallAndAgent` mode, on-demand `SpeakDelta` / `SpeakPrompt` injections can also be
//! synthesized directly onto either output lane without blocking live call translation.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::Mutex;
use rfa_audio::mix::{Mixer, MixerConfig};
use rfa_audio::resample::MonoResampler;
use rfa_media::{
    AudioFrame, ClauseId, ClauseSplitter, Clock, Direction, Lang, MonoTime, SampleRate, SegmentId,
    SpokenTextFilter, SystemClock, has_speakable_content,
};
use rfa_ports::{
    CancellationToken, SpeechSynth, TraceEvent, TraceSink, TtsItem, TtsRequest, VoiceSelection,
};
use rfa_protocol::voice_rpc::{
    FLAG_END_OF_TURN, FLAG_URGENT, HostEvent, Lane, LocalMixPolicy, VOICE_PCM_SAMPLE_RATE_HZ,
    VOICE_PCM_SAMPLES_PER_FRAME, VoiceFrame, pcm_f32_to_i16le, pcm_i16le_to_f32,
};
use rfa_session::pipeline::{
    DirectionPipeline, EventReceiver, PipelineEvent, PipelineParams, SnapshotSubscriber,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::runtime::CallLaneProviders;
use crate::session_agent::{emit_event, emit_fault, to_mix_mode};

/// Silent trace sink used by headless voice-host pipelines (no call content logged).
struct NoopTrace;

impl TraceSink for NoopTrace {
    fn wants_text(&self) -> bool {
        false
    }

    fn record(&self, _ev: TraceEvent) {}
}

enum LaneAudioCmd {
    Original48k(Vec<u8>),
    Stop,
}

enum HybridSpeakCmd {
    Text {
        turn_seq: u64,
        text: String,
        urgent: bool,
    },
    Cancel(Option<u64>),
    Stop,
}

struct LaneWorker {
    source_lane: Lane,
    target_lane: Lane,
    pipeline: Arc<DirectionPipeline>,
    audio_tx: SyncSender<LaneAudioCmd>,
    mixer: Arc<Mutex<Mixer>>,
    hybrid_tx: Option<SyncSender<HybridSpeakCmd>>,
    hybrid_cancel: Arc<Mutex<CancellationToken>>,
    threads: Vec<JoinHandle<()>>,
}

/// Running bidirectional `CallTranslation` (or `HybridCallAndAgent`) session.
pub struct CallTranslationSession {
    session_id: String,
    call_token: CancellationToken,
    /// Keyed by `source_lane` (`Lane::Near` or `Lane::Far`).
    lanes: HashMap<Lane, LaneWorker>,
    prompt_turn_counter: AtomicU64,
}

impl CallTranslationSession {
    /// Start one concurrent `DirectionPipeline` per configured source lane.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        session_id: String,
        hybrid: bool,
        near_mix_policy: LocalMixPolicy,
        far_mix_policy: LocalMixPolicy,
        lane_providers: Vec<CallLaneProviders>,
        outbound: UnboundedSender<VoiceFrame>,
    ) -> Result<Self, String> {
        let call_token = CancellationToken::new();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
        let trace: Arc<dyn TraceSink> = Arc::new(NoopTrace);
        let mut lanes = HashMap::with_capacity(lane_providers.len());

        for lane_cfg in lane_providers {
            let source_lane = lane_cfg.source_lane;
            let target_lane = source_lane.opposite();
            let target_mix = match target_lane {
                Lane::Near => near_mix_policy,
                Lane::Far => far_mix_policy,
            };

            let mut params = PipelineParams::new(
                lane_cfg.direction,
                lane_cfg.source_lang,
                lane_cfg.target_lang,
                lane_cfg.voice.clone(),
            );
            params.jitter_buffer = Duration::from_millis(20);
            params.vad_threshold = 0.45;
            params.vad_release_threshold = 0.3;
            params.min_speech = Duration::from_millis(96);
            params.commit.clause_pause = Duration::from_millis(250);
            params.commit.segment_end_pause = Duration::from_millis(450);

            let tts_for_hybrid = Arc::clone(&lane_cfg.providers.tts);
            let started = DirectionPipeline::start(
                params,
                lane_cfg.providers,
                Arc::clone(&clock),
                Arc::clone(&trace),
                &call_token,
            )
            .map_err(|e| format!("failed to start {source_lane:?} pipeline: {e}"))?;

            let mixer = Arc::new(Mutex::new(Mixer::new(MixerConfig {
                output_rate: SampleRate::HZ_48000,
                mode: to_mix_mode(target_mix),
                jitter_buffer: Duration::from_millis(20),
                fade: Duration::from_millis(5),
                adaptive_preroll: false,
                trim_silence: false,
                ..MixerConfig::default()
            })));

            let out_seq = Arc::new(AtomicU32::new(0));
            let (audio_tx, audio_rx) = sync_channel::<LaneAudioCmd>(128);
            let mut threads = Vec::new();

            // Thread 1: ingest 48 kHz AudioIn(source_lane) -> push original to mixer + resample to 16 kHz -> pipeline.
            {
                let session_id = session_id.clone();
                let audio_in = started.pipeline.audio();
                let mixer = Arc::clone(&mixer);
                let outbound = outbound.clone();
                let handle = std::thread::Builder::new()
                    .name(format!("rfa-vh-call-in-{source_lane:?}"))
                    .spawn(move || {
                        run_lane_ingest(
                            &session_id,
                            source_lane,
                            audio_rx,
                            audio_in,
                            mixer,
                            &outbound,
                        );
                    })
                    .map_err(|e| format!("failed to spawn lane ingest thread: {e}"))?;
                threads.push(handle);
            }

            // Thread 2: drain PipelineEvent -> push translated PCM to Mixer -> emit AudioOut(target_lane) + TranslationEvent.
            let pipeline_arc = Arc::new(started.pipeline);
            {
                let session_id = session_id.clone();
                let pipeline = Arc::clone(&pipeline_arc);
                let events = started.events;
                let snapshots = started.snapshots;
                let mixer = Arc::clone(&mixer);
                let out_seq = Arc::clone(&out_seq);
                let outbound = outbound.clone();
                let clock = Arc::clone(&clock);
                let handle = std::thread::Builder::new()
                    .name(format!("rfa-vh-call-out-{target_lane:?}"))
                    .spawn(move || {
                        run_lane_events(
                            &session_id,
                            source_lane,
                            target_lane,
                            &pipeline,
                            events,
                            snapshots,
                            mixer,
                            &out_seq,
                            clock.as_ref(),
                            &outbound,
                        );
                    })
                    .map_err(|e| format!("failed to spawn lane event thread: {e}"))?;
                threads.push(handle);
            }

            let hybrid_cancel = Arc::new(Mutex::new(CancellationToken::new()));
            let hybrid_tx = if hybrid {
                let (tx, rx) = sync_channel::<HybridSpeakCmd>(32);
                let session_id = session_id.clone();
                let mixer = Arc::clone(&mixer);
                let out_seq = Arc::clone(&out_seq);
                let outbound = outbound.clone();
                let cancel_slot = Arc::clone(&hybrid_cancel);
                let voice = lane_cfg.voice.clone();
                let lang = lane_cfg.target_lang;
                let handle = std::thread::Builder::new()
                    .name(format!("rfa-vh-hybrid-{target_lane:?}"))
                    .spawn(move || {
                        run_hybrid_speaker(
                            &session_id,
                            target_lane,
                            lang,
                            tts_for_hybrid,
                            voice,
                            mixer,
                            &out_seq,
                            cancel_slot,
                            rx,
                            &outbound,
                        );
                    })
                    .map_err(|e| format!("failed to spawn hybrid speaker thread: {e}"))?;
                threads.push(handle);
                Some(tx)
            } else {
                None
            };

            // Store pipeline behind Arc inside worker (stop() uses &self!).
            lanes.insert(
                source_lane,
                LaneWorker {
                    source_lane,
                    target_lane,
                    pipeline: pipeline_arc,
                    audio_tx,
                    mixer,
                    hybrid_tx,
                    hybrid_cancel,
                    threads,
                },
            );
        }

        Ok(Self {
            session_id,
            call_token,
            lanes,
            prompt_turn_counter: AtomicU64::new(2_000_000),
        })
    }

    /// Push one 48 kHz mono `i16le` frame arriving on `lane`.
    pub fn push_audio_in(&self, lane: Lane, pcm_i16le: Vec<u8>) {
        if let Some(worker) = self.lanes.get(&lane) {
            let _ = worker
                .audio_tx
                .try_send(LaneAudioCmd::Original48k(pcm_i16le));
        }
    }

    /// Update the local mix policy for output on `output_lane`.
    pub fn set_mix_policy(&self, output_lane: Lane, policy: LocalMixPolicy) {
        for worker in self.lanes.values() {
            if worker.target_lane == output_lane {
                worker.mixer.lock().set_mode(to_mix_mode(policy));
            }
        }
    }

    /// Inject hybrid agent speech onto `target_lane` (no-op in pure `CallTranslation` mode).
    pub fn speak_hybrid(
        &self,
        target_lane: Lane,
        turn_seq: Option<u64>,
        text: String,
        urgent: bool,
    ) {
        let seq =
            turn_seq.unwrap_or_else(|| self.prompt_turn_counter.fetch_add(1, Ordering::Relaxed));
        for worker in self.lanes.values() {
            if worker.target_lane == target_lane
                && let Some(tx) = &worker.hybrid_tx
            {
                if urgent {
                    worker.hybrid_cancel.lock().cancel();
                }
                let _ = tx.send(HybridSpeakCmd::Text {
                    turn_seq: seq,
                    text,
                    urgent,
                });
                break;
            }
        }
    }

    /// Cancel active hybrid speech on `target_lane` (or all lanes).
    pub fn cancel_hybrid(&self, target_lane: Option<Lane>, turn_seq: Option<u64>) {
        for worker in self.lanes.values() {
            if target_lane.is_none_or(|l| l == worker.target_lane)
                && let Some(tx) = &worker.hybrid_tx
            {
                worker.hybrid_cancel.lock().cancel();
                let _ = tx.send(HybridSpeakCmd::Cancel(turn_seq));
            }
        }
    }

    /// Stop all concurrent lane pipelines and join worker threads cleanly.
    pub fn stop(self) {
        self.call_token.cancel();
        for (_, worker) in self.lanes {
            let _ = worker.audio_tx.send(LaneAudioCmd::Stop);
            if let Some(tx) = &worker.hybrid_tx {
                worker.hybrid_cancel.lock().cancel();
                let _ = tx.send(HybridSpeakCmd::Stop);
            }
            let _ = worker.pipeline.stop(Duration::from_secs(2));
            for handle in worker.threads {
                let _ = handle.join();
            }
            tracing::debug!(
                session_id = %self.session_id,
                source_lane = ?worker.source_lane,
                target_lane = ?worker.target_lane,
                "call-translation lane stopped"
            );
        }
    }
}

fn run_lane_ingest(
    session_id: &str,
    source_lane: Lane,
    rx: Receiver<LaneAudioCmd>,
    audio_in: rfa_session::pipeline::AudioInput,
    mixer: Arc<Mutex<Mixer>>,
    outbound: &UnboundedSender<VoiceFrame>,
) {
    let mut resampler = match MonoResampler::new(VOICE_PCM_SAMPLE_RATE_HZ, 16_000) {
        Ok(r) => r,
        Err(e) => {
            emit_fault(
                outbound,
                session_id,
                source_lane,
                "resampler",
                &e.to_string(),
            );
            return;
        }
    };
    let mut seq_48k: u64 = 0;
    let mut seq_16k: u64 = 0;
    let mut total_48k: u64 = 0;
    let mut total_16k: u64 = 0;

    while let Ok(cmd) = rx.recv() {
        let raw_pcm = match cmd {
            LaneAudioCmd::Original48k(b) => b,
            LaneAudioCmd::Stop => break,
        };
        let samples_48k = match pcm_i16le_to_f32(&raw_pcm) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let ts_48k = MonoTime::from_millis(total_48k * 1000 / u64::from(VOICE_PCM_SAMPLE_RATE_HZ));
        total_48k += samples_48k.len() as u64;
        if let Ok(orig_frame) =
            AudioFrame::new(samples_48k.clone(), SampleRate::HZ_48000, ts_48k, seq_48k)
        {
            seq_48k += 1;
            let _ = mixer.lock().push_original(&orig_frame);
        }
        let samples_16k = match resampler.convert_block(&samples_48k) {
            Ok(r) => r,
            Err(e) => {
                emit_fault(
                    outbound,
                    session_id,
                    source_lane,
                    "resampler",
                    &e.to_string(),
                );
                continue;
            }
        };
        if samples_16k.is_empty() {
            continue;
        }
        let ts_16k = MonoTime::from_millis(total_16k * 1000 / 16_000);
        total_16k += samples_16k.len() as u64;
        if let Ok(frame_16k) = AudioFrame::new(samples_16k, SampleRate::HZ_16000, ts_16k, seq_16k) {
            seq_16k += 1;
            let _ = audio_in.push(frame_16k);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_lane_events(
    session_id: &str,
    source_lane: Lane,
    target_lane: Lane,
    pipeline: &DirectionPipeline,
    events: EventReceiver,
    snapshots: SnapshotSubscriber,
    mixer: Arc<Mutex<Mixer>>,
    out_seq: &AtomicU32,
    clock: &dyn Clock,
    outbound: &UnboundedSender<VoiceFrame>,
) {
    let mut started_clauses: HashSet<ClauseId> = HashSet::new();
    let mut emitted_clauses: HashSet<ClauseId> = HashSet::new();
    let mut chunk_seq: u64 = 0;

    while let Some(ev) = events.recv() {
        match ev {
            PipelineEvent::Audio(env) => {
                let clause = env.payload.clause;
                if started_clauses.insert(clause) {
                    pipeline.playback_started(clause, clock.now());
                }
                let chunk = env.payload.chunk;
                let expected_48k = ((chunk.samples.len() as u64)
                    * u64::from(VOICE_PCM_SAMPLE_RATE_HZ))
                .div_ceil(u64::from(chunk.rate.hz())) as usize;
                if let Ok(frame) =
                    AudioFrame::new(chunk.samples, chunk.rate, MonoTime::ZERO, chunk_seq)
                {
                    chunk_seq += 1;
                    let mut m = mixer.lock();
                    if m.push_translated(&frame).is_ok() {
                        let frames = expected_48k.div_ceil(VOICE_PCM_SAMPLES_PER_FRAME).max(1);
                        for _ in 0..frames {
                            let mut buf = [0.0_f32; VOICE_PCM_SAMPLES_PER_FRAME];
                            m.render(&mut buf);
                            let bytes = pcm_f32_to_i16le(&buf);
                            let seq = out_seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                            if let Ok(vf) = VoiceFrame::audio_pcm(
                                target_lane,
                                seq,
                                VOICE_PCM_SAMPLE_RATE_HZ,
                                0,
                                bytes,
                            ) {
                                let _ = outbound.send(vf);
                            }
                        }
                    }
                }
            }
            PipelineEvent::AudioEnd(env) => {
                let clause = env.payload;
                {
                    let mut m = mixer.lock();
                    let _ = m.end_translated();
                    for _ in 0..4 {
                        let mut buf = [0.0_f32; VOICE_PCM_SAMPLES_PER_FRAME];
                        m.render(&mut buf);
                        if buf.iter().all(|&s| s.abs() < 1e-6) {
                            break;
                        }
                        let bytes = pcm_f32_to_i16le(&buf);
                        let seq = out_seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                        if let Ok(vf) = VoiceFrame::audio_pcm(
                            target_lane,
                            seq,
                            VOICE_PCM_SAMPLE_RATE_HZ,
                            FLAG_END_OF_TURN,
                            bytes,
                        ) {
                            let _ = outbound.send(vf);
                        }
                    }
                }
                pipeline.playback_finished(clause, clock.now());
                emit_clause_translation(
                    session_id,
                    source_lane,
                    target_lane,
                    clause,
                    &snapshots,
                    &mut emitted_clauses,
                    outbound,
                );
            }
            PipelineEvent::Flush(_) => {
                let mut m = mixer.lock();
                m.flush_translated();
                let mut buf = [0.0_f32; VOICE_PCM_SAMPLES_PER_FRAME];
                m.render(&mut buf);
                if buf.iter().any(|&s| s.abs() >= 1e-6) {
                    let bytes = pcm_f32_to_i16le(&buf);
                    let seq = out_seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                    if let Ok(vf) = VoiceFrame::audio_pcm(
                        target_lane,
                        seq,
                        VOICE_PCM_SAMPLE_RATE_HZ,
                        FLAG_URGENT,
                        bytes,
                    ) {
                        let _ = outbound.send(vf);
                    }
                }
            }
            PipelineEvent::Failed { stage, fault } => {
                emit_fault(
                    outbound,
                    session_id,
                    source_lane,
                    &format!("{stage:?}"),
                    &format!("{fault:?}"),
                );
            }
            PipelineEvent::ClauseFailed { clause, stage } => {
                emit_fault(
                    outbound,
                    session_id,
                    source_lane,
                    &format!("{stage:?}"),
                    &format!("clause {:?} failed", clause),
                );
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_clause_translation(
    session_id: &str,
    source_lane: Lane,
    target_lane: Lane,
    clause: ClauseId,
    snapshots: &SnapshotSubscriber,
    emitted: &mut HashSet<ClauseId>,
    outbound: &UnboundedSender<VoiceFrame>,
) {
    if !emitted.insert(clause) {
        return;
    }
    let Some(snap) = snapshots.latest() else {
        return;
    };
    if let Some(found) = snap.clauses.iter().find(|c| c.clause == clause) {
        emit_event(
            outbound,
            HostEvent::TranslationEvent {
                session_id: session_id.to_owned(),
                source_lane,
                target_lane,
                segment_id: clause.segment().seq(),
                clause_index: clause.index(),
                src_text: found.source_text.clone(),
                dst_text: found.translation.clone(),
                provisional: false,
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn run_hybrid_speaker(
    session_id: &str,
    target_lane: Lane,
    lang: Lang,
    tts: Arc<dyn SpeechSynth>,
    voice: VoiceSelection,
    mixer: Arc<Mutex<Mixer>>,
    out_seq: &AtomicU32,
    cancel_slot: Arc<Mutex<CancellationToken>>,
    rx: Receiver<HybridSpeakCmd>,
    outbound: &UnboundedSender<VoiceFrame>,
) {
    let direction = match target_lane {
        Lane::Near => Direction::Incoming,
        Lane::Far => Direction::Outgoing,
    };
    while let Ok(cmd) = rx.recv() {
        match cmd {
            HybridSpeakCmd::Stop => break,
            HybridSpeakCmd::Cancel(turn_seq) => {
                mixer.lock().flush_translated();
                if let Some(t) = turn_seq {
                    emit_event(
                        outbound,
                        HostEvent::SpeakDone {
                            session_id: session_id.to_owned(),
                            lane: target_lane,
                            turn_seq: t,
                            cancelled: true,
                        },
                    );
                }
            }
            HybridSpeakCmd::Text {
                turn_seq,
                text,
                urgent,
            } => {
                if urgent {
                    mixer.lock().flush_translated();
                }
                let cancel = {
                    let mut guard = cancel_slot.lock();
                    guard.cancel();
                    let next = CancellationToken::new();
                    *guard = next.clone();
                    next
                };
                let mut filter = SpokenTextFilter::new();
                let mut clean = filter.push(&text);
                clean.push_str(&filter.finish());
                let mut splitter = ClauseSplitter::new(lang);
                let mut clauses = splitter.push(&clean);
                clauses.extend(splitter.finish());

                let mut cancelled = false;
                let mut chunk_seq: u64 = 0;
                for (idx, clause_text) in clauses.into_iter().enumerate() {
                    if !has_speakable_content(&clause_text) {
                        continue;
                    }
                    if cancel.is_cancelled() {
                        cancelled = true;
                        break;
                    }
                    emit_event(
                        outbound,
                        HostEvent::SynthesizedCaption {
                            session_id: session_id.to_owned(),
                            lane: target_lane,
                            turn_seq,
                            clause_index: idx as u16,
                            text: clause_text.clone(),
                        },
                    );
                    let seg = SegmentId::new(direction, turn_seq.max(1))
                        .unwrap_or_else(|| SegmentId::first(direction));
                    let req = TtsRequest {
                        clause: ClauseId::new(seg, idx as u16),
                        text: clause_text,
                        lang,
                        voice: voice.clone(),
                    };
                    let mut stream = match tts.synthesize(req) {
                        Ok(s) => s,
                        Err(e) if e.is_cancelled() => {
                            cancelled = true;
                            break;
                        }
                        Err(e) => {
                            emit_fault(outbound, session_id, target_lane, "tts", &e.to_string());
                            break;
                        }
                    };
                    while let Some(item) = stream.next(&cancel) {
                        if cancel.is_cancelled() {
                            cancelled = true;
                            break;
                        }
                        match item {
                            Ok(TtsItem::Chunk(chunk)) => {
                                let expected_48k = ((chunk.samples.len() as u64)
                                    * u64::from(VOICE_PCM_SAMPLE_RATE_HZ))
                                .div_ceil(u64::from(chunk.rate.hz()))
                                    as usize;
                                if let Ok(frame) = AudioFrame::new(
                                    chunk.samples,
                                    chunk.rate,
                                    MonoTime::ZERO,
                                    chunk_seq,
                                ) {
                                    chunk_seq += 1;
                                    let mut m = mixer.lock();
                                    if m.push_translated(&frame).is_ok() {
                                        let frames = expected_48k
                                            .div_ceil(VOICE_PCM_SAMPLES_PER_FRAME)
                                            .max(1);
                                        for _ in 0..frames {
                                            let mut buf = [0.0_f32; VOICE_PCM_SAMPLES_PER_FRAME];
                                            m.render(&mut buf);
                                            let bytes = pcm_f32_to_i16le(&buf);
                                            let seq = out_seq
                                                .fetch_add(1, Ordering::Relaxed)
                                                .wrapping_add(1);
                                            if let Ok(vf) = VoiceFrame::audio_pcm(
                                                target_lane,
                                                seq,
                                                VOICE_PCM_SAMPLE_RATE_HZ,
                                                0,
                                                bytes,
                                            ) {
                                                let _ = outbound.send(vf);
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(TtsItem::Done { .. }) => {
                                let _ = mixer.lock().end_translated();
                                break;
                            }
                            Err(e) if e.is_cancelled() => {
                                cancelled = true;
                                break;
                            }
                            Err(e) => {
                                emit_fault(
                                    outbound,
                                    session_id,
                                    target_lane,
                                    "tts",
                                    &e.to_string(),
                                );
                                break;
                            }
                        }
                    }
                    if cancelled {
                        break;
                    }
                }
                emit_event(
                    outbound,
                    HostEvent::SpeakDone {
                        session_id: session_id.to_owned(),
                        lane: target_lane,
                        turn_seq,
                        cancelled,
                    },
                );
            }
        }
    }
}
