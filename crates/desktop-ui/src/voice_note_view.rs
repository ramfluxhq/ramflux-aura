//! View model of the Voice Message Translator window: plain data published by the desktop worker
//! and drawn by the `voice_note_window_view` module.

/// Delivery mode for a synthesized voice message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VoiceNoteDelivery {
    /// Mode 1: export clean `.m4a` audio (trimmed silence) and put the file URL on the clipboard
    /// so `Cmd+V` pastes and sends it directly in WhatsApp, Telegram or WeChat.
    ClipboardFile,
    /// Mode 2: switch system default input to the virtual microphone, poll Core Audio at 10 ms
    /// and inject the pre-synthesized audio from `0 ms` the instant the chat app starts recording.
    #[default]
    VirtualMic,
}

/// Lifecycle phase of the Voice Message Translator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VoiceNotePhase {
    /// Ready to record a new message.
    #[default]
    Idle,
    /// Recording the user's voice from their physical microphone.
    Recording,
    /// Running whole-utterance ASR -> translation -> cloned TTS + `.m4a` export.
    Processing,
    /// Synthesized audio is ready (and copied to clipboard when in Mode 1).
    Ready,
    /// Playing the synthesized audio locally on headphones/speakers as a preview.
    Previewing,
    /// Mode 2: virtual mic is active, waiting for WhatsApp / Telegram / WeChat to start recording.
    Armed,
    /// Mode 2: external app opened the virtual mic; injecting pre-synthesized audio now.
    Injecting,
    /// Mode 2: playback into the virtual mic finished; the user can release to send.
    Injected,
}

impl VoiceNotePhase {
    /// The i18n key of the chip label.
    pub const fn chip_key(self) -> &'static str {
        match self {
            Self::Idle => "voicenote.chip.idle",
            Self::Recording => "voicenote.chip.recording",
            Self::Processing => "voicenote.chip.processing",
            Self::Ready => "voicenote.chip.ready",
            Self::Previewing => "voicenote.chip.previewing",
            Self::Armed => "voicenote.chip.armed",
            Self::Injecting => "voicenote.chip.injecting",
            Self::Injected => "voicenote.chip.injected",
        }
    }
}

/// Snapshot of the Voice Message Translator displayed by the UI.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VoiceNotePanel {
    /// Current lifecycle phase.
    pub phase: VoiceNotePhase,
    /// Selected delivery mode (Mode 1 clipboard vs Mode 2 virtual mic).
    pub delivery: VoiceNoteDelivery,
    /// Elapsed recording milliseconds while `phase == Recording`.
    pub recording_ms: u32,
    /// Peak microphone input amplitude (`0.0..=1.0`) while recording.
    pub input_peak: f32,
    /// Recognized source text.
    pub source_text: String,
    /// Translated text synthesized into audio.
    pub translated_text: String,
    /// Duration of the synthesized (silence-trimmed) audio in milliseconds.
    pub audio_duration_ms: u32,
    /// Exported audio file path (`.m4a` or `.wav`), when ready.
    pub audio_path: Option<String>,
    /// Whether the audio file has been copied to the system clipboard.
    pub copied_to_clipboard: bool,
    /// Visible error detail, if the last action failed.
    pub error: Option<String>,
}

impl VoiceNotePanel {
    /// Whether a synthesized audio note is available to copy, preview or inject.
    pub fn has_audio(&self) -> bool {
        self.audio_duration_ms > 0
            && matches!(
                self.phase,
                VoiceNotePhase::Ready
                    | VoiceNotePhase::Previewing
                    | VoiceNotePhase::Armed
                    | VoiceNotePhase::Injecting
                    | VoiceNotePhase::Injected
            )
    }

    /// Whether starting a new recording is allowed right now.
    pub fn can_record(&self) -> bool {
        matches!(
            self.phase,
            VoiceNotePhase::Idle | VoiceNotePhase::Ready | VoiceNotePhase::Injected
        )
    }
}

/// Command strings pushed by the Voice Message Translator window.
pub mod command {
    /// Start recording from the physical microphone.
    pub const RECORD: &str = "VoiceNoteRecord";
    /// Stop recording and run offline ASR + MT + cloned TTS.
    pub const STOP: &str = "VoiceNoteStop";
    /// Cancel an active recording, synthesis or armed virtual-mic session.
    pub const CANCEL: &str = "VoiceNoteCancel";
    /// Clear the current synthesized note.
    pub const CLEAR: &str = "VoiceNoteClear";
    /// Select Mode 1 (clipboard audio file).
    pub const MODE_CLIPBOARD: &str = "VoiceNoteModeClipboard";
    /// Select Mode 2 (zero-latency virtual mic injection).
    pub const MODE_VIRTUAL_MIC: &str = "VoiceNoteModeVirtualMic";
    /// Copy the exported `.m4a` file URL to the system clipboard.
    pub const COPY_FILE: &str = "VoiceNoteCopyFile";
    /// Reveal the exported audio file in Finder.
    pub const REVEAL_FILE: &str = "VoiceNoteRevealFile";
    /// Play the synthesized audio locally for preview.
    pub const PREVIEW: &str = "VoiceNotePreview";
    /// Arm the virtual mic and wait for an app to start recording (Mode 2).
    pub const ARM_VIRTUAL_MIC: &str = "VoiceNoteArmVirtualMic";
    /// Manually trigger immediate playback into the armed virtual mic.
    pub const INJECT_NOW: &str = "VoiceNoteInjectNow";
    /// Disarm the virtual mic and restore the physical default microphone.
    pub const DISARM_VIRTUAL_MIC: &str = "VoiceNoteDisarmVirtualMic";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_phase_has_a_translated_chip_label() {
        for phase in [
            VoiceNotePhase::Idle,
            VoiceNotePhase::Recording,
            VoiceNotePhase::Processing,
            VoiceNotePhase::Ready,
            VoiceNotePhase::Previewing,
            VoiceNotePhase::Armed,
            VoiceNotePhase::Injecting,
            VoiceNotePhase::Injected,
        ] {
            assert_ne!(rfa_i18n::t(phase.chip_key()), phase.chip_key());
        }
    }

    #[test]
    fn can_record_and_has_audio_follow_phase() {
        let mut p = VoiceNotePanel::default();
        assert!(p.can_record());
        assert!(!p.has_audio());

        p.phase = VoiceNotePhase::Recording;
        assert!(!p.can_record());

        p.phase = VoiceNotePhase::Ready;
        p.audio_duration_ms = 2100;
        assert!(p.can_record());
        assert!(p.has_audio());

        p.phase = VoiceNotePhase::Armed;
        assert!(!p.can_record());
        assert!(p.has_audio());
    }
}
