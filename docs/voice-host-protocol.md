# Voice Host Protocol (`aura-voice-rpc/v1`)

`rfa-voice-host` is a headless bidirectional full-duplex streaming voice daemon exposing `aura-voice-rpc/v1` over a local Unix Domain Socket (`<aura_data_dir>/run/voice-host.sock`).

The wire types live in `rfa-protocol::voice_rpc`, the async client SDK lives in `rfa-voice-host-client`, and the daemon lives in `rfa-voice-host`.

## Security Model

- The socket directory is created with mode `0700`, and the socket itself is `0600`.
- Every accepted connection is checked with `peer_cred().uid() == geteuid()` (or the explicit `--expected-uid` value) before reading any frame. Mismatched peers receive `SessionRejected { error: "unauthorized_peer" }` and are disconnected immediately.
- `SessionOpen` rejects any request with `baseline_context_tokens < 1_048_576` (`BaselineContextBelowMinimum`).
- Fail-closed model readiness: `rfa-voice-host` loads models through a single shared `ProviderRegistry` across concurrent sessions (zero duplicate weight loading) and never falls back to synthetic audio or silence when VAD, ASR, MT, or TTS models are missing. Missing or unverified models return `SessionRejected { error: "models_not_ready", problems: [...] }`.

## Symmetrical Dual-Track Architecture

Every session carries two independent full-duplex 48 kHz, 20 ms mono `i16le` (960 samples = 1,920 bytes/frame) audio tracks over a single Unix socket:

| Lane | Wire Byte | Role |
|---|---|---|
| `Control` | `0x00` | JSON control RPCs, transcripts, captions, and barge-in events |
| `Near` | `0x01` | Local / outgoing / agent reply output track |
| `Far` | `0x02` | Remote peer / incoming caller track |

Three session modes share the same bidirectional stream and model weight pool:

- **`agent_work`**: Connects remote caller `AudioIn(Far)` through `48k->16k MonoResampler -> OpenGate -> VAD + Streaming ASR` to emit `TranscriptPartial(Far)` and `TranscriptCommitted(Far)`. An external bridge (such as `ramflux-agent-host -> BridgeEngine -> prx`) streams replies back via `SpeakDelta` / `SpeakPrompt(Near)` through `SpokenTextFilter -> ClauseSplitter -> TTS (24k) -> Mixer (48k, 5 ms fade)` to emit `SynthesizedCaption(Near)` and `AudioPcm(Near)`. Caller speech onset on `AudioIn(Far)` during agent playback immediately cancels TTS, flushes the mixer with a 5 ms fade-out, and emits `BargeInDetected` + `SpeakDone { cancelled: true }`.
- **`call_translation`**: Runs independent concurrent `DirectionPipeline` instances on `Near -> Outgoing -> AudioOut(Far)` and `Far -> Incoming -> AudioOut(Near)` with bilingual `TranslationEvent` captions and per-lane `LocalMixPolicy` (`translation_only`, `duck_original`, `passthrough_original`).
- **`hybrid_call_and_agent`**: Runs simultaneous call translation while allowing `SpeakDelta` / `SpeakPrompt` injections onto either output lane without blocking translation.

## Binary Framing

Every frame starts with a fixed 20-byte big-endian header followed by raw payload bytes (no Base64 encoding for PCM):

```text
Offset  Size  Field        Description
0       4     magic        b"RFVH"
4       1     version      1
5       1     frame_kind   0x01 ControlJson, 0x02 AudioPcm, 0x03 Ping, 0x04 Pong
6       1     lane         0x00 Control, 0x01 Near, 0x02 Far
7       1     flags        bit 0: urgent/barge-in, bit 1: end-of-turn, bit 2: agent-sidecar
8       4     seq          Monotonic u32 sequence number
12      4     sample_rate  48000 for AudioPcm, 0 for Control/Ping/Pong
16      4     payload_len  Payload byte length
20      N     payload      UTF-8 JSON (ControlJson) or raw mono i16le PCM (AudioPcm)
```

Hard payload caps enforced before allocation:
- `ControlJson`: `256 KiB`
- `AudioPcm`: `16 KiB` (must be non-zero even byte length; sample rate in `8_000..=192_000`)
- `Ping` / `Pong`: `1 KiB`

## Control Messages & Events

Client control messages (`ClientControl`, tagged with `"type"` in `snake_case`):
- `host_status` -> `host_status_reply`
- `ensure_models` -> `ensure_models_reply`
- `session_open` -> `session_opened` | `session_rejected`
- `session_close` -> `session_closed`
- `speak_delta` / `speak_prompt` / `cancel_speak` / `set_mix_policy`

Host events (`HostEvent`, tagged with `"type"` in `snake_case`):
- `host_status_reply`, `ensure_models_reply`, `session_opened`, `session_closed`, `session_rejected`
- `transcript_partial`, `transcript_committed`
- `synthesized_caption`, `translation_event`
- `barge_in_detected`, `speak_done`, `session_fault`

## Running the Daemon

```bash
cargo run -p rfa-voice-host -- \
  --socket /path/to/voice-host.sock \
  --data-dir /path/to/aura-data
```
