//! Shared single-instance model weight pool and fail-closed provider resolution for `rfa-voice-host`.
//!
//! Production builds use [`LiveProviderFactory`] backed by `rfa_providers::ProviderRegistry` and
//! `rfa_models::ModelStore`. Multiple concurrent sessions share the same in-process engine leases
//! (zero duplicate weight loading) and fail closed with structured [`ProblemReport`] errors whenever
//! any required model or runtime is missing or unverified.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use rfa_config::AppConfig;
use rfa_config::paths::AppPaths;
use rfa_media::{Direction, Lang};
use rfa_models::{
    Catalogue, FailReason, InstallState, ModelId, ModelStore, NotReady, ReadyModel,
    StoreInstallState,
};
use rfa_ports::{RefineAsr, SpeechSynth, StreamingAsr, Translator, VadProvider, VoiceSelection};
use rfa_protocol::voice_rpc::{
    Lane, LiveEngineCounts, ProblemReport, SessionMode, SessionOpenRequest,
};
use rfa_providers::{
    BuildError, EnvCredentials, ModelSource, Problem, ProblemKind, ProviderRegistry, Slot,
    VoiceChoice, VoiceDirs,
};
use rfa_session::pipeline::PipelineProviders;

/// Providers leased for one [`SessionMode::AgentWork`] session.
#[derive(Clone)]
pub struct AgentWorkProviders {
    /// Voice activity detector for `Lane::Far`.
    pub vad: Arc<dyn VadProvider>,
    /// Streaming ASR for `Lane::Far`.
    pub asr: Arc<dyn StreamingAsr>,
    /// Streaming TTS for `Lane::Near`.
    pub tts: Arc<dyn SpeechSynth>,
    /// Resolved voice selection for `Lane::Near`.
    pub voice: VoiceSelection,
}

/// Providers leased for one direction of [`SessionMode::CallTranslation`].
#[derive(Clone)]
pub struct CallLaneProviders {
    /// Source lane (`Near` or `Far`).
    pub source_lane: Lane,
    /// Corresponding pipeline direction (`Near -> Outgoing`, `Far -> Incoming`).
    pub direction: Direction,
    /// Source language spoken on `source_lane`.
    pub source_lang: Lang,
    /// Target language emitted on `source_lane.opposite()`.
    pub target_lang: Lang,
    /// Leased pipeline providers (shared across concurrent sessions).
    pub providers: PipelineProviders,
    /// Output TTS voice selection.
    pub voice: VoiceSelection,
}

/// Abstract backend factory allowing [`crate::VoiceHostServer`] to bind either the real
/// [`LiveProviderFactory`] or deterministic test fixtures in automated verification.
pub trait VoiceBackendFactory: Send + Sync {
    /// Snapshot of currently loaded shared engines.
    fn live_engines(&self) -> LiveEngineCounts;

    /// Check overall host readiness for `HostStatus` / `EnsureModels`.
    fn check_models(
        &self,
        mode: SessionMode,
        near_lang: Lang,
        far_lang: Lang,
        voice_id: Option<&str>,
    ) -> Vec<ProblemReport>;

    /// Lease VAD + ASR + TTS for one `AgentWork` session. Fails closed with structured problems.
    fn lease_agent_work(
        &self,
        req: &SessionOpenRequest,
        near_lang: Lang,
        far_lang: Lang,
    ) -> Result<AgentWorkProviders, Vec<ProblemReport>>;

    /// Lease bidirectional providers for `CallTranslation` / `HybridCallAndAgent`.
    fn lease_call_translation(
        &self,
        req: &SessionOpenRequest,
        near_lang: Lang,
        far_lang: Lang,
    ) -> Result<Vec<CallLaneProviders>, Vec<ProblemReport>>;
}

/// Read-only view of the on-disk [`ModelStore`] matching `rfa-desktop`'s model verification rules.
struct StoreModels {
    store: ModelStore,
    catalogue: Arc<Catalogue>,
}

impl StoreModels {
    fn open(models_dir: PathBuf, catalogue: Arc<Catalogue>) -> Result<Self, String> {
        let store = ModelStore::open(models_dir).map_err(|e| e.to_string())?;
        Ok(Self { store, catalogue })
    }
}

impl ModelSource for StoreModels {
    fn ready(&self, id: &ModelId) -> Result<ReadyModel, NotReady> {
        let entry = self.catalogue.get(id).ok_or(NotReady::NoSelection)?;
        if let Some(ready) = self.store.ready(entry) {
            return Ok(ready);
        }
        match self.store.install_state(entry) {
            StoreInstallState::Corrupt => Err(NotReady::Failed {
                id: id.clone(),
                reason: FailReason::ChecksumMismatch {
                    file: entry
                        .files
                        .first()
                        .map(|f| f.name.clone())
                        .unwrap_or_default(),
                },
            }),
            StoreInstallState::Partial { done } => Err(NotReady::InProgress {
                id: id.clone(),
                state: InstallState::Paused {
                    done,
                    total: entry.total_size(),
                },
            }),
            _ => Err(NotReady::NotInstalled {
                id: id.clone(),
                size: entry.total_size(),
            }),
        }
    }
}

/// Production backend factory wrapping one shared [`ProviderRegistry`] (zero duplicate model loads).
pub struct LiveProviderFactory {
    registry: Arc<ProviderRegistry>,
    config: AppConfig,
    voice_dirs: Option<VoiceDirs>,
}

#[derive(serde::Deserialize)]
struct LocalPresetMeta {
    #[serde(default)]
    language: Option<String>,
}

fn valid_preset_dir_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Inspect `<presets_dir>/<name>/reference.wav` + optional `preset.json` (`{"language": ...}`).
/// Returns `Some(true)` if the preset explicitly targets `lang` (or carries a `-{lang}`/`_{lang}`
/// suffix without a conflicting `preset.json`), `Some(false)` if it is a valid language-neutral
/// preset compatible with `lang`, and `None` if missing, malformed, or explicitly bound to another
/// language.
fn inspect_local_preset(presets_dir: &Path, name: &str, lang: Lang) -> Option<bool> {
    let name = name.trim();
    if !valid_preset_dir_id(name) {
        return None;
    }
    let dir = presets_dir.join(name);
    if !dir.is_dir() || !dir.join("reference.wav").is_file() {
        return None;
    }
    let declared_lang = match fs::read_to_string(dir.join("preset.json")) {
        Ok(text) => {
            let parsed: LocalPresetMeta = serde_json::from_str(&text).ok()?;
            match parsed
                .language
                .as_deref()
                .map(str::trim)
                .filter(|l| !l.is_empty())
            {
                Some(tag) => {
                    let found = Lang::from_str(tag).ok().or_else(|| {
                        tag.split(['-', '_'])
                            .next()
                            .and_then(|p| Lang::from_str(p).ok())
                    })?;
                    if found != lang {
                        return None;
                    }
                    Some(found)
                }
                None => None,
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return None,
    };
    let lower = name.to_ascii_lowercase();
    let suffix_dash = format!("-{}", lang.code());
    let suffix_under = format!("_{}", lang.code());
    let exact_match = declared_lang == Some(lang)
        || lower == lang.code()
        || lower.ends_with(&suffix_dash)
        || lower.ends_with(&suffix_under);
    Some(exact_match)
}

fn discover_installed_preset(presets_dir: &Path, lang: Lang) -> Option<String> {
    let rd = fs::read_dir(presets_dir).ok()?;
    let mut names = BTreeSet::new();
    for entry in rd.flatten() {
        if let Ok(name) = entry.file_name().into_string()
            && valid_preset_dir_id(&name)
        {
            names.insert(name);
        }
    }
    let mut neutral_fallback = None;
    for name in names {
        match inspect_local_preset(presets_dir, &name, lang) {
            Some(true) => return Some(name),
            Some(false) if neutral_fallback.is_none() => {
                neutral_fallback = Some(name);
            }
            _ => {}
        }
    }
    neutral_fallback
}

fn has_enrolled_voice_profile(voices_dir: &Path, profile_id: &str, lang: Lang) -> bool {
    let base = profile_id.trim();
    if !valid_preset_dir_id(base) {
        return false;
    }
    let candidates = [
        format!("{base}-{}", lang.code()),
        base.to_owned(),
        format!("{base}-zh"),
        format!("{base}-en"),
        format!("{base}-ru"),
    ];
    candidates.iter().any(|id| {
        valid_preset_dir_id(id)
            && voices_dir.join(id).join("reference.wav").is_file()
            && voices_dir.join(id).join("profile.json").is_file()
    })
}

impl LiveProviderFactory {
    /// Open the Aura model store and construct a shared [`ProviderRegistry`].
    pub fn open(config: &AppConfig, paths: &AppPaths) -> Result<Self, String> {
        let catalogue = Arc::new(Catalogue::embedded());
        let models = StoreModels::open(paths.models_dir.clone(), Arc::clone(&catalogue))?;
        let voice_dirs = VoiceDirs::from_paths(paths);
        let registry = Arc::new(ProviderRegistry::new(
            config,
            catalogue,
            Arc::new(models),
            Arc::new(EnvCredentials::from_process()),
            voice_dirs.clone(),
        ));
        Ok(Self {
            registry,
            config: config.clone(),
            voice_dirs: Some(voice_dirs),
        })
    }

    /// Wrap an already-constructed [`ProviderRegistry`].
    pub fn from_registry(registry: Arc<ProviderRegistry>) -> Self {
        Self {
            registry,
            config: AppConfig::default(),
            voice_dirs: None,
        }
    }

    /// Resolve a requested `voice_id` into a [`VoiceChoice`] for `lang`.
    ///
    /// - Explicit `"clone"` / `"own_clone"` selects [`VoiceChoice::OwnClone`].
    /// - Any explicit non-empty preset other than `"default"` passes through verbatim so unknown
    ///   preset names fail closed (`VoicePresetUnknown`) without silent substitution.
    /// - `None`, `Some("")`, or `Some("default")` resolves deterministically from:
    ///   1. An explicit `"default"` preset directory if installed and compatible with `lang`;
    ///   2. Configured `assistant.voice_preset` / `voice.incoming_preset` / `voice.fallback_preset`;
    ///   3. Configured `OwnClone` when `voice.self_profile_id` is enrolled on disk;
    ///   4. Installed presets under `<data_dir>/voice-presets/` (preferring language-matched
    ///      presets before cross-lingual presets);
    ///   5. Fail-closed fallback (`""` or `"default"`) when no preset or profile exists on disk.
    pub fn voice_choice_for_lang(&self, voice_id: Option<&str>, lang: Lang) -> VoiceChoice {
        let trimmed = voice_id.map(str::trim).filter(|s| !s.is_empty());
        if let Some(raw) = trimmed {
            if raw.eq_ignore_ascii_case("clone") || raw.eq_ignore_ascii_case("own_clone") {
                return VoiceChoice::OwnClone;
            }
            if !raw.eq_ignore_ascii_case("default") {
                return VoiceChoice::Preset(raw.to_owned());
            }
            if let Some(dirs) = &self.voice_dirs
                && inspect_local_preset(&dirs.presets, "default", lang).is_some()
            {
                return VoiceChoice::Preset("default".to_owned());
            }
        }

        for configured in [
            self.config.assistant.voice_preset.trim(),
            self.config.voice.incoming_preset.trim(),
            self.config.voice.fallback_preset.trim(),
        ] {
            if configured.is_empty() {
                continue;
            }
            let ok_on_disk = self
                .voice_dirs
                .as_ref()
                .is_none_or(|dirs| inspect_local_preset(&dirs.presets, configured, lang).is_some());
            if ok_on_disk {
                return VoiceChoice::Preset(configured.to_owned());
            }
        }

        if (self
            .config
            .assistant
            .voice
            .trim()
            .eq_ignore_ascii_case("clone")
            || self.config.voice.use_clone_outgoing)
            && !self.config.voice.self_profile_id.trim().is_empty()
            && self.voice_dirs.as_ref().is_some_and(|dirs| {
                has_enrolled_voice_profile(&dirs.profiles, &self.config.voice.self_profile_id, lang)
            })
        {
            return VoiceChoice::OwnClone;
        }

        if let Some(dirs) = &self.voice_dirs
            && let Some(discovered) = discover_installed_preset(&dirs.presets, lang)
        {
            return VoiceChoice::Preset(discovered);
        }

        if !self.config.voice.self_profile_id.trim().is_empty()
            && self.voice_dirs.as_ref().is_some_and(|dirs| {
                has_enrolled_voice_profile(&dirs.profiles, &self.config.voice.self_profile_id, lang)
            })
        {
            return VoiceChoice::OwnClone;
        }

        match trimmed {
            Some(default_name) => VoiceChoice::Preset(default_name.to_owned()),
            None => VoiceChoice::Preset(String::new()),
        }
    }
}

impl VoiceBackendFactory for LiveProviderFactory {
    fn live_engines(&self) -> LiveEngineCounts {
        let live = self.registry.live_engines();
        LiveEngineCounts {
            tts: live.tts,
            mt: live.mt,
            asr: live.asr,
            refine: live.refine,
            vad: live.vad,
        }
    }

    fn check_models(
        &self,
        mode: SessionMode,
        near_lang: Lang,
        far_lang: Lang,
        voice_id: Option<&str>,
    ) -> Vec<ProblemReport> {
        let mut problems = Vec::new();
        if let Err(p) = self.registry.resolve_vad() {
            problems.extend(p.iter().map(problem_to_report));
        }
        match mode {
            SessionMode::AgentWork => {
                if let Err(p) = self.registry.resolve_asr(far_lang) {
                    problems.extend(p.iter().map(problem_to_report));
                }
                let near_voice = self.voice_choice_for_lang(voice_id, near_lang);
                if let Err(p) = self.registry.resolve_tts(near_lang, &near_voice) {
                    problems.extend(p.iter().map(problem_to_report));
                }
            }
            SessionMode::CallTranslation | SessionMode::HybridCallAndAgent => {
                if let Err(p) = self.registry.resolve_asr(near_lang) {
                    problems.extend(p.iter().map(problem_to_report));
                }
                if let Err(p) = self.registry.resolve_asr(far_lang) {
                    problems.extend(p.iter().map(problem_to_report));
                }
                if let Err(p) = self.registry.resolve_mt(near_lang, far_lang) {
                    problems.extend(p.iter().map(problem_to_report));
                }
                if let Err(p) = self.registry.resolve_mt(far_lang, near_lang) {
                    problems.extend(p.iter().map(problem_to_report));
                }
                let far_voice = self.voice_choice_for_lang(voice_id, far_lang);
                if let Err(p) = self.registry.resolve_tts(far_lang, &far_voice) {
                    problems.extend(p.iter().map(problem_to_report));
                }
                let near_voice = self.voice_choice_for_lang(voice_id, near_lang);
                if let Err(p) = self.registry.resolve_tts(near_lang, &near_voice) {
                    problems.extend(p.iter().map(problem_to_report));
                }
            }
        }
        problems
    }

    fn lease_agent_work(
        &self,
        req: &SessionOpenRequest,
        near_lang: Lang,
        far_lang: Lang,
    ) -> Result<AgentWorkProviders, Vec<ProblemReport>> {
        let mut problems = Vec::new();
        let vad_spec = match self.registry.resolve_vad() {
            Ok(v) => Some(v.primary),
            Err(p) => {
                problems.extend(p.iter().map(problem_to_report));
                None
            }
        };
        let asr_spec = match self.registry.resolve_asr(far_lang) {
            Ok(a) => Some(a.primary),
            Err(p) => {
                problems.extend(p.iter().map(problem_to_report));
                None
            }
        };
        let voice = self.voice_choice_for_lang(req.voice_id.as_deref(), near_lang);
        let tts_spec = match self.registry.resolve_tts(near_lang, &voice) {
            Ok(t) => Some(t.primary),
            Err(p) => {
                problems.extend(p.iter().map(problem_to_report));
                None
            }
        };
        if !problems.is_empty() {
            return Err(problems);
        }

        let (Some(vad_spec), Some(asr_spec), Some(tts_spec)) = (vad_spec, asr_spec, tts_spec)
        else {
            return Err(vec![ProblemReport {
                role: None,
                slot: "primary".into(),
                kind: "internal_resolution_error".into(),
                message: "incomplete provider resolution".into(),
                model_id: None,
                size_bytes: None,
            }]);
        };

        let vad: Arc<dyn VadProvider> = self
            .registry
            .build_vad(&vad_spec)
            .map(Arc::from)
            .map_err(|e| vec![build_error_to_report("vad", &e)])?;
        let asr: Arc<dyn StreamingAsr> = self
            .registry
            .build_asr(&asr_spec)
            .map(Arc::from)
            .map_err(|e| vec![build_error_to_report("asr", &e)])?;
        let tts: Arc<dyn SpeechSynth> = self
            .registry
            .build_tts(&tts_spec)
            .map(Arc::from)
            .map_err(|e| vec![build_error_to_report("tts", &e)])?;

        Ok(AgentWorkProviders {
            vad,
            asr,
            tts,
            voice: tts_spec.voice.selection(),
        })
    }

    fn lease_call_translation(
        &self,
        req: &SessionOpenRequest,
        near_lang: Lang,
        far_lang: Lang,
    ) -> Result<Vec<CallLaneProviders>, Vec<ProblemReport>> {
        let mut problems = Vec::new();
        let vad_spec = match self.registry.resolve_vad() {
            Ok(v) => Some(v.primary),
            Err(p) => {
                problems.extend(p.iter().map(problem_to_report));
                None
            }
        };
        let mut lane_specs = Vec::new();
        for &lane in &req.active_lanes {
            let (direction, source_lang, target_lang) = match lane {
                Lane::Near => (Direction::Outgoing, near_lang, far_lang),
                Lane::Far => (Direction::Incoming, far_lang, near_lang),
            };
            let asr = match self.registry.resolve_asr(source_lang) {
                Ok(a) => Some(a.primary),
                Err(p) => {
                    problems.extend(p.iter().map(problem_to_report));
                    None
                }
            };
            let mt = match self.registry.resolve_mt(source_lang, target_lang) {
                Ok(m) => Some(m.primary),
                Err(p) => {
                    problems.extend(p.iter().map(problem_to_report));
                    None
                }
            };
            let target_voice = self.voice_choice_for_lang(req.voice_id.as_deref(), target_lang);
            let tts = match self.registry.resolve_tts(target_lang, &target_voice) {
                Ok(t) => Some(t.primary),
                Err(p) => {
                    problems.extend(p.iter().map(problem_to_report));
                    None
                }
            };
            if let (Some(asr), Some(mt), Some(tts)) = (asr, mt, tts) {
                lane_specs.push((lane, direction, source_lang, target_lang, asr, mt, tts));
            }
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        let Some(vad_spec) = vad_spec else {
            return Err(vec![ProblemReport {
                role: Some("vad".into()),
                slot: "primary".into(),
                kind: "no_provider_selected".into(),
                message: "VAD provider could not be resolved".into(),
                model_id: None,
                size_bytes: None,
            }]);
        };

        let mut out = Vec::with_capacity(lane_specs.len());
        for (lane, direction, source_lang, target_lang, asr_spec, mt_spec, tts_spec) in lane_specs {
            let vad: Arc<dyn VadProvider> = self
                .registry
                .build_vad(&vad_spec)
                .map(Arc::from)
                .map_err(|e| vec![build_error_to_report("vad", &e)])?;
            let asr: Arc<dyn StreamingAsr> = self
                .registry
                .build_asr(&asr_spec)
                .map(Arc::from)
                .map_err(|e| vec![build_error_to_report("asr", &e)])?;
            let refine: Option<Arc<dyn RefineAsr>> = None;
            let mt: Arc<dyn Translator> = self
                .registry
                .build_mt(&mt_spec)
                .map(Arc::from)
                .map_err(|e| vec![build_error_to_report("mt", &e)])?;
            let tts: Arc<dyn SpeechSynth> = self
                .registry
                .build_tts(&tts_spec)
                .map(Arc::from)
                .map_err(|e| vec![build_error_to_report("tts", &e)])?;
            out.push(CallLaneProviders {
                source_lane: lane,
                direction,
                source_lang,
                target_lang,
                providers: PipelineProviders {
                    vad,
                    asr,
                    refine,
                    mt,
                    tts,
                },
                voice: tts_spec.voice.selection(),
            });
        }
        Ok(out)
    }
}

/// Convert a [`Problem`] from `rfa-providers` into a wire-serializable [`ProblemReport`].
pub fn problem_to_report(problem: &Problem) -> ProblemReport {
    let slot = match problem.slot {
        Slot::Primary => "primary",
        Slot::Fallback => "fallback",
    }
    .to_owned();
    let (kind, model_id, size_bytes) = match &problem.kind {
        ProblemKind::ModelNotInstalled { model, size_bytes } => (
            "model_not_installed".to_owned(),
            Some(model.as_str().to_owned()),
            Some(*size_bytes),
        ),
        ProblemKind::ModelInstalling { model } => (
            "model_installing".to_owned(),
            Some(model.as_str().to_owned()),
            None,
        ),
        ProblemKind::ModelFailedVerification { model, .. } => (
            "model_failed_verification".to_owned(),
            Some(model.as_str().to_owned()),
            None,
        ),
        ProblemKind::ModelFailed { model, .. } => (
            "model_failed".to_owned(),
            Some(model.as_str().to_owned()),
            None,
        ),
        ProblemKind::RuntimeNotBuiltIn { .. } => ("runtime_not_built_in".to_owned(), None, None),
        ProblemKind::EndpointBlocked { .. } => ("endpoint_blocked".to_owned(), None, None),
        ProblemKind::NoProviderSelected => ("no_provider_selected".to_owned(), None, None),
        ProblemKind::UnknownProvider { .. } => ("unknown_provider".to_owned(), None, None),
        ProblemKind::InvalidLanguage { .. } => ("invalid_language".to_owned(), None, None),
        ProblemKind::LanguageNotSet { .. } => ("language_not_set".to_owned(), None, None),
        _ => ("provider_problem".to_owned(), None, None),
    };
    ProblemReport {
        role: problem.role.map(|r| r.to_string()),
        slot,
        kind,
        message: problem.to_string(),
        model_id,
        size_bytes,
    }
}

fn build_error_to_report(role: &str, err: &BuildError) -> ProblemReport {
    ProblemReport {
        role: Some(role.to_owned()),
        slot: "primary".into(),
        kind: "provider_build_failed".into(),
        message: err.to_string(),
        model_id: None,
        size_bytes: None,
    }
}

/// Parse a short BCP-47 language tag (`"zh"`, `"en"`, `"zh-CN"`, `"en-US"`) into [`Lang`].
pub fn parse_lang_tag(raw: &str) -> Result<Lang, Box<ProblemReport>> {
    let trimmed = raw.trim();
    if let Ok(lang) = trimmed.parse::<Lang>() {
        return Ok(lang);
    }
    let primary = trimmed.split(['-', '_']).next().unwrap_or("");
    primary.parse::<Lang>().map_err(|_| {
        Box::new(ProblemReport {
            role: None,
            slot: "primary".into(),
            kind: "invalid_language".into(),
            message: format!("unsupported language tag `{raw}`"),
            model_id: None,
            size_bytes: None,
        })
    })
}

/// Deterministic scripted providers for automated dual-process E2E tests (opt-in feature only).
#[cfg(any(test, feature = "test-fixtures"))]
pub mod fixtures {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use rfa_media::{ClauseId, Lang, MonoTime, PcmChunk, SampleRate};
    use rfa_ports::fakes::{FakeTranslator, MtScript};
    use rfa_ports::{
        AsrContext, AsrError, AsrHypothesis, AsrStream, CancellationToken, ProviderDescriptor,
        SegmentEnd, SpeechSynth, StreamingAsr, StreamingKind, Translator, TtsError, TtsItem,
        TtsRequest, TtsStream, VadEngine, VadError, VadProvider, VoiceReference, VoiceSelection,
    };
    use rfa_protocol::voice_rpc::{
        Lane, LiveEngineCounts, ProblemReport, SessionMode, SessionOpenRequest,
    };
    use rfa_session::pipeline::PipelineProviders;

    use super::{AgentWorkProviders, CallLaneProviders, VoiceBackendFactory};

    /// Energy-sensitive deterministic VAD engine: returns high probability (>0.9) on non-silent
    /// audio frames and low probability (<0.05) on silence, exercising real speech/barge-in timing.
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
            ProviderDescriptor::new("fixture-energy-vad", "energy-vad", StreamingKind::Native)
                .with_sample_rates([SampleRate::HZ_16000])
        }

        fn open(&self) -> Result<Box<dyn VadEngine>, VadError> {
            Ok(Box::new(EnergyVadEngine))
        }
    }

    /// Streaming ASR fixture whose emitted text varies strictly by language (`En` vs `Zh`) and
    /// tracks accumulated speech samples so `Near` and `Far` lanes stay cleanly distinguishable.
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
                let partial_end = self
                    .text
                    .char_indices()
                    .nth(4)
                    .map_or(self.text.len(), |(i, _)| i);
                return Ok(Some(AsrHypothesis {
                    text: self.text[..partial_end].to_owned(),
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
            ProviderDescriptor::new("fixture-asr", "scripted-asr", StreamingKind::Native)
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

    /// Deterministic 24 kHz TTS fixture emitting paced non-zero sine-wave chunks whose frequency
    /// encodes the target language (`Zh`: 440 Hz, `En`: 660 Hz) so barge-in cancellation and
    /// dual-lane non-crosstalk are verifiable at the raw PCM level.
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
                samples.push(0.25 * (2.0 * std::f32::consts::PI * self.freq_hz * t).sin());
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
            ProviderDescriptor::new("fixture-tone-tts", "tone-tts", StreamingKind::Native)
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

    /// Scripted backend factory for deterministic dual-process integration tests.
    pub struct TestFixtureFactory {
        vad: Arc<dyn VadProvider>,
        asr: Arc<dyn StreamingAsr>,
        tts: Arc<dyn SpeechSynth>,
        mt: Arc<dyn Translator>,
        leases: AtomicUsize,
        fail_models_not_ready: bool,
    }

    impl TestFixtureFactory {
        /// Build a ready fixture factory (shared single-instance providers across sessions).
        pub fn ready() -> Self {
            let clock = rfa_media::SystemClock::new();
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
                    chunk_delay: Duration::from_millis(25),
                    chunks_per_clause: 12,
                    chunk_samples: 2400, // 100 ms @ 24 kHz per chunk -> 1.2 s per clause for barge-in testing
                }),
                mt: Arc::new(mt),
                leases: AtomicUsize::new(0),
                fail_models_not_ready: false,
            }
        }

        /// Build a fail-closed factory simulating missing models (negative control).
        pub fn missing_models() -> Self {
            let mut f = Self::ready();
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
                    Lane::Near => (rfa_media::Direction::Outgoing, near_lang, far_lang),
                    Lane::Far => (rfa_media::Direction::Incoming, far_lang, near_lang),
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
}

#[cfg(test)]
mod tests {
    use std::fs;

    use rfa_config::AppConfig;
    use rfa_config::paths::AppPaths;
    use rfa_media::Lang;
    use rfa_providers::VoiceChoice;

    use super::LiveProviderFactory;

    fn test_paths(tmp: &tempfile::TempDir, cfg: &AppConfig) -> AppPaths {
        let root = tmp.path();
        AppPaths::from_roots(
            root.join("config"),
            root.join("data"),
            root.join("data").join("models"),
            cfg,
        )
    }

    #[test]
    fn default_voice_choice_discovers_installed_presets_and_fails_closed_when_absent_or_unknown() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = AppConfig::default();
        let paths = test_paths(&tmp, &cfg);
        paths.ensure_dirs().expect("ensure dirs");

        // Negative Control 1: Empty `voice-presets/` and `voices/` must NOT invent a fake voice;
        // `None` -> `Preset("")`, `Some("default")` -> `Preset("default")` so TTS resolution fails closed.
        let empty_factory = LiveProviderFactory::open(&cfg, &paths).expect("open factory");
        assert_eq!(
            empty_factory.voice_choice_for_lang(None, Lang::Zh),
            VoiceChoice::Preset(String::new())
        );
        assert_eq!(
            empty_factory.voice_choice_for_lang(Some("default"), Lang::En),
            VoiceChoice::Preset("default".to_owned())
        );

        // Positive Control 1: Language-tagged presets (`calm-zh` + `warm-en`) resolve automatically
        // per target language for both `None` (`aura.host.manage status`) and `Some("default")`.
        let presets_dir = paths.data_dir.join("voice-presets");
        fs::create_dir_all(presets_dir.join("calm-zh")).expect("mkdir calm-zh");
        fs::write(
            presets_dir.join("calm-zh").join("reference.wav"),
            b"RIFF....WAVE",
        )
        .expect("wav");
        fs::write(
            presets_dir.join("calm-zh").join("preset.json"),
            r#"{"language":"zh"}"#,
        )
        .expect("preset.json");

        fs::create_dir_all(presets_dir.join("warm-en")).expect("mkdir warm-en");
        fs::write(
            presets_dir.join("warm-en").join("reference.wav"),
            b"RIFF....WAVE",
        )
        .expect("wav");
        fs::write(
            presets_dir.join("warm-en").join("preset.json"),
            r#"{"language":"en"}"#,
        )
        .expect("preset.json");

        let factory = LiveProviderFactory::open(&cfg, &paths).expect("open factory");
        assert_eq!(
            factory.voice_choice_for_lang(None, Lang::Zh),
            VoiceChoice::Preset("calm-zh".to_owned())
        );
        assert_eq!(
            factory.voice_choice_for_lang(Some("default"), Lang::Zh),
            VoiceChoice::Preset("calm-zh".to_owned())
        );
        assert_eq!(
            factory.voice_choice_for_lang(None, Lang::En),
            VoiceChoice::Preset("warm-en".to_owned())
        );
        assert_eq!(
            factory.voice_choice_for_lang(Some("default"), Lang::En),
            VoiceChoice::Preset("warm-en".to_owned())
        );
        assert_eq!(
            factory.voice_choice_for_lang(Some("clone"), Lang::Zh),
            VoiceChoice::OwnClone
        );

        // Negative Control 2: Explicit unknown preset ID must NEVER silently fall back to `calm-zh`
        // or `warm-en`; it must pass through verbatim and fail closed with `VoicePresetUnknown`.
        assert_eq!(
            factory.voice_choice_for_lang(Some("nonexistent-preset"), Lang::Zh),
            VoiceChoice::Preset("nonexistent-preset".to_owned())
        );
    }

    #[cfg(all(
        feature = "qwentts",
        feature = "transcribe",
        feature = "apple-translation"
    ))]
    #[test]
    fn default_macos_features_compile_all_native_runtimes_with_zero_runtime_not_built_in_problems()
    {
        use rfa_protocol::voice_rpc::SessionMode;

        use super::VoiceBackendFactory;

        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = AppConfig::default();
        let paths = test_paths(&tmp, &cfg);
        paths.ensure_dirs().expect("ensure dirs");

        let factory = LiveProviderFactory::open(&cfg, &paths).expect("open factory");
        for mode in [SessionMode::AgentWork, SessionMode::CallTranslation] {
            let problems = factory.check_models(mode, Lang::Zh, Lang::En, None);
            assert!(
                !problems.is_empty(),
                "empty temp model store must still fail closed with model_not_installed"
            );
            assert!(
                !problems.iter().any(|p| p.kind == "runtime_not_built_in"),
                "native runtimes must all be built in for {mode:?}, got problems: {problems:?}"
            );
        }
    }
}
