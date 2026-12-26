//! `rfa-voice-host` headless daemon binary.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use rfa_config::paths::{AppPaths, DATA_DIR_ENV};
use rfa_config::{AppConfig, AppConfigManager, CONFIG_FILE_NAME, ConfigManager};
use rfa_media::Lang;
use rfa_voice_host::{LiveProviderFactory, VoiceBackendFactory, VoiceHostConfig, VoiceHostServer};
use rfa_voice_host_client::default_socket_path;

fn load_host_config(data_dir_override: Option<&Path>) -> AppConfig {
    if let Some(dir) = data_dir_override
        && dir.join(CONFIG_FILE_NAME).is_file()
        && let Ok(cfg) = ConfigManager::new(dir.to_path_buf()).load()
    {
        return cfg;
    }
    if let Some(env_dir) = std::env::var_os(DATA_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        && env_dir.join(CONFIG_FILE_NAME).is_file()
        && let Ok(cfg) = ConfigManager::new(env_dir).load()
    {
        return cfg;
    }
    AppConfigManager::with_default_dir()
        .and_then(|mgr| mgr.load())
        .unwrap_or_default()
}

struct CliArgs {
    socket: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    expected_uid: Option<u32>,
    #[cfg(feature = "test-fixtures")]
    test_fixtures: bool,
    #[cfg(feature = "test-fixtures")]
    fail_models_not_ready: bool,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut args = CliArgs {
        socket: None,
        data_dir: None,
        expected_uid: None,
        #[cfg(feature = "test-fixtures")]
        test_fixtures: false,
        #[cfg(feature = "test-fixtures")]
        fail_models_not_ready: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--socket" => {
                let val = it.next().ok_or("--socket requires a path")?;
                args.socket = Some(PathBuf::from(val));
            }
            "--data-dir" => {
                let val = it.next().ok_or("--data-dir requires a path")?;
                args.data_dir = Some(PathBuf::from(val));
            }
            "--expected-uid" => {
                let val = it.next().ok_or("--expected-uid requires a u32")?;
                let uid = val
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --expected-uid `{val}`"))?;
                args.expected_uid = Some(uid);
            }
            #[cfg(feature = "test-fixtures")]
            "--test-fixtures" => {
                args.test_fixtures = true;
            }
            #[cfg(feature = "test-fixtures")]
            "--fail-models-not-ready" => {
                args.fail_models_not_ready = true;
            }
            "--help" | "-h" => {
                return Err(
                    "usage: rfa-voice-host [--socket PATH] [--data-dir PATH] [--expected-uid UID]"
                        .to_owned(),
                );
            }
            other => {
                return Err(format!("unknown argument `{other}`"));
            }
        }
    }
    Ok(args)
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };

    let cfg = load_host_config(args.data_dir.as_deref());
    let paths = match AppPaths::resolve_with(&cfg, args.data_dir.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("failed to resolve Aura paths: {e}");
            return ExitCode::FAILURE;
        }
    };
    let socket_path = args.socket.unwrap_or_else(|| {
        if args.data_dir.is_some() {
            paths.data_dir.join("run").join("voice-host.sock")
        } else {
            default_socket_path()
                .unwrap_or_else(|_| paths.data_dir.join("run").join("voice-host.sock"))
        }
    });

    let factory: Arc<dyn VoiceBackendFactory> = {
        #[cfg(feature = "test-fixtures")]
        if args.test_fixtures {
            if args.fail_models_not_ready {
                Arc::new(rfa_voice_host::runtime::fixtures::TestFixtureFactory::missing_models())
            } else {
                Arc::new(rfa_voice_host::runtime::fixtures::TestFixtureFactory::ready())
            }
        } else {
            match LiveProviderFactory::open(&cfg, &paths) {
                Ok(live) => Arc::new(live),
                Err(e) => {
                    eprintln!("failed to initialize voice model store: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
        #[cfg(not(feature = "test-fixtures"))]
        match LiveProviderFactory::open(&cfg, &paths) {
            Ok(live) => Arc::new(live),
            Err(e) => {
                eprintln!("failed to initialize voice model store: {e}");
                return ExitCode::FAILURE;
            }
        }
    };

    let server = VoiceHostServer::new(
        VoiceHostConfig {
            socket_path,
            expected_uid: args.expected_uid,
            default_near_lang: Lang::Zh,
            default_far_lang: Lang::En,
        },
        factory,
    );

    let handle = match server.bind_and_spawn() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("failed to start rfa-voice-host: {e}");
            return ExitCode::FAILURE;
        }
    };

    #[cfg(unix)]
    {
        let mut sigterm =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => Some(s),
                Err(e) => {
                    tracing::warn!(error = %e, "failed to install SIGTERM handler");
                    None
                }
            };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }

    handle.shutdown().await;
    ExitCode::SUCCESS
}
