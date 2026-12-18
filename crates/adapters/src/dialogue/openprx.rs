//! `OpenPrxDialogue`: the assistant's conversational backend wired directly to an OpenPRX Gateway
//! (`127.0.0.1:16830` by default), with an optional fast/slow intent router separating low-latency
//! casual chitchat from real agent execution.
//!
//! Protocol (verified live against PRX Gateway `0.9.26+`):
//! 1. Authenticate with the paired Bearer token (`Authorization: Bearer <token>`), which grants
//!    `owner_authenticated = true`. Under PRX's default `autonomy.level = "full"`, all tool calls
//!    execute directly without approval prompts.
//! 2. Create or reuse a caller-keyed session via `POST /api/sessions` (`{"session_key": "..."}`).
//! 3. For casual chitchat (when `route_chitchat` is enabled and a local server is configured):
//!    stream immediately from the local `OpenAiChatDialogue` for minimal time-to-first-audio, then
//!    record the turn summary into PRX via `POST /api/sessions/{id}/message` with
//!    `"deliver": "context"` (persists to `main` history without triggering an LLM or tool call).
//! 4. For real execution turns: subscribe to `GET /api/sessions/{id}/stream` (native SSE), submit
//!    `POST /api/sessions/{id}/message?mode=async` with `"deliver": "turn"`, stream `step_upsert`
//!    (first text token) + `text_delta` (subsequent tokens) for the returned `run_id`, and cancel
//!    via `POST /api/sessions/{id}/runs/{run_id}/cancel` on voice barge-in or drop.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::redirect::Policy;
use rfa_media::Lang;
use rfa_ports::{
    CancellationToken, ConversationId, DialogueBackend, DialogueDelta, DialogueError,
    DialogueRequest, DialogueRole, DialogueStream, Egress, ProviderDescriptor, StreamingKind,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use uuid::Uuid;

use super::config::DialogueConfig;
use super::openai_chat::OpenAiChatDialogue;
use crate::chat_http::{endpoint_url, is_loopback};
use crate::mt::config::{ApiKey, ConfigError, Timeouts};

const CHANNEL_CAPACITY: usize = 256;
const CLASSIFIER_TIMEOUT: Duration = Duration::from_millis(1500);
const CONTEXT_SYNC_TIMEOUT: Duration = Duration::from_secs(10);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(180);
const FIRST_PROGRESS_DELAY: Duration = Duration::from_secs(7);
const REPEAT_PROGRESS_DELAY: Duration = Duration::from_secs(12);

/// Configuration for [`OpenPrxDialogue`].
#[derive(Clone)]
pub struct OpenPrxConfig {
    /// Provider id reported in [`ProviderDescriptor`].
    pub provider_id: String,
    /// OpenPRX Gateway base URL (for example `http://127.0.0.1:16830`).
    pub gateway_url: String,
    /// Paired Bearer token issued by `prx token issue`.
    pub bearer_token: ApiKey,
    /// Languages supported by the assistant session.
    pub languages: Vec<Lang>,
    /// Connect and streaming timeouts.
    pub timeouts: Timeouts,
    /// When `true` and `local_chitchat` is present, route pure chitchat locally and sync context
    /// back into PRX via `deliver: "context"`.
    pub route_chitchat: bool,
    /// Optional local OpenAI-compatible chat endpoint used for fast intent classification and
    /// low-latency chitchat replies.
    pub local_chitchat: Option<DialogueConfig>,
}

impl fmt::Debug for OpenPrxConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenPrxConfig")
            .field("provider_id", &self.provider_id)
            .field("gateway_url", &self.gateway_url)
            .field("has_token", &!self.bearer_token.expose().is_empty())
            .field("route_chitchat", &self.route_chitchat)
            .field("has_local_chitchat", &self.local_chitchat.is_some())
            .finish()
    }
}

impl OpenPrxConfig {
    /// Validate gateway URL and token.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let trimmed = self.gateway_url.trim();
        if trimmed.is_empty() {
            return Err(ConfigError::InvalidBaseUrl(
                "openprx gateway_url must not be empty".to_owned(),
            ));
        }
        let parsed = reqwest::Url::parse(trimmed)
            .map_err(|e| ConfigError::InvalidBaseUrl(format!("{trimmed}: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ConfigError::InvalidBaseUrl(format!(
                "unsupported scheme in openprx gateway_url: {}",
                parsed.scheme()
            )));
        }
        if self.bearer_token.expose().trim().is_empty() {
            return Err(ConfigError::Client(
                "openprx bearer token must not be empty".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Intent {
    Chat,
    Action,
}

struct LocalRouter {
    dialogue: OpenAiChatDialogue,
    classify_url: reqwest::Url,
    model: String,
    api_key: Option<String>,
}

struct Inner {
    gateway_url: String,
    bearer_token: String,
    timeouts: Timeouts,
    client: reqwest::Client,
    runtime: tokio::runtime::Runtime,
    descriptor: ProviderDescriptor,
    router: Option<LocalRouter>,
    ensured_sessions: Mutex<HashSet<String>>,
}

/// Conversational backend connected directly to an OpenPRX Gateway.
#[derive(Clone)]
pub struct OpenPrxDialogue {
    inner: Arc<Inner>,
}

impl fmt::Debug for OpenPrxDialogue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenPrxDialogue")
            .field("gateway_url", &self.inner.gateway_url)
            .field("has_router", &self.inner.router.is_some())
            .finish()
    }
}

impl OpenPrxDialogue {
    /// Construct a live OpenPRX dialogue backend.
    pub fn new(cfg: OpenPrxConfig) -> Result<Self, ConfigError> {
        cfg.validate()?;
        let gateway_url = cfg.gateway_url.trim().trim_end_matches('/').to_owned();
        let parsed = reqwest::Url::parse(&gateway_url)
            .map_err(|e| ConfigError::InvalidBaseUrl(format!("{gateway_url}: {e}")))?;
        let host = parsed.host_str().unwrap_or_default().to_owned();
        let egress = if is_loopback(&host) {
            Egress::Local
        } else {
            Egress::Text { host }
        };

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("openprx-dialogue")
            .build()
            .map_err(|e| ConfigError::Client(e.to_string()))?;

        let client = reqwest::Client::builder()
            .connect_timeout(cfg.timeouts.connect)
            .redirect(Policy::none())
            .build()
            .map_err(|e| ConfigError::Client(e.to_string()))?;

        let router = if cfg.route_chitchat {
            if let Some(local_cfg) = cfg.local_chitchat {
                match (
                    OpenAiChatDialogue::new(local_cfg.clone()),
                    endpoint_url(&local_cfg.base_url),
                ) {
                    (Ok(dialogue), Ok(classify_url)) => Some(LocalRouter {
                        dialogue,
                        classify_url,
                        model: local_cfg.model,
                        api_key: local_cfg.api_key.map(|k| k.expose().to_owned()),
                    }),
                    (Err(e), _) | (_, Err(e)) => {
                        tracing::warn!(error = %e, "local chitchat router unavailable; routing all turns to OpenPRX");
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let descriptor =
            ProviderDescriptor::new(&cfg.provider_id, "openprx", StreamingKind::Native)
                .with_languages(cfg.languages)
                .with_egress(egress);

        Ok(Self {
            inner: Arc::new(Inner {
                gateway_url,
                bearer_token: cfg.bearer_token.expose().trim().to_owned(),
                timeouts: cfg.timeouts,
                client,
                runtime,
                descriptor,
                router,
                ensured_sessions: Mutex::new(HashSet::new()),
            }),
        })
    }
}

impl DialogueBackend for OpenPrxDialogue {
    fn descriptor(&self) -> ProviderDescriptor {
        self.inner.descriptor.clone()
    }

    fn respond(&self, req: DialogueRequest) -> Result<Box<dyn DialogueStream>, DialogueError> {
        let user_text = latest_user_text(&req);
        if user_text.is_empty() {
            return Err(DialogueError::EmptyReply);
        }

        let lang = req.lang;
        let session_key = session_key_for(&req.conversation);

        if let Some(router) = &self.inner.router {
            let intent = classify_intent(&self.inner, router, &user_text);
            tracing::info!(
                session = %session_key,
                intent = ?intent,
                "openprx voice assistant intent classified"
            );
            if intent == Intent::Chat {
                match router.dialogue.respond(req) {
                    Ok(local_stream) => {
                        return Ok(Box::new(ContextSyncStream {
                            inner: Arc::clone(&self.inner),
                            session_key,
                            user_text,
                            reply: String::new(),
                            synced: false,
                            stream: local_stream,
                        }));
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "local chitchat failed; falling through to OpenPRX turn"
                        );
                    }
                }
            }
        }

        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let run_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let inner = Arc::clone(&self.inner);
        let task_session = session_key.clone();
        let task_run_slot = Arc::clone(&run_slot);

        let task = self.inner.runtime.spawn(async move {
            if let Err(err) = drive_prx_turn(
                inner,
                task_session,
                user_text,
                lang,
                task_run_slot,
                tx.clone(),
            )
            .await
            {
                let _ = tx.send(Err(err)).await;
            }
        });

        Ok(Box::new(PrxTurnStream {
            inner: Arc::clone(&self.inner),
            session_key,
            run_id: run_slot,
            rx,
            task: Some(task),
            finished: false,
        }))
    }

    fn end_conversation(&self, conversation: &ConversationId) {
        if let Some(router) = &self.inner.router {
            router.dialogue.end_conversation(conversation);
        }
        let key = session_key_for(conversation);
        self.inner.ensured_sessions.lock().remove(&key);
    }
}

/// Wrapper around local chitchat stream that asynchronously persists the turn into PRX via
/// `deliver: "context"` without triggering any LLM or tool call.
struct ContextSyncStream {
    inner: Arc<Inner>,
    session_key: String,
    user_text: String,
    reply: String,
    synced: bool,
    stream: Box<dyn DialogueStream>,
}

impl ContextSyncStream {
    fn sync_once(&mut self) {
        if self.synced {
            return;
        }
        self.synced = true;
        let reply = self.reply.trim().to_owned();
        if reply.is_empty() {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let session_key = self.session_key.clone();
        let user_text = self.user_text.clone();
        self.inner.runtime.spawn(async move {
            let summary = format!("[Voice chitchat] User: {user_text}\nAssistant: {reply}");
            if let Err(err) = post_context_message(&inner, &session_key, &summary).await {
                tracing::debug!(error = %err, session = %session_key, "failed to sync chitchat context to OpenPRX");
            }
        });
    }
}

impl DialogueStream for ContextSyncStream {
    fn next(&mut self, cancel: &CancellationToken) -> Option<Result<DialogueDelta, DialogueError>> {
        let item = self.stream.next(cancel)?;
        match &item {
            Ok(DialogueDelta::Text(chunk)) => self.reply.push_str(chunk),
            Ok(DialogueDelta::Done { .. }) => self.sync_once(),
            Err(_) => self.sync_once(),
        }
        Some(item)
    }
}

impl Drop for ContextSyncStream {
    fn drop(&mut self) {
        self.sync_once();
    }
}

/// Streaming handle for an OpenPRX agent turn (`GET /stream` + `POST /message?mode=async`).
struct PrxTurnStream {
    inner: Arc<Inner>,
    session_key: String,
    run_id: Arc<Mutex<Option<String>>>,
    rx: mpsc::Receiver<Result<DialogueDelta, DialogueError>>,
    task: Option<JoinHandle<()>>,
    finished: bool,
}

impl PrxTurnStream {
    fn abort_and_cancel(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if !self.finished {
            self.finished = true;
            if let Some(run_id) = self.run_id.lock().clone() {
                let inner = Arc::clone(&self.inner);
                let session_key = self.session_key.clone();
                self.inner.runtime.spawn(async move {
                    cancel_prx_run(&inner, &session_key, &run_id).await;
                });
            }
        }
    }
}

impl DialogueStream for PrxTurnStream {
    fn next(&mut self, cancel: &CancellationToken) -> Option<Result<DialogueDelta, DialogueError>> {
        if self.finished {
            return None;
        }
        if cancel.is_cancelled() {
            self.abort_and_cancel();
            return Some(Err(DialogueError::Cancelled));
        }

        let recv = self.inner.runtime.block_on(async {
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                item = self.rx.recv() => Some(item),
            }
        });

        match recv {
            None => {
                self.abort_and_cancel();
                Some(Err(DialogueError::Cancelled))
            }
            Some(Some(Ok(DialogueDelta::Done {
                prompt_tokens,
                completion_tokens,
            }))) => {
                self.finished = true;
                Some(Ok(DialogueDelta::Done {
                    prompt_tokens,
                    completion_tokens,
                }))
            }
            Some(Some(Ok(delta))) => Some(Ok(delta)),
            Some(Some(Err(err))) => {
                self.finished = true;
                Some(Err(err))
            }
            Some(None) => {
                self.finished = true;
                None
            }
        }
    }
}

impl Drop for PrxTurnStream {
    fn drop(&mut self) {
        self.abort_and_cancel();
    }
}

fn latest_user_text(req: &DialogueRequest) -> String {
    req.messages
        .iter()
        .filter(|m| m.role == DialogueRole::User)
        .map(|m| m.text.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Convert any `ConversationId` into a valid PRX caller `session_key` (`[A-Za-z0-9_-]{8,128}`,
/// never starting with a reserved prefix such as `console-`).
pub(crate) fn session_key_for(conversation: &ConversationId) -> String {
    let cleaned: String = conversation
        .as_str()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut key = format!("voice_{cleaned}");
    if key.len() < 8 {
        key.push_str("_session");
    }
    if key.len() > 120 {
        key.truncate(120);
    }
    key
}

fn action_ack(lang: Lang) -> &'static str {
    match lang {
        Lang::Zh => "好的，我来处理。\n",
        Lang::En => "Got it, on it.\n",
        Lang::Ru => "Хорошо, сейчас сделаю.\n",
    }
}

fn progress_update(lang: Lang, count: usize) -> &'static str {
    match (lang, count) {
        (Lang::Zh, 0) => "正在帮你查，稍等一下。\n",
        (Lang::Zh, _) => "还在整理结果，马上就好。\n",
        (Lang::En, 0) => "Still checking that for you, one moment.\n",
        (Lang::En, _) => "Almost done putting the result together.\n",
        (Lang::Ru, 0) => "Проверяю, секунду.\n",
        (Lang::Ru, _) => "Ещё немного, заканчиваю.\n",
    }
}

/// Wrap the user's spoken request with a compact voice-output instruction so PRX replies in
/// concise plain speech rather than Markdown/URLs/code blocks that trip TTS.
fn voice_turn_message(user_text: &str, lang: Lang) -> String {
    let lang_hint = match lang {
        Lang::Zh => "Reply in natural spoken Simplified Chinese.",
        Lang::En => "Reply in natural spoken English.",
        Lang::Ru => "Reply in natural spoken Russian.",
    };
    format!(
        "[Voice assistant mode: {lang_hint} Output plain spoken text only for TTS: no Markdown, \
         no asterisks, no backticks, no bullet lists, no URLs or raw file paths unless explicitly \
         requested. Summarize key findings concisely in 1 to 4 natural sentences.]\n{user_text}"
    )
}

/// Incremental cleaner that strips Markdown syntax and URLs from PRX text before it reaches TTS.
#[derive(Default)]
struct SpokenTextFilter {
    pending: String,
}

impl SpokenTextFilter {
    fn push(&mut self, chunk: &str) -> String {
        self.pending.push_str(chunk);
        if let Some(safe_end) = self.safe_flush_boundary() {
            let head: String = self.pending.drain(..safe_end).collect();
            clean_spoken_text(&head)
        } else {
            String::new()
        }
    }

    fn finish(&mut self) -> String {
        let rest = std::mem::take(&mut self.pending);
        clean_spoken_text(&rest)
    }

    fn safe_flush_boundary(&self) -> Option<usize> {
        if let Some(open_bracket) = self.pending.rfind('[') {
            let after = &self.pending[open_bracket..];
            if !after.contains(')') && after.len() < 240 {
                return if open_bracket > 0 {
                    Some(open_bracket)
                } else {
                    None
                };
            }
        }
        if let Some(http_idx) = self.pending.rfind("http") {
            let after = &self.pending[http_idx..];
            if !after
                .chars()
                .any(|c| c.is_whitespace() || c == ')' || c == '）')
                && after.len() < 240
            {
                return if http_idx > 0 { Some(http_idx) } else { None };
            }
        }
        Some(self.pending.len())
    }
}

/// Remove Markdown links/formatting and bare URLs while preserving natural spoken text.
fn clean_spoken_text(input: &str) -> String {
    let mut s = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '['
            && let Some(close_br) = chars[i + 1..].iter().position(|&c| c == ']')
        {
            let close_br = i + 1 + close_br;
            if close_br + 1 < chars.len()
                && chars[close_br + 1] == '('
                && let Some(close_par) = chars[close_br + 2..].iter().position(|&c| c == ')')
            {
                let close_par = close_br + 2 + close_par;
                let url_part: String = chars[close_br + 2..close_par].iter().collect();
                if url_part.starts_with("http://") || url_part.starts_with("https://") {
                    for &c in &chars[i + 1..close_br] {
                        s.push(c);
                    }
                    i = close_par + 1;
                    continue;
                }
            }
        }
        s.push(chars[i]);
        i += 1;
    }

    let mut no_urls = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(pos) = rest.find("http://").or_else(|| rest.find("https://")) {
        no_urls.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let end = after
            .find(|c: char| {
                c.is_whitespace() || matches!(c, ')' | '）' | ']' | '>' | '，' | '。' | '、' | '；')
            })
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    no_urls.push_str(rest);

    let mut out = String::with_capacity(no_urls.len());
    for c in no_urls.chars() {
        if matches!(c, '*' | '`' | '#' | '~') {
            continue;
        }
        out.push(c);
    }
    out
}

/// Fast-path keyword check for unmistakable execution intents (0 ms).
fn keyword_indicates_action(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const ZH_TRIGGERS: &[&str] = &[
        "帮我查",
        "帮我找",
        "帮我发",
        "帮我写",
        "帮我看",
        "帮我改",
        "帮我记",
        "帮我删",
        "帮我建",
        "帮我跑",
        "帮我运行",
        "帮我执行",
        "帮我打开",
        "帮我重启",
        "帮我检查",
        "帮我搜",
        "帮我发给",
        "查一下",
        "搜一下",
        "看一下",
        "记一下",
        "记住",
        "发给",
        "发消息",
        "发邮件",
        "发微信",
        "执行",
        "运行",
        "重启",
        "部署",
        "查看日志",
        "检查日志",
        "查天气",
        "查日程",
        "查邮件",
        "定时任务",
    ];
    const EN_TRIGGERS: &[&str] = &[
        "prx",
        "check my",
        "search for",
        "look up",
        "send a ",
        "send message",
        "send email",
        "run the",
        "execute ",
        "restart ",
        "open the",
        "remember that",
        "remind me",
        "save this",
        "delete the",
        "check the log",
        "check status",
    ];
    ZH_TRIGGERS.iter().any(|k| text.contains(k)) || EN_TRIGGERS.iter().any(|k| lower.contains(k))
}

fn classify_intent(inner: &Inner, router: &LocalRouter, user_text: &str) -> Intent {
    if keyword_indicates_action(user_text) {
        return Intent::Action;
    }

    let prompt = "Classify the user's spoken utterance into one word: ACTION or CHAT.\n\
        Output ACTION if the user asks the assistant to execute a task, use tools, check external \
        information (weather, email, calendar, files, logs, servers, web, news, memory), send a \
        message, remember something, control the computer, or act on prior work.\n\
        Output CHAT only for pure casual conversation, greetings, jokes, emotional chat, or simple \
        general knowledge / word translation needing no tools or personal data.\n\
        Reply with strictly one word: ACTION or CHAT.";

    let body = json!({
        "model": router.model,
        "temperature": 0.0,
        "max_tokens": 6,
        "stream": false,
        "chat_template_kwargs": { "enable_thinking": false },
        "messages": [
            { "role": "system", "content": prompt },
            { "role": "user", "content": user_text },
        ]
    });

    let res = inner.runtime.block_on(async {
        let mut req = inner
            .client
            .post(router.classify_url.clone())
            .header(CONTENT_TYPE, "application/json")
            .json(&body);
        if let Some(key) = &router.api_key {
            req = req.header(AUTHORIZATION, format!("Bearer {key}"));
        }
        let resp = timeout(CLASSIFIER_TIMEOUT, req.send()).await.ok()?.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let json: Value = timeout(CLASSIFIER_TIMEOUT, resp.json()).await.ok()?.ok()?;
        json.pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });

    match res {
        Some(label) if label.to_ascii_uppercase().contains("CHAT") => Intent::Chat,
        Some(_) => Intent::Action,
        // Fail safe to OpenPRX if local classifier is unavailable.
        None => Intent::Action,
    }
}

fn rf_message_body(deliver: &str, message: &str) -> Value {
    json!({
        "client_message_id": format!("vc-{}", Uuid::new_v4().simple()),
        "deliver": deliver,
        "message": message,
        "chat": {
            "id": "ramflux-aura-assistant",
            "kind": "dm",
            "title": "Ramflux Aura Assistant",
            "member_count": 2
        },
        "sender": {
            "principal_id": "owner",
            "display": "Owner"
        }
    })
}

async fn ensure_session(inner: &Inner, session_key: &str) -> Result<(), DialogueError> {
    if inner.ensured_sessions.lock().contains(session_key) {
        return Ok(());
    }
    let url = format!("{}/api/sessions", inner.gateway_url);
    let resp = timeout(
        inner.timeouts.connect,
        inner
            .client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {}", inner.bearer_token))
            .json(&json!({ "session_key": session_key }))
            .send(),
    )
    .await
    .map_err(|_| DialogueError::Timeout)?
    .map_err(|e| DialogueError::Unavailable {
        reason: e.to_string(),
    })?;

    let status = resp.status();
    if status.is_success() {
        inner.ensured_sessions.lock().insert(session_key.to_owned());
        Ok(())
    } else {
        Err(DialogueError::Rejected {
            status: status.as_u16(),
        })
    }
}

async fn post_context_message(
    inner: &Inner,
    session_key: &str,
    summary: &str,
) -> Result<(), DialogueError> {
    ensure_session(inner, session_key).await?;
    let url = format!("{}/api/sessions/{session_key}/message", inner.gateway_url);
    let resp = timeout(
        CONTEXT_SYNC_TIMEOUT,
        inner
            .client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {}", inner.bearer_token))
            .json(&rf_message_body("context", summary))
            .send(),
    )
    .await
    .map_err(|_| DialogueError::Timeout)?
    .map_err(|e| DialogueError::Unavailable {
        reason: e.to_string(),
    })?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(DialogueError::Rejected {
            status: resp.status().as_u16(),
        })
    }
}

async fn cancel_prx_run(inner: &Inner, session_key: &str, run_id: &str) {
    let url = format!(
        "{}/api/sessions/{session_key}/runs/{run_id}/cancel",
        inner.gateway_url
    );
    let res = timeout(
        CANCEL_TIMEOUT,
        inner
            .client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {}", inner.bearer_token))
            .send(),
    )
    .await;
    match res {
        Ok(Ok(r)) => tracing::info!(
            session = %session_key,
            run_id = %run_id,
            status = r.status().as_u16(),
            "openprx run cancelled on barge-in"
        ),
        Ok(Err(e)) => tracing::warn!(
            session = %session_key,
            run_id = %run_id,
            error = %e,
            "openprx run cancel failed"
        ),
        Err(_) => tracing::warn!(
            session = %session_key,
            run_id = %run_id,
            "openprx run cancel timed out"
        ),
    }
}

async fn map_http_error(resp: reqwest::Response) -> DialogueError {
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    let snippet: String = body.trim().chars().take(240).collect();
    tracing::warn!(status, body = %snippet, "openprx gateway returned non-success HTTP status");
    if status >= 500 {
        DialogueError::Unavailable {
            reason: if snippet.is_empty() {
                format!("OpenPRX HTTP {status}")
            } else {
                format!("OpenPRX HTTP {status}: {snippet}")
            },
        }
    } else {
        DialogueError::Rejected { status }
    }
}

async fn drive_prx_turn(
    inner: Arc<Inner>,
    session_key: String,
    user_text: String,
    lang: Lang,
    run_slot: Arc<Mutex<Option<String>>>,
    tx: mpsc::Sender<Result<DialogueDelta, DialogueError>>,
) -> Result<(), DialogueError> {
    ensure_session(&inner, &session_key).await?;

    // Subscribe to the session SSE stream BEFORE submitting the message so we never miss
    // `step_upsert` or early `text_delta` frames.
    let stream_url = format!("{}/api/sessions/{session_key}/stream", inner.gateway_url);
    let mut stream_resp = timeout(
        inner.timeouts.connect,
        inner
            .client
            .get(&stream_url)
            .header(AUTHORIZATION, format!("Bearer {}", inner.bearer_token))
            .header(ACCEPT, "text/event-stream")
            .send(),
    )
    .await
    .map_err(|_| DialogueError::Timeout)?
    .map_err(|e| DialogueError::Unavailable {
        reason: e.to_string(),
    })?;
    if !stream_resp.status().is_success() {
        return Err(map_http_error(stream_resp).await);
    }

    // Submit the real turn asynchronously; returns 202 {"run_id": "...", "job_id": "..."}.
    let msg_url = format!(
        "{}/api/sessions/{session_key}/message?mode=async",
        inner.gateway_url
    );
    let turn_payload = voice_turn_message(&user_text, lang);
    let msg_resp = timeout(
        inner.timeouts.connect,
        inner
            .client
            .post(&msg_url)
            .header(AUTHORIZATION, format!("Bearer {}", inner.bearer_token))
            .json(&rf_message_body("turn", &turn_payload))
            .send(),
    )
    .await
    .map_err(|_| DialogueError::Timeout)?
    .map_err(|e| DialogueError::Unavailable {
        reason: e.to_string(),
    })?;
    if !msg_resp.status().is_success() {
        return Err(map_http_error(msg_resp).await);
    }
    let body: Value = msg_resp
        .json()
        .await
        .map_err(|e| DialogueError::Internal(format!("invalid openprx message reply: {e}")))?;
    let run_id = body
        .get("run_id")
        .and_then(Value::as_str)
        .ok_or_else(|| DialogueError::Internal("openprx reply missing run_id".to_owned()))?
        .to_owned();
    *run_slot.lock() = Some(run_id.clone());

    // Only emit the short spoken acknowledgement after PRX has accepted the turn.
    if tx
        .send(Ok(DialogueDelta::Text(action_ack(lang).to_owned())))
        .await
        .is_err()
    {
        return Ok(());
    }

    let mut parser = PrxSseParser::default();
    let mut filter = SpokenTextFilter::default();
    let mut emitted_any = false;
    let mut seen_steps: HashSet<String> = HashSet::new();
    let mut progress_count = 0usize;
    let mut next_progress = tokio::time::Instant::now() + FIRST_PROGRESS_DELAY;
    let idle_deadline = tokio::time::Instant::now() + STREAM_IDLE_TIMEOUT;

    loop {
        let next_chunk = if !emitted_any && progress_count < 4 {
            tokio::select! {
                biased;
                res = timeout(STREAM_IDLE_TIMEOUT, stream_resp.chunk()) => {
                    res.map_err(|_| DialogueError::Timeout)?
                        .map_err(|e| DialogueError::Unavailable { reason: e.to_string() })?
                }
                () = tokio::time::sleep_until(next_progress) => {
                    let msg = progress_update(lang, progress_count);
                    progress_count += 1;
                    next_progress = tokio::time::Instant::now() + REPEAT_PROGRESS_DELAY;
                    if tx.send(Ok(DialogueDelta::Text(msg.to_owned()))).await.is_err() {
                        return Ok(());
                    }
                    continue;
                }
            }
        } else {
            let remaining = idle_deadline.saturating_duration_since(tokio::time::Instant::now());
            timeout(remaining, stream_resp.chunk())
                .await
                .map_err(|_| DialogueError::Timeout)?
                .map_err(|e| DialogueError::Unavailable {
                    reason: e.to_string(),
                })?
        };

        let Some(bytes) = next_chunk else {
            break;
        };
        for frame in parser.push(&bytes) {
            match handle_prx_frame(&frame, &run_id, &mut seen_steps) {
                FrameAction::Ignore => {}
                FrameAction::Text(text) => {
                    let cleaned = filter.push(&text);
                    if !cleaned.is_empty() {
                        emitted_any = true;
                        if tx.send(Ok(DialogueDelta::Text(cleaned))).await.is_err() {
                            return Ok(());
                        }
                    }
                }
                FrameAction::Finished { error } => {
                    let tail = filter.finish();
                    if !tail.is_empty() {
                        emitted_any = true;
                        let _ = tx.send(Ok(DialogueDelta::Text(tail))).await;
                    }
                    if let Some(err) = error
                        && !emitted_any
                    {
                        return Err(DialogueError::Internal(err));
                    }
                    let _ = tx
                        .send(Ok(DialogueDelta::Done {
                            prompt_tokens: 0,
                            completion_tokens: 0,
                        }))
                        .await;
                    return Ok(());
                }
            }
        }
    }

    let tail = filter.finish();
    if !tail.is_empty() {
        emitted_any = true;
        let _ = tx.send(Ok(DialogueDelta::Text(tail))).await;
    }
    if emitted_any {
        let _ = tx
            .send(Ok(DialogueDelta::Done {
                prompt_tokens: 0,
                completion_tokens: 0,
            }))
            .await;
        Ok(())
    } else {
        Err(DialogueError::EmptyReply)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct PrxSseFrame {
    event: String,
    data: String,
}

#[derive(Default)]
struct PrxSseParser {
    buf: Vec<u8>,
    event: String,
    data: Vec<String>,
}

impl PrxSseParser {
    fn push(&mut self, chunk: &[u8]) -> Vec<PrxSseFrame> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = self.buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if !self.data.is_empty() {
                    out.push(PrxSseFrame {
                        event: std::mem::take(&mut self.event),
                        data: self.data.join("\n"),
                    });
                    self.data.clear();
                } else {
                    self.event.clear();
                }
            } else if let Some(ev) = line.strip_prefix("event:") {
                self.event = ev.trim().to_owned();
            } else if let Some(d) = line.strip_prefix("data:") {
                self.data.push(d.trim_start().to_owned());
            }
        }
        out
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FrameAction {
    Ignore,
    Text(String),
    Finished { error: Option<String> },
}

fn handle_prx_frame(
    frame: &PrxSseFrame,
    expected_run_id: &str,
    seen_steps: &mut HashSet<String>,
) -> FrameAction {
    let Ok(val) = serde_json::from_str::<Value>(&frame.data) else {
        return FrameAction::Ignore;
    };
    match frame.event.as_str() {
        "step_upsert" => {
            if val.get("run_id").and_then(Value::as_str) != Some(expected_run_id) {
                return FrameAction::Ignore;
            }
            let Some(step) = val.get("step") else {
                return FrameAction::Ignore;
            };
            if step.get("kind").and_then(Value::as_str) != Some("text") {
                return FrameAction::Ignore;
            }
            let step_id = step
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if !step_id.is_empty() && !seen_steps.insert(step_id) {
                // Subsequent updates for the same text step arrive via `text_delta`.
                return FrameAction::Ignore;
            }
            let text = step.get("text").and_then(Value::as_str).unwrap_or_default();
            if text.is_empty() {
                FrameAction::Ignore
            } else {
                FrameAction::Text(text.to_owned())
            }
        }
        "text_delta" => {
            if val.get("run_id").and_then(Value::as_str) != Some(expected_run_id) {
                return FrameAction::Ignore;
            }
            let delta = val.get("delta").and_then(Value::as_str).unwrap_or_default();
            if delta.is_empty() {
                FrameAction::Ignore
            } else {
                FrameAction::Text(delta.to_owned())
            }
        }
        "turn_finished" => {
            let trace_run = val.pointer("/trace/run_id").and_then(Value::as_str);
            if trace_run != Some(expected_run_id) {
                return FrameAction::Ignore;
            }
            let error = val
                .pointer("/trace/error")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned);
            FrameAction::Finished { error }
        }
        _ => FrameAction::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_key_is_valid_caller_key() {
        let key = session_key_for(&ConversationId::new("01a27efe-25e1:test"));
        assert!(key.starts_with("voice_"));
        assert!((8..=128).contains(&key.len()));
        assert!(
            key.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );
        assert!(!key.starts_with("console-"));

        let short = session_key_for(&ConversationId::new("a"));
        assert!(short.len() >= 8);
    }

    #[test]
    fn prx_sse_parser_extracts_step_upsert_and_text_deltas() {
        let mut parser = PrxSseParser::default();
        let raw = concat!(
            "event: snapshot\n",
            "data: {\"active\":null,\"session_id\":\"voice_1\"}\n\n",
            "event: step_upsert\n",
            "data: {\"run_id\":\"run-1\",\"step\":{\"id\":\"text-1\",\"kind\":\"text\",\"text\":\"一\"}}\n\n",
            "event: text_delta\n",
            "data: {\"run_id\":\"run-1\",\"step_id\":\"text-1\",\"delta\":\"加一\"}\n\n",
            "event: text_delta\n",
            "data: {\"run_id\":\"other-run\",\"step_id\":\"text-1\",\"delta\":\"ignored\"}\n\n",
            "event: turn_finished\n",
            "data: {\"trace\":{\"run_id\":\"run-1\"}}\n\n",
        );
        let frames = parser.push(raw.as_bytes());
        assert_eq!(frames.len(), 5);
        let mut seen = HashSet::new();
        assert_eq!(
            handle_prx_frame(&frames[0], "run-1", &mut seen),
            FrameAction::Ignore
        );
        assert_eq!(
            handle_prx_frame(&frames[1], "run-1", &mut seen),
            FrameAction::Text("一".to_owned())
        );
        assert_eq!(
            handle_prx_frame(&frames[2], "run-1", &mut seen),
            FrameAction::Text("加一".to_owned())
        );
        assert_eq!(
            handle_prx_frame(&frames[3], "run-1", &mut seen),
            FrameAction::Ignore
        );
        assert_eq!(
            handle_prx_frame(&frames[4], "run-1", &mut seen),
            FrameAction::Finished { error: None }
        );
    }

    #[test]
    fn keyword_fast_path_separates_obvious_actions_from_chitchat() {
        assert!(keyword_indicates_action("帮我查一下今天的邮件"));
        assert!(keyword_indicates_action("Check my calendar for tomorrow"));
        assert!(keyword_indicates_action("记住我明天上午十点开会"));
        assert!(!keyword_indicates_action("今天心情不错，聊两句吧"));
        assert!(!keyword_indicates_action("How are you doing today?"));
    }

    #[test]
    fn spoken_text_filter_strips_markdown_links_and_formatting_across_chunks() {
        let mut filter = SpokenTextFilter::default();
        let mut out = String::new();
        for piece in [
            "你打开的是 [Early",
            "bird-29M](https://huggingface.co/sahilmahendrakar/Earlybird-29M)。",
            "它是**低延迟**的 `STT` 模型，参考 https://example.com/docs 即可。",
        ] {
            out.push_str(&filter.push(piece));
        }
        out.push_str(&filter.finish());
        assert_eq!(
            out,
            "你打开的是 Earlybird-29M。它是低延迟的 STT 模型，参考  即可。"
        );
    }
}
