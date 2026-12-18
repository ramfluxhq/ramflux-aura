//! Offline whole-message ASR -> MT -> cloned TTS synthesis for Voice Message Translator.
//!
//! Reuses `ProviderHost` for `Direction::Outgoing` (the exact same `qwen3-asr`, Apple/LLM
//! translator and `qwen3-tts` with the owner's cloned voice profile) and keeps the engines warm
//! across messages until released (e.g. when call mode starts or the app exits).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rfa_config::AppConfig;
use rfa_media::{ClauseId, Direction, MonoTime, SegmentId};
use rfa_ports::{AsrContext, CancellationToken, MtDelta, MtRequest, TtsItem, TtsRequest};
use rfa_session::call::DirectionBuild;

use crate::call_kit::config::ConfigSource;
use crate::call_kit::providers::ProviderHost;
use crate::call_kit::trace::NullTrace;

use super::audio::{duration_ms, export_audio_file, trim_silence};

/// A finished translated voice message ready for Mode 1 (clipboard file) and Mode 2 (virtual mic).
#[derive(Clone, Debug)]
pub(crate) struct ReadyNote {
    pub source_text: String,
    pub translated_text: String,
    pub pcm: Vec<f32>,
    pub sample_rate: u32,
    pub duration_ms: u32,
    pub audio_path: PathBuf,
}

/// Configuration fingerprint that invalidates warm providers when relevant settings change.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProviderKey {
    ui_language: String,
    self_language: String,
    peer_language: String,
    translation_engine: String,
    use_clone: bool,
    self_profile_id: String,
}

impl ProviderKey {
    fn from(c: &AppConfig) -> Self {
        Self {
            ui_language: c.ui.language.clone(),
            self_language: c.call.self_language.clone(),
            peer_language: c.call.peer_language.clone(),
            translation_engine: c.call.translation_engine.clone(),
            use_clone: c.voice.use_clone_outgoing,
            self_profile_id: c.voice.self_profile_id.clone(),
        }
    }
}

/// Warm outgoing providers owned by the voice-note worker thread.
pub(crate) struct WarmVoiceNoteProviders {
    config_source: ConfigSource,
    host: Option<ProviderHost>,
    build: Option<DirectionBuild>,
    key: Option<ProviderKey>,
}

impl WarmVoiceNoteProviders {
    pub(crate) fn new(config_source: ConfigSource) -> Self {
        Self {
            config_source,
            host: None,
            build: None,
            key: None,
        }
    }

    /// Release all loaded engines (e.g. before call mode starts or on shutdown).
    pub(crate) fn release(&mut self) {
        self.build = None;
        if let Some(mut host) = self.host.take() {
            host.release();
        }
        self.key = None;
    }

    fn ensure_ready(&mut self) -> Result<&DirectionBuild, String> {
        let cfg = (self.config_source)();
        let new_key = ProviderKey::from(&cfg);
        if self.build.is_none() || self.key.as_ref() != Some(&new_key) {
            self.release();
            let mut host =
                ProviderHost::new(Arc::clone(&self.config_source), vec![Direction::Outgoing]);
            let prepared = host.prepare(Arc::new(NullTrace)).map_err(|failure| {
                let msg = failure
                    .faults
                    .iter()
                    .map(|f| f.detail.as_str())
                    .collect::<Vec<_>>()
                    .join("; ");
                tracing::warn!(error = %msg, "voice note provider preparation failed");
                msg
            })?;
            let Some(direction) = prepared.directions.into_iter().next() else {
                host.release();
                return Err("no outgoing translation provider was prepared".to_owned());
            };
            self.host = Some(host);
            self.build = Some(direction);
            self.key = Some(new_key);
        }
        self.build
            .as_ref()
            .ok_or_else(|| "no outgoing translation provider was prepared".to_owned())
    }

    /// Run offline whole-utterance ASR -> MT -> cloned TTS -> trimmed PCM + `.m4a` export.
    pub(crate) fn synthesize(
        &mut self,
        pcm_16k: &[f32],
        notes_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<ReadyNote, String> {
        if pcm_16k.len() < 1600 {
            return Err("recording is too short; speak for at least 0.2 s".to_owned());
        }
        let build = self.ensure_ready()?;
        let source_lang = build.params.source;
        let target_lang = build.params.target;
        let voice = build.params.voice.clone();

        // 1. Offline whole-utterance ASR.
        let mut asr_stream = build
            .providers
            .asr
            .open(source_lang, AsrContext::default())
            .map_err(|e| format!("recognition failed to open: {e}"))?;
        let mut parts: Vec<String> = Vec::new();
        let chunk_size = 3200; // 200 ms at 16 kHz
        let mut offset = 0usize;
        while offset < pcm_16k.len() {
            if cancel.is_cancelled() {
                return Err("cancelled".to_owned());
            }
            let end = (offset + chunk_size).min(pcm_16k.len());
            let ts = MonoTime::from_millis((end as u64 * 1000) / 16_000);
            if let Some(hyp) = asr_stream
                .feed(&pcm_16k[offset..end], ts)
                .map_err(|e| format!("recognition failed: {e}"))?
                && hyp.is_final
                && !hyp.text.trim().is_empty()
            {
                parts.push(hyp.text.trim().to_owned());
            }
            offset = end;
        }
        let final_hyp = asr_stream
            .finalize(cancel)
            .map_err(|e| format!("recognition failed: {e}"))?;
        if !final_hyp.text.trim().is_empty() {
            parts.push(final_hyp.text.trim().to_owned());
        }
        let source_text = parts.join(" ").trim().to_owned();
        if source_text.is_empty() {
            return Err("no speech was recognized in the recording".to_owned());
        }

        // 2. Whole-message translation.
        let clause = ClauseId::new(SegmentId::first(Direction::Outgoing), 0);
        let mut mt_stream = build
            .providers
            .mt
            .translate(MtRequest {
                clause,
                source: source_lang,
                target: target_lang,
                text: source_text.clone(),
                context: Vec::new(),
                glossary: Vec::new(),
                strict_language: false,
            })
            .map_err(|e| format!("translation failed to start: {e}"))?;
        let mut translated_text = String::new();
        while let Some(item) = mt_stream.next(cancel) {
            match item.map_err(|e| format!("translation failed: {e}"))? {
                MtDelta::Text(delta) => translated_text.push_str(&delta),
                MtDelta::Done { .. } => break,
            }
        }
        let translated_text = translated_text.trim().to_owned();
        if translated_text.is_empty() {
            return Err("translation returned empty text".to_owned());
        }

        // 3. Whole-message cloned TTS synthesis.
        let mut tts_stream = build
            .providers
            .tts
            .synthesize(TtsRequest {
                clause,
                text: translated_text.clone(),
                lang: target_lang,
                voice,
            })
            .map_err(|e| format!("voice synthesis failed to start: {e}"))?;
        let mut raw_pcm: Vec<f32> = Vec::new();
        let mut sample_rate = 24_000u32;
        while let Some(item) = tts_stream.next(cancel) {
            match item.map_err(|e| format!("voice synthesis failed: {e}"))? {
                TtsItem::Chunk(chunk) => {
                    sample_rate = chunk.rate.hz();
                    raw_pcm.extend_from_slice(&chunk.samples);
                }
                TtsItem::Done { .. } => break,
            }
        }
        if raw_pcm.is_empty() {
            return Err("voice synthesis produced no audio".to_owned());
        }

        let pcm = trim_silence(&raw_pcm, sample_rate);
        let audio_ms = duration_ms(pcm.len(), sample_rate);
        let audio_path = export_audio_file(&pcm, sample_rate, notes_dir)?;
        tracing::info!(
            source_chars = source_text.chars().count(),
            translated_chars = translated_text.chars().count(),
            audio_ms,
            sample_rate,
            path = %audio_path.display(),
            "voice note synthesized"
        );
        Ok(ReadyNote {
            source_text,
            translated_text,
            pcm,
            sample_rate,
            duration_ms: audio_ms,
            audio_path,
        })
    }
}
