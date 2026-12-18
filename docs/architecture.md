# Architecture Overview

## Design Principles

1. **Session-centric** -- The core object is the `Session`, not individual messages. All state, turns, and transcripts are scoped to a session.
2. **Real-time priority** -- Audio capture and playback happen on dedicated threads with minimal latency. The UI never blocks audio.
3. **Observable** -- Every state change emits an event. The debug page and diagnostics bundle expose full system introspection.
4. **Ports and adapters** -- Providers (voice activity, recognition, dialogue, translation, synthesis) and audio endpoints sit behind the traits of `rfa-ports`; the provider registry builds them from configuration and never substitutes a stand-in. The protocol layer's command/event contract and `Transport` trait remain for the mobile skeleton (`rfa-ffi`), which runs on the in-memory `MockGateway` (feature `test-double`) until it gets a transport of its own.
5. **Platform-native shells** -- Each platform (desktop, iOS, Android) has a thin native shell. Shared logic lives in Rust crates.
6. **Graceful degradation** -- Missing permissions, unavailable storage, or failed hotkey registration degrade features without crashing.

## System Architecture

```
+---------------------------------------------------------------+
|                      Platform Shell                            |
|  +------------------+  +----------------+  +----------------+ |
|  | Desktop (egui)   |  | iOS (SwiftUI)  |  | Android (Comp) | |
|  +--------+---------+  +-------+--------+  +-------+--------+ |
|           |                     |                    |          |
+-----------+---------------------+--------------------+----------+
            |                     |                    |
            v                     v                    v
+---------------------------------------------------------------+
|                     FFI / Bridge Layer                         |
|  Desktop: direct Rust call  |  Mobile: C API (rfa-ffi)      |
+-------------------------------+-------------------------------+
                                |
                                v
+---------------------------------------------------------------+
|                      Rust Core Engine                          |
|  +----------+  +-----------+  +----------+  +-----------+     |
|  | session  |  | protocol  |  | audio    |  | config    |     |
|  +----------+  +-----------+  +----------+  +-----------+     |
|  +----------+  +-----------+  +----------+  +-----------+     |
|  | core     |  | storage   |  | observe  |  | security  |     |
|  +----------+  +-----------+  +----------+  +-----------+     |
|  +----------+  +-----------+  +----------+                    |
|  | i18n     |  | testkit   |  | adapters |                    |
|  +----------+  +-----------+  +----------+                    |
+---------------------------------------------------------------+
                                |
                                v
+---------------------------------------------------------------+
|            Transport (mobile skeleton only)                    |
|  +------------------+                                          |
|  | MockGateway      |  (feature `test-double`; never built      |
|  | (tests, FFI)     |   by the desktop application)             |
|  +------------------+                                          |
+---------------------------------------------------------------+
```

## Crate Map

| Crate | Package Name | Purpose | Key Types |
|-------|-------------|---------|-----------|
| `crates/core` | `rfa-core` | App context, lifecycle, the engine of the mobile skeleton (not used by the desktop assistant) | `AppContext`, `AppState`, `Engine`, `RfaError` |
| `crates/session` | `rfa-session` | Session + interpreting state machines, turns, the call pipeline and the assistant's voice loop | `Session`, `SessionState`, `assistant::start`, `AssistantState`, `Turn` |
| `crates/audio` | `rfa-audio` | Audio I/O, per-app capture, resampling, VAD, routing | `AudioFrame`, `AudioPipeline`, `CoreAudioTapSource`, `MonoResampler16k`, `AppAudioSource` |
| `crates/protocol` | `rfa-protocol` | Command/event contracts, transport trait | `Command`, `Event`, `Transport`, `ContractVersion` |
| `crates/config` | `rfa-config` | Configuration model, TOML persistence | `AppConfig`, `ConfigManager`, `AppConfigManager` |
| `crates/storage` | `rfa-storage` | Local SQLite session persistence | `StorageManager`, `SessionRecord` |
| `crates/observe` | `rfa-observe` | Tracing, metrics, diagnostics export | `DiagnosticsBundle`, `SystemInfo` |
| `crates/security` | `rfa-security` | Credential store, data sanitization | `SecurityError`, `CredentialStore`, `Sanitizer` |
| `crates/ffi` | `rfa-ffi` | FFI boundary for iOS/Android | `ffi_initialize`, `ffi_create_session`, `FfiEvent` |
| `crates/desktop-ui` | `rfa-desktop-ui` | egui view layer, shared UI state | `DesktopUiState`, `SharedAppState`, `SessionViewModel` |
| `crates/i18n` | `rfa-i18n` | Internationalization (EN, ZH-CN) | `Locale`, `t()`, `t_with()` |
| `crates/adapters` | `rfa-adapters` | MT/TTS adapters (translation, speech synthesis) | `Translator`, `Synthesizer`, `OpenAiTranslator`, `SineToneSynthesizer` |
| `crates/testkit` | `rfa-testkit` | Test utilities and mocks | `MockAudioSource`, test factory functions |
| `apps/desktop` | `rfa-desktop` | Desktop binary (egui), the assistant's host and call composition | `RamfluxAuraApp`, `AssistantHost`, `main()` |

## Voice assistant (desktop)

```
Orb click -> UI thread: command string -> SharedAppState
    |
    v
Assistant host thread (apps/desktop/src/assistant): claims the microphone (refused while a call runs),
reads the configuration, prepares the providers from the registry (every problem is an issue with an
action), starts the session loop
    |
    v
Session loop (rfa-session/src/assistant)   idle -> listening -> thinking -> speaking
  microphone (16 kHz) -> Silero VAD -> Qwen3-ASR (partials, final at the end of speech, filler dropped)
  -> dialogue port (streamed text; the local llama-server by default) -> clause splitter
  -> Qwen3-TTS (a preset voice or the owner's) -> reply output + half-duplex echo gate
  speech while it speaks, or a click, cuts the reply; a second click ends the session
    |
    v
Host: events -> SharedAppState (orb state, transcript, issue card), session record -> History
```

Recognition, voice activity and synthesis are the call pipeline's own providers and, for recognition,
its own stage; the dialogue is a port (`DialogueBackend`) with one adapter today (OpenAI-compatible
chat completions, SSE) and a registered placeholder for the future OpenPRX agent that resolves to a
typed "not available yet" problem. `scripts/dev/assistant-harness.sh` runs the loop on recorded speech
without a microphone or speakers and reports latencies.

## Data Flow (mobile skeleton)

The flow below is the engine of `rfa-core`, which the mobile skeleton (`rfa-ffi`) still uses. The
desktop assistant does not go through it.

```
User Action (click / hotkey / tray)
    |
    v
UI Thread: push command string to SharedAppState
    |
    v
Engine Thread: take_commands() -> parse -> Command enum
    |
    v
Engine::process_command()
    |-- Update SessionManager (state machine transition)
    |-- Forward to Transport (MockGateway)
    |-- Broadcast resulting Event via EventBroadcaster
    |
    v
Engine Thread: poll_transport_events()
    |-- Receive events from Transport
    |-- Drive session state machine for transcript/playback events
    |-- Broadcast all events
    |
    v
SharedAppState: update session state, transcript, history
    |
    v
UI Thread: sync_from_shared() -> render
```

## State Machine

The session state machine enforces all valid transitions. Any invalid transition returns an error without mutating state.

```
                         +--------+
                         |  Idle  |
                         +---+----+
                             |
                      [CreateSession]
                             |
                             v
                       +-----------+
                       | Starting  |---> Failed
                       +-----+-----+
                             |
                             v
              +----------> +----------+
              |            | Listening |<--------+--------+--------+
              |            +-----+----+          |        |        |
              |                  |          [playback] [recover] [interrupt]
              |           [voice detected]       |        |        |
              |                  v               |        |        |
              |          +--------------+        |        |        |
              |          | UserSpeaking |        |        |        |
              |          +------+-------+        |        |        |
              |                 |                 |        |        |
              |          [speech ended]           |        |        |
              |                 v                 |        |        |
              |         +---------------+         |        |        |
              |         | UserSpeechEnded|        |        |        |
              |         +-------+-------+         |        |        |
              |                 |                  |        |        |
              |                 v                  |        |        |
              |          +-------------+           |        |        |
              |          | Recognizing |-----------|---> Recovering |
              |          +------+------+           |                |
              |                 |                   |               |
              |                 v                   |               |
              |           +----------+              |               |
              |           | Thinking |--------------|---> Recovering|
              |           +-----+----+              |               |
              |                 |                    |               |
              |                 v                    |               |
              |       +-------------------+          |               |
              |       | AssistantSpeaking |--->  Interrupted --------+
              |       +---------+---------+          |
              |                 |                    |
              |          [playback done]       [user interrupts]
              |                 |                    |
              +----<------------+                    +---> Completed
              |                                      |
              +---> Paused ---> Listening             |
              |                                      |
              +---> Completed <----------------------+
              |
              +---> Failed (reachable from most states)
```

## Threading Model

The application uses three distinct thread categories:

1. **UI Thread** (main thread)
   - Runs the egui/eframe event loop on desktop, or native UI framework on mobile.
   - Renders at ~60 FPS, polling `SharedAppState` for display data.
   - Pushes command strings into `SharedAppState.pending_commands` when buttons are clicked.
   - Never blocks on I/O or engine operations.

2. **Engine Thread** (background, tokio runtime)
   - Runs the `Engine` in a polling loop (~50ms interval).
   - Drains UI commands and processes them through the session state machine.
   - Polls the transport for incoming events.
   - Manages reconnection logic with exponential backoff.

3. **Audio Threads** (cpal callbacks)
   - Input callback: captures microphone data into `AudioFrame` structs.
   - Output callback: plays buffered audio frames to the speaker.
   - These callbacks run on real-time OS threads managed by `cpal` and must never block.

**Communication:**

- UI <-> Engine: `SharedAppState` (an `Arc<parking_lot::Mutex<...>>` wrapper with typed accessors).
- Engine <-> Transport: direct method calls on the `Transport` trait object.
- Events: `EventBroadcaster` (tokio broadcast channel) for engine-internal distribution.

## FFI Boundary

The `rfa-ffi` crate exposes a minimal C-compatible API for mobile platforms:

- **JSON-based** -- all function arguments and return values are JSON strings.
- **Flat surface area** -- no complex types cross the boundary; only `*const c_char` and integers.
- **Event polling model** -- the host calls `rfa_poll_events()` periodically to receive events as a JSON array.
- **Global engine** -- a single `LazyLock<Mutex<Option<EngineHandle>>>` holds the engine instance.

Key FFI functions:

| Function | Purpose |
|----------|---------|
| `rfa_initialize(config_json)` | Initialize engine, returns status JSON |
| `rfa_shutdown()` | Graceful shutdown |
| `rfa_create_session(config_json)` | Create a new voice session |
| `rfa_start_session(session_id)` | Start a session |
| `rfa_stop_session(session_id)` | Stop a session |
| `rfa_interrupt(session_id)` | Interrupt assistant playback |
| `rfa_poll_events()` | Poll for pending events |
| `rfa_get_session_state(session_id)` | Query session state |
| `rfa_list_devices()` | List audio devices |
| `rfa_free_string(ptr)` | Free a string returned by FFI functions |

## Storage

- **SQLite** (`rfa-storage`) -- persists session records (id, state, created_at, duration, turn count, transcript). Located in the platform data directory.
- **TOML** (`rfa-config`) -- persists user configuration (audio, UI, assistant, call, pipeline, providers, privacy, debug settings). Located in the platform config directory.
- **Platform paths** resolved via the `directories` crate:
  - macOS: `~/Library/Application Support/org.ramflux.aura/`
  - Linux: `~/.config/prx/ramflux-aura/` (config), `~/.local/share/prx/ramflux-aura/` (data)
  - Windows: `%APPDATA%\prx\ramflux-aura\`

## Audio Pipeline

```
Input Path:
  Platform Microphone
      |
      v
  cpal Input Callback (real-time thread)
      |
      v
  AudioFrame { sequence_no, sample_rate, channels, format, data }
      |
      v
  VAD (Voice Activity Detection) -> VadDecision { speaking, confidence }
      |
      v
  Session Router (tag with session_id) -> AudioInputFrame
      |
      v
  Transport.send_audio_data()

Output Path:
  Transport (received audio events)
      |
      v
  AudioBuffer (jitter buffer, reordering)
      |
      v
  AudioOutputFrame (tagged with session_id)
      |
      v
  cpal Output Callback (real-time thread)
      |
      v
  Platform Speaker / Headphone
```

Audio configuration defaults:
- Sample rate: 16,000 Hz
- Channels: 1 (mono)
- Format: F32
- Echo control: enabled
- Input/output gain: 1.0

## Interpreting Pipeline

The bilingual interpreter runs two independent, symmetric pipelines (one per
direction) over a consecutive turn model. Each turn is captured, recognized,
translated, synthesized, and played back before the floor is released; the
per-turn latency is absorbed by turn-taking.

```
Capture (per application)
    |
    v
AppAudioSource  (macOS: CoreAudioTapSource over a Core Audio process tap)
    |
    v
MonoResampler16k  (downmix to mono, resample to 16 kHz)
    |
    v
ASR  ->  recognized text
    |
    v
InterpretDriver / InterpretSession  (state machine = single source of truth)
    Listening -> Recognizing -> Translating -> Speaking -> Idle
    |
    |-- Translator (rfa-adapters)   source text  -> target text
    |-- Synthesizer (rfa-adapters)  target text  -> audio (optional cloned voice)
    |
    v
Playback
    - to the ear (remote -> local direction), or
    - into the meeting app via VirtualMicSink (local -> remote)
```

The pipeline stays platform- and engine-agnostic through traits:

- `AppAudioSource` / `VirtualMicSink` (`rfa-audio`) abstract per-app capture and
  virtual-mic injection. macOS backends are provided; other platforms plug in
  behind the same traits.
- `Translator` / `Synthesizer` (`rfa-adapters`) abstract machine translation and
  speech synthesis. Bundled implementations include an OpenAI-compatible
  translator and a tone synthesizer for development.
