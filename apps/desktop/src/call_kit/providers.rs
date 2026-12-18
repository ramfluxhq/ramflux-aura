//! Preparing the translation providers of a call from the registry: resolve what the directions need, report every problem, build, and free everything when the call ends.
//!
//! Nothing here starts a pipeline: it returns the providers and the parameters of each translated
//! direction ([`DirectionBuild`]), which the coordinator hands to its pipelines. The providers
//! are owned by the pipelines from then on; when the last of them is dropped the registry's
//! shared engines are freed ([`ProviderHost::release`] reports the count).

use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rfa_config::AppConfig;
use rfa_config::paths::AppPaths;
use rfa_media::{ClauseId, Direction, Lang, SegmentId};
use rfa_models::Catalogue;
use rfa_ports::{
    CancellationToken, MtRequest, SpeechSynth, StreamingAsr, TraceSink, Translator, VadProvider,
};
use rfa_providers::{
    DirectionPlan, EnvCredentials, LiveEngines, Locality, MtSpec, ProviderRegistry, VoiceDirs,
};
use rfa_session::ProviderRole;
use rfa_session::call::{
    CallErrorCode, DirectionBuild, HostFault, PreparedProviders, ProvidersFailure,
};
use rfa_session::pipeline::PipelineProviders;

use super::config::{ConfigSource, paths_for};
use super::models::StoreModels;
use super::params::pipeline_params_for_engine;
use super::problems::{build_fault, problem_fault, role_of, unreachable_fault};

/// How long the translation server may take to accept a connection.
const SERVER_PROBE: Duration = Duration::from_secs(1);

/// How long call / voice-note ASR and TTS engines stay warm after a call or voice note ends,
/// so switching between calls and voice notes avoids a ~2 s cold reload.
const CALL_KEEP_WARM: Duration = Duration::from_secs(300);

/// Engine handles kept alive across idle call/voice-note transitions.
#[derive(Default)]
struct WarmHandles {
    vads: Vec<Arc<dyn VadProvider>>,
    asrs: Vec<Arc<dyn StreamingAsr>>,
    ttss: Vec<Arc<dyn SpeechSynth>>,
}

impl WarmHandles {
    fn is_empty(&self) -> bool {
        self.asrs.is_empty() && self.ttss.is_empty()
    }
}

/// Warm ASR/TTS/VAD handles retained after a call or voice note ends.
struct WarmHold {
    models_dir: PathBuf,
    registry: Arc<ProviderRegistry>,
    _handles: WarmHandles,
    expires_at: Instant,
}

#[derive(Default)]
struct WarmPoolState {
    /// Active or recently used registry, shared across Call Mode and Voice Note so they never
    /// double-load ASR/TTS even across rapid transitions.
    registry: Option<(PathBuf, Weak<ProviderRegistry>)>,
    /// Idle keep-alive handles that keep the registry's engines loaded for `CALL_KEEP_WARM`.
    hold: Option<WarmHold>,
}

static WARM_POOL: LazyLock<Mutex<WarmPoolState>> =
    LazyLock::new(|| Mutex::new(WarmPoolState::default()));

/// Drop any expired warm call/voice-note engines. Called periodically from the host loop.
#[allow(dead_code)]
pub(crate) fn expire_warm_pool() {
    let expired = {
        let mut pool = WARM_POOL.lock();
        if pool
            .hold
            .as_ref()
            .is_some_and(|h| Instant::now() >= h.expires_at)
        {
            pool.hold.take()
        } else {
            None
        }
    };
    if let Some(hold) = expired {
        drop(hold);
        tracing::info!("warm call/voice-note ASR/TTS engines expired and were freed");
    }
}

/// Immediately release any idle warm call/voice-note engines (e.g. when the voice assistant
/// starts or the application shuts down).
#[allow(dead_code)]
pub(crate) fn clear_warm_pool() {
    let old = {
        let mut pool = WARM_POOL.lock();
        pool.hold.take()
    };
    drop(old);
}

fn acquire_shared_registry(
    config: &AppConfig,
    paths: &AppPaths,
) -> Result<(Arc<ProviderRegistry>, Option<WarmHold>), HostFault> {
    let mut pool = WARM_POOL.lock();
    // Take any idle hold so its handles stay alive while `build_directions` runs, then drop it
    // once the new session holds its own handles.
    let hold = pool.hold.take();
    let keep_hold = hold.filter(|h| h.models_dir == paths.models_dir);
    if let Some(ref h) = keep_hold {
        h.registry.reload(config);
        pool.registry = Some((paths.models_dir.clone(), Arc::downgrade(&h.registry)));
        return Ok((Arc::clone(&h.registry), keep_hold));
    }
    if let Some((ref dir, ref weak)) = pool.registry
        && dir == &paths.models_dir
        && let Some(existing) = weak.upgrade()
    {
        existing.reload(config);
        return Ok((existing, None));
    }
    drop(pool);
    let fresh = ProviderHost::registry_for(config, Some(paths))?;
    WARM_POOL.lock().registry = Some((paths.models_dir.clone(), Arc::downgrade(&fresh)));
    Ok((fresh, None))
}

fn stash_warm_hold(models_dir: PathBuf, registry: Arc<ProviderRegistry>, handles: WarmHandles) {
    let previous = {
        let mut pool = WARM_POOL.lock();
        pool.registry = Some((models_dir.clone(), Arc::downgrade(&registry)));
        pool.hold.replace(WarmHold {
            models_dir,
            registry,
            _handles: handles,
            expires_at: Instant::now() + CALL_KEEP_WARM,
        })
    };
    drop(previous);
}

fn collect_warm_handles(directions: &[DirectionBuild]) -> WarmHandles {
    let mut handles = WarmHandles::default();
    for d in directions {
        if handles.vads.is_empty() {
            handles.vads.push(Arc::clone(&d.providers.vad));
        }
        handles.asrs.push(Arc::clone(&d.providers.asr));
        handles.ttss.push(Arc::clone(&d.providers.tts));
    }
    handles
}

/// Builds the providers of a call and keeps the registry that owns their engines.
pub(crate) struct ProviderHost {
    source: ConfigSource,
    directions: Vec<Direction>,
    registry: Option<Arc<ProviderRegistry>>,
    /// The hold on the local model server while the call uses it as its translation engine.
    server: Option<super::model_server::Hold>,
    /// Background warm-up that primes local LLM prefix caches for both directions right after
    /// call start; cancelled and joined in [`release`](Self::release) so no engine handle leaks.
    warmup: Option<(CancellationToken, JoinHandle<()>)>,
    /// Handles captured on [`prepare`](Self::prepare) to keep ASR/TTS warm after
    /// [`release`](Self::release) when running with platform directories (`paths.is_none()`).
    warm_models_dir: Option<PathBuf>,
    warm_handles: WarmHandles,
    /// Directories to use instead of the platform's (tests).
    paths: Option<AppPaths>,
}

impl ProviderHost {
    /// A host that translates `directions` with the configuration `source` gives.
    pub(crate) fn new(source: ConfigSource, directions: Vec<Direction>) -> Self {
        Self {
            source,
            directions,
            registry: None,
            server: None,
            warmup: None,
            warm_models_dir: None,
            warm_handles: WarmHandles::default(),
            paths: None,
        }
    }

    /// Use these directories instead of the platform's.
    #[must_use]
    pub(crate) fn with_paths(mut self, paths: AppPaths) -> Self {
        self.paths = Some(paths);
        self
    }

    /// The registry of the configuration `config`, over the model store of its directories.
    pub(crate) fn registry_for(
        config: &AppConfig,
        paths: Option<&AppPaths>,
    ) -> Result<Arc<ProviderRegistry>, HostFault> {
        fn setting(detail: String) -> HostFault {
            HostFault::new(
                CallErrorCode::Provider(rfa_session::call::ProviderIssue::Setting),
                detail,
            )
        }
        let paths = match paths {
            Some(p) => p.clone(),
            None => paths_for(config).map_err(setting)?,
        };
        let catalogue = Arc::new(Catalogue::embedded());
        let models = StoreModels::open(paths.models_dir.clone(), Arc::clone(&catalogue))
            .map_err(|e| setting(format!("the model store cannot be read: {e}")))?;
        Ok(Arc::new(ProviderRegistry::new(
            config,
            catalogue,
            Arc::new(models),
            Arc::new(EnvCredentials::from_process()),
            VoiceDirs::from_paths(&paths),
        )))
    }

    /// Resolve and build the providers of the directions to translate.
    ///
    /// # Errors
    /// Every problem found, each as a typed fault; nothing stays loaded.
    pub(crate) fn prepare(
        &mut self,
        trace: Arc<dyn TraceSink>,
    ) -> Result<PreparedProviders, ProvidersFailure> {
        let config = (self.source)();
        let (registry, warm_guard, warm_models_dir) = match self.paths.as_ref() {
            Some(paths) => (
                Self::registry_for(&config, Some(paths))
                    .map_err(|fault| ProvidersFailure::single(ProviderRole::Asr, fault))?,
                None,
                None,
            ),
            None => {
                let paths = paths_for(&config).map_err(|detail| {
                    ProvidersFailure::single(
                        ProviderRole::Asr,
                        HostFault::new(
                            CallErrorCode::Provider(rfa_session::call::ProviderIssue::Setting),
                            detail,
                        ),
                    )
                })?;
                let models_dir = paths.models_dir.clone();
                let (reg, guard) = acquire_shared_registry(&config, &paths)
                    .map_err(|fault| ProvidersFailure::single(ProviderRole::Asr, fault))?;
                (reg, guard, Some(models_dir))
            }
        };
        let plan = registry
            .resolve_directions(&self.directions)
            .map_err(|problems| {
                let role = problems.first().map_or(ProviderRole::Asr, role_of);
                ProvidersFailure {
                    role,
                    faults: problems.iter().map(problem_fault).collect(),
                }
            })?;
        for warning in &plan.warnings {
            tracing::warn!(%warning, "a fallback provider cannot be used");
        }
        self.server = hold_model_server(&plan.directions)?;
        check_servers(&plan.directions)?;
        let built = build_directions(&registry, &config, &plan);
        // Keep the warm guard alive until `build_directions` has upgraded the cached engines.
        drop(warm_guard);
        // Keep the registry only when something was built, so that `release` can report the engines.
        self.registry = Some(Arc::clone(&registry));
        let directions = built?;
        if let Some(dir) = warm_models_dir {
            self.warm_models_dir = Some(dir);
            self.warm_handles = collect_warm_handles(&directions);
        }
        self.warmup = spawn_local_mt_warmup(&plan.directions, &directions);
        Ok(PreparedProviders { directions, trace })
    }

    /// Let go of the registry after the call ended and report which engines are still alive.
    ///
    /// In production (platform directories), ASR/TTS/VAD handles are stashed in the shared warm
    /// pool for [`CALL_KEEP_WARM`] so follow-up calls or voice notes start without a ~2 s reload.
    pub(crate) fn release(&mut self) -> LiveEngines {
        if let Some((cancel, handle)) = self.warmup.take() {
            cancel.cancel();
            let _ = handle.join();
        }
        // The call is over: the model server may idle out (or keep running for the engine's pin).
        self.server = None;
        let handles = std::mem::take(&mut self.warm_handles);
        let models_dir = self.warm_models_dir.take();
        if self.paths.is_none()
            && let (Some(dir), Some(registry)) = (models_dir, self.registry.take())
            && !handles.is_empty()
        {
            stash_warm_hold(dir, registry, handles);
            tracing::info!(
                keep_warm_s = CALL_KEEP_WARM.as_secs(),
                "keeping call/voice-note ASR/TTS engines warm"
            );
            return LiveEngines::default();
        }
        drop(handles);
        let live = self
            .registry
            .take()
            .map(|r| r.live_engines())
            .unwrap_or_default();
        if live != LiveEngines::default() {
            tracing::warn!(?live, "engines are still alive after the call ended");
        } else {
            tracing::info!("every provider engine was freed");
        }
        live
    }
}

/// The language-model engine runs on the local model server: start it if it is not running and
/// wait until it is ready; the problem it reports is the call's typed fault.
fn hold_model_server(
    directions: &[DirectionPlan],
) -> Result<Option<super::model_server::Hold>, ProvidersFailure> {
    for d in directions {
        let spec = &d.mt.primary;
        if spec.is_system() {
            continue;
        }
        match super::model_server::hold(spec.id.as_str(), &spec.base_url) {
            Ok(Some(lease)) => return Ok(Some(lease)),
            Ok(None) => {}
            Err(problem) => {
                return Err(ProvidersFailure::single(
                    ProviderRole::Mt,
                    super::problems::server_fault(&problem),
                ));
            }
        }
    }
    Ok(None)
}

/// The translation server of each direction that uses one must accept a connection.
fn check_servers(directions: &[DirectionPlan]) -> Result<(), ProvidersFailure> {
    let mut faults = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for d in directions {
        let spec = &d.mt.primary;
        // System translation has no server to reach.
        if spec.is_system() {
            continue;
        }
        if seen.contains(&spec.base_url.as_str()) {
            continue;
        }
        seen.push(&spec.base_url);
        if let Err(reason) = probe_server(spec) {
            faults.push(unreachable_fault(&spec.base_url, &reason));
        }
    }
    if faults.is_empty() {
        Ok(())
    } else {
        Err(ProvidersFailure {
            role: ProviderRole::Mt,
            faults,
        })
    }
}

/// Connect to a local or local-network server; a remote endpoint is judged by its first request.
pub(crate) fn probe_server(spec: &MtSpec) -> Result<(), String> {
    probe_address(&spec.base_url, spec.locality)
}

/// Connect to the server at `base_url` when it is on this computer or the local network (the
/// assistant's dialogue server shares this check with the call's translation server).
pub(crate) fn probe_address(base_url: &str, locality: Locality) -> Result<(), String> {
    if locality == Locality::Remote {
        return Ok(());
    }
    let url = url::Url::parse(base_url).map_err(|e| e.to_string())?;
    let host = url.host_str().ok_or("the address has no host")?;
    let port = url
        .port_or_known_default()
        .ok_or("the address has no port")?;
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("the address does not resolve")?;
    TcpStream::connect_timeout(&addr, SERVER_PROBE)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Build every provider the plan names; the first failures of a role are reported together.
pub(crate) fn build_directions(
    registry: &ProviderRegistry,
    config: &AppConfig,
    plan: &rfa_providers::DirectionsPlan,
) -> Result<Vec<DirectionBuild>, ProvidersFailure> {
    let fail = |role, e: &rfa_providers::BuildError| ProvidersFailure::single(role, build_fault(e));
    let vad: Arc<dyn VadProvider> = Arc::from(
        registry
            .build_vad(&plan.vad.primary)
            .map_err(|e| fail(ProviderRole::Vad, &e))?,
    );
    let mut out = Vec::new();
    for d in &plan.directions {
        let asr = registry
            .build_asr(&d.asr.primary)
            .map_err(|e| fail(ProviderRole::Asr, &e))?;
        let refine = match &d.refine {
            Some(r) => Some(
                registry
                    .build_asr_refine(&r.primary)
                    .map_err(|e| fail(ProviderRole::AsrRefine, &e))?,
            ),
            None => None,
        };
        let mt = registry
            .build_mt(&d.mt.primary)
            .map_err(|e| fail(ProviderRole::Mt, &e))?;
        let tts = registry
            .build_tts(&d.tts.primary)
            .map_err(|e| fail(ProviderRole::Tts, &e))?;
        let params = pipeline_params_for_engine(
            config,
            d.direction,
            (d.source, d.target),
            d.tts.primary.voice.selection(),
            plan.recognition,
            mt.descriptor().supports_context,
        );
        out.push(DirectionBuild {
            params,
            providers: PipelineProviders {
                vad: Arc::clone(&vad),
                asr: Arc::from(asr),
                refine: refine.map(Arc::from),
                mt: Arc::from(mt),
                tts: Arc::from(tts),
            },
            // Only the outgoing direction speaks to the other party.
            disclosure: (d.direction == Direction::Outgoing)
                .then(|| super::disclosure::disclosure_spec(config, d.target)),
        });
    }
    Ok(out)
}

/// Short phrase used to pre-populate the local model server's system-prompt KV prefix cache for
/// each direction before the first real spoken clause arrives.
fn warmup_phrase(source: Lang) -> &'static str {
    match source {
        Lang::Zh => "你好",
        Lang::En => "Hello",
        Lang::Ru => "Привет",
    }
}

/// Prime the local LLM server's prefix cache for each non-system, non-remote direction in the
/// background so Segment #1 hits L1 cache instead of paying a cold prefill (~900 ms).
fn spawn_local_mt_warmup(
    plans: &[DirectionPlan],
    built: &[DirectionBuild],
) -> Option<(CancellationToken, JoinHandle<()>)> {
    let targets: Vec<(Direction, Lang, Lang, Arc<dyn Translator>)> = plans
        .iter()
        .zip(built.iter())
        .filter(|(p, _)| !p.mt.primary.is_system() && p.mt.primary.locality != Locality::Remote)
        .map(|(p, b)| (p.direction, p.source, p.target, Arc::clone(&b.providers.mt)))
        .collect();
    if targets.is_empty() {
        return None;
    }
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let handle = std::thread::Builder::new()
        .name("rfa-mt-warmup".into())
        .spawn(move || {
            let started = Instant::now();
            for (direction, source, target, mt) in targets {
                if token.is_cancelled() {
                    return;
                }
                let req = MtRequest {
                    clause: ClauseId::new(SegmentId::first(direction), 0),
                    source,
                    target,
                    text: warmup_phrase(source).to_owned(),
                    context: Vec::new(),
                    glossary: Vec::new(),
                    strict_language: false,
                };
                match mt.translate(req) {
                    Ok(mut stream) => {
                        while let Some(item) = stream.next(&token) {
                            if item.is_err() || token.is_cancelled() {
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::debug!(?direction, error = %e, "local MT prefix warm-up skipped");
                    }
                }
            }
            if !token.is_cancelled() {
                tracing::info!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "local MT prefix warm-up completed"
                );
            }
        })
        .ok()?;
    Some((cancel, handle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_kit::trace::NullTrace;
    use rfa_session::call::{CallErrorCode, ProviderIssue};

    fn host(dir: &std::path::Path, directions: Vec<Direction>) -> ProviderHost {
        let mut config = AppConfig::default();
        // The owner's interface language is Chinese: the call languages derive to zh and en.
        config.ui.language = "zh-CN".into();
        let paths = AppPaths::from_roots(
            dir.join("config"),
            dir.join("data"),
            dir.join("data/models"),
            &config,
        );
        ProviderHost::new(Arc::new(move || config.clone()), directions).with_paths(paths)
    }

    fn codes(failure: &ProvidersFailure) -> Vec<CallErrorCode> {
        failure.faults.iter().map(|f| f.code).collect()
    }

    #[test]
    fn an_empty_installation_reports_every_problem_with_what_to_do() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let mut host = host(dir.path(), vec![Direction::Outgoing, Direction::Incoming]);
        let failure = match host.prepare(Arc::new(NullTrace)) {
            Ok(_) => panic!("nothing is installed, so nothing can be prepared"),
            Err(f) => f,
        };
        let codes = codes(&failure);
        assert!(
            codes.contains(&CallErrorCode::Provider(ProviderIssue::ModelNotInstalled)),
            "{codes:?}"
        );
        assert!(
            codes.contains(&CallErrorCode::Provider(ProviderIssue::VoiceProfileMissing)),
            "the owner's voice is reported with the models: {codes:?}"
        );
        assert!(
            codes.contains(&CallErrorCode::Provider(ProviderIssue::VoicePresetMissing)),
            "the incoming direction's preset voice is reported too: {codes:?}"
        );
        assert!(failure.faults.iter().all(|f| !f.detail.is_empty()));
        assert_eq!(host.release(), LiveEngines::default());
    }

    #[test]
    fn a_direction_that_does_not_translate_needs_none_of_its_roles() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let mut host = host(dir.path(), vec![Direction::Outgoing]);
        let failure = match host.prepare(Arc::new(NullTrace)) {
            Ok(_) => panic!("nothing is installed"),
            Err(f) => f,
        };
        assert!(
            !codes(&failure).contains(&CallErrorCode::Provider(ProviderIssue::VoicePresetMissing)),
            "the preset voice belongs to the incoming direction only: {:?}",
            failure.faults
        );
    }
}
