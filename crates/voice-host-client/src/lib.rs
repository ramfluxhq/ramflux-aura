//! Async Unix Domain Socket client SDK for `aura-voice-rpc/v1` (`rfa-voice-host`).
//!
//! Designed for downstream hosts such as `ramflux-agent-host` (PRX Agent voice calls) and desktop
//! call-translation clients to exchange low-latency 48 kHz 20 ms mono `i16le` binary PCM frames
//! alongside structured control RPCs over `<aura_data_dir>/run/voice-host.sock`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use rfa_config::AppConfig;
use rfa_config::paths::AppPaths;
use rfa_protocol::voice_rpc::{
    ClientControl, HostEvent, Lane, LocalMixPolicy, ProblemReport, SessionMode, SessionOpenRequest,
    VOICE_PCM_SAMPLE_RATE_HZ, VOICE_RPC_HEADER_LEN, VoiceFrame, VoiceFrameError, VoiceFrameHeader,
    VoiceFrameKind, VoiceHostErrorCode, WireLane,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

/// Default socket filename inside `<aura_data_dir>/run/`.
pub const DEFAULT_VOICE_HOST_SOCKET_NAME: &str = "voice-host.sock";

/// Resolve the default Unix Domain Socket path (`<aura_data_dir>/run/voice-host.sock`).
pub fn default_socket_path() -> Result<PathBuf, VoiceClientError> {
    let paths = AppPaths::resolve(&AppConfig::default())
        .map_err(|e| VoiceClientError::Io(std::io::Error::other(e.to_string())))?;
    Ok(paths
        .data_dir
        .join("run")
        .join(DEFAULT_VOICE_HOST_SOCKET_NAME))
}

/// Errors produced by [`VoiceHostClient`] and framed Unix socket I/O.
#[derive(Debug, thiserror::Error)]
pub enum VoiceClientError {
    /// Underlying socket I/O error.
    #[error("voice-host socket I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Wire framing or JSON validation failure.
    #[error("voice-host protocol error: {0}")]
    Frame(#[from] VoiceFrameError),
    /// Unexpected end of stream before completing a frame or handshake.
    #[error("voice-host connection closed unexpectedly")]
    UnexpectedEof,
    /// Host explicitly rejected a session or control request.
    #[error("voice-host rejected request ({code:?}): {message}")]
    Rejected {
        /// Typed error code from the host.
        code: VoiceHostErrorCode,
        /// Human-readable reason.
        message: String,
        /// Structured model/runtime problems (when `code == ModelsNotReady`).
        problems: Vec<ProblemReport>,
    },
    /// Host returned an unexpected event type in response to a synchronous RPC.
    #[error("unexpected voice-host reply: {0}")]
    UnexpectedReply(String),
}

/// Decoded inbound frame received from `rfa-voice-host`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceHostFrame {
    /// Structured control/transcript/caption/barge-in event.
    Event(HostEvent),
    /// Raw mono `i16le` PCM audio frame on [`Lane::Near`] or [`Lane::Far`].
    Audio {
        /// Output lane.
        lane: Lane,
        /// Header sequence number.
        seq: u32,
        /// Sample rate in Hz (default `48_000`).
        sample_rate_hz: u32,
        /// Header flags (`FLAG_*`).
        flags: u8,
        /// Raw `i16le` PCM payload bytes (1,920 bytes for 20 ms @ 48 kHz).
        pcm_i16le: Vec<u8>,
    },
    /// Liveness ping.
    Ping(Vec<u8>),
    /// Liveness pong.
    Pong(Vec<u8>),
}

/// Read one strictly validated [`VoiceFrame`] from any async byte reader.
pub async fn read_voice_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<VoiceFrame>, VoiceClientError> {
    let mut hdr_bytes = [0u8; VOICE_RPC_HEADER_LEN];
    match reader.read_exact(&mut hdr_bytes).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(VoiceClientError::Io(e)),
    }
    let header = VoiceFrameHeader::decode(&hdr_bytes)?;
    let mut payload = vec![0u8; header.payload_len as usize];
    if !payload.is_empty() {
        reader.read_exact(&mut payload).await?;
    }
    Ok(Some(VoiceFrame { header, payload }))
}

/// Write one [`VoiceFrame`] atomically and flush.
pub async fn write_voice_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &VoiceFrame,
) -> Result<(), VoiceClientError> {
    let raw = frame.encode();
    writer.write_all(&raw).await?;
    writer.flush().await?;
    Ok(())
}

/// Convert a wire [`VoiceFrame`] received from the host into [`VoiceHostFrame`].
pub fn decode_host_frame(frame: VoiceFrame) -> Result<VoiceHostFrame, VoiceClientError> {
    match frame.header.kind {
        VoiceFrameKind::ControlJson => Ok(VoiceHostFrame::Event(frame.decode_json()?)),
        VoiceFrameKind::AudioPcm => {
            let lane = frame.header.lane.to_media_lane()?;
            Ok(VoiceHostFrame::Audio {
                lane,
                seq: frame.header.seq,
                sample_rate_hz: frame.header.sample_rate,
                flags: frame.header.flags,
                pcm_i16le: frame.payload,
            })
        }
        VoiceFrameKind::Ping => Ok(VoiceHostFrame::Ping(frame.payload)),
        VoiceFrameKind::Pong => Ok(VoiceHostFrame::Pong(frame.payload)),
    }
}

/// Full-duplex client connected to `rfa-voice-host` over a local Unix Domain Socket.
#[cfg(unix)]
pub struct VoiceHostClient {
    writer: VoiceHostWriter,
    reader: VoiceHostReader,
}

/// Write half of a split [`VoiceHostClient`] for concurrent full-duplex streaming.
#[cfg(unix)]
pub struct VoiceHostWriter {
    stream: OwnedWriteHalf,
    seq: AtomicU32,
}

/// Read half of a split [`VoiceHostClient`] for concurrent full-duplex streaming.
#[cfg(unix)]
pub struct VoiceHostReader {
    stream: OwnedReadHalf,
}

#[cfg(unix)]
impl VoiceHostClient {
    /// Connect to `rfa-voice-host` at the specified Unix Domain Socket path.
    pub async fn connect(socket_path: impl AsRef<Path>) -> Result<Self, VoiceClientError> {
        let stream = UnixStream::connect(socket_path.as_ref()).await?;
        let (read_half, write_half) = stream.into_split();
        Ok(Self {
            writer: VoiceHostWriter {
                stream: write_half,
                seq: AtomicU32::new(0),
            },
            reader: VoiceHostReader { stream: read_half },
        })
    }

    /// Split into independent concurrent write and read halves for full-duplex audio I/O.
    pub fn into_split(self) -> (VoiceHostWriter, VoiceHostReader) {
        (self.writer, self.reader)
    }

    /// Borrow the write half.
    pub fn writer(&mut self) -> &mut VoiceHostWriter {
        &mut self.writer
    }

    /// Borrow the read half.
    pub fn reader(&mut self) -> &mut VoiceHostReader {
        &mut self.reader
    }

    /// Query host health, shared engine counts, and any fail-closed model problems.
    pub async fn host_status(&mut self) -> Result<HostEvent, VoiceClientError> {
        self.writer.send_control(&ClientControl::HostStatus).await?;
        match self.reader.recv_control_event().await? {
            ev @ HostEvent::HostStatusReply { .. } => Ok(ev),
            HostEvent::SessionRejected {
                error,
                message,
                problems,
                ..
            } => Err(VoiceClientError::Rejected {
                code: error,
                message,
                problems,
            }),
            other => Err(VoiceClientError::UnexpectedReply(format!("{other:?}"))),
        }
    }

    /// Pre-flight check model readiness for a given mode and language pair.
    pub async fn ensure_models(
        &mut self,
        mode: SessionMode,
        near_lang: impl Into<String>,
        far_lang: impl Into<String>,
        voice_id: Option<String>,
    ) -> Result<HostEvent, VoiceClientError> {
        self.writer
            .send_control(&ClientControl::EnsureModels {
                mode,
                near_lang: near_lang.into(),
                far_lang: far_lang.into(),
                voice_id,
            })
            .await?;
        match self.reader.recv_control_event().await? {
            ev @ HostEvent::EnsureModelsReply { .. } => Ok(ev),
            HostEvent::SessionRejected {
                error,
                message,
                problems,
                ..
            } => Err(VoiceClientError::Rejected {
                code: error,
                message,
                problems,
            }),
            other => Err(VoiceClientError::UnexpectedReply(format!("{other:?}"))),
        }
    }

    /// Open a bidirectional session (enforcing 1M baseline and fail-closed model readiness).
    pub async fn open_session(
        &mut self,
        req: SessionOpenRequest,
    ) -> Result<HostEvent, VoiceClientError> {
        self.writer
            .send_control(&ClientControl::SessionOpen(req))
            .await?;
        match self.reader.recv_control_event().await? {
            ev @ HostEvent::SessionOpened { .. } => Ok(ev),
            HostEvent::SessionRejected {
                error,
                message,
                problems,
                ..
            } => Err(VoiceClientError::Rejected {
                code: error,
                message,
                problems,
            }),
            other => Err(VoiceClientError::UnexpectedReply(format!("{other:?}"))),
        }
    }

    /// Send a raw 48 kHz mono `i16le` PCM audio frame on `lane`.
    pub async fn send_audio_pcm(
        &mut self,
        lane: Lane,
        pcm_i16le: Vec<u8>,
    ) -> Result<(), VoiceClientError> {
        self.writer.send_audio_pcm(lane, pcm_i16le).await
    }

    /// Send streaming text delta for synthesis on `lane`.
    pub async fn speak_delta(
        &mut self,
        session_id: impl Into<String>,
        lane: Lane,
        turn_seq: u64,
        text_delta: impl Into<String>,
        is_final: bool,
    ) -> Result<(), VoiceClientError> {
        self.writer
            .speak_delta(session_id, lane, turn_seq, text_delta, is_final)
            .await
    }

    /// Cancel active synthesis on `lane` and flush queued audio with a 5 ms fade.
    pub async fn cancel_speak(
        &mut self,
        session_id: impl Into<String>,
        lane: Lane,
        turn_seq: Option<u64>,
    ) -> Result<(), VoiceClientError> {
        self.writer.cancel_speak(session_id, lane, turn_seq).await
    }

    /// Update mixing policy on `lane`.
    pub async fn set_mix_policy(
        &mut self,
        session_id: impl Into<String>,
        lane: Lane,
        policy: LocalMixPolicy,
    ) -> Result<(), VoiceClientError> {
        self.writer.set_mix_policy(session_id, lane, policy).await
    }

    /// Close an active session.
    pub async fn close_session(
        &mut self,
        session_id: impl Into<String>,
    ) -> Result<(), VoiceClientError> {
        self.writer.close_session(session_id).await
    }

    /// Read the next frame (event or binary PCM audio) from the host.
    pub async fn recv_frame(&mut self) -> Result<Option<VoiceHostFrame>, VoiceClientError> {
        self.reader.recv_frame().await
    }
}

#[cfg(unix)]
impl VoiceHostWriter {
    fn next_seq(&self) -> u32 {
        self.seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    /// Send a structured [`ClientControl`] JSON control frame.
    pub async fn send_control(&mut self, msg: &ClientControl) -> Result<(), VoiceClientError> {
        let frame = VoiceFrame::control_json(self.next_seq(), msg)?;
        write_voice_frame(&mut self.stream, &frame).await
    }

    /// Send raw 48 kHz mono `i16le` PCM bytes on `lane` (zero Base64).
    pub async fn send_audio_pcm(
        &mut self,
        lane: Lane,
        pcm_i16le: Vec<u8>,
    ) -> Result<(), VoiceClientError> {
        let frame = VoiceFrame::audio_pcm(
            lane,
            self.next_seq(),
            VOICE_PCM_SAMPLE_RATE_HZ,
            0,
            pcm_i16le,
        )?;
        write_voice_frame(&mut self.stream, &frame).await
    }

    /// Send raw mono `i16` samples at `sample_rate_hz` on `lane`.
    pub async fn send_audio_samples(
        &mut self,
        lane: Lane,
        sample_rate_hz: u32,
        samples: &[i16],
    ) -> Result<(), VoiceClientError> {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        let frame = VoiceFrame::audio_pcm(lane, self.next_seq(), sample_rate_hz, 0, bytes)?;
        write_voice_frame(&mut self.stream, &frame).await
    }

    /// Send a `SpeakDelta` control message.
    pub async fn speak_delta(
        &mut self,
        session_id: impl Into<String>,
        lane: Lane,
        turn_seq: u64,
        text_delta: impl Into<String>,
        is_final: bool,
    ) -> Result<(), VoiceClientError> {
        self.send_control(&ClientControl::SpeakDelta {
            session_id: session_id.into(),
            lane,
            turn_seq,
            text_delta: text_delta.into(),
            is_final,
        })
        .await
    }

    /// Send a `SpeakPrompt` control message.
    pub async fn speak_prompt(
        &mut self,
        session_id: impl Into<String>,
        lane: Lane,
        prompt_id: impl Into<String>,
        text: impl Into<String>,
        urgent: bool,
    ) -> Result<(), VoiceClientError> {
        self.send_control(&ClientControl::SpeakPrompt {
            session_id: session_id.into(),
            lane,
            prompt_id: prompt_id.into(),
            text: text.into(),
            urgent,
        })
        .await
    }

    /// Send a `CancelSpeak` control message.
    pub async fn cancel_speak(
        &mut self,
        session_id: impl Into<String>,
        lane: Lane,
        turn_seq: Option<u64>,
    ) -> Result<(), VoiceClientError> {
        self.send_control(&ClientControl::CancelSpeak {
            session_id: session_id.into(),
            lane,
            turn_seq,
        })
        .await
    }

    /// Send a `SetMixPolicy` control message.
    pub async fn set_mix_policy(
        &mut self,
        session_id: impl Into<String>,
        lane: Lane,
        policy: LocalMixPolicy,
    ) -> Result<(), VoiceClientError> {
        self.send_control(&ClientControl::SetMixPolicy {
            session_id: session_id.into(),
            lane,
            policy,
        })
        .await
    }

    /// Send a `SessionClose` control message.
    pub async fn close_session(
        &mut self,
        session_id: impl Into<String>,
    ) -> Result<(), VoiceClientError> {
        self.send_control(&ClientControl::SessionClose {
            session_id: session_id.into(),
        })
        .await
    }

    /// Send a Ping liveness frame.
    pub async fn ping(&mut self, payload: Vec<u8>) -> Result<(), VoiceClientError> {
        let frame = VoiceFrame {
            header: VoiceFrameHeader {
                kind: VoiceFrameKind::Ping,
                lane: WireLane::Control,
                flags: 0,
                seq: self.next_seq(),
                sample_rate: 0,
                payload_len: payload.len() as u32,
            },
            payload,
        };
        write_voice_frame(&mut self.stream, &frame).await
    }

    /// Write raw bytes directly (for protocol negative-control tests).
    pub async fn write_raw_bytes(&mut self, raw: &[u8]) -> Result<(), VoiceClientError> {
        self.stream.write_all(raw).await?;
        self.stream.flush().await?;
        Ok(())
    }
}

#[cfg(unix)]
impl VoiceHostReader {
    /// Receive the next decoded frame (`Event`, `Audio`, `Ping`, `Pong`), or `None` on EOF.
    pub async fn recv_frame(&mut self) -> Result<Option<VoiceHostFrame>, VoiceClientError> {
        match read_voice_frame(&mut self.stream).await? {
            Some(frame) => Ok(Some(decode_host_frame(frame)?)),
            None => Ok(None),
        }
    }

    /// Receive the next [`HostEvent`], skipping liveness frames.
    pub async fn recv_control_event(&mut self) -> Result<HostEvent, VoiceClientError> {
        loop {
            match self.recv_frame().await? {
                Some(VoiceHostFrame::Event(ev)) => return Ok(ev),
                Some(VoiceHostFrame::Ping(_) | VoiceHostFrame::Pong(_)) => continue,
                Some(VoiceHostFrame::Audio { lane, .. }) => {
                    return Err(VoiceClientError::UnexpectedReply(format!(
                        "unexpected Audio frame on {lane:?} while awaiting control reply"
                    )));
                }
                None => return Err(VoiceClientError::UnexpectedEof),
            }
        }
    }
}
