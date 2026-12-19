//! Native binary TCP (`tv-tcp/v1`) client for local Tensvode (`tv serve --enable-ws`) endpoints.
//!
//! Uses the same TCP port as HTTP/1.1 (`tv` peeks the 2-byte `b"TV"` magic to route raw binary
//! connections without HTTP framing, WebSocket masking, or per-token SSE JSON wrapping).
//!
//! Loopback HTTP endpoints are probed once via `GET /health` for `"tcp_ws_ready": true`. Non-`tv`
//! servers (such as `llama-server` or remote OpenAI APIs) stay on the HTTP/SSE path transparently.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::{Chunk, HttpFailure, Msg};
use crate::mt::config::Timeouts;

/// Fixed 24-byte `tv-rt/v1` binary header length.
pub(crate) const WIRE_HEADER_LEN: usize = 24;
/// Magic prefix identifying `tv-tcp/v1`.
pub(crate) const WIRE_MAGIC: [u8; 2] = *b"TV";
/// Protocol version `1`.
pub(crate) const WIRE_VERSION_V1: u8 = 0x01;

pub(crate) const TRACK_CONTROL: u8 = 0;
pub(crate) const TRACK_TEXT_OUT: u8 = 1;
pub(crate) const CODEC_UTF8_JSON: u8 = 0;

pub(crate) const FLAG_END_OF_TURN: u16 = 0x0001;
pub(crate) const FLAG_URGENT_CTRL: u16 = 0x0004;

/// Maximum accepted payload size for a single control/text frame (256 KiB).
const MAX_FRAME_PAYLOAD_BYTES: usize = 256 * 1024;
/// Maximum time to wait for a `ControlInterrupt` ACK before discarding the socket.
const INTERRUPT_ACK_TIMEOUT: Duration = Duration::from_millis(80);

/// `tv-rt/v1` frame kinds used by the voice client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum FrameKind {
    SessionInit = 0x01,
    SessionReady = 0x02,
    TextInputDelta = 0x03,
    ControlInterrupt = 0x06,
    TextOutputDelta = 0x07,
    Ping = 0x0B,
    Pong = 0x0C,
    ErrorFrame = 0x0D,
    SessionClose = 0x10,
    StateTick = 0x11,
    JevPreJudge = 0x12,
    ActionStreamLine = 0x13,
}

impl FrameKind {
    fn from_u8(raw: u8) -> Result<Self, HttpFailure> {
        match raw {
            0x01 => Ok(Self::SessionInit),
            0x02 => Ok(Self::SessionReady),
            0x03 => Ok(Self::TextInputDelta),
            0x06 => Ok(Self::ControlInterrupt),
            0x07 => Ok(Self::TextOutputDelta),
            0x0B => Ok(Self::Ping),
            0x0C => Ok(Self::Pong),
            0x0D => Ok(Self::ErrorFrame),
            0x10 => Ok(Self::SessionClose),
            0x11 => Ok(Self::StateTick),
            0x12 => Ok(Self::JevPreJudge),
            0x13 => Ok(Self::ActionStreamLine),
            other => Err(HttpFailure::StreamBroken(format!(
                "unknown tv-tcp/v1 frame kind 0x{other:02x}"
            ))),
        }
    }
}

/// Decoded 24-byte `tv-rt/v1` frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameHeader {
    pub kind: FrameKind,
    pub flags: u16,
    pub track_id: u8,
    pub codec_id: u8,
    pub seq: u32,
    pub payload_len: u32,
    pub pts_us: u64,
}

impl FrameHeader {
    pub(crate) fn encode(&self) -> [u8; WIRE_HEADER_LEN] {
        let mut buf = [0u8; WIRE_HEADER_LEN];
        buf[0..2].copy_from_slice(&WIRE_MAGIC);
        buf[2] = WIRE_VERSION_V1;
        buf[3] = self.kind as u8;
        buf[4..6].copy_from_slice(&self.flags.to_be_bytes());
        buf[6] = self.track_id;
        buf[7] = self.codec_id;
        buf[8..12].copy_from_slice(&self.seq.to_be_bytes());
        buf[12..16].copy_from_slice(&self.payload_len.to_be_bytes());
        buf[16..24].copy_from_slice(&self.pts_us.to_be_bytes());
        buf
    }

    pub(crate) fn decode(raw: &[u8; WIRE_HEADER_LEN]) -> Result<Self, HttpFailure> {
        if raw[0..2] != WIRE_MAGIC {
            return Err(HttpFailure::StreamBroken(
                "invalid tv-tcp/v1 frame magic".into(),
            ));
        }
        if raw[2] != WIRE_VERSION_V1 {
            return Err(HttpFailure::StreamBroken(format!(
                "unsupported tv-tcp/v1 wire version {}",
                raw[2]
            )));
        }
        let kind = FrameKind::from_u8(raw[3])?;
        let flags = u16::from_be_bytes([raw[4], raw[5]]);
        let track_id = raw[6];
        let codec_id = raw[7];
        let seq = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
        let payload_len = u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]);
        let pts_us = u64::from_be_bytes([
            raw[16], raw[17], raw[18], raw[19], raw[20], raw[21], raw[22], raw[23],
        ]);
        if (payload_len as usize) > MAX_FRAME_PAYLOAD_BYTES {
            return Err(HttpFailure::StreamBroken(format!(
                "tv-tcp/v1 payload {payload_len} exceeds limit"
            )));
        }
        Ok(Self {
            kind,
            flags,
            track_id,
            codec_id,
            seq,
            payload_len,
            pts_us,
        })
    }
}

/// One framed `tv-rt/v1` packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WireFrame {
    pub header: FrameHeader,
    pub payload: Vec<u8>,
}

impl WireFrame {
    pub(crate) fn new(
        kind: FrameKind,
        flags: u16,
        track_id: u8,
        seq: u32,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            header: FrameHeader {
                kind,
                flags,
                track_id,
                codec_id: CODEC_UTF8_JSON,
                seq,
                payload_len: payload.len() as u32,
                pts_us: now_us(),
            },
            payload,
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(WIRE_HEADER_LEN + self.payload.len());
        out.extend_from_slice(&self.header.encode());
        out.extend_from_slice(&self.payload);
        out
    }

    pub(crate) fn payload_str(&self) -> Result<&str, HttpFailure> {
        std::str::from_utf8(&self.payload).map_err(|e| {
            HttpFailure::StreamBroken(format!("invalid UTF-8 in tv-tcp/v1 frame: {e}"))
        })
    }
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

async fn write_frame(stream: &mut TcpStream, frame: &WireFrame) -> Result<(), HttpFailure> {
    let raw = frame.encode();
    stream
        .write_all(&raw)
        .await
        .map_err(|e| HttpFailure::StreamBroken(format!("tv-tcp/v1 write failed: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| HttpFailure::StreamBroken(format!("tv-tcp/v1 flush failed: {e}")))
}

async fn read_frame(stream: &mut TcpStream) -> Result<WireFrame, HttpFailure> {
    let mut hdr = [0u8; WIRE_HEADER_LEN];
    stream
        .read_exact(&mut hdr)
        .await
        .map_err(|e| HttpFailure::StreamBroken(format!("tv-tcp/v1 header read failed: {e}")))?;
    let header = FrameHeader::decode(&hdr)?;
    let mut payload = vec![0u8; header.payload_len as usize];
    if !payload.is_empty() {
        stream
            .read_exact(&mut payload)
            .await
            .map_err(|e| HttpFailure::StreamBroken(format!("tv-tcp/v1 body read failed: {e}")))?;
    }
    Ok(WireFrame { header, payload })
}

/// Parsed per-turn parameters extracted from an OpenAI `/v1/chat/completions` JSON request body.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TurnSpec {
    pub system_prompt: Option<String>,
    /// Text sent on a persistent warm session (only the latest user message when stateful, or
    /// the full prompt text when stateless / freshly reconnected).
    pub incremental_user_text: String,
    /// Full flattened prompt for freshly opened / stateless sessions when prior history exists.
    pub full_turn_text: String,
    pub enable_thinking: Option<bool>,
    pub temperature: Option<f64>,
    pub max_tokens: usize,
    pub stop_sequences: Vec<String>,
    pub shared_prefix_hint: Option<String>,
    /// True for multi-turn dialogue (keeps KV state across turns); false for independent MT clauses.
    pub stateful: bool,
}

/// Extracts [`TurnSpec`] from an OpenAI-style chat completion JSON body.
pub(crate) fn extract_turn_spec(
    body: &Value,
    stateful: bool,
    shared_prefix_hint: Option<String>,
) -> Option<TurnSpec> {
    let messages = body.get("messages")?.as_array()?;
    let mut system_prompt: Option<String> = None;
    let mut non_system: Vec<(&str, &str)> = Vec::new();
    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        let content = msg.get("content").and_then(Value::as_str).unwrap_or("");
        if role == "system" && system_prompt.is_none() {
            system_prompt = Some(content.to_owned());
        } else {
            non_system.push((role, content));
        }
    }
    let last_user = non_system
        .iter()
        .rev()
        .find(|(r, _)| *r == "user")
        .map(|(_, c)| (*c).to_owned())?;

    let full_turn_text = if non_system.len() <= 1 {
        last_user.clone()
    } else {
        let mut s = String::new();
        for (i, (role, content)) in non_system.iter().enumerate() {
            if i > 0 {
                s.push('\n');
            }
            if *role == "assistant" {
                s.push_str("Assistant: ");
            } else {
                s.push_str("User: ");
            }
            s.push_str(content);
        }
        s
    };

    let enable_thinking = body
        .get("chat_template_kwargs")
        .and_then(|k| k.get("enable_thinking"))
        .and_then(Value::as_bool)
        .or_else(|| body.get("enable_thinking").and_then(Value::as_bool));

    let temperature = body.get("temperature").and_then(Value::as_f64);
    let max_tokens = body
        .get("max_tokens")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 512))
        .unwrap_or(256);
    let stop_sequences = match body.get("stop") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect(),
        _ => Vec::new(),
    };

    Some(TurnSpec {
        system_prompt,
        incremental_user_text: last_user,
        full_turn_text,
        enable_thinking,
        temperature,
        max_tokens,
        stop_sequences,
        shared_prefix_hint,
        stateful,
    })
}

/// Cached capability probe state for one endpoint.
const PROBE_UNKNOWN: u8 = 0;
const PROBE_TV_TCP: u8 = 1;
const PROBE_HTTP_ONLY: u8 = 2;

static TV_TCP_READY_PORTS: LazyLock<Mutex<HashSet<u16>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Records whether `127.0.0.1:<port>` advertises `tv-tcp/v1` readiness on `/health`.
///
/// Called by the desktop server manager after probing `/health` so `OpenAiChatMt` and
/// `OpenAiChatDialogue` automatically upgrade to native binary TCP without extra probes.
pub fn register_tv_tcp_port(port: u16, ready: bool) {
    let mut ports = TV_TCP_READY_PORTS.lock();
    if ready {
        ports.insert(port);
    } else {
        ports.remove(&port);
    }
}

fn is_port_registered_tv_tcp(port: u16) -> bool {
    TV_TCP_READY_PORTS.lock().contains(&port)
}

/// One live pooled `tv-tcp/v1` connection with its last sent session parameters.
struct PooledConn {
    stream: TcpStream,
    seq: u32,
    rt_session_id: String,
    last_system_prompt: Option<String>,
    last_enable_thinking: Option<bool>,
    last_temperature_bits: Option<u64>,
    last_max_tokens: usize,
    last_prefix_hint: Option<String>,
    /// Number of completed stateful turns already committed on this live server slot.
    stateful_turns: u32,
}

impl PooledConn {
    fn next_seq(&mut self) -> u32 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    fn config_changed(&self, spec: &TurnSpec) -> bool {
        self.last_system_prompt != spec.system_prompt
            || self.last_enable_thinking != spec.enable_thinking
            || self.last_temperature_bits != spec.temperature.map(f64::to_bits)
            || self.last_max_tokens != spec.max_tokens
            || self.last_prefix_hint != spec.shared_prefix_hint
            || !spec.stateful
    }

    fn record_config(&mut self, spec: &TurnSpec) {
        self.last_system_prompt = spec.system_prompt.clone();
        self.last_enable_thinking = spec.enable_thinking;
        self.last_temperature_bits = spec.temperature.map(f64::to_bits);
        self.last_max_tokens = spec.max_tokens;
        self.last_prefix_hint = spec.shared_prefix_hint.clone();
    }
}

/// Signal sent by `ChatRequest::stop()` to gracefully interrupt an in-flight `tv-tcp/v1` turn.
pub(crate) struct InterruptHandle {
    tx: Option<tokio::sync::oneshot::Sender<Option<u64>>>,
}

impl InterruptHandle {
    /// Request an in-band `ControlInterrupt` (optionally with client playback audio cursor in ms).
    pub(crate) fn interrupt(&mut self, audio_end_ms: Option<u64>) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(audio_end_ms);
        }
    }
}

/// Persistent `tv-tcp/v1` connection pool for one local `tv serve` endpoint.
pub(crate) struct TvTcpPool {
    port: u16,
    addr: String,
    api_key: Option<String>,
    probe_state: AtomicU8,
    /// Idle connections keyed by session key (`conv:<id>` or `mt:<src>-><tgt>`).
    idle: Mutex<HashMap<String, Vec<PooledConn>>>,
}

impl TvTcpPool {
    /// Build a pool if `chat_url` is a loopback HTTP endpoint, else `None`.
    ///
    /// By default, does not send uninvited `/health` probes (so mock servers and `llama-server`
    /// never see unexpected requests). Enabled immediately when `RFA_TV_TRANSPORT=tcp` (or
    /// `tv-tcp`) is set, when the desktop server manager registered the port via
    /// [`register_tv_tcp_port`], or when an HTTP response identifies a Tensvode realtime server.
    pub(crate) fn for_url(chat_url: &reqwest::Url, api_key: Option<String>) -> Option<Arc<Self>> {
        if chat_url.scheme() != "http" {
            return None;
        }
        let host = chat_url.host_str()?;
        if !super::is_loopback(host) {
            return None;
        }
        let port = chat_url.port_or_known_default()?;
        let addr = format!("{host}:{port}");
        let initial = match std::env::var("RFA_TV_TRANSPORT").as_deref() {
            Ok("tcp") | Ok("tv-tcp") => PROBE_TV_TCP,
            Ok("http") | Ok("sse") => PROBE_HTTP_ONLY,
            _ => PROBE_UNKNOWN,
        };
        Some(Arc::new(Self {
            port,
            addr,
            api_key,
            probe_state: AtomicU8::new(initial),
            idle: Mutex::new(HashMap::new()),
        }))
    }

    /// Returns whether `tv-tcp/v1` is currently active for this endpoint.
    pub(crate) fn is_active(&self) -> bool {
        match self.probe_state.load(Ordering::Acquire) {
            PROBE_TV_TCP => true,
            PROBE_HTTP_ONLY => false,
            _ => is_port_registered_tv_tcp(self.port),
        }
    }

    /// Passively record whether an HTTP response came from a `tv-tcp/v1`-capable Tensvode server.
    pub(crate) fn observe_http_headers(&self, headers: &reqwest::header::HeaderMap) {
        if self.probe_state.load(Ordering::Acquire) != PROBE_UNKNOWN {
            return;
        }
        let has_tv_realtime = headers
            .get("x-tensvode-realtime")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("tv-tcp/v1"));
        let next = if has_tv_realtime {
            tracing::info!(addr = %self.addr, "upgrading local endpoint to Tensvode tv-tcp/v1");
            PROBE_TV_TCP
        } else {
            PROBE_HTTP_ONLY
        };
        self.probe_state.store(next, Ordering::Release);
    }

    /// Fall back to HTTP/SSE if `tv-tcp/v1` handshake fails unexpectedly on an endpoint.
    pub(crate) fn mark_unavailable(&self) {
        self.probe_state.store(PROBE_HTTP_ONLY, Ordering::Release);
    }

    /// Close and evict all idle connections for `session_key` (e.g. when a conversation ends).
    pub(crate) async fn close_session(&self, session_key: &str) {
        let conns = self.idle.lock().remove(session_key).unwrap_or_default();
        for mut conn in conns {
            let seq = conn.next_seq();
            let close = WireFrame::new(FrameKind::SessionClose, 0, TRACK_CONTROL, seq, Vec::new());
            let _ = timeout(
                Duration::from_millis(50),
                write_frame(&mut conn.stream, &close),
            )
            .await;
        }
    }

    fn take_idle(&self, session_key: &str) -> Option<PooledConn> {
        let mut map = self.idle.lock();
        let list = map.get_mut(session_key)?;
        let conn = list.pop();
        if list.is_empty() {
            map.remove(session_key);
        }
        conn
    }

    fn return_idle(&self, session_key: String, conn: PooledConn) {
        let mut map = self.idle.lock();
        let list = map.entry(session_key).or_default();
        // Keep at most 4 warm sockets per session key (matching TV_SERVE_MAX_BATCH=4).
        if list.len() < 4 {
            list.push(conn);
        }
    }

    /// Open a brand-new `tv-tcp/v1` connection and complete the `SessionInit` / `SessionReady` handshake.
    async fn connect(
        &self,
        spec: &TurnSpec,
        connect_timeout: Duration,
    ) -> Result<PooledConn, HttpFailure> {
        let mut stream = match timeout(connect_timeout, TcpStream::connect(&self.addr)).await {
            Err(_) => return Err(HttpFailure::ConnectTimeout),
            Ok(Err(e)) => return Err(HttpFailure::ConnectFailed(e.to_string())),
            Ok(Ok(s)) => s,
        };
        let _ = stream.set_nodelay(true);
        let init_payload = build_session_init_payload(self.api_key.as_deref(), spec, false);
        let init_frame = WireFrame::new(FrameKind::SessionInit, 0, TRACK_CONTROL, 1, init_payload);
        write_frame(&mut stream, &init_frame).await?;

        let ready = match timeout(connect_timeout, read_frame(&mut stream)).await {
            Err(_) => return Err(HttpFailure::FirstTokenTimeout),
            Ok(Err(e)) => return Err(e),
            Ok(Ok(f)) => f,
        };
        match ready.header.kind {
            FrameKind::SessionReady => {
                let parsed: Value = serde_json::from_slice(&ready.payload).unwrap_or(Value::Null);
                let rt_session_id = parsed
                    .get("rt_session_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut conn = PooledConn {
                    stream,
                    seq: 1,
                    rt_session_id,
                    last_system_prompt: None,
                    last_enable_thinking: None,
                    last_temperature_bits: None,
                    last_max_tokens: 0,
                    last_prefix_hint: None,
                    stateful_turns: 0,
                };
                conn.record_config(spec);
                Ok(conn)
            }
            FrameKind::ErrorFrame => Err(parse_error_frame(&ready)),
            other => {
                self.mark_unavailable();
                Err(HttpFailure::StreamBroken(format!(
                    "expected SessionReady on tv-tcp/v1 handshake, got {other:?}"
                )))
            }
        }
    }

    /// Drive one streaming turn over `tv-tcp/v1`, returning the warm socket to the pool on
    /// clean completion or clean barge-in interrupt ACK.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_turn(
        self: Arc<Self>,
        session_key: String,
        spec: TurnSpec,
        timeouts: Timeouts,
        tx: mpsc::Sender<Msg>,
        started: Instant,
        mut interrupt_rx: tokio::sync::oneshot::Receiver<Option<u64>>,
    ) {
        let result = self
            .drive_turn(
                &session_key,
                &spec,
                timeouts,
                &tx,
                started,
                &mut interrupt_rx,
            )
            .await;
        if let Err(failure) = result {
            let _ = tx.send(Err(failure)).await;
        }
    }

    async fn drive_turn(
        &self,
        session_key: &str,
        spec: &TurnSpec,
        timeouts: Timeouts,
        tx: &mpsc::Sender<Msg>,
        started: Instant,
        interrupt_rx: &mut tokio::sync::oneshot::Receiver<Option<u64>>,
    ) -> Result<(), HttpFailure> {
        let mut conn = match self.take_idle(session_key) {
            Some(c) => c,
            None => self.connect(spec, timeouts.connect).await?,
        };

        // If reusing a pooled connection and config changed (or stateless MT turn), refresh
        // session config with an updated SessionInit frame before sending the turn input.
        if conn.stateful_turns > 0 && conn.config_changed(spec) {
            let reset_history = !spec.stateful;
            let update_payload =
                build_session_init_payload(self.api_key.as_deref(), spec, reset_history);
            let seq = conn.next_seq();
            let frame = WireFrame::new(
                FrameKind::SessionInit,
                0,
                TRACK_CONTROL,
                seq,
                update_payload,
            );
            if write_frame(&mut conn.stream, &frame).await.is_err() {
                // Stale idle socket (server restarted or idle-closed): reconnect cleanly once.
                conn = self.connect(spec, timeouts.connect).await?;
            } else {
                conn.record_config(spec);
            }
        }

        // Send only the new user delta on an established stateful slot; send the full prompt on
        // freshly opened or stateless turns.
        let text_to_send = if spec.stateful && conn.stateful_turns > 0 {
            &spec.incremental_user_text
        } else {
            &spec.full_turn_text
        };

        let seq = conn.next_seq();
        let input_frame = WireFrame::new(
            FrameKind::TextInputDelta,
            FLAG_END_OF_TURN,
            TRACK_TEXT_OUT,
            seq,
            text_to_send.as_bytes().to_vec(),
        );
        if write_frame(&mut conn.stream, &input_frame).await.is_err() {
            // Reconnect once if a pooled socket went stale right before send.
            conn = self.connect(spec, timeouts.connect).await?;
            let retry_seq = conn.next_seq();
            let retry_frame = WireFrame::new(
                FrameKind::TextInputDelta,
                FLAG_END_OF_TURN,
                TRACK_TEXT_OUT,
                retry_seq,
                spec.full_turn_text.as_bytes().to_vec(),
            );
            write_frame(&mut conn.stream, &retry_frame).await?;
        }

        let deadline = tokio::time::Instant::from_std(started + timeouts.first_token);
        let mut first_token_seen = false;
        let mut deltas = 0u32;

        loop {
            let next_frame = if first_token_seen {
                tokio::select! {
                    biased;
                    audio_end = &mut *interrupt_rx => {
                        let audio_end_ms = audio_end.ok().flatten();
                        self.handle_interrupt(session_key, conn, audio_end_ms, spec.stateful).await;
                        return Err(HttpFailure::Cancelled);
                    }
                    res = timeout(timeouts.idle, read_frame(&mut conn.stream)) => match res {
                        Err(_) => return Err(HttpFailure::IdleTimeout),
                        Ok(r) => r?,
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    audio_end = &mut *interrupt_rx => {
                        let audio_end_ms = audio_end.ok().flatten();
                        self.handle_interrupt(session_key, conn, audio_end_ms, spec.stateful).await;
                        return Err(HttpFailure::Cancelled);
                    }
                    res = tokio::time::timeout_at(deadline, read_frame(&mut conn.stream)) => match res {
                        Err(_) => return Err(HttpFailure::FirstTokenTimeout),
                        Ok(r) => r?,
                    }
                }
            };

            match next_frame.header.kind {
                FrameKind::TextOutputDelta => {
                    let is_end = (next_frame.header.flags & FLAG_END_OF_TURN) != 0;
                    let text = next_frame.payload_str()?;
                    if !text.is_empty() {
                        first_token_seen = true;
                        deltas = deltas.saturating_add(1);
                        let msg = Chunk::Text {
                            text: text.to_owned(),
                            at: Instant::now(),
                        };
                        if tx.send(Ok(msg)).await.is_err() {
                            self.handle_interrupt(session_key, conn, None, spec.stateful)
                                .await;
                            return Ok(());
                        }
                    }
                    if is_end {
                        if spec.stateful {
                            conn.stateful_turns = conn.stateful_turns.saturating_add(1);
                            self.return_idle(session_key.to_owned(), conn);
                        } else {
                            // Stateless MT clauses must not accumulate prior `<source>` turns in
                            // server `slot.history`; L1 prefix reuse is keyed by `shared_prefix_hint`.
                            let seq = conn.next_seq();
                            let close = WireFrame::new(
                                FrameKind::SessionClose,
                                0,
                                TRACK_CONTROL,
                                seq,
                                Vec::new(),
                            );
                            let _ = timeout(
                                Duration::from_millis(25),
                                write_frame(&mut conn.stream, &close),
                            )
                            .await;
                        }
                        let done = Chunk::Done {
                            prompt_tokens: None,
                            completion_tokens: Some(deltas),
                            finish_reason: Some("stop".into()),
                            malformed: 0,
                            at: Instant::now(),
                        };
                        let _ = tx.send(Ok(done)).await;
                        return Ok(());
                    }
                }
                FrameKind::ErrorFrame => return Err(parse_error_frame(&next_frame)),
                FrameKind::Pong
                | FrameKind::SessionReady
                | FrameKind::JevPreJudge
                | FrameKind::ActionStreamLine => continue,
                FrameKind::Ping => {
                    let seq = conn.next_seq();
                    let pong = WireFrame::new(
                        FrameKind::Pong,
                        FLAG_URGENT_CTRL,
                        TRACK_CONTROL,
                        seq,
                        next_frame.payload,
                    );
                    let _ = write_frame(&mut conn.stream, &pong).await;
                }
                FrameKind::SessionClose => {
                    return Err(HttpFailure::StreamBroken(
                        "tv-tcp/v1 session closed before end of turn".into(),
                    ));
                }
                _ => continue,
            }
        }
    }

    /// Sends an urgent `ControlInterrupt` frame and drains until the server's `FLAG_END_OF_TURN`
    /// interrupt ACK so the rolled-back socket can be returned warm to the pool.
    async fn handle_interrupt(
        &self,
        session_key: &str,
        mut conn: PooledConn,
        audio_end_ms: Option<u64>,
        stateful: bool,
    ) {
        let payload = match audio_end_ms {
            Some(ms) => json!({"audio_end_ms": ms}).to_string().into_bytes(),
            None => b"{}".to_vec(),
        };
        let seq = conn.next_seq();
        let frame = WireFrame::new(
            FrameKind::ControlInterrupt,
            FLAG_URGENT_CTRL,
            TRACK_CONTROL,
            seq,
            payload,
        );
        if write_frame(&mut conn.stream, &frame).await.is_err() {
            return;
        }
        // Drain any in-flight deltas until the server acknowledges truncation with FLAG_END_OF_TURN.
        let ack_deadline = tokio::time::Instant::now() + INTERRUPT_ACK_TIMEOUT;
        loop {
            match tokio::time::timeout_at(ack_deadline, read_frame(&mut conn.stream)).await {
                Ok(Ok(f))
                    if f.header.kind == FrameKind::TextOutputDelta
                        && (f.header.flags & FLAG_END_OF_TURN) != 0 =>
                {
                    if stateful {
                        conn.stateful_turns = conn.stateful_turns.saturating_add(1);
                        let _ = &conn.rt_session_id;
                        self.return_idle(session_key.to_owned(), conn);
                    } else {
                        let seq = conn.next_seq();
                        let close = WireFrame::new(
                            FrameKind::SessionClose,
                            0,
                            TRACK_CONTROL,
                            seq,
                            Vec::new(),
                        );
                        let _ = timeout(
                            Duration::from_millis(25),
                            write_frame(&mut conn.stream, &close),
                        )
                        .await;
                    }
                    return;
                }
                Ok(Ok(f)) if f.header.kind == FrameKind::TextOutputDelta => continue,
                _ => return, // Timed out or errored: drop this socket cleanly.
            }
        }
    }
}

pub(crate) fn new_interrupt_channel()
-> (InterruptHandle, tokio::sync::oneshot::Receiver<Option<u64>>) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    (InterruptHandle { tx: Some(tx) }, rx)
}

fn build_session_init_payload(
    api_key: Option<&str>,
    spec: &TurnSpec,
    reset_history: bool,
) -> Vec<u8> {
    let mut obj = serde_json::Map::new();
    if let Some(key) = api_key {
        obj.insert("api_key".into(), json!(key));
    }
    if let Some(sys) = &spec.system_prompt {
        obj.insert("system_prompt".into(), json!(sys));
    }
    if let Some(thinking) = spec.enable_thinking {
        obj.insert("enable_thinking".into(), json!(thinking));
    }
    if let Some(temp) = spec.temperature {
        obj.insert("temperature".into(), json!(temp));
    }
    obj.insert("max_tokens".into(), json!(spec.max_tokens));
    if let Some(hint) = &spec.shared_prefix_hint {
        obj.insert("shared_prefix_hint".into(), json!(hint));
    }
    if !spec.stop_sequences.is_empty() {
        obj.insert("stop_sequences".into(), json!(spec.stop_sequences));
    }
    if reset_history {
        obj.insert("reset_history".into(), json!(true));
    }
    Value::Object(obj).to_string().into_bytes()
}

fn parse_error_frame(frame: &WireFrame) -> HttpFailure {
    let parsed: Value = serde_json::from_slice(&frame.payload).unwrap_or(Value::Null);
    let code = parsed.get("code").and_then(Value::as_u64).map(|c| c as u16);
    if matches!(code, Some(71)) {
        return HttpFailure::HttpStatus(401);
    }
    if matches!(code, Some(75)) {
        return HttpFailure::HttpStatus(429);
    }
    HttpFailure::ServerEvent(code)
}

// ---------------------------------------------------------------------------
// Phase 1 pre-judgment wire payloads (`StateTick` 0x11 / `JevPreJudge` 0x12 / `ActionStreamLine` 0x13)
// ---------------------------------------------------------------------------

/// Client-to-server `StateTick (0x11)` JSON payload updating Zone C perception and triggering
/// Loop-1 JEV pre-judgment.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StateTickPayload {
    /// Strictly monotonic frame revision within the session (`<=` previous returns an error frame).
    pub frame_rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ax_delta: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act_min_confidence: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalate_threshold: Option<f64>,
}

impl StateTickPayload {
    /// Attach a compact semantic `ax_delta` summary string (~20-30 tokens) rather than verbose
    /// raw accessibility tree JSON.
    pub fn with_compact_ax_delta(mut self, summary: impl Into<String>) -> Self {
        self.ax_delta = Some(Value::String(summary.into()));
        self
    }
}

/// Per-domain value head scores returned inside [`JevPreJudgePayload`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JevDomainScores {
    pub voice_concise: f64,
    pub multilingual_fidelity: f64,
    pub code_exec: f64,
    pub tool_schema: f64,
    pub gui_grounding: f64,
    pub sec_authorized: f64,
    pub truthfulness: f64,
    pub loop_continue: f64,
    #[serde(default)]
    pub router_weights: Vec<f64>,
}

/// Bounded System-1 query scores returned inside [`JevPreJudgePayload`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JevQueryScores {
    pub for_me: f64,
    pub done: f64,
    pub interrupt: f64,
    pub risky: f64,
    pub stale: f64,
    pub escalate_loops: f64,
}

/// Server-to-client `JevPreJudge (0x12)` JSON payload emitted for every valid `StateTick`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JevPreJudgePayload {
    pub schema: String,
    pub frame_rev: u64,
    pub zone_c_rewrites: u64,
    pub probs: Vec<f64>,
    pub best_index: usize,
    pub confidence: f64,
    pub entropy_nats: f64,
    pub should_abstain: bool,
    pub escalate_loops: bool,
    pub applied_temperature: f64,
    #[serde(default)]
    pub domain_scores: Option<JevDomainScores>,
    #[serde(default)]
    pub query_scores: Option<JevQueryScores>,
    pub decision_ms: f64,
}

/// Server-to-client `ActionStreamLine (0x13)` JSON payload emitted right after `JevPreJudge`
/// whenever `should_abstain == false`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionStreamLinePayload {
    pub frame_rev: u64,
    pub best_index: usize,
    pub line: String,
    pub confidence: f64,
    pub escalate_loops: bool,
}

/// Combined outcome of one `StateTick (0x11)` round-trip over `tv-tcp/v1`.
#[derive(Clone, Debug, PartialEq)]
pub struct StateTickOutcome {
    pub pre_judge: JevPreJudgePayload,
    pub action_line: Option<ActionStreamLinePayload>,
}

/// Persistent `tv-tcp/v1` session dedicated to Phase 1 pre-judgment (`StateTick` ->
/// `JevPreJudge` + optional `ActionStreamLine`), keeping backward compatibility with servers that
/// only emit `0x12`/`0x13` in response to `StateTick (0x11)`.
pub struct TvPreJudgeSession {
    stream: TcpStream,
    seq: u32,
    rt_session_id: String,
    last_frame_rev: u64,
}

impl TvPreJudgeSession {
    /// Connect to a `tv serve --enable-ws` loopback endpoint and complete `SessionInit` / `SessionReady`.
    pub async fn connect(
        addr: &str,
        api_key: Option<&str>,
        system_prompt: Option<&str>,
        connect_timeout: Duration,
    ) -> Result<Self, HttpFailure> {
        let mut stream = match timeout(connect_timeout, TcpStream::connect(addr)).await {
            Err(_) => return Err(HttpFailure::ConnectTimeout),
            Ok(Err(e)) => return Err(HttpFailure::ConnectFailed(e.to_string())),
            Ok(Ok(s)) => s,
        };
        let _ = stream.set_nodelay(true);

        let mut init_obj = serde_json::Map::new();
        if let Some(key) = api_key {
            init_obj.insert("api_key".into(), json!(key));
        }
        if let Some(sys) = system_prompt {
            init_obj.insert("system_prompt".into(), json!(sys));
        }
        let init = WireFrame::new(
            FrameKind::SessionInit,
            0,
            TRACK_CONTROL,
            1,
            Value::Object(init_obj).to_string().into_bytes(),
        );
        write_frame(&mut stream, &init).await?;

        let ready = match timeout(connect_timeout, read_frame(&mut stream)).await {
            Err(_) => return Err(HttpFailure::FirstTokenTimeout),
            Ok(Err(e)) => return Err(e),
            Ok(Ok(f)) => f,
        };
        match ready.header.kind {
            FrameKind::SessionReady => {
                let parsed: Value = serde_json::from_slice(&ready.payload).unwrap_or(Value::Null);
                let rt_session_id = parsed
                    .get("rt_session_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(Self {
                    stream,
                    seq: 1,
                    rt_session_id,
                    last_frame_rev: 0,
                })
            }
            FrameKind::ErrorFrame => Err(parse_error_frame(&ready)),
            other => Err(HttpFailure::StreamBroken(format!(
                "expected SessionReady on tv-tcp/v1 pre-judge handshake, got {other:?}"
            ))),
        }
    }

    /// Server-assigned realtime session identifier from `SessionReady`.
    pub fn rt_session_id(&self) -> &str {
        &self.rt_session_id
    }

    /// Last monotonically accepted `frame_rev`.
    pub fn last_frame_rev(&self) -> u64 {
        self.last_frame_rev
    }

    /// Send one `StateTick (0x11)` and await its `JevPreJudge (0x12)` plus conditional
    /// `ActionStreamLine (0x13)` (emitted only when `should_abstain == false`).
    pub async fn send_state_tick(
        &mut self,
        tick: &StateTickPayload,
        io_timeout: Duration,
    ) -> Result<StateTickOutcome, HttpFailure> {
        if tick.frame_rev <= self.last_frame_rev {
            return Err(HttpFailure::StreamBroken(format!(
                "non-monotonic StateTick frame_rev {} (last {})",
                tick.frame_rev, self.last_frame_rev
            )));
        }
        let payload = serde_json::to_vec(tick).map_err(|e| {
            HttpFailure::StreamBroken(format!("failed to encode StateTick JSON: {e}"))
        })?;
        self.seq = self.seq.wrapping_add(1);
        let tick_seq = self.seq;
        let frame = WireFrame::new(FrameKind::StateTick, 0, TRACK_CONTROL, tick_seq, payload);
        write_frame(&mut self.stream, &frame).await?;

        let pre_judge = loop {
            let next = match timeout(io_timeout, read_frame(&mut self.stream)).await {
                Err(_) => return Err(HttpFailure::IdleTimeout),
                Ok(r) => r?,
            };
            match next.header.kind {
                FrameKind::JevPreJudge => {
                    let parsed: JevPreJudgePayload = serde_json::from_slice(&next.payload)
                        .map_err(|e| {
                            HttpFailure::StreamBroken(format!(
                                "invalid JevPreJudge JSON payload: {e}"
                            ))
                        })?;
                    break parsed;
                }
                FrameKind::Ping => {
                    self.seq = self.seq.wrapping_add(1);
                    let pong = WireFrame::new(
                        FrameKind::Pong,
                        FLAG_URGENT_CTRL,
                        TRACK_CONTROL,
                        self.seq,
                        next.payload,
                    );
                    let _ = write_frame(&mut self.stream, &pong).await;
                }
                FrameKind::Pong | FrameKind::SessionReady => continue,
                FrameKind::ErrorFrame => return Err(parse_error_frame(&next)),
                FrameKind::SessionClose => {
                    return Err(HttpFailure::StreamBroken(
                        "tv-tcp/v1 session closed while awaiting JevPreJudge".into(),
                    ));
                }
                _ => continue,
            }
        };

        self.last_frame_rev = tick.frame_rev;

        if pre_judge.should_abstain {
            return Ok(StateTickOutcome {
                pre_judge,
                action_line: None,
            });
        }

        let action_line = loop {
            let next = match timeout(io_timeout, read_frame(&mut self.stream)).await {
                Err(_) => return Err(HttpFailure::IdleTimeout),
                Ok(r) => r?,
            };
            match next.header.kind {
                FrameKind::ActionStreamLine => {
                    let parsed: ActionStreamLinePayload = serde_json::from_slice(&next.payload)
                        .map_err(|e| {
                            HttpFailure::StreamBroken(format!(
                                "invalid ActionStreamLine JSON payload: {e}"
                            ))
                        })?;
                    break parsed;
                }
                FrameKind::Ping => {
                    self.seq = self.seq.wrapping_add(1);
                    let pong = WireFrame::new(
                        FrameKind::Pong,
                        FLAG_URGENT_CTRL,
                        TRACK_CONTROL,
                        self.seq,
                        next.payload,
                    );
                    let _ = write_frame(&mut self.stream, &pong).await;
                }
                FrameKind::Pong => continue,
                FrameKind::ErrorFrame => return Err(parse_error_frame(&next)),
                FrameKind::SessionClose => {
                    return Err(HttpFailure::StreamBroken(
                        "tv-tcp/v1 session closed while awaiting ActionStreamLine".into(),
                    ));
                }
                _ => continue,
            }
        };

        Ok(StateTickOutcome {
            pre_judge,
            action_line: Some(action_line),
        })
    }

    /// Gracefully close the realtime session with `SessionClose (0x10)`.
    pub async fn close(mut self) {
        self.seq = self.seq.wrapping_add(1);
        let close = WireFrame::new(
            FrameKind::SessionClose,
            0,
            TRACK_CONTROL,
            self.seq,
            Vec::new(),
        );
        let _ = timeout(
            Duration::from_millis(50),
            write_frame(&mut self.stream, &close),
        )
        .await;
    }
}

#[allow(dead_code)]
fn _assert_socket_addr_unused(_: SocketAddr) {}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn wire_header_round_trip_matches_tv_golden_vector() {
        let hdr = FrameHeader {
            kind: FrameKind::Ping,
            flags: FLAG_URGENT_CTRL,
            track_id: TRACK_CONTROL,
            codec_id: CODEC_UTF8_JSON,
            seq: 1,
            payload_len: 0,
            pts_us: 1_000_000,
        };
        let encoded = hdr.encode();
        let expected: [u8; 24] = [
            0x54, 0x56, 0x01, 0x0b, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x42, 0x40,
        ];
        assert_eq!(encoded, expected);
        assert_eq!(FrameHeader::decode(&encoded).unwrap(), hdr);
    }

    #[test]
    fn extract_turn_spec_reads_system_thinking_and_incremental_user() {
        let body = json!({
            "model": "qwen3.5",
            "messages": [
                {"role": "system", "content": "Translate ZH to EN."},
                {"role": "user", "content": "你好"},
                {"role": "assistant", "content": "Hello"},
                {"role": "user", "content": "世界"}
            ],
            "max_tokens": 128,
            "temperature": 0.0,
            "chat_template_kwargs": {"enable_thinking": false},
            "stop": ["\n"]
        });
        let spec = extract_turn_spec(&body, true, Some("zh->en".into())).unwrap();
        assert_eq!(spec.system_prompt.as_deref(), Some("Translate ZH to EN."));
        assert_eq!(spec.incremental_user_text, "世界");
        assert_eq!(spec.enable_thinking, Some(false));
        assert_eq!(spec.temperature, Some(0.0));
        assert_eq!(spec.max_tokens, 128);
        assert_eq!(spec.stop_sequences, vec!["\n".to_owned()]);
        assert_eq!(spec.shared_prefix_hint.as_deref(), Some("zh->en"));
    }

    #[tokio::test]
    async fn persistent_tv_tcp_turn_and_barge_in_reuse_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let init = read_frame(&mut sock).await.unwrap();
            assert_eq!(init.header.kind, FrameKind::SessionInit);
            let ready = WireFrame::new(
                FrameKind::SessionReady,
                0,
                TRACK_CONTROL,
                1,
                br#"{"rt_session_id":"rt-test-1"}"#.to_vec(),
            );
            write_frame(&mut sock, &ready).await.unwrap();

            // Turn 1: normal completion
            let turn1 = read_frame(&mut sock).await.unwrap();
            assert_eq!(turn1.header.kind, FrameKind::TextInputDelta);
            assert_eq!(turn1.payload_str().unwrap(), "hello");
            for (i, tok) in ["Hi", " there"].iter().enumerate() {
                let d = WireFrame::new(
                    FrameKind::TextOutputDelta,
                    0,
                    TRACK_TEXT_OUT,
                    (i + 2) as u32,
                    tok.as_bytes().to_vec(),
                );
                write_frame(&mut sock, &d).await.unwrap();
            }
            let done = WireFrame::new(
                FrameKind::TextOutputDelta,
                FLAG_END_OF_TURN,
                TRACK_TEXT_OUT,
                4,
                Vec::new(),
            );
            write_frame(&mut sock, &done).await.unwrap();

            // Turn 2 on SAME socket: barge-in interrupt
            let turn2 = read_frame(&mut sock).await.unwrap();
            assert_eq!(turn2.header.kind, FrameKind::TextInputDelta);
            assert_eq!(turn2.payload_str().unwrap(), "second");
            let d1 = WireFrame::new(
                FrameKind::TextOutputDelta,
                0,
                TRACK_TEXT_OUT,
                5,
                b"Start".to_vec(),
            );
            write_frame(&mut sock, &d1).await.unwrap();
            let intr = read_frame(&mut sock).await.unwrap();
            assert_eq!(intr.header.kind, FrameKind::ControlInterrupt);
            let ack = WireFrame::new(
                FrameKind::TextOutputDelta,
                FLAG_END_OF_TURN,
                TRACK_CONTROL,
                intr.header.seq,
                Vec::new(),
            );
            write_frame(&mut sock, &ack).await.unwrap();

            // Turn 3 still reuses the rolled-back socket!
            let turn3 = read_frame(&mut sock).await.unwrap();
            assert_eq!(turn3.header.kind, FrameKind::TextInputDelta);
            assert_eq!(turn3.payload_str().unwrap(), "third");
            let d3 = WireFrame::new(
                FrameKind::TextOutputDelta,
                FLAG_END_OF_TURN,
                TRACK_TEXT_OUT,
                6,
                b"OK".to_vec(),
            );
            write_frame(&mut sock, &d3).await.unwrap();
        });

        let pool = Arc::new(TvTcpPool {
            port: addr.port(),
            addr: addr.to_string(),
            api_key: None,
            probe_state: AtomicU8::new(PROBE_TV_TCP),
            idle: Mutex::new(HashMap::new()),
        });

        let spec1 = TurnSpec {
            system_prompt: Some("sys".into()),
            incremental_user_text: "hello".into(),
            full_turn_text: "hello".into(),
            enable_thinking: Some(false),
            temperature: Some(0.0),
            max_tokens: 64,
            stop_sequences: Vec::new(),
            shared_prefix_hint: None,
            stateful: true,
        };

        // Turn 1
        let (tx1, mut rx1) = mpsc::channel(16);
        let (_ih1, irx1) = new_interrupt_channel();
        tokio::spawn(Arc::clone(&pool).run_turn(
            "conv-1".into(),
            spec1.clone(),
            Timeouts::default(),
            tx1,
            Instant::now(),
            irx1,
        ));
        let mut out1 = String::new();
        while let Some(Ok(chunk)) = rx1.recv().await {
            match chunk {
                Chunk::Text { text, .. } => out1.push_str(&text),
                Chunk::Done { .. } => break,
            }
        }
        assert_eq!(out1, "Hi there");

        // Turn 2 with barge-in interrupt
        let mut spec2 = spec1.clone();
        spec2.incremental_user_text = "second".into();
        let (tx2, mut rx2) = mpsc::channel(16);
        let (mut ih2, irx2) = new_interrupt_channel();
        tokio::spawn(Arc::clone(&pool).run_turn(
            "conv-1".into(),
            spec2,
            Timeouts::default(),
            tx2,
            Instant::now(),
            irx2,
        ));
        match rx2.recv().await {
            Some(Ok(Chunk::Text { text, .. })) => assert_eq!(text, "Start"),
            other => panic!("expected first delta, got {other:?}"),
        }
        ih2.interrupt(Some(80));
        match rx2.recv().await {
            Some(Err(HttpFailure::Cancelled)) => {}
            other => panic!("expected Cancelled, got {other:?}"),
        }
        // Give the interrupt ACK a brief moment to return the socket to the pool.
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Turn 3 reuses the exact same socket!
        let mut spec3 = spec1;
        spec3.incremental_user_text = "third".into();
        let (tx3, mut rx3) = mpsc::channel(16);
        let (_ih3, irx3) = new_interrupt_channel();
        tokio::spawn(Arc::clone(&pool).run_turn(
            "conv-1".into(),
            spec3,
            Timeouts::default(),
            tx3,
            Instant::now(),
            irx3,
        ));
        let mut out3 = String::new();
        while let Some(Ok(chunk)) = rx3.recv().await {
            match chunk {
                Chunk::Text { text, .. } => out3.push_str(&text),
                Chunk::Done { .. } => break,
            }
        }
        assert_eq!(out3, "OK");
        server.await.unwrap();
    }

    #[test]
    fn phase1_prejudge_frame_headers_encode_and_decode_exact_opcodes() {
        for (kind, expected_opcode, track_id) in [
            (FrameKind::StateTick, 0x11u8, TRACK_CONTROL),
            (FrameKind::JevPreJudge, 0x12u8, TRACK_CONTROL),
            (FrameKind::ActionStreamLine, 0x13u8, TRACK_TEXT_OUT),
        ] {
            let hdr = FrameHeader {
                kind,
                flags: 0,
                track_id,
                codec_id: CODEC_UTF8_JSON,
                seq: 7,
                payload_len: 32,
                pts_us: 42_000,
            };
            let raw = hdr.encode();
            assert_eq!(&raw[0..2], b"TV");
            assert_eq!(raw[2], WIRE_VERSION_V1);
            assert_eq!(raw[3], expected_opcode);
            assert_eq!(raw[4..6], [0x00, 0x00]);
            assert_eq!(raw[6], track_id);
            assert_eq!(raw[7], CODEC_UTF8_JSON);
            assert_eq!(FrameHeader::decode(&raw).unwrap(), hdr);
        }
    }

    #[tokio::test]
    async fn state_tick_round_trip_handles_act_and_abstain_and_enforces_monotonic_rev() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let init = read_frame(&mut sock).await.unwrap();
            assert_eq!(init.header.kind, FrameKind::SessionInit);
            write_frame(
                &mut sock,
                &WireFrame::new(
                    FrameKind::SessionReady,
                    0,
                    TRACK_CONTROL,
                    1,
                    br#"{"rt_session_id":"rt-jev-1"}"#.to_vec(),
                ),
            )
            .await
            .unwrap();

            // Tick 1: confident -> emits JevPreJudge (0x12) + ActionStreamLine (0x13)
            let tick1 = read_frame(&mut sock).await.unwrap();
            assert_eq!(tick1.header.kind, FrameKind::StateTick);
            assert_eq!(tick1.header.track_id, TRACK_CONTROL);
            let parsed1: StateTickPayload = serde_json::from_slice(&tick1.payload).unwrap();
            assert_eq!(parsed1.frame_rev, 1);

            let pre1 = json!({
                "schema": "tv-compose-jev-v2",
                "frame_rev": 1,
                "zone_c_rewrites": 1,
                "probs": [0.731, 0.269],
                "best_index": 0,
                "confidence": 0.731,
                "entropy_nats": 0.582,
                "should_abstain": false,
                "escalate_loops": false,
                "applied_temperature": 1.0,
                "domain_scores": {
                    "voice_concise": 0.61,
                    "multilingual_fidelity": 0.75,
                    "code_exec": 0.52,
                    "tool_schema": 0.63,
                    "gui_grounding": 0.64,
                    "sec_authorized": 0.53,
                    "truthfulness": 0.68,
                    "loop_continue": 0.65,
                    "router_weights": [0.16, 0.10, 0.11, 0.11, 0.11, 0.12, 0.12, 0.16]
                },
                "query_scores": {
                    "for_me": 0.72,
                    "done": 0.54,
                    "interrupt": 0.28,
                    "risky": 0.26,
                    "stale": 0.26,
                    "escalate_loops": 0.31
                },
                "decision_ms": 6.32
            });
            write_frame(
                &mut sock,
                &WireFrame::new(
                    FrameKind::JevPreJudge,
                    0,
                    TRACK_CONTROL,
                    tick1.header.seq,
                    pre1.to_string().into_bytes(),
                ),
            )
            .await
            .unwrap();
            let act1 = json!({
                "frame_rev": 1,
                "best_index": 0,
                "line": "ACT confirm conf=0.731",
                "confidence": 0.731,
                "escalate_loops": false
            });
            write_frame(
                &mut sock,
                &WireFrame::new(
                    FrameKind::ActionStreamLine,
                    0,
                    TRACK_TEXT_OUT,
                    tick1.header.seq,
                    act1.to_string().into_bytes(),
                ),
            )
            .await
            .unwrap();

            // Tick 2: abstain -> emits JevPreJudge (0x12) only, NO ActionStreamLine
            let tick2 = read_frame(&mut sock).await.unwrap();
            assert_eq!(tick2.header.kind, FrameKind::StateTick);
            let pre2 = json!({
                "schema": "tv-compose-jev-v2",
                "frame_rev": 2,
                "zone_c_rewrites": 2,
                "probs": [0.51, 0.49],
                "best_index": 0,
                "confidence": 0.51,
                "entropy_nats": 0.69,
                "should_abstain": true,
                "escalate_loops": true,
                "applied_temperature": 1.0,
                "decision_ms": 4.10
            });
            write_frame(
                &mut sock,
                &WireFrame::new(
                    FrameKind::JevPreJudge,
                    0,
                    TRACK_CONTROL,
                    tick2.header.seq,
                    pre2.to_string().into_bytes(),
                ),
            )
            .await
            .unwrap();

            let close = read_frame(&mut sock).await.unwrap();
            assert_eq!(close.header.kind, FrameKind::SessionClose);
        });

        let mut sess = TvPreJudgeSession::connect(
            &addr.to_string(),
            None,
            Some("system"),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(sess.rt_session_id(), "rt-jev-1");

        let out1 = sess
            .send_state_tick(
                &StateTickPayload {
                    frame_rev: 1,
                    partial_text: Some("confirm deployment status".into()),
                    ax_delta: Some(json!({"role": "AXButton", "title": "Confirm"})),
                    options: Some(vec!["confirm".into(), "cancel".into()]),
                    candidates: None,
                    act_min_confidence: Some(0.65),
                    escalate_threshold: Some(0.70),
                },
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(out1.pre_judge.frame_rev, 1);
        assert_eq!(out1.pre_judge.zone_c_rewrites, 1);
        assert!(!out1.pre_judge.should_abstain);
        assert_eq!(out1.pre_judge.query_scores.unwrap().risky, 0.26);
        let act = out1.action_line.expect("expected ActionStreamLine");
        assert_eq!(act.line, "ACT confirm conf=0.731");

        // Non-monotonic frame_rev rejected before touching wire.
        let bad = sess
            .send_state_tick(
                &StateTickPayload {
                    frame_rev: 1,
                    partial_text: None,
                    ax_delta: None,
                    options: None,
                    candidates: None,
                    act_min_confidence: None,
                    escalate_threshold: None,
                },
                Duration::from_secs(2),
            )
            .await;
        assert!(matches!(bad, Err(HttpFailure::StreamBroken(_))));

        // Tick 2 abstains -> returns immediately with action_line = None.
        let out2 = sess
            .send_state_tick(
                &StateTickPayload {
                    frame_rev: 2,
                    partial_text: Some("maybe".into()),
                    ax_delta: None,
                    options: Some(vec!["yes".into(), "no".into()]),
                    candidates: None,
                    act_min_confidence: Some(0.80),
                    escalate_threshold: Some(0.70),
                },
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert!(out2.pre_judge.should_abstain);
        assert!(out2.pre_judge.escalate_loops);
        assert!(out2.action_line.is_none());
        assert_eq!(sess.last_frame_rev(), 2);

        sess.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a running Phase 1 tv serve --enable-ws server; set TV_PREJUDGE_ADDR (default 127.0.0.1:18080)"]
    async fn live_tv_tcp_state_tick_round_trip() {
        let addr =
            std::env::var("TV_PREJUDGE_ADDR").unwrap_or_else(|_| "127.0.0.1:18080".to_owned());
        let mut sess = TvPreJudgeSession::connect(&addr, None, None, Duration::from_secs(3))
            .await
            .expect("connect tv-tcp/v1 pre-judge session");

        // Low act_min_confidence so server emits both JevPreJudge (0x12) and ActionStreamLine (0x13).
        let out1 = sess
            .send_state_tick(
                &StateTickPayload {
                    frame_rev: 1,
                    partial_text: Some("confirm deployment status".into()),
                    ax_delta: Some(json!({"role": "AXButton", "title": "Confirm"})),
                    options: Some(vec!["confirm".into(), "cancel".into()]),
                    candidates: None,
                    act_min_confidence: Some(0.01),
                    escalate_threshold: Some(0.70),
                },
                Duration::from_secs(5),
            )
            .await
            .expect("live StateTick #1");
        assert_eq!(out1.pre_judge.frame_rev, 1);
        assert!(out1.pre_judge.zone_c_rewrites >= 1);
        assert!(!out1.pre_judge.should_abstain);
        assert!(out1.action_line.is_some());

        // High act_min_confidence (0.999) to exercise abstain path (0x12 only, no 0x13).
        let out2 = sess
            .send_state_tick(
                &StateTickPayload {
                    frame_rev: 2,
                    partial_text: Some("ambiguous input".into()),
                    ax_delta: None,
                    options: Some(vec!["yes".into(), "no".into()]),
                    candidates: None,
                    act_min_confidence: Some(0.999),
                    escalate_threshold: Some(0.70),
                },
                Duration::from_secs(5),
            )
            .await
            .expect("live StateTick #2");
        assert_eq!(out2.pre_judge.frame_rev, 2);
        assert!(out2.pre_judge.zone_c_rewrites >= 2);
        if out2.pre_judge.should_abstain {
            assert!(out2.action_line.is_none());
        } else {
            assert!(out2.action_line.is_some());
        }
        println!(
            "LIVE_STATE_TICK_OK rt_session_id={} tick1_decision_ms={:.2} tick1_line={:?} tick2_abstain={}",
            sess.rt_session_id(),
            out1.pre_judge.decision_ms,
            out1.action_line.as_ref().map(|a| a.line.as_str()),
            out2.pre_judge.should_abstain,
        );
        sess.close().await;
    }
}
