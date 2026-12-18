//! Automatic live voice cloning for the remote speaker on `Direction::Incoming`.
//!
//! While a call is active, the recognition stage feeds VAD-confirmed clean speech frames
//! (16 kHz mono) from the remote party into [`PeerVoiceCollector`]. Once enough clean speech
//! has been heard (3 s for a fast initial lock, refined once at 8 s), a background thread
//! extracts the speaker embedding through [`SpeechSynth::prepare_voice`] and swaps
//! [`LiveVoiceSlot`] from the fallback preset to the caller's own cloned voice.
//!
//! Ephemeral speaker embeddings are never persisted to disk and are released through
//! [`SpeechSynth::release_voice`] when superseded or when the call ends.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Instant;

use parking_lot::{Mutex, RwLock};
use rfa_media::{Lang, SampleRate};
use rfa_ports::{CancellationToken, SpeechSynth, VoiceReference, VoiceSelection};

/// Clean VAD-active speech needed for the first rapid voice lock (3.0 s at 16 kHz).
const FAST_LOCK_SAMPLES: usize = 3 * 16_000;
/// Clean VAD-active speech needed for the higher-fidelity refinement pass (8.0 s at 16 kHz).
const REFINE_SAMPLES: usize = 8 * 16_000;
/// Minimum mean-square frame power (~ -45 dBFS) required to keep quiet background noise out.
const MIN_SPEECH_POWER: f32 = 3.16e-5;
/// Maximum fraction of clipped samples (`|s| >= 0.99`) allowed in a collected frame.
const MAX_CLIP_RATIO: f32 = 0.10;

/// Prefix shared by ephemeral live peer voice profile IDs.
const PEER_LIVE_PREFIX: &str = "peer-live-";

/// Whether `voice` is an ephemeral live-cloned peer voice created by [`PeerVoiceCollector`].
pub(crate) fn is_peer_live_voice(voice: &VoiceSelection) -> bool {
    matches!(
        voice,
        VoiceSelection::Cloned { profile_id } if profile_id.starts_with(PEER_LIVE_PREFIX)
    )
}

/// Monotonic call counter so ephemeral profile IDs never collide across calls sharing a warm
/// TTS engine.
static NEXT_PEER_VOICE_ID: AtomicU64 = AtomicU64::new(1);

/// Shared voice handle read by the synthesis stage and upgraded asynchronously by
/// [`PeerVoiceCollector`].
pub(crate) struct LiveVoiceSlot {
    tts: Arc<dyn SpeechSynth>,
    current: RwLock<VoiceSelection>,
    active_handle: Mutex<Option<String>>,
    closed: AtomicBool,
}

impl LiveVoiceSlot {
    /// Start with `fallback` (the configured incoming preset) until the peer's voice locks in.
    pub(crate) fn new(tts: Arc<dyn SpeechSynth>, fallback: VoiceSelection) -> Self {
        Self {
            tts,
            current: RwLock::new(fallback),
            active_handle: Mutex::new(None),
            closed: AtomicBool::new(false),
        }
    }

    /// The voice the synthesis stage should use for the next clause.
    pub(crate) fn current(&self) -> VoiceSelection {
        self.current.read().clone()
    }

    /// Whether the pipeline has closed this slot.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Switch synthesis to `voice` (backed by `handle`) and release any older ephemeral handle.
    /// If the slot was already closed while extraction ran, `handle` is released immediately.
    fn activate(&self, voice: VoiceSelection, handle: String) -> bool {
        let mut active = self.active_handle.lock();
        if self.closed.load(Ordering::Acquire) {
            drop(active);
            let _ = self.tts.release_voice(&handle);
            return false;
        }
        *self.current.write() = voice;
        let previous = active.replace(handle);
        drop(active);
        if let Some(old) = previous {
            let _ = self.tts.release_voice(&old);
        }
        true
    }

    /// Mark the slot closed and release any ephemeral voice handle currently registered.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let handle = self.active_handle.lock().take();
        if let Some(h) = handle {
            let _ = self.tts.release_voice(&h);
        }
    }
}

impl Drop for LiveVoiceSlot {
    fn drop(&mut self) {
        self.close();
    }
}

/// Collects clean remote-speaker speech frames and triggers background speaker extraction.
pub(crate) struct PeerVoiceCollector {
    slot: Arc<LiveVoiceSlot>,
    tts: Arc<dyn SpeechSynth>,
    source_lang: Lang,
    call: CancellationToken,
    call_id: u64,
    buffer: Vec<f32>,
    /// `0` = waiting for `FAST_LOCK_SAMPLES`, `1` = waiting for `REFINE_SAMPLES`, `2` = done.
    stage: u8,
    extracting: Arc<AtomicBool>,
    fast_samples: usize,
    refine_samples: usize,
}

impl PeerVoiceCollector {
    /// Create a collector bound to `slot` for one incoming direction pipeline.
    pub(crate) fn new(
        slot: Arc<LiveVoiceSlot>,
        tts: Arc<dyn SpeechSynth>,
        source_lang: Lang,
        call: CancellationToken,
    ) -> Self {
        Self::with_thresholds(
            slot,
            tts,
            source_lang,
            call,
            FAST_LOCK_SAMPLES,
            REFINE_SAMPLES,
        )
    }

    fn with_thresholds(
        slot: Arc<LiveVoiceSlot>,
        tts: Arc<dyn SpeechSynth>,
        source_lang: Lang,
        call: CancellationToken,
        fast_samples: usize,
        refine_samples: usize,
    ) -> Self {
        let call_id = NEXT_PEER_VOICE_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            slot,
            tts,
            source_lang,
            call,
            call_id,
            buffer: Vec::with_capacity(fast_samples),
            stage: 0,
            extracting: Arc::new(AtomicBool::new(false)),
            fast_samples,
            refine_samples,
        }
    }

    /// Feed a VAD-active speech frame (`16 kHz` mono) with its mean-square `power`.
    pub(crate) fn push(&mut self, samples: &[f32], power: f32) {
        if self.stage >= 2 || self.call.is_cancelled() || self.slot.is_closed() {
            return;
        }
        if !is_clean_speech(samples, power) {
            return;
        }
        let remaining = self.refine_samples.saturating_sub(self.buffer.len());
        if remaining > 0 {
            let take = remaining.min(samples.len());
            self.buffer.extend_from_slice(&samples[..take]);
        }

        if self.stage == 0 && self.buffer.len() >= self.fast_samples {
            if self.try_start_extraction(1, self.buffer.clone()) {
                self.stage = 1;
            }
        } else if self.stage == 1
            && self.buffer.len() >= self.refine_samples
            && !self.extracting.load(Ordering::Acquire)
        {
            let audio = std::mem::take(&mut self.buffer);
            if self.try_start_extraction(2, audio) {
                self.stage = 2;
            }
        }
    }

    fn try_start_extraction(&self, version: u8, samples: Vec<f32>) -> bool {
        if self
            .extracting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let slot = Arc::clone(&self.slot);
        let tts = Arc::clone(&self.tts);
        let call = self.call.clone();
        let extracting = Arc::clone(&self.extracting);
        let lang = self.source_lang;
        let profile_id = format!("{PEER_LIVE_PREFIX}{}-v{version}", self.call_id);
        let speech_secs = samples.len() as f32 / SampleRate::HZ_16000.hz() as f32;

        let spawned = thread::Builder::new()
            .name("rfa-peer-voice".into())
            .spawn(move || {
                let started = Instant::now();
                let _guard = ResetFlag(extracting);
                if call.is_cancelled() || slot.is_closed() {
                    return;
                }
                let reference = VoiceReference {
                    profile_id: profile_id.clone(),
                    samples,
                    rate: SampleRate::HZ_16000,
                    transcript: None,
                    lang,
                };
                match tts.prepare_voice(&reference) {
                    Ok(prepared) => {
                        if call.is_cancelled() || slot.is_closed() {
                            let _ = tts.release_voice(&prepared.handle);
                            return;
                        }
                        let selection = VoiceSelection::Cloned {
                            profile_id: profile_id.clone(),
                        };
                        if slot.activate(selection, prepared.handle) {
                            tracing::info!(
                                profile_id,
                                speech_secs = format_args!("{speech_secs:.1}"),
                                elapsed_ms = started.elapsed().as_millis() as u64,
                                "peer live voice cloned and activated"
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            profile_id,
                            error = %e,
                            "peer live voice cloning failed; keeping fallback voice"
                        );
                    }
                }
            });
        if spawned.is_err() {
            self.extracting.store(false, Ordering::Release);
            return false;
        }
        true
    }
}

struct ResetFlag(Arc<AtomicBool>);

impl Drop for ResetFlag {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn is_clean_speech(samples: &[f32], power: f32) -> bool {
    if samples.is_empty() || !power.is_finite() || power < MIN_SPEECH_POWER {
        return false;
    }
    let clipped = samples
        .iter()
        .filter(|s| !s.is_finite() || s.abs() >= 0.99)
        .count();
    (clipped as f32) / (samples.len() as f32) <= MAX_CLIP_RATIO
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rfa_media::{ClauseId, Direction, ManualClock, SegmentId};
    use rfa_ports::TtsRequest;
    use rfa_ports::fakes::{FakeSpeechSynth, TtsScript};

    use super::*;

    fn wait_for_voice(slot: &LiveVoiceSlot, want_substr: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let VoiceSelection::Cloned { profile_id } = slot.current()
                && profile_id.contains(want_substr)
            {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "timed out waiting for voice containing `{want_substr}`, got {:?}",
            slot.current()
        );
    }

    #[test]
    fn silent_and_clipped_frames_do_not_trigger_cloning() {
        let tts: Arc<dyn SpeechSynth> = Arc::new(FakeSpeechSynth::new(ManualClock::new()));
        let fallback = VoiceSelection::Preset {
            name: "preset-a".into(),
        };
        let slot = Arc::new(LiveVoiceSlot::new(Arc::clone(&tts), fallback.clone()));
        let mut collector = PeerVoiceCollector::with_thresholds(
            Arc::clone(&slot),
            tts,
            Lang::En,
            CancellationToken::new(),
            1600,
            3200,
        );
        let silence = vec![0.0001_f32; 3200];
        collector.push(&silence, 1e-8);
        let clipped = vec![1.0_f32; 3200];
        collector.push(&clipped, 1.0);
        assert_eq!(slot.current(), fallback);
    }

    #[test]
    fn locks_at_fast_threshold_upgrades_at_refine_and_releases_on_close() {
        let fake =
            FakeSpeechSynth::new(ManualClock::new()).with_default_script(TtsScript::chunks(1, 240));
        let tts: Arc<dyn SpeechSynth> = Arc::new(fake);
        let fallback = VoiceSelection::Preset {
            name: "preset-a".into(),
        };
        let slot = Arc::new(LiveVoiceSlot::new(Arc::clone(&tts), fallback.clone()));
        let mut collector = PeerVoiceCollector::with_thresholds(
            Arc::clone(&slot),
            Arc::clone(&tts),
            Lang::En,
            CancellationToken::new(),
            1600,
            3200,
        );
        let clean = vec![0.1_f32; 1600];
        collector.push(&clean, 0.01);
        wait_for_voice(&slot, "-v1");
        let v1 = slot.current();
        assert!(matches!(v1, VoiceSelection::Cloned { .. }));
        assert!(is_peer_live_voice(&v1));
        assert!(!is_peer_live_voice(&fallback));
        assert!(!is_peer_live_voice(&VoiceSelection::Cloned {
            profile_id: "owner".into(),
        }));

        // The cloned voice is actually usable for synthesis on the engine.
        let req = TtsRequest {
            clause: ClauseId::new(SegmentId::first(Direction::Incoming), 0),
            text: "你好".into(),
            lang: Lang::Zh,
            voice: v1.clone(),
        };
        assert!(tts.synthesize(req).is_ok());

        // Wait for extraction flag to clear, then push another 1600 samples for the v2 upgrade.
        let deadline = Instant::now() + Duration::from_secs(2);
        while collector.extracting.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        collector.push(&clean, 0.01);
        wait_for_voice(&slot, "-v2");
        let v2 = slot.current();
        assert_ne!(v1, v2);

        // v1 was released when v2 replaced it; v2 is released when the slot closes.
        slot.close();
        let after_close = TtsRequest {
            clause: ClauseId::new(SegmentId::first(Direction::Incoming), 1),
            text: "再见".into(),
            lang: Lang::Zh,
            voice: v2,
        };
        assert!(tts.synthesize(after_close).is_err());
    }
}
