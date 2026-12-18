//! Voice Message Translator coordinator (Mode 1 clipboard `.m4a` audio file + Mode 2
//! zero-latency pre-synthesized virtual microphone injection).
//!
//! Runs on a dedicated worker thread (`rfa-voice-note`) so neither the egui UI thread nor the
//! call coordinator ever blocks. Shares [`MicOwnership`] with call mode and the voice assistant.

mod audio;
mod pipeline;
mod virtual_mic;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rfa_audio::call_pump::EventQueue;
use rfa_audio::input_supervisor::PlatformInputBackend;
use rfa_audio::resample::{ASR_SAMPLE_RATE, MonoResampler};
use rfa_audio::supervised_mic::SupervisedMic;
use rfa_desktop_ui::SharedAppState;
use rfa_desktop_ui::voice_note_view::{VoiceNoteDelivery, VoiceNotePanel, VoiceNotePhase, command};
use rfa_ports::{AudioSource, CancellationToken};
use rfa_session::call::{MicOwner, MicOwnership};

use crate::call_kit::config::ConfigSource;

use self::audio::{
    CueKind, copy_file_to_clipboard, play_cue, play_cue_blocking, play_preview, reveal_in_finder,
};
use self::pipeline::{ReadyNote, WarmVoiceNoteProviders};
use self::virtual_mic::{InjectOutcome, arm_and_inject};

/// Maximum single voice-note recording length (2 minutes).
const MAX_RECORDING: Duration = Duration::from_secs(120);

/// Automatic end-of-speech detector for one-tap voice-note recording: once speech has been heard,
/// pauses of 900 ms automatically stop recording and start synthesis; pure silence for 8 seconds
/// cancels cleanly so recording never hangs indefinitely.
#[derive(Debug, Default)]
struct AutoStopDetector {
    elapsed_ms: u32,
    speech_ms: u32,
    silence_ms: u32,
    heard_speech: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutoStopAction {
    Continue,
    StopAndSynthesize,
    CancelEmpty,
}

impl AutoStopDetector {
    const IGNORE_INITIAL_MS: u32 = 180;
    const SPEECH_START_PEAK: f32 = 0.025;
    const SILENCE_PEAK: f32 = 0.015;
    const MIN_SPEECH_MS: u32 = 160;
    const AUTO_STOP_SILENCE_MS: u32 = 900;
    const NO_SPEECH_TIMEOUT_MS: u32 = 8_000;

    fn update(&mut self, window_ms: u32, peak: f32) -> AutoStopAction {
        self.elapsed_ms = self.elapsed_ms.saturating_add(window_ms);
        if self.elapsed_ms <= Self::IGNORE_INITIAL_MS {
            return AutoStopAction::Continue;
        }
        if !self.heard_speech {
            if peak >= Self::SPEECH_START_PEAK {
                self.speech_ms = self.speech_ms.saturating_add(window_ms);
                if self.speech_ms >= Self::MIN_SPEECH_MS {
                    self.heard_speech = true;
                    self.silence_ms = 0;
                }
            } else {
                self.speech_ms = self.speech_ms.saturating_sub(window_ms / 2);
                if self.elapsed_ms >= Self::NO_SPEECH_TIMEOUT_MS {
                    return AutoStopAction::CancelEmpty;
                }
            }
            return AutoStopAction::Continue;
        }

        if peak < Self::SILENCE_PEAK {
            self.silence_ms = self.silence_ms.saturating_add(window_ms);
            if self.silence_ms >= Self::AUTO_STOP_SILENCE_MS {
                return AutoStopAction::StopAndSynthesize;
            }
        } else {
            self.silence_ms = 0;
        }
        AutoStopAction::Continue
    }
}

enum WorkerMsg {
    Record,
    StopRecord,
    Cancel,
    Clear,
    SetDelivery(VoiceNoteDelivery),
    CopyFile,
    RevealFile,
    Preview,
    ArmVirtualMic,
    InjectNow,
    DisarmVirtualMic,
    ReleaseWarm,
    Shutdown,
}

struct Inner {
    tx: Mutex<Option<Sender<WorkerMsg>>>,
    handle: Mutex<Option<JoinHandle<()>>>,
    stop_recording: Arc<AtomicBool>,
    cancel_active: Arc<AtomicBool>,
    inject_now: Arc<AtomicBool>,
}

/// Thread-safe handle for Voice Message Translator commands and lifecycle.
#[derive(Clone)]
pub(crate) struct VoiceNoteControl(Arc<Inner>);

impl VoiceNoteControl {
    /// Spawn the background worker thread and connect its snapshots to `shared`.
    pub(crate) fn start(
        shared: &SharedAppState,
        ownership: MicOwnership,
        config_source: ConfigSource,
        data_dir: PathBuf,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let stop_recording = Arc::new(AtomicBool::new(false));
        let cancel_active = Arc::new(AtomicBool::new(false));
        let inject_now = Arc::new(AtomicBool::new(false));

        let worker = Worker {
            shared: shared.clone(),
            ownership,
            config_source,
            data_dir,
            providers: WarmVoiceNoteProviders::new(crate::call_kit::config::current_source()),
            panel: VoiceNotePanel::default(),
            note: None,
            stop_recording: Arc::clone(&stop_recording),
            cancel_active: Arc::clone(&cancel_active),
            inject_now: Arc::clone(&inject_now),
        };
        let handle = std::thread::Builder::new()
            .name("rfa-voice-note".into())
            .spawn(move || worker.run(rx))
            .ok();

        Self(Arc::new(Inner {
            tx: Mutex::new(handle.as_ref().map(|_| tx)),
            handle: Mutex::new(handle),
            stop_recording,
            cancel_active,
            inject_now,
        }))
    }

    /// Handle a `VoiceNote*` UI command; returns whether `cmd` was recognized.
    pub(crate) fn handle_command(&self, cmd: &str) -> bool {
        let msg = match cmd {
            command::RECORD => WorkerMsg::Record,
            command::STOP => {
                self.0.stop_recording.store(true, Ordering::Release);
                WorkerMsg::StopRecord
            }
            command::CANCEL => {
                self.0.stop_recording.store(true, Ordering::Release);
                self.0.cancel_active.store(true, Ordering::Release);
                WorkerMsg::Cancel
            }
            command::CLEAR => WorkerMsg::Clear,
            command::MODE_CLIPBOARD => WorkerMsg::SetDelivery(VoiceNoteDelivery::ClipboardFile),
            command::MODE_VIRTUAL_MIC => WorkerMsg::SetDelivery(VoiceNoteDelivery::VirtualMic),
            command::COPY_FILE => WorkerMsg::CopyFile,
            command::REVEAL_FILE => WorkerMsg::RevealFile,
            command::PREVIEW => WorkerMsg::Preview,
            command::ARM_VIRTUAL_MIC => WorkerMsg::ArmVirtualMic,
            command::INJECT_NOW => {
                self.0.inject_now.store(true, Ordering::Release);
                WorkerMsg::InjectNow
            }
            command::DISARM_VIRTUAL_MIC => {
                self.0.cancel_active.store(true, Ordering::Release);
                WorkerMsg::DisarmVirtualMic
            }
            _ => return false,
        };
        self.send(msg);
        true
    }

    /// Release warm ASR/MT/TTS models (called when call mode starts so models do not double-load).
    pub(crate) fn release_warm(&self) {
        self.0.cancel_active.store(true, Ordering::Release);
        self.send(WorkerMsg::ReleaseWarm);
    }

    /// Cancel any active recording/armed virtual mic (restoring default input) and join the thread.
    pub(crate) fn shutdown(&self) {
        self.0.stop_recording.store(true, Ordering::Release);
        self.0.cancel_active.store(true, Ordering::Release);
        self.send(WorkerMsg::Shutdown);
        *self.0.tx.lock() = None;
        if let Some(handle) = self.0.handle.lock().take() {
            let _ = handle.join();
        }
        crate::call_kit::providers::clear_warm_pool();
    }

    fn send(&self, msg: WorkerMsg) {
        if let Some(tx) = self.0.tx.lock().as_ref() {
            let _ = tx.send(msg);
        }
    }
}

struct Worker {
    shared: SharedAppState,
    ownership: MicOwnership,
    config_source: ConfigSource,
    data_dir: PathBuf,
    providers: WarmVoiceNoteProviders,
    panel: VoiceNotePanel,
    note: Option<ReadyNote>,
    stop_recording: Arc<AtomicBool>,
    cancel_active: Arc<AtomicBool>,
    inject_now: Arc<AtomicBool>,
}

impl Worker {
    fn publish(&self) {
        self.shared.set_voice_note_panel(self.panel.clone());
    }

    fn run(mut self, rx: Receiver<WorkerMsg>) {
        self.publish();
        while let Ok(msg) = rx.recv() {
            match msg {
                WorkerMsg::Record => self.record_and_synthesize(),
                WorkerMsg::StopRecord | WorkerMsg::InjectNow => {}
                WorkerMsg::Cancel | WorkerMsg::DisarmVirtualMic => {
                    self.panel.error = None;
                    self.panel.phase = if self.note.is_some() {
                        VoiceNotePhase::Ready
                    } else {
                        VoiceNotePhase::Idle
                    };
                    self.publish();
                }
                WorkerMsg::Clear => {
                    self.note = None;
                    self.panel = VoiceNotePanel {
                        delivery: self.panel.delivery,
                        ..VoiceNotePanel::default()
                    };
                    self.publish();
                }
                WorkerMsg::SetDelivery(delivery) => {
                    self.panel.delivery = delivery;
                    self.publish();
                }
                WorkerMsg::CopyFile => self.copy_current_file(),
                WorkerMsg::RevealFile => self.reveal_current_file(),
                WorkerMsg::Preview => self.preview_current_note(),
                WorkerMsg::ArmVirtualMic => self.arm_current_note(),
                WorkerMsg::ReleaseWarm => self.providers.release(),
                WorkerMsg::Shutdown => {
                    self.providers.release();
                    break;
                }
            }
        }
    }

    fn record_and_synthesize(&mut self) {
        self.stop_recording.store(false, Ordering::Release);
        self.cancel_active.store(false, Ordering::Release);
        self.panel.error = None;
        self.panel.copied_to_clipboard = false;

        // Release assistant warm engines to avoid VRAM overlap.
        crate::assistant::launch::release_warm();

        let claim = match self.ownership.claim(MicOwner::VoiceNote) {
            Ok(c) => c,
            Err(busy) => {
                self.panel.error = Some(format!(
                    "Microphone is currently in use ({busy}); stop call mode or the assistant first."
                ));
                self.publish();
                return;
            }
        };

        let cfg = (self.config_source)();
        let pcm_16k = match self.capture_until_stopped(&cfg.audio.input_device) {
            Ok(Some(pcm)) => pcm,
            Ok(None) => {
                drop(claim);
                self.panel.phase = if self.note.is_some() {
                    VoiceNotePhase::Ready
                } else {
                    VoiceNotePhase::Idle
                };
                self.panel.recording_ms = 0;
                self.panel.input_peak = 0.0;
                self.publish();
                return;
            }
            Err(e) => {
                drop(claim);
                self.panel.phase = VoiceNotePhase::Idle;
                self.panel.error = Some(e);
                self.publish();
                return;
            }
        };
        // Release microphone claim during offline ASR + MT + TTS synthesis.
        drop(claim);

        self.panel.phase = VoiceNotePhase::Processing;
        self.panel.recording_ms = 0;
        self.panel.input_peak = 0.0;
        self.publish();

        let cancel_token = CancellationToken::new();
        let cancel_flag = Arc::clone(&self.cancel_active);
        let token_watcher = cancel_token.clone();
        let watcher_done = Arc::new(AtomicBool::new(false));
        let watcher_done_flag = Arc::clone(&watcher_done);
        let watcher = std::thread::spawn(move || {
            while !watcher_done_flag.load(Ordering::Acquire) {
                if cancel_flag.load(Ordering::Acquire) {
                    token_watcher.cancel();
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });

        let notes_dir = self.data_dir.join("voice-notes");
        let outcome = self
            .providers
            .synthesize(&pcm_16k, &notes_dir, &cancel_token);
        watcher_done.store(true, Ordering::Release);
        let _ = watcher.join();

        if self.cancel_active.load(Ordering::Acquire) {
            self.panel.phase = if self.note.is_some() {
                VoiceNotePhase::Ready
            } else {
                VoiceNotePhase::Idle
            };
            self.publish();
            return;
        }

        match outcome {
            Ok(note) => {
                self.panel.source_text = note.source_text.clone();
                self.panel.translated_text = note.translated_text.clone();
                self.panel.audio_duration_ms = note.duration_ms;
                self.panel.audio_path = Some(note.audio_path.display().to_string());
                self.panel.phase = VoiceNotePhase::Ready;
                self.panel.error = None;
                self.note = Some(note);
                self.publish();

                match self.panel.delivery {
                    VoiceNoteDelivery::ClipboardFile => self.copy_current_file(),
                    VoiceNoteDelivery::VirtualMic => self.arm_current_note(),
                }
            }
            Err(e) => {
                self.panel.phase = if self.note.is_some() {
                    VoiceNotePhase::Ready
                } else {
                    VoiceNotePhase::Idle
                };
                self.panel.error = Some(e);
                self.publish();
            }
        }
    }

    fn capture_until_stopped(&mut self, input_device: &str) -> Result<Option<Vec<f32>>, String> {
        // Play crisp start chime BEFORE opening the mic so it never leaks into speech.
        play_cue_blocking(CueKind::Start);
        let mut mic = SupervisedMic::new(PlatformInputBackend, input_device, EventQueue::new());
        mic.start()
            .map_err(|e| format!("could not open microphone: {e}"))?;

        self.panel.phase = VoiceNotePhase::Recording;
        self.panel.recording_ms = 0;
        self.panel.input_peak = 0.0;
        self.publish();

        let started = Instant::now();
        let mut last_ui = Instant::now();
        let mut frames = Vec::new();
        let mut pcm_16k: Vec<f32> = Vec::with_capacity(16_000 * 10);
        let mut resampler: Option<(u32, MonoResampler)> = None;
        let mut peak_window = 0.0f32;
        let mut auto_stop = AutoStopDetector::default();
        let mut cancelled_empty = false;

        while !self.stop_recording.load(Ordering::Acquire)
            && !self.cancel_active.load(Ordering::Acquire)
            && started.elapsed() < MAX_RECORDING
        {
            frames.clear();
            mic.read(&mut frames, Duration::from_millis(20))
                .map_err(|e| format!("microphone read failed: {e}"))?;
            for frame in &frames {
                let rate = frame.rate().hz();
                for &s in frame.samples() {
                    let a = s.abs();
                    if a > peak_window {
                        peak_window = a;
                    }
                }
                if rate == ASR_SAMPLE_RATE {
                    pcm_16k.extend_from_slice(frame.samples());
                } else {
                    let need_new = resampler.as_ref().is_none_or(|(r, _)| *r != rate);
                    if need_new {
                        let conv = MonoResampler::new(rate, ASR_SAMPLE_RATE)
                            .map_err(|e| format!("resampler failed: {e}"))?;
                        resampler = Some((rate, conv));
                    }
                    if let Some((_, conv)) = resampler.as_mut() {
                        let out = conv
                            .push_samples(frame.samples())
                            .map_err(|e| format!("resampling failed: {e}"))?;
                        pcm_16k.extend_from_slice(&out);
                    }
                }
            }
            let elapsed_window = last_ui.elapsed();
            if elapsed_window >= Duration::from_millis(50) {
                let window_ms = elapsed_window.as_millis().min(250) as u32;
                let window_peak = peak_window.min(1.0);
                self.panel.recording_ms = started.elapsed().as_millis() as u32;
                self.panel.input_peak = window_peak;
                self.publish();
                peak_window = 0.0;
                last_ui = Instant::now();

                match auto_stop.update(window_ms, window_peak) {
                    AutoStopAction::Continue => {}
                    AutoStopAction::StopAndSynthesize => {
                        tracing::info!(
                            recording_ms = self.panel.recording_ms,
                            "voice note auto-stopped on end-of-speech pause"
                        );
                        break;
                    }
                    AutoStopAction::CancelEmpty => {
                        tracing::info!("voice note auto-cancelled after silence with no speech");
                        cancelled_empty = true;
                        break;
                    }
                }
            }
        }

        mic.stop();
        if self.cancel_active.load(Ordering::Acquire) || cancelled_empty {
            return Ok(None);
        }
        Ok(Some(pcm_16k))
    }

    fn copy_current_file(&mut self) {
        let Some(note) = &self.note else {
            return;
        };
        match copy_file_to_clipboard(&note.audio_path) {
            Ok(()) => {
                self.panel.copied_to_clipboard = true;
                self.panel.error = None;
                play_cue(CueKind::Ready);
                tracing::info!(path = %note.audio_path.display(), "voice note copied to clipboard");
            }
            Err(e) => {
                self.panel.copied_to_clipboard = false;
                self.panel.error = Some(e);
            }
        }
        self.publish();
    }

    fn reveal_current_file(&mut self) {
        let Some(note) = &self.note else {
            return;
        };
        if let Err(e) = reveal_in_finder(&note.audio_path) {
            self.panel.error = Some(e);
            self.publish();
        }
    }

    fn preview_current_note(&mut self) {
        let Some(note) = self.note.clone() else {
            return;
        };
        self.cancel_active.store(false, Ordering::Release);
        self.panel.phase = VoiceNotePhase::Previewing;
        self.panel.error = None;
        self.publish();

        let cfg = (self.config_source)();
        if let Err(e) = play_preview(
            &note.pcm,
            note.sample_rate,
            &cfg.audio.output_device,
            &self.cancel_active,
        ) {
            self.panel.error = Some(e);
        }
        self.panel.phase = VoiceNotePhase::Ready;
        self.publish();
    }

    fn arm_current_note(&mut self) {
        let Some(note) = self.note.clone() else {
            return;
        };
        self.cancel_active.store(false, Ordering::Release);
        self.inject_now.store(false, Ordering::Release);
        self.panel.error = None;

        let claim = match self.ownership.claim(MicOwner::VoiceNote) {
            Ok(c) => c,
            Err(busy) => {
                self.panel.error = Some(format!(
                    "Cannot arm virtual mic ({busy}); stop call mode or the assistant first."
                ));
                self.publish();
                return;
            }
        };

        let cfg = (self.config_source)();
        let base_panel = self.panel.clone();
        let publish_update = |phase: VoiceNotePhase, warning: Option<String>| {
            let mut next = base_panel.clone();
            next.phase = phase;
            next.error = warning;
            self.shared.set_voice_note_panel(next);
        };
        let result = arm_and_inject(
            &note,
            &cfg,
            &self.data_dir,
            &self.cancel_active,
            &self.inject_now,
            publish_update,
        );
        drop(claim);

        match result {
            Ok(InjectOutcome::Injected) => {
                self.panel.phase = VoiceNotePhase::Injected;
                self.panel.error = None;
            }
            Ok(InjectOutcome::TimedOut) => {
                self.panel.phase = VoiceNotePhase::Ready;
                self.panel.error = Some(
                    "Timed out waiting for chat app to open Ramflux Aura Microphone; physical mic restored."
                        .to_owned(),
                );
            }
            Ok(InjectOutcome::Cancelled) => {
                self.panel.phase = VoiceNotePhase::Ready;
            }
            Err(e) => {
                self.panel.phase = VoiceNotePhase::Ready;
                self.panel.error = Some(e);
            }
        }
        self.publish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_stop_ignores_initial_click_and_stops_after_post_speech_pause() {
        let mut d = AutoStopDetector::default();
        // Initial 150 ms key click is ignored.
        for _ in 0..3 {
            assert_eq!(d.update(50, 0.4), AutoStopAction::Continue);
        }
        assert!(!d.heard_speech);

        // 200 ms of real speech marks speech heard.
        for _ in 0..4 {
            assert_eq!(d.update(50, 0.12), AutoStopAction::Continue);
        }
        assert!(d.heard_speech);

        // 850 ms of silence still continues; 900 ms triggers StopAndSynthesize.
        for _ in 0..17 {
            assert_eq!(d.update(50, 0.005), AutoStopAction::Continue);
        }
        assert_eq!(d.update(50, 0.005), AutoStopAction::StopAndSynthesize);
    }

    #[test]
    fn auto_stop_cancels_after_prolonged_silence_without_speech() {
        let mut d = AutoStopDetector::default();
        let mut action = AutoStopAction::Continue;
        for _ in 0..170 {
            action = d.update(50, 0.002);
            if action != AutoStopAction::Continue {
                break;
            }
        }
        assert_eq!(action, AutoStopAction::CancelEmpty);
    }
}
