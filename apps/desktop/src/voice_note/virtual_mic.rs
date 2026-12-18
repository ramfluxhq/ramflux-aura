//! Mode 2 (zero-latency virtual microphone injection): switches system default input to
//! `Ramflux Aura Microphone`, polls Core Audio at 10 ms for any local app opening the virtual mic
//! (WhatsApp, Telegram, WeChat, Zoom, FaceTime), and immediately streams the pre-synthesized
//! translated audio with a 30 ms lead-in (<50 ms total offset).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rfa_config::AppConfig;
use rfa_desktop_ui::voice_note_view::VoiceNotePhase;

use super::pipeline::ReadyNote;

/// Tiny lead-in silence prepended before playback so a chat app's recorder spin-up never clips
/// the first consonant while keeping total start latency strictly under 50 ms.
#[cfg(target_os = "macos")]
const LEAD_IN_MS: u32 = 30;
/// Core Audio poll interval while waiting for an external app to press record.
#[cfg(target_os = "macos")]
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Maximum wait while armed for an external app to start recording before automatically
/// disarming and restoring the physical microphone so the system input never stays stuck.
#[cfg(target_os = "macos")]
const ARM_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum wait after playback finishes before restoring the default microphone even if the app
/// keeps the input stream open.
#[cfg(target_os = "macos")]
const POST_PLAY_HOLD: Duration = Duration::from_secs(3);

/// Outcome of an armed virtual-mic injection session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InjectOutcome {
    /// Audio was injected to completion.
    Injected,
    /// Timed out waiting for a chat app to open the virtual mic; physical mic was restored.
    TimedOut,
    /// Cancelled before injection completed.
    Cancelled,
}

#[cfg(target_os = "macos")]
pub(crate) fn arm_and_inject(
    note: &ReadyNote,
    config: &AppConfig,
    data_dir: &Path,
    cancel: &AtomicBool,
    inject_now: &AtomicBool,
    on_update: impl Fn(VoiceNotePhase, Option<String>),
) -> Result<InjectOutcome, String> {
    use rfa_audio::call_activity::native::read_all_apps_activity;
    use rfa_audio::call_activity::{CallJudgement, judge_call};
    use rfa_audio::device_directory::device_is_running_somewhere;
    use rfa_audio::driver_status::DriverVariant;
    use rfa_audio::input_policy::OWN_MIC_UID;
    use rfa_audio::routing::{
        CoreAudioRouting, EnterRequest, FileJournalStore, OsSystem, RoutingController,
    };
    use rfa_audio::virtual_mic::{VirtualMicOptions, VirtualMicSink};
    use rfa_ports::AudioSink;

    use super::audio::{CueKind, play_cue, prepend_silence, write_pcm_to_sink};

    let mut sink = VirtualMicSink::open(&VirtualMicOptions::from_config(
        &config.audio.virtual_mic_device,
        Some(DriverVariant::Usb),
    ))
    .map_err(|e| format!("virtual microphone is not ready: {e}"))?;
    sink.start()
        .map_err(|e| format!("failed to start virtual microphone: {e}"))?;

    let routing =
        CoreAudioRouting::new().map_err(|e| format!("cannot access system audio routing: {e}"))?;
    let mut controller =
        RoutingController::new(routing, OsSystem, FileJournalStore::in_dir(data_dir));
    let request = EnterRequest {
        required_variant: Some(DriverVariant::Usb),
        configured_input: config.audio.input_device.clone(),
    };
    crate::routing_recovery::set_call_mode(true);
    if let Err(e) = controller.enter_call_mode(&request) {
        sink.stop();
        crate::routing_recovery::set_call_mode(false);
        return Err(format!(
            "could not switch default input to virtual mic: {e}"
        ));
    }

    // RAII guard ensures the physical microphone is always restored on every exit path.
    struct Guard {
        sink: VirtualMicSink,
        controller: RoutingController<CoreAudioRouting, OsSystem, FileJournalStore>,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            self.sink.stop();
            if let Err(e) = self.controller.leave_call_mode() {
                tracing::warn!(error = %e, "voice note: failed to restore default input");
            }
            crate::routing_recovery::set_call_mode(false);
        }
    }
    let mut guard = Guard { sink, controller };

    // Pre-build the lead-in padded buffer BEFORE polling so trigger -> first sample is <1 ms.
    let padded = prepend_silence(&note.pcm, note.sample_rate, LEAD_IN_MS);

    on_update(VoiceNotePhase::Armed, None);
    play_cue(CueKind::Ready);
    tracing::info!(
        duration_ms = note.duration_ms,
        lead_in_ms = LEAD_IN_MS,
        timeout_s = ARM_TIMEOUT.as_secs(),
        "voice note virtual mic armed; waiting for chat app to start recording"
    );

    // Wait for any external app to open Ramflux Aura Microphone, or manual trigger.
    // Primary detector: Core Audio `kAudioDevicePropertyDeviceIsRunningSomewhere` on `OWN_MIC_UID`
    // (kernel/HAL-level, works for every app/helper process including WhatsApp, Telegram, WeChat,
    // Zoom, browsers). Fallback detector: process-object audio activity enumeration.
    let armed_at = Instant::now();
    let mut warned_wrong_mic = false;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(InjectOutcome::Cancelled);
        }
        if armed_at.elapsed() >= ARM_TIMEOUT {
            tracing::warn!(
                timeout_s = ARM_TIMEOUT.as_secs(),
                "voice note virtual mic arm timed out; restoring physical microphone"
            );
            play_cue(CueKind::Warning);
            return Ok(InjectOutcome::TimedOut);
        }
        if inject_now.swap(false, Ordering::AcqRel) {
            tracing::info!("voice note manual virtual-mic injection triggered");
            break;
        }
        if device_is_running_somewhere(OWN_MIC_UID) == Some(true) {
            tracing::info!(
                source = "device_is_running_somewhere",
                "voice note detected app recording on virtual mic; injecting now"
            );
            break;
        }
        if let Ok(activity) = read_all_apps_activity() {
            match judge_call(&activity, OWN_MIC_UID) {
                CallJudgement::ActiveOnOurMicrophone { .. } => {
                    tracing::info!(
                        source = "process_activity",
                        "voice note detected app recording on virtual mic; injecting now"
                    );
                    break;
                }
                CallJudgement::ActiveOnOtherMicrophone { devices } if !warned_wrong_mic => {
                    let names = devices
                        .iter()
                        .map(|d| d.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    tracing::warn!(
                        other_devices = %names,
                        "voice note: chat app is recording on another microphone instead of Ramflux Aura Microphone"
                    );
                    warned_wrong_mic = true;
                    play_cue(CueKind::Warning);
                    on_update(
                        VoiceNotePhase::Armed,
                        Some(format!(
                            "App is recording on `{names}` instead of Ramflux Aura Microphone; set its microphone to System Default or Ramflux Aura Microphone."
                        )),
                    );
                }
                _ => {}
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    on_update(VoiceNotePhase::Injecting, None);
    write_pcm_to_sink(&mut guard.sink, &padded, note.sample_rate, cancel)?;
    if cancel.load(Ordering::Acquire) {
        return Ok(InjectOutcome::Cancelled);
    }

    on_update(VoiceNotePhase::Injected, None);
    play_cue(CueKind::Done);
    tracing::info!("voice note virtual-mic playback finished");

    // Hold the virtual mic briefly while the user releases the chat app's record button, then
    // restore the physical microphone automatically.
    let wait_start = Instant::now();
    while !cancel.load(Ordering::Acquire) && wait_start.elapsed() < POST_PLAY_HOLD {
        if device_is_running_somewhere(OWN_MIC_UID) == Some(false) {
            break;
        }
        if let Ok(activity) = read_all_apps_activity()
            && !matches!(
                judge_call(&activity, OWN_MIC_UID),
                CallJudgement::ActiveOnOurMicrophone { .. }
            )
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    Ok(InjectOutcome::Injected)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn arm_and_inject(
    _note: &ReadyNote,
    _config: &AppConfig,
    _data_dir: &Path,
    _cancel: &AtomicBool,
    _inject_now: &AtomicBool,
    _on_update: impl Fn(VoiceNotePhase, Option<String>),
) -> Result<InjectOutcome, String> {
    Err("virtual microphone injection is currently supported on macOS only".to_owned())
}
