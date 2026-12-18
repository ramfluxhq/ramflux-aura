# Development helpers for this machine

These scripts set up and check what a first translated call needs. They are **development helpers
for this machine, not part of the product**: they know where the models and recordings of this
workspace live and install a stand-in voice. The translation engine needs no hand-started server any more: the default is
system translation (macOS 26), and the language-model engine's local server is started and stopped by the application
itself. `llama-server.sh` remains for running a server of your own, which the application adopts and never stops. Nothing
here is bundled or shipped.

Everything is written inside the application's own data directory
(`~/Library/Application Support/org.ramflux.aura/`, or `$RFA_DATA_DIR`), except the
build output under `target/`.

| Script | What it does |
|---|---|
| `adopt-models.sh` | Installs the models of the default call plan (Silero VAD, Qwen3-ASR 0.6B and 1.7B, Qwen3-TTS 1.7B with its codec, Gemma 4 E4B) into the model store through the store's own adopt path: APFS clones of the existing files are checked against the catalogue's size and SHA-256 pins and moved into the store with a receipt. The source files stay where they are. Safe to run again. Needs the app closed. |
| `install-voices.sh` | Installs the owner's two confirmed recordings as the profiles `owner-zh` and `owner-en` (embedding-only), a stand-in preset `dev-standin` (Chinese; `dev-standin-en` for English) made from the system-synthesizer recordings, sets `voice.self_profile_id = owner` and `voice.incoming_preset = dev-standin` when they are empty (after backing up `config.toml`), and prepares the owner's voice for the synthesis model. |
| `llama-server.sh start\|stop\|status` | Optional now: the application starts the server itself when the language model is the engine. Starts a server of your own as the default provider expects it (Gemma 4 E4B as `gemma-4-e4b-it-qat-q4-0` on `http://127.0.0.1:8080/v1`, two slots, 8192 context, all layers on the GPU), with a PID file, a health wait and a `stop` that only stops what the script started. |
| `assistant-harness.sh` | Runs the voice assistant's loop on recorded speech without a microphone or speakers: the real providers and the local dialogue server, the reply's audio written to a file, and a latency table (end of speech to final text, first reply token, first reply audio). |
| `preflight.sh` | Prints, changing nothing, whether everything is in place: bundle and signature, native libraries, driver, consents (as the bundle sees them), default input and output and whether the output is the built-in speaker, models, owner's voice, preset voice, the selected translation engine (language packs for system translation; the local server for the language model) and the state of the local server. |

All of them build `rfa-dev` (release, features `qwentts transcribe apple-translation`) on first use; set
`RFA_DEV_BIN` to use another build. The native runtimes print their own log lines; the scripts
filter those out.

## Where the files come from

`adopt-models.sh` looks, after any `--source DIR` and `$RFA_DEV_SOURCES` (colon separated), in
`bench/asr/models/hf`, `bench/tts/models` and `code/ramflux-aura/models/llm` of this workspace, and
matches files by catalogue name and exact size. `install-voices.sh` reads
`bench/tts/refs/{zh_owner,en_owner,zh_ref,en_ref}.{wav,txt}` (`--refs DIR` changes the folder). The
stand-in recordings are local test material made with the system synthesizer: never commit, bundle
or ship them, and never use them as the owner's voice.

## Order for a first test

1. `scripts/dev/adopt-models.sh`, then `scripts/dev/install-voices.sh`.
2. `scripts/run-app.sh --native --no-open`, then `scripts/dev/preflight.sh`. With system translation (the default) make sure the
   Chinese (Simplified) and English packs are downloaded (System Settings, General, Language & Region, Translation Languages).
3. Start a call from the Call translation window. Nothing to start or stop by hand.
