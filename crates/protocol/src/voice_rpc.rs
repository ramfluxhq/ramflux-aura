//! Bidirectional full-duplex voice host RPC protocol (`aura-voice-rpc/v1`).
//!
//! Designed for local Unix Domain Socket (`<aura_data_dir>/run/voice-host.sock`, `0700` dir /
//! `0600` socket + strict `peer_cred().uid() == geteuid()` verification) communication between
//! `rfa-voice-host` and callers such as `ramflux-agent-host` or desktop call clients.
//!
//! # Symmetrical Dual-Track Architecture
//!
//! Every session carries two independent 48 kHz 20 ms mono `i16le` (960 samples = 1,920 bytes)
//! full-duplex audio lanes and structured control/event channels over a single Unix socket:
//! - [`Lane::Near`]: local caller / outgoing / agent reply track (`Direction::Outgoing`).
//! - [`Lane::Far`]: remote peer / incoming caller track (`Direction::Incoming`).
//!
//! The same bidirectional stream supports:
//! - [`SessionMode::AgentWork`]: PRX agent voice calls (`AudioIn(Far)` -> VAD+ASR ->
//!   `TranscriptPartial`/`TranscriptCommitted(Far)` -> external bridge -> `SpeakDelta`/`SpeakPrompt(Near)`
//!   -> `AudioOut(Near)` + full-duplex barge-in).
//! - [`SessionMode::CallTranslation`]: simultaneous bidirectional call translation
//!   (`AudioIn(Near) -> AudioOut(Far)` and `AudioIn(Far) -> AudioOut(Near)` + bilingual captions).
//! - [`SessionMode::HybridCallAndAgent`]: live bidirectional translation plus on-demand agent
//!   voice prompts/replies routed cleanly on either lane without blocking translation.
//!
//! # Binary Framing (20-Byte Fixed Big-Endian Header)
//!
//! ```text
//! [0..4]   magic        [u8; 4] = b"RFVH"
//! [4]      version      u8      = 1
//! [5]      frame_kind   u8      (0x01 ControlJson, 0x02 AudioPcm, 0x03 Ping, 0x04 Pong)
//! [6]      lane         u8      (0x00 Control, 0x01 Near, 0x02 Far)
//! [7]      flags        u8      (bit 0: urgent/barge-in, bit 1: end-of-turn, bit 2: agent-sidecar)
//! [8..12]  seq          u32     monotonic sequence number
//! [12..16] sample_rate  u32     Hz for AudioPcm (default 48_000), 0 for Control/Ping/Pong
//! [16..20] payload_len  u32     payload byte length
//! [20..]   payload      [u8; payload_len] (UTF-8 JSON or raw i16le PCM — zero Base64)
//! ```

use serde::{Deserialize, Serialize};

use crate::companion::COMPANION_BASELINE_CONTEXT_TOKENS;

/// Protocol version identifier negotiated during `SessionOpen` and reported by `HostStatus`.
pub const VOICE_RPC_PROTOCOL_VERSION: &str = "aura-voice-rpc/v1";

/// Required minimum context window baseline (1M tokens) enforced on `SessionOpen`.
pub const VOICE_BASELINE_CONTEXT_TOKENS: u32 = COMPANION_BASELINE_CONTEXT_TOKENS;

/// 4-byte binary frame magic identifying `aura-voice-rpc/v1`.
pub const VOICE_RPC_MAGIC: [u8; 4] = *b"RFVH";

/// Binary wire framing version.
pub const VOICE_RPC_WIRE_VERSION: u8 = 1;

/// Fixed 20-byte binary frame header length.
pub const VOICE_RPC_HEADER_LEN: usize = 20;

/// Standard full-duplex PCM sample rate (48 kHz, matching WebRTC/Opus).
pub const VOICE_PCM_SAMPLE_RATE_HZ: u32 = 48_000;

/// Standard PCM frame duration in milliseconds.
pub const VOICE_PCM_FRAME_MS: u32 = 20;

/// Number of mono samples per 20 ms frame at 48 kHz.
pub const VOICE_PCM_SAMPLES_PER_FRAME: usize = 960;

/// Number of raw `i16le` bytes per 20 ms frame at 48 kHz (zero Base64).
pub const VOICE_PCM_BYTES_PER_FRAME: usize = VOICE_PCM_SAMPLES_PER_FRAME * 2;

/// Upper bound on control JSON payload size (256 KiB).
pub const MAX_CONTROL_FRAME_BYTES: usize = 256 * 1024;

/// Upper bound on a single binary PCM audio payload (16 KiB, ~170 ms @ 48 kHz mono i16le).
pub const MAX_AUDIO_FRAME_BYTES: usize = 16 * 1024;

/// Upper bound on Ping/Pong payload size (1 KiB).
pub const MAX_PING_FRAME_BYTES: usize = 1024;

/// Header flag bit 0: urgent control or barge-in priority.
pub const FLAG_URGENT: u8 = 0x01;

/// Header flag bit 1: end-of-turn / end-of-utterance marker.
pub const FLAG_END_OF_TURN: u8 = 0x02;

/// Header flag bit 2: sidecar agent voice route hint (used in hybrid call + agent mode).
pub const FLAG_AGENT_SIDECAR: u8 = 0x04;

/// Errors raised while decoding or validating `aura-voice-rpc/v1` binary frames.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VoiceFrameError {
    /// Header magic did not match `b"RFVH"`.
    #[error("invalid voice-rpc frame magic")]
    InvalidMagic,
    /// Wire framing version is not supported.
    #[error("unsupported voice-rpc wire version {0}")]
    UnsupportedVersion(u8),
    /// Frame kind byte is not recognized.
    #[error("unknown voice-rpc frame kind 0x{0:02x}")]
    UnknownFrameKind(u8),
    /// Lane byte is not recognized.
    #[error("unknown voice-rpc lane 0x{0:02x}")]
    UnknownLane(u8),
    /// Declared payload length exceeds the hard cap for that frame kind.
    #[error("voice-rpc payload length {actual} exceeds maximum {max}")]
    PayloadTooLarge {
        /// Bytes declared in the header.
        actual: usize,
        /// Hard maximum for this frame kind.
        max: usize,
    },
    /// Audio PCM frame had an odd byte count or zero length.
    #[error("invalid i16le PCM audio payload length {0} (must be non-zero even byte count)")]
    InvalidAudioPayloadLength(usize),
    /// Audio PCM frame specified an invalid sample rate.
    #[error("invalid audio sample rate {0} Hz")]
    InvalidAudioSampleRate(u32),
    /// Audio PCM frame must target `Near` or `Far`, not `Control`.
    #[error("audio frame requires Near or Far lane, got Control")]
    AudioRequiresMediaLane,
    /// JSON control payload failed to decode.
    #[error("invalid voice-rpc control JSON: {0}")]
    JsonDecode(String),
}

/// Discriminator byte of a binary `aura-voice-rpc/v1` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum VoiceFrameKind {
    /// UTF-8 JSON [`ClientControl`] or [`HostEvent`].
    ControlJson = 0x01,
    /// Raw mono `i16le` PCM audio samples (zero Base64).
    AudioPcm = 0x02,
    /// Liveness probe.
    Ping = 0x03,
    /// Liveness response.
    Pong = 0x04,
}

impl VoiceFrameKind {
    /// Decode a wire frame kind byte.
    pub fn from_u8(raw: u8) -> Result<Self, VoiceFrameError> {
        match raw {
            0x01 => Ok(Self::ControlJson),
            0x02 => Ok(Self::AudioPcm),
            0x03 => Ok(Self::Ping),
            0x04 => Ok(Self::Pong),
            other => Err(VoiceFrameError::UnknownFrameKind(other)),
        }
    }

    /// Maximum legal payload length for this frame kind.
    pub const fn max_payload_bytes(self) -> usize {
        match self {
            Self::ControlJson => MAX_CONTROL_FRAME_BYTES,
            Self::AudioPcm => MAX_AUDIO_FRAME_BYTES,
            Self::Ping | Self::Pong => MAX_PING_FRAME_BYTES,
        }
    }
}

/// Wire lane byte identifying control vs symmetrical media tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WireLane {
    /// Control-plane message (not bound to a single audio track).
    Control = 0x00,
    /// Local / outgoing / agent reply track (`Lane::Near`).
    Near = 0x01,
    /// Remote peer / incoming caller track (`Lane::Far`).
    Far = 0x02,
}

impl WireLane {
    /// Decode a wire lane byte.
    pub fn from_u8(raw: u8) -> Result<Self, VoiceFrameError> {
        match raw {
            0x00 => Ok(Self::Control),
            0x01 => Ok(Self::Near),
            0x02 => Ok(Self::Far),
            other => Err(VoiceFrameError::UnknownLane(other)),
        }
    }

    /// Convert a media wire lane into [`Lane`].
    pub fn to_media_lane(self) -> Result<Lane, VoiceFrameError> {
        match self {
            Self::Near => Ok(Lane::Near),
            Self::Far => Ok(Lane::Far),
            Self::Control => Err(VoiceFrameError::AudioRequiresMediaLane),
        }
    }
}

/// Symmetrical audio/transcript lane within a bidirectional voice session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    /// Near-end / local caller / outgoing / Agent reply output track.
    Near,
    /// Far-end / remote caller / incoming track.
    Far,
}

impl Lane {
    /// Opposite lane on the symmetrical dual-track stream.
    pub const fn opposite(self) -> Self {
        match self {
            Self::Near => Self::Far,
            Self::Far => Self::Near,
        }
    }

    /// Encode onto the wire lane byte.
    pub const fn to_wire(self) -> WireLane {
        match self {
            Self::Near => WireLane::Near,
            Self::Far => WireLane::Far,
        }
    }
}

/// Fixed 20-byte header for every `aura-voice-rpc/v1` Unix socket frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceFrameHeader {
    /// Frame type (`ControlJson`, `AudioPcm`, `Ping`, `Pong`).
    pub kind: VoiceFrameKind,
    /// Track lane (`Control`, `Near`, `Far`).
    pub lane: WireLane,
    /// Bitmask of `FLAG_*` routing and urgency bits.
    pub flags: u8,
    /// Monotonic sequence number.
    pub seq: u32,
    /// Sample rate in Hz for `AudioPcm`, `0` for control frames.
    pub sample_rate: u32,
    /// Payload byte length.
    pub payload_len: u32,
}

impl VoiceFrameHeader {
    /// Encode this header into its 20-byte big-endian wire representation.
    pub fn encode(&self) -> [u8; VOICE_RPC_HEADER_LEN] {
        let mut buf = [0u8; VOICE_RPC_HEADER_LEN];
        buf[0..4].copy_from_slice(&VOICE_RPC_MAGIC);
        buf[4] = VOICE_RPC_WIRE_VERSION;
        buf[5] = self.kind as u8;
        buf[6] = self.lane as u8;
        buf[7] = self.flags;
        buf[8..12].copy_from_slice(&self.seq.to_be_bytes());
        buf[12..16].copy_from_slice(&self.sample_rate.to_be_bytes());
        buf[16..20].copy_from_slice(&self.payload_len.to_be_bytes());
        buf
    }

    /// Decode and strictly validate a 20-byte wire header before allocating payload memory.
    pub fn decode(raw: &[u8; VOICE_RPC_HEADER_LEN]) -> Result<Self, VoiceFrameError> {
        if raw[0..4] != VOICE_RPC_MAGIC {
            return Err(VoiceFrameError::InvalidMagic);
        }
        if raw[4] != VOICE_RPC_WIRE_VERSION {
            return Err(VoiceFrameError::UnsupportedVersion(raw[4]));
        }
        let kind = VoiceFrameKind::from_u8(raw[5])?;
        let lane = WireLane::from_u8(raw[6])?;
        let flags = raw[7];
        let seq = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
        let sample_rate = u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]);
        let payload_len = u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]);

        let len_usize = payload_len as usize;
        let max_len = kind.max_payload_bytes();
        if len_usize > max_len {
            return Err(VoiceFrameError::PayloadTooLarge {
                actual: len_usize,
                max: max_len,
            });
        }
        if kind == VoiceFrameKind::AudioPcm {
            let _ = lane.to_media_lane()?;
            if len_usize == 0 || !len_usize.is_multiple_of(2) {
                return Err(VoiceFrameError::InvalidAudioPayloadLength(len_usize));
            }
            if !(8_000..=192_000).contains(&sample_rate) {
                return Err(VoiceFrameError::InvalidAudioSampleRate(sample_rate));
            }
        }

        Ok(Self {
            kind,
            lane,
            flags,
            seq,
            sample_rate,
            payload_len,
        })
    }
}

/// One framed `aura-voice-rpc/v1` wire packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceFrame {
    /// Decoded 20-byte header.
    pub header: VoiceFrameHeader,
    /// Raw payload bytes (JSON or `i16le` PCM).
    pub payload: Vec<u8>,
}

impl VoiceFrame {
    /// Build a UTF-8 JSON control frame.
    pub fn control_json<T: Serialize>(seq: u32, msg: &T) -> Result<Self, VoiceFrameError> {
        let payload =
            serde_json::to_vec(msg).map_err(|e| VoiceFrameError::JsonDecode(e.to_string()))?;
        if payload.len() > MAX_CONTROL_FRAME_BYTES {
            return Err(VoiceFrameError::PayloadTooLarge {
                actual: payload.len(),
                max: MAX_CONTROL_FRAME_BYTES,
            });
        }
        Ok(Self {
            header: VoiceFrameHeader {
                kind: VoiceFrameKind::ControlJson,
                lane: WireLane::Control,
                flags: 0,
                seq,
                sample_rate: 0,
                payload_len: payload.len() as u32,
            },
            payload,
        })
    }

    /// Build a raw `i16le` PCM audio frame (zero Base64).
    pub fn audio_pcm(
        lane: Lane,
        seq: u32,
        sample_rate: u32,
        flags: u8,
        pcm_i16le: Vec<u8>,
    ) -> Result<Self, VoiceFrameError> {
        if pcm_i16le.is_empty() || !pcm_i16le.len().is_multiple_of(2) {
            return Err(VoiceFrameError::InvalidAudioPayloadLength(pcm_i16le.len()));
        }
        if pcm_i16le.len() > MAX_AUDIO_FRAME_BYTES {
            return Err(VoiceFrameError::PayloadTooLarge {
                actual: pcm_i16le.len(),
                max: MAX_AUDIO_FRAME_BYTES,
            });
        }
        if !(8_000..=192_000).contains(&sample_rate) {
            return Err(VoiceFrameError::InvalidAudioSampleRate(sample_rate));
        }
        Ok(Self {
            header: VoiceFrameHeader {
                kind: VoiceFrameKind::AudioPcm,
                lane: lane.to_wire(),
                flags,
                seq,
                sample_rate,
                payload_len: pcm_i16le.len() as u32,
            },
            payload: pcm_i16le,
        })
    }

    /// Encode header + payload into contiguous bytes ready for socket write.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(VOICE_RPC_HEADER_LEN + self.payload.len());
        out.extend_from_slice(&self.header.encode());
        out.extend_from_slice(&self.payload);
        out
    }

    /// Decode a `ControlJson` payload into `T`.
    pub fn decode_json<T: for<'de> Deserialize<'de>>(&self) -> Result<T, VoiceFrameError> {
        serde_json::from_slice(&self.payload)
            .map_err(|e| VoiceFrameError::JsonDecode(e.to_string()))
    }
}

/// Convert raw mono `i16le` PCM bytes into normalized `f32` samples in `[-1.0, 1.0]`.
pub fn pcm_i16le_to_f32(raw: &[u8]) -> Result<Vec<f32>, VoiceFrameError> {
    if raw.is_empty() || !raw.len().is_multiple_of(2) {
        return Err(VoiceFrameError::InvalidAudioPayloadLength(raw.len()));
    }
    let mut out = Vec::with_capacity(raw.len() / 2);
    for &[lo, hi] in raw.as_chunks::<2>().0 {
        let sample = i16::from_le_bytes([lo, hi]);
        out.push(f32::from(sample) / 32768.0);
    }
    Ok(out)
}

/// Convert normalized `f32` samples in `[-1.0, 1.0]` into raw mono `i16le` PCM bytes.
pub fn pcm_f32_to_i16le(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let clamped = s.clamp(-1.0, 1.0);
        let scaled = (clamped * 32767.0).round() as i16;
        out.extend_from_slice(&scaled.to_le_bytes());
    }
    out
}

// ---------------------------------------------------------------------------
// High-level session vocabulary
// ---------------------------------------------------------------------------

/// Operating mode of a bidirectional `aura-voice-rpc/v1` session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    /// PRX Agent voice work: `AudioIn(Far)` -> VAD+ASR -> external bridge -> `SpeakDelta(Near)`
    /// -> TTS -> `AudioOut(Near)` with full-duplex barge-in.
    AgentWork,
    /// Bidirectional call simultaneous translation: `AudioIn(Near) -> AudioOut(Far)` and/or
    /// `AudioIn(Far) -> AudioOut(Near)` with bilingual captions and mix policies.
    CallTranslation,
    /// Simultaneous call translation plus on-demand agent voice prompts/replies on either lane.
    HybridCallAndAgent,
}

/// How synthesized speech and original audio mix on an output lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalMixPolicy {
    /// Emit synthesized speech only.
    #[default]
    TranslationOnly,
    /// Duck original audio (-12 dB) underneath synthesized speech.
    DuckOriginal,
    /// Pass original audio through without synthesis.
    PassthroughOriginal,
}

/// Typed error code returned in [`HostEvent::SessionRejected`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceHostErrorCode {
    /// Client requested an unknown protocol version.
    UnsupportedProtocolVersion,
    /// Client advertised a context baseline below `1,048,576` tokens.
    BaselineContextBelowMinimum,
    /// Required VAD/ASR/TTS/MT models or runtimes are missing or unverified (fail-closed).
    ModelsNotReady,
    /// A session with this ID already exists on the connection.
    SessionAlreadyExists,
    /// Referenced session ID does not exist.
    SessionNotFound,
    /// Invalid session ID, lane configuration, or frame format.
    InvalidRequest,
    /// Unix socket peer UID did not match the daemon owner's effective UID.
    UnauthorizedPeer,
    /// Internal runtime or thread spawn failure.
    InternalError,
}

/// Serializable mirror of `rfa_providers::Problem` / `ProblemKind` for fail-closed reporting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProblemReport {
    /// Role key (e.g. `"vad"`, `"asr"`, `"tts"`, `"mt"`), or `None` for session-wide issues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// `"primary"` or `"fallback"`.
    pub slot: String,
    /// Stable machine-readable `ProblemKind` variant tag (e.g. `"model_not_installed"`).
    pub kind: String,
    /// Human-readable explanation.
    pub message: String,
    /// Missing/invalid model ID when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Required download size in bytes when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

/// Snapshot of live shared in-process model engines held by `rfa-voice-host`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveEngineCounts {
    /// Loaded synthesis engines.
    pub tts: usize,
    /// Loaded translation clients/engines.
    pub mt: usize,
    /// Loaded streaming recognition engines.
    pub asr: usize,
    /// Loaded refine-pass recognition engines.
    pub refine: usize,
    /// Loaded voice activity detection engines.
    pub vad: usize,
}

/// Request payload for opening a new bidirectional voice session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOpenRequest {
    /// Caller-chosen session identifier (`[A-Za-z0-9_-]{1,128}`).
    pub session_id: String,
    /// Must equal [`VOICE_RPC_PROTOCOL_VERSION`].
    pub protocol_version: String,
    /// Must be `>= VOICE_BASELINE_CONTEXT_TOKENS` (`1,048,576`).
    pub baseline_context_tokens: u32,
    /// Operating mode (`agent_work`, `call_translation`, `hybrid_call_and_agent`).
    pub mode: SessionMode,
    /// Language spoken on [`Lane::Near`] (BCP-47 short tag, e.g. `"zh"`, `"en"`).
    pub near_lang: String,
    /// Language spoken on [`Lane::Far`] (BCP-47 short tag, e.g. `"en"`, `"zh"`).
    pub far_lang: String,
    /// Active source lanes for translation (defaults to `[Near, Far]` when omitted).
    #[serde(default = "default_both_lanes")]
    pub active_lanes: Vec<Lane>,
    /// Output mixing policy for [`Lane::Near`].
    #[serde(default)]
    pub near_mix_policy: LocalMixPolicy,
    /// Output mixing policy for [`Lane::Far`].
    #[serde(default)]
    pub far_mix_policy: LocalMixPolicy,
    /// Optional preset or cloned voice identifier for TTS output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_id: Option<String>,
    /// Whether call translation may clone the remote speaker's voice when supported.
    #[serde(default)]
    pub peer_voice_cloning: bool,
}

fn default_both_lanes() -> Vec<Lane> {
    vec![Lane::Near, Lane::Far]
}

/// Validate a [`SessionOpenRequest`] before mutating host state or allocating engines.
pub fn validate_session_open(req: &SessionOpenRequest) -> Result<(), (VoiceHostErrorCode, String)> {
    if req.protocol_version != VOICE_RPC_PROTOCOL_VERSION {
        return Err((
            VoiceHostErrorCode::UnsupportedProtocolVersion,
            format!(
                "unsupported protocol_version `{}` (expected `{VOICE_RPC_PROTOCOL_VERSION}`)",
                req.protocol_version
            ),
        ));
    }
    if req.baseline_context_tokens < VOICE_BASELINE_CONTEXT_TOKENS {
        return Err((
            VoiceHostErrorCode::BaselineContextBelowMinimum,
            format!(
                "baseline_context_tokens={} is below required 1M baseline ({VOICE_BASELINE_CONTEXT_TOKENS})",
                req.baseline_context_tokens
            ),
        ));
    }
    if req.session_id.is_empty()
        || req.session_id.len() > 128
        || !req
            .session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err((
            VoiceHostErrorCode::InvalidRequest,
            "session_id must be 1..=128 ASCII [A-Za-z0-9_-] characters".into(),
        ));
    }
    if matches!(
        req.mode,
        SessionMode::CallTranslation | SessionMode::HybridCallAndAgent
    ) && req.active_lanes.is_empty()
    {
        return Err((
            VoiceHostErrorCode::InvalidRequest,
            "active_lanes must contain at least one lane for translation modes".into(),
        ));
    }
    Ok(())
}

/// Control messages sent from client (e.g. `ramflux-agent-host`) to `rfa-voice-host`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientControl {
    /// Query host readiness, shared engine counts, active sessions, and any model problems.
    HostStatus,
    /// Pre-flight check whether all models required for `mode` and languages are installed & ready.
    EnsureModels {
        /// Target session mode.
        mode: SessionMode,
        /// Near-end language (`"zh"`, `"en"`, ...).
        near_lang: String,
        /// Far-end language (`"en"`, `"zh"`, ...).
        far_lang: String,
        /// Optional voice ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voice_id: Option<String>,
    },
    /// Open a bidirectional voice session (enforces 1M baseline & fail-closed model readiness).
    SessionOpen(SessionOpenRequest),
    /// Close an active session and release its pipelines cleanly.
    SessionClose {
        /// Session identifier.
        session_id: String,
    },
    /// Push a streaming text delta (e.g. from PRX agent turn) into `SpokenTextFilter ->
    /// ClauseSplitter -> TTS -> Mixer -> AudioOut(lane)`.
    SpeakDelta {
        /// Target session identifier.
        session_id: String,
        /// Output lane (`Lane::Near` for Agent reply to caller).
        lane: Lane,
        /// Monotonic turn sequence number.
        turn_seq: u64,
        /// Streaming text fragment (may contain Markdown / code blocks / URLs).
        text_delta: String,
        /// `true` on the final delta of the turn to flush the clause splitter.
        #[serde(default)]
        is_final: bool,
    },
    /// Speak a self-contained prompt immediately (e.g. tool-approval verbal confirmation cue).
    SpeakPrompt {
        /// Target session identifier.
        session_id: String,
        /// Output lane.
        lane: Lane,
        /// Caller prompt identifier.
        prompt_id: String,
        /// Prompt text.
        text: String,
        /// If `true`, flushes lower-priority queued speech with a 5 ms fade first.
        #[serde(default)]
        urgent: bool,
    },
    /// Cancel active TTS synthesis and flush queued output audio with a 5 ms fade-out.
    CancelSpeak {
        /// Target session identifier.
        session_id: String,
        /// Output lane to flush.
        lane: Lane,
        /// Optional turn sequence being cancelled (`None` cancels whichever turn is active).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_seq: Option<u64>,
    },
    /// Dynamically change original/translated audio mixing on an output lane.
    SetMixPolicy {
        /// Target session identifier.
        session_id: String,
        /// Output lane.
        lane: Lane,
        /// New mixing policy.
        policy: LocalMixPolicy,
    },
}

/// Control & telemetry events emitted by `rfa-voice-host` to the connected client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostEvent {
    /// Reply to [`ClientControl::HostStatus`].
    HostStatusReply {
        /// Protocol version (`aura-voice-rpc/v1`).
        protocol_version: String,
        /// Enforced 1M context baseline (`1,048,576`).
        baseline_context_tokens: u32,
        /// `true` iff required models are ready with zero fatal problems.
        ready: bool,
        /// Shared single-instance engine counts across all active sessions.
        live_engines: LiveEngineCounts,
        /// Number of currently open sessions on this host.
        active_sessions: usize,
        /// Structured fail-closed problems (empty when ready).
        problems: Vec<ProblemReport>,
    },
    /// Reply to [`ClientControl::EnsureModels`].
    EnsureModelsReply {
        /// `true` iff every required model/runtime is installed and verified.
        ready: bool,
        /// Structured problems preventing readiness.
        problems: Vec<ProblemReport>,
    },
    /// Confirmation that a bidirectional session is open and ready for binary PCM frames.
    SessionOpened {
        /// Opened session identifier.
        session_id: String,
        /// Negotiated protocol version.
        protocol_version: String,
        /// Negotiated context baseline (`>= 1,048,576`).
        baseline_context_tokens: u32,
        /// Active session mode.
        mode: SessionMode,
        /// Audio PCM sample rate in Hz (`48_000`).
        sample_rate_hz: u32,
        /// Audio PCM frame duration in milliseconds (`20`).
        frame_ms: u32,
    },
    /// Confirmation that a session closed cleanly.
    SessionClosed {
        /// Closed session identifier.
        session_id: String,
        /// Reason for closure.
        reason: String,
    },
    /// Structured fail-closed rejection of `SessionOpen` or a control request.
    SessionRejected {
        /// Rejected session identifier (if any).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Typed error code.
        error: VoiceHostErrorCode,
        /// Human-readable reason.
        message: String,
        /// Detailed `ProblemReport` items when `error == ModelsNotReady`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        problems: Vec<ProblemReport>,
    },
    /// Interim streaming ASR transcript hypothesis on `lane`.
    TranscriptPartial {
        /// Session identifier.
        session_id: String,
        /// Source lane (`Lane::Far` in `AgentWork`).
        lane: Lane,
        /// Monotonic speech segment number.
        segment_id: u64,
        /// Interim transcript text.
        text: String,
        /// Language tag.
        lang: String,
    },
    /// Final committed ASR transcript on `lane` (ready for `BridgeEngine -> prx`).
    TranscriptCommitted {
        /// Session identifier.
        session_id: String,
        /// Source lane (`Lane::Far` in `AgentWork`).
        lane: Lane,
        /// Monotonic turn sequence number for correlating `SpeakDelta` and `BargeInDetected`.
        turn_seq: u64,
        /// Speech segment number.
        segment_id: u64,
        /// Final committed text.
        text: String,
        /// Language tag.
        lang: String,
    },
    /// Caption of one spoken clause being synthesized onto `lane`.
    SynthesizedCaption {
        /// Session identifier.
        session_id: String,
        /// Output lane (`Lane::Near` for Agent reply).
        lane: Lane,
        /// Turn sequence number.
        turn_seq: u64,
        /// Zero-based clause index within the turn.
        clause_index: u16,
        /// Filtered spoken clause text.
        text: String,
    },
    /// Bilingual caption emitted by `CallTranslation` / `HybridCallAndAgent`.
    TranslationEvent {
        /// Session identifier.
        session_id: String,
        /// Speaker lane.
        source_lane: Lane,
        /// Listener output lane (`source_lane.opposite()`).
        target_lane: Lane,
        /// Speech segment number.
        segment_id: u64,
        /// Zero-based clause index within the segment.
        clause_index: u16,
        /// Original source utterance text.
        src_text: String,
        /// Translated target text.
        dst_text: String,
        /// `true` while interim/provisional, `false` once committed/translated.
        provisional: bool,
    },
    /// Full-duplex barge-in triggered: active output lane flushed with 5 ms fade-out.
    BargeInDetected {
        /// Session identifier.
        session_id: String,
        /// Lane whose incoming speech triggered barge-in (`Lane::Far`).
        trigger_lane: Lane,
        /// Output lane whose playback was flushed (`Lane::Near`).
        interrupted_lane: Lane,
        /// Interrupted turn sequence number (for `prx` `turn.cancel`).
        turn_seq: u64,
        /// Fade-out duration applied by `Mixer` in milliseconds (`5`).
        fade_ms: u32,
    },
    /// Synthesis and playout of one turn finished (or stopped due to cancellation/barge-in).
    SpeakDone {
        /// Session identifier.
        session_id: String,
        /// Output lane.
        lane: Lane,
        /// Turn sequence number.
        turn_seq: u64,
        /// `true` if ended early by barge-in or `CancelSpeak`.
        cancelled: bool,
    },
    /// Runtime stage fault within an active session.
    SessionFault {
        /// Session identifier.
        session_id: String,
        /// Affected lane.
        lane: Lane,
        /// Pipeline stage name (`"vad"`, `"asr"`, `"mt"`, `"tts"`, `"mixer"`).
        stage: String,
        /// Human-readable error message.
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_header_round_trips_and_rejects_corrupt_or_oversized_frames() {
        let pcm = vec![0u8; VOICE_PCM_BYTES_PER_FRAME];
        let frame = VoiceFrame::audio_pcm(
            Lane::Far,
            42,
            VOICE_PCM_SAMPLE_RATE_HZ,
            FLAG_URGENT,
            pcm.clone(),
        )
        .unwrap();
        let encoded = frame.encode();
        assert_eq!(
            encoded.len(),
            VOICE_RPC_HEADER_LEN + VOICE_PCM_BYTES_PER_FRAME
        );

        let mut hdr_bytes = [0u8; VOICE_RPC_HEADER_LEN];
        hdr_bytes.copy_from_slice(&encoded[..VOICE_RPC_HEADER_LEN]);
        let decoded = VoiceFrameHeader::decode(&hdr_bytes).unwrap();
        assert_eq!(decoded, frame.header);
        assert_eq!(decoded.lane.to_media_lane().unwrap(), Lane::Far);

        // Negative controls: bad magic, bad version, unknown kind, oversized payload, odd PCM len.
        let mut bad_magic = hdr_bytes;
        bad_magic[0] = b'X';
        assert_eq!(
            VoiceFrameHeader::decode(&bad_magic),
            Err(VoiceFrameError::InvalidMagic)
        );

        let mut bad_ver = hdr_bytes;
        bad_ver[4] = 99;
        assert_eq!(
            VoiceFrameHeader::decode(&bad_ver),
            Err(VoiceFrameError::UnsupportedVersion(99))
        );

        let mut bad_kind = hdr_bytes;
        bad_kind[5] = 0x7f;
        assert_eq!(
            VoiceFrameHeader::decode(&bad_kind),
            Err(VoiceFrameError::UnknownFrameKind(0x7f))
        );

        let mut oversized_audio = hdr_bytes;
        oversized_audio[16..20]
            .copy_from_slice(&((MAX_AUDIO_FRAME_BYTES as u32) + 2).to_be_bytes());
        assert_eq!(
            VoiceFrameHeader::decode(&oversized_audio),
            Err(VoiceFrameError::PayloadTooLarge {
                actual: MAX_AUDIO_FRAME_BYTES + 2,
                max: MAX_AUDIO_FRAME_BYTES,
            })
        );

        let mut odd_pcm = hdr_bytes;
        odd_pcm[16..20].copy_from_slice(&1919u32.to_be_bytes());
        assert_eq!(
            VoiceFrameHeader::decode(&odd_pcm),
            Err(VoiceFrameError::InvalidAudioPayloadLength(1919))
        );
    }

    #[test]
    fn session_open_enforces_1m_context_baseline_and_protocol_version() {
        let mut req = SessionOpenRequest {
            session_id: "call_agent_01".into(),
            protocol_version: VOICE_RPC_PROTOCOL_VERSION.into(),
            baseline_context_tokens: VOICE_BASELINE_CONTEXT_TOKENS,
            mode: SessionMode::AgentWork,
            near_lang: "zh".into(),
            far_lang: "zh".into(),
            active_lanes: vec![Lane::Near, Lane::Far],
            near_mix_policy: LocalMixPolicy::TranslationOnly,
            far_mix_policy: LocalMixPolicy::TranslationOnly,
            voice_id: None,
            peer_voice_cloning: false,
        };
        assert!(validate_session_open(&req).is_ok());

        // Negative control: below 1M (e.g. 524,288 or 32,768) MUST be rejected.
        req.baseline_context_tokens = VOICE_BASELINE_CONTEXT_TOKENS - 1;
        assert_eq!(
            validate_session_open(&req).unwrap_err().0,
            VoiceHostErrorCode::BaselineContextBelowMinimum
        );

        req.baseline_context_tokens = 32_768;
        assert_eq!(
            validate_session_open(&req).unwrap_err().0,
            VoiceHostErrorCode::BaselineContextBelowMinimum
        );

        // Negative control: mismatched protocol version MUST be rejected.
        req.baseline_context_tokens = VOICE_BASELINE_CONTEXT_TOKENS;
        req.protocol_version = "aura-voice-rpc/v0".into();
        assert_eq!(
            validate_session_open(&req).unwrap_err().0,
            VoiceHostErrorCode::UnsupportedProtocolVersion
        );
    }

    #[test]
    fn pcm_conversion_round_trips_without_clipping_or_panics() {
        let samples = [-1.0_f32, -0.5, 0.0, 0.5, 1.0];
        let bytes = pcm_f32_to_i16le(&samples);
        assert_eq!(bytes.len(), 10);
        let back = pcm_i16le_to_f32(&bytes).unwrap();
        for (a, b) in samples.iter().zip(back.iter()) {
            assert!((a - b).abs() < 1e-3, "a={a} b={b}");
        }
        assert!(pcm_i16le_to_f32(&[1, 2, 3]).is_err());
    }
}
