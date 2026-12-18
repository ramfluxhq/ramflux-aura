//! The assistant's dialogue backend: an OpenAI-compatible chat endpoint (the built-in
//! `local-llama-server`, or a user entry of protocol `openai-chat`), and the native OpenPRX agent
//! (`openprx`, connecting to the OpenPRX Gateway with optional fast local chitchat routing).

use std::fs;
use std::path::PathBuf;

use rfa_adapters::dialogue::HistoryLimits;
use rfa_adapters::mt::Timeouts;
use rfa_ports::ProviderId;
use serde_json::Map;

use super::{DEFAULT_MT_PROVIDER, Resolver};
use crate::credentials::Secret;
use crate::keys::{CallRole, RoleKey};
use crate::problem::{Problem, ProblemKind};
use crate::spec::{DialogueProtocol, DialogueSpec, Resolved, locality_of};

/// The id of the OpenPRX agent backend.
pub const OPENPRX_PROVIDER: &str = "openprx";

/// What the OpenPRX entry is called.
pub const OPENPRX_NAME: &str = "OpenPRX agent";

/// The id of the built-in dialogue provider: the same local `llama-server` the translation uses.
pub const DEFAULT_DIALOGUE_PROVIDER: &str = DEFAULT_MT_PROVIDER;

/// Where a dialogue backend of the settings list comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogueKind {
    /// The built-in local server.
    LocalServer,
    /// A provider entry of `providers.entries`.
    Entry,
    /// The native OpenPRX agent.
    OpenPrx,
}

/// One dialogue backend the settings can offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialogueChoice {
    /// The id `providers.active.dialogue` takes.
    pub id: String,
    /// What to call it.
    pub display_name: String,
    /// Where it comes from.
    pub kind: DialogueKind,
}

fn expand_tilde(path: &str) -> PathBuf {
    let trimmed = path.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(trimmed)
}

fn read_openprx_token(token_path: &str) -> Result<Secret, ProblemKind> {
    if let Ok(env_token) = std::env::var("OPENPRX_TOKEN") {
        let trimmed = env_token.trim();
        if !trimmed.is_empty() {
            return Ok(Secret::new(trimmed.to_owned()));
        }
    }
    let path = expand_tilde(token_path);
    match fs::read_to_string(&path) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(ProblemKind::CredentialMissing {
                    entry: OPENPRX_PROVIDER.to_owned(),
                })
            } else {
                Ok(Secret::new(trimmed.to_owned()))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ProblemKind::CredentialMissing {
            entry: OPENPRX_PROVIDER.to_owned(),
        }),
        Err(e) => Err(ProblemKind::CredentialUnreadable {
            entry: OPENPRX_PROVIDER.to_owned(),
            detail: format!("{}: {e}", path.display()),
        }),
    }
}

impl Resolver<'_> {
    /// The dialogue backend of `providers.active.dialogue` (the built-in local server when
    /// nothing is selected), with its fallback.
    pub fn dialogue(&self) -> Result<Resolved<DialogueSpec>, Vec<Problem>> {
        self.resolve_pair(RoleKey::Dialogue, |id| self.dialogue_provider(id))
    }

    fn openprx_provider(&self) -> Result<DialogueSpec, Vec<ProblemKind>> {
        let a = &self.cfg.assistant;
        let base_url = if a.openprx_url.trim().is_empty() {
            "http://127.0.0.1:16830".to_owned()
        } else {
            a.openprx_url.trim().to_owned()
        };
        if let Err(blocked) = self.policy.check(&base_url) {
            return Err(vec![match blocked {
                rfa_config::Blocked::Offline { host } => ProblemKind::EndpointBlocked {
                    entry: OPENPRX_PROVIDER.to_owned(),
                    host,
                },
                rfa_config::Blocked::MalformedUrl { detail, .. } => ProblemKind::InvalidEndpoint {
                    entry: OPENPRX_PROVIDER.to_owned(),
                    detail,
                },
            }]);
        }
        let parsed = url::Url::parse(&base_url).map_err(|e| {
            vec![ProblemKind::InvalidEndpoint {
                entry: OPENPRX_PROVIDER.to_owned(),
                detail: e.to_string(),
            }]
        })?;
        let host = parsed.host_str().unwrap_or_default().to_owned();
        let loc = locality_of(parsed.host());
        let token = read_openprx_token(&a.openprx_token_path).map_err(|e| vec![e])?;

        let history = HistoryLimits {
            max_turns: usize::try_from(a.history_max_turns.max(1)).unwrap_or(1),
            max_tokens: a.history_max_tokens.max(1),
        };
        let local_chitchat = if a.openprx_route_chitchat {
            self.chat_provider(DEFAULT_DIALOGUE_PROVIDER, CallRole::Dialogue, None)
                .ok()
                .map(|ep| {
                    Box::new(DialogueSpec {
                        id: ep.id,
                        display_name: ep.display_name,
                        template: ep.template,
                        protocol: DialogueProtocol::OpenAiChat,
                        base_url: ep.base_url,
                        host: ep.host,
                        locality: ep.locality,
                        model: ep.model,
                        serves: ep.serves,
                        secret: ep.secret,
                        params: ep.params,
                        timeouts: ep.timeouts,
                        history,
                    })
                })
        } else {
            None
        };

        Ok(DialogueSpec {
            id: ProviderId::new(OPENPRX_PROVIDER),
            display_name: OPENPRX_NAME.to_owned(),
            template: None,
            protocol: DialogueProtocol::OpenPrx {
                route_chitchat: a.openprx_route_chitchat,
                local_chitchat,
            },
            base_url,
            host,
            locality: loc,
            model: "openprx".to_owned(),
            serves: None,
            secret: Some(token),
            params: Map::new(),
            timeouts: Timeouts::default(),
            history,
        })
    }

    fn dialogue_provider(&self, id: &str) -> Result<DialogueSpec, Vec<ProblemKind>> {
        let has_entry = self.cfg.providers.entries.iter().any(|e| e.id == id);
        if id == OPENPRX_PROVIDER && !has_entry {
            return self.openprx_provider();
        }
        let ep = self.chat_provider(id, CallRole::Dialogue, None)?;
        let a = &self.cfg.assistant;
        Ok(DialogueSpec {
            id: ep.id,
            display_name: ep.display_name,
            template: ep.template,
            protocol: DialogueProtocol::OpenAiChat,
            base_url: ep.base_url,
            host: ep.host,
            locality: ep.locality,
            model: ep.model,
            serves: ep.serves,
            secret: ep.secret,
            params: ep.params,
            timeouts: ep.timeouts,
            history: HistoryLimits {
                max_turns: usize::try_from(a.history_max_turns.max(1)).unwrap_or(1),
                max_tokens: a.history_max_tokens.max(1),
            },
        })
    }

    /// Every backend the settings can offer for the dialogue: the built-in local server, the
    /// entries that speak a chat protocol, and the OpenPRX placeholder.
    pub fn dialogue_choices(&self) -> Vec<DialogueChoice> {
        let mut out = vec![DialogueChoice {
            id: DEFAULT_DIALOGUE_PROVIDER.to_owned(),
            display_name: "Local server".to_owned(),
            kind: DialogueKind::LocalServer,
        }];
        for e in &self.cfg.providers.entries {
            let chat = super::protocol::Protocol::parse(e.protocol.trim())
                .or_else(|| {
                    self.catalogue
                        .provider(e.template.trim())
                        .and_then(|t| super::protocol::Protocol::parse(&t.protocol))
                })
                .is_some_and(|p| p.serves(CallRole::Dialogue));
            if chat && e.id != DEFAULT_DIALOGUE_PROVIDER && e.id != OPENPRX_PROVIDER {
                out.push(DialogueChoice {
                    id: e.id.clone(),
                    display_name: if e.display_name.is_empty() {
                        e.id.clone()
                    } else {
                        e.display_name.clone()
                    },
                    kind: DialogueKind::Entry,
                });
            }
        }
        out.push(DialogueChoice {
            id: OPENPRX_PROVIDER.to_owned(),
            display_name: OPENPRX_NAME.to_owned(),
            kind: DialogueKind::OpenPrx,
        });
        out
    }
}
