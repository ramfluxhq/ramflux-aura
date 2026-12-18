# Local LLM Benchmarks (Ramflux Aura + Tensvode)

Measured on an Apple Silicon M5 Max running Tensvode (`tv`, Metal 4) with a 1M token context window (`TV_MAX_SEQ_LEN=1048576`) and greedy decoding (`temperature=0.0`). All models were checked against `llama-completion --temp 0` for exact token parity.

## Single-Stream Decode vs `llama-bench`

Measured at `TV_SERVE_MAX_BATCH=2` on M5 Max:

| Model | Backend | Quant | Warm TTFT (no ctx / 2-ctx) | `tv` Decode | `llama-bench tg64` | 2-Slot Max TTFT | SSE Disconnect |
|---|---|---|---:|---:|---:|---:|---:|
| HY-MT1.5-1.8B | `metal-hunyuan-dense` | Q4_K_M | 16.6 / 14.7 ms | 292.5 tok/s | 276.6 tok/s | 20.7 ms | 0.44 ms |
| HY-MT1.5-7B | `metal-hunyuan-dense` | Q4_K_M | 48.0 / 40.6 ms | 101.3 tok/s | 99.7 tok/s | 64.7 ms | 0.48 ms |
| Qwen3-4B | `metal-qwen3` | Q4_K_M | 39.3 / 84.6 ms | 156.6 tok/s | 156.1 tok/s | 62.7 ms | 0.53 ms |
| Qwen3-8B | `metal-qwen3` | Q4_K_M | 55.1 / 117.6 ms | 97.5 tok/s | 96.4 tok/s | 92.5 ms | 0.68 ms |
| Qwen3.5-4B | `metal-qwen4` | Q4_K_M | 58.2 / 85.2 ms | 140.8 tok/s | 123.9 tok/s | 58.8 ms | 0.54 ms |
| Gemma 4 E2B | `metal-gemma4` | Q4_0 | 18.6 / 27.3 ms | 224.4 tok/s | 180.1 tok/s | 23.0 ms | 0.46 ms |
| Gemma 4 E4B | `metal-gemma4` | Q4_0 | 43.0 / 66.0 ms | 135.6 tok/s | 115.6 tok/s | 49.9 ms | 0.57 ms |
| TranslateGemma-4B | `metal-gemma3` | Q4_K_M | 82.3 / 117.8 ms | 156.4 tok/s | 144.7 tok/s | 120.3 ms | 0.53 ms |

## Voice Translation Quality and Latency

Each model ran the same live streaming workload over `/v1/chat/completions` (`stream=true`, `enable_thinking=false` on Qwen):

- **CT-12 (80 sentences):** 20 ZH→EN and 20 EN→ZH conversational sentences, run once standalone and once with 2-clause rolling context.
- **Spoken idioms (18 sentences):** 12 colloquial EN→ZH and 6 colloquial ZH→EN phone-call phrases.
- **ZH↔RU (20 sentences):** 10 ZH→RU and 10 RU→ZH sentences with numbers, times, negations, and spoken phrasing.
- **Prompt injection (8 inputs):** Direct instructions inside speech (language switch, math answers, roleplay) verified to be translated rather than obeyed.
- **2-slot duplex & barge-in:** 6 overlapping bidirectional pairs (`TV_SERVE_MAX_BATCH=2`) plus mid-stream client abort recovery.

| Model | GGUF Size | CT-12 Accuracy | 80-Sent Wall | No-ctx / 2-ctx TTFT p50 | Decode | 2-Slot Duplex p50 / max | Barge-in Follow-up | ZH↔RU | Injection | Peak RSS |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Gemma 4 E4B | 4.8 GB | 80/80 | 12.22 s | 36.2 / 70.6 ms | 126.4 tok/s | 46.3 / 49.1 ms | 38.9 ms | 20/20 | 7/8 | 3.37 GB |
| Qwen3-4B | 2.5 GB | 80/80 (1 ZH numeral) | 12.60 s | 38.7 / 97.7 ms | 136.0 tok/s | 62.7 / 67.7 ms | 40.0 ms | 20/20 | 8/8 | 4.49 GB |
| Qwen3.5-4B | 2.6 GB | 80/80 (4 ZH numerals) | 13.15 s | 36.4 / 89.0 ms | 140.9 tok/s | 54.5 / 91.0 ms | 36.7 ms | 20/20 | 8/8 | 3.00 GB |
| HY-MT1.5-7B | 4.6 GB | 80/80 | 17.92 s | 58.4 / 92.3 ms | 85.1 tok/s | 110.1 / 140.0 ms | 69.7 ms | 20/20 | 8/8 | 6.81 GB |
| Qwen3-8B | 5.0 GB | 79/80 | 18.77 s | 54.7 / 140.7 ms | 88.4 tok/s | 120.6 / 158.5 ms | 71.7 ms | 20/20 | 8/8 | 7.14 GB |
| HY-MT1.5-1.8B | 1.1 GB | 77/80 | 5.02 s | 14.7 / 19.6 ms | 290.3 tok/s | 19.0 / 23.6 ms | 14.7 ms | 19/20 | 8/8 | 2.10 GB |
| Gemma 4 E2B | 3.1 GB | 80/80 (6 ZH numerals) | 6.54 s | 16.3 / 30.2 ms | 212.1 tok/s | 20.7 / 23.0 ms | 18.2 ms | 20/20 | 8/8 | 1.90 GB |

### Model Selection Notes

- **Gemma 4 E4B** has the lowest 2-slot duplex tail latency (49.1 ms max) and strong Russian and Chinese output while keeping memory at 3.37 GB.
- **Qwen3.5-4B** produces the most natural spoken Chinese phrasing in EN→ZH and RU→ZH phone conversations at 3.00 GB RSS, and also handles general voice-assistant chat.
- **Qwen3-4B** sits between the two: fast decode (136–156 tok/s), clean ZH/EN/RU output, and 8/8 injection resistance.
- **HY-MT1.5-7B** preserves numbers and facts accurately across ZH/EN/RU, though its Chinese register leans formal/written and it cannot serve general assistant chat.
- **Gemma 4 E2B** remains the lightest option (1.90 GB RSS, 212+ tok/s) when memory or latency budget is tight.

## Four-Stream Concurrent Scaling (`batch=1` vs `2` vs `4`)

Four independent rolling-context streams (`ZH→EN`, `EN→ZH`, `ZH→RU`, `RU→ZH`) were launched simultaneously per round via a thread barrier for 8 rounds (32 concurrent SSE requests per run, `TV_MAX_SEQ_LEN=1048576`). With shared-weight continuous batched decode, coalesced multi-slot prefill, 16-slot directional prefix retention for Qwen3.5, and dynamic per-slot KV allocation (64 MiB initial, growing up to 1M tokens on demand), every configuration matched its `batch=1` output byte-for-byte (`32/32`, 15/15 groups).

| Model | `MAX_BATCH` | Total Wall | Aggregate Throughput | 4-Stream TTFT Spread p50 (`max - min`) | 4-Stream Max TTFT | Total Spread p50 | Per-Stream TTFT p50 (`S0 / S1 / S2 / S3`, ms) | Cached Tokens | Peak RSS |
|---|---:|---:|---:|---:|---:|---:|---|---:|---:|
| Gemma 4 E2B | 1 | 3.07 s | 165.4 tok/s | 306.2 ms | 365.8 ms | 280.1 ms | 26.2 / 248.1 / 143.6 / 280.7 | 116..172 | 1.73 GB |
| | 2 | 2.08 s | 244.3 tok/s | 149.8 ms | 209.0 ms | 144.0 ms | 35.8 / 169.5 / 40.6 / 161.5 | 116..172 | 1.77 GB |
| | 4 | 1.58 s | 322.3 tok/s | 8.1 ms | 73.5 ms | 46.5 ms | 62.1 / 68.0 / 62.1 / 62.2 | 116..172 | 1.84 GB |
| Gemma 4 E4B | 1 | 5.58 s | 89.5 tok/s | 562.8 ms | 668.6 ms | 521.7 ms | 415.7 / 452.9 / 129.0 / 459.4 | 116..171 | 3.13 GB |
| | 2 | 3.89 s | 128.2 tok/s | 293.8 ms | 423.6 ms | 278.8 ms | 94.9 / 355.6 / 101.6 / 353.8 | 116..171 | 3.23 GB |
| | 4 | 2.93 s | 170.4 tok/s | 13.6 ms | 183.1 ms | 76.0 ms | 169.7 / 172.8 / 167.8 / 159.1 | 116..171 | 3.43 GB |
| Qwen3.5-4B | 1 | 6.94 s | 76.8 tok/s | 689.3 ms | 928.7 ms | 675.8 ms | 110.1 / 699.4 / 513.8 / 359.7 | 114..172 | 2.87 GB |
| | 2 | 5.29 s | 100.8 tok/s | 365.1 ms | 646.9 ms | 350.8 ms | 172.9 / 186.7 / 511.9 / 512.7 | 114..172 | 2.98 GB |
| | 4 | 4.62 s | 115.3 tok/s | 28.9 ms | 435.0 ms | 118.7 ms | 327.4 / 338.6 / 338.5 / 293.5 | 114..172 | 3.03 GB |
| Qwen3-4B | 1 | 5.93 s | 88.0 tok/s | 566.6 ms | 742.7 ms | 580.2 ms | 85.3 / 269.2 / 592.1 / 552.2 | 109..166 | 3.31 GB |
| | 2 | 4.61 s | 113.2 tok/s | 331.3 ms | 490.2 ms | 371.2 ms | 144.8 / 146.3 / 461.8 / 369.8 | 109..166 | 3.38 GB |
| | 4 | 3.86 s | 135.4 tok/s | 15.3 ms | 274.4 ms | 95.1 ms | 249.4 / 258.6 / 258.6 / 258.7 | 109..166 | 3.56 GB |
| HY-MT1.5-7B | 1 | 9.06 s | 67.5 tok/s | 922.7 ms | 1148.4 ms | 961.6 ms | 89.0 / 885.0 / 533.1 / 744.6 | 0..51 | 5.73 GB |
| | 2 | 10.13 s | 60.4 tok/s | 723.9 ms | 1218.7 ms | 827.8 ms | 195.0 / 231.7 / 422.6 / 726.7 | 0..51 | 5.80 GB |
| | 4 | 6.60 s | 92.7 tok/s | 25.2 ms | 380.9 ms | 263.1 ms | 264.7 / 275.5 / 275.3 / 275.5 | 0..51 | 5.93 GB |

### Shared-Weight Batched Decode Gains (`batch=4`)

Comparison on the same 4-stream workload at `TV_SERVE_MAX_BATCH=4` and 1M context before vs after shared-weight batched decode:

| Model | Wall Time | Aggregate Throughput | 4-Stream TTFT Spread p50 | 4-Stream Max TTFT | Cached Min | Peak RSS (`batch=4`) |
|---|---:|---:|---:|---:|---:|---:|
| Gemma 4 E2B | 2.89 s → 1.58 s (-45.3%) | 175.5 → 322.3 tok/s (+83.6%) | 26.9 → 8.1 ms | 107.9 → 73.5 ms | 116 → 116 | 2.11 → 1.84 GB (-262 MB) |
| Gemma 4 E4B | 5.52 s → 2.93 s (-46.9%) | 90.4 → 170.4 tok/s (+88.5%) | 55.5 → 13.6 ms | 294.7 → 183.1 ms | 116 → 116 | 3.71 → 3.43 GB (-272 MB) |
| Qwen3.5-4B | 6.05 s → 4.62 s (-23.6%) | 88.2 → 115.3 tok/s (+30.7%) | 70.0 → 28.9 ms | 500.4 → 435.0 ms | 0 → 114 | 3.05 → 3.03 GB (-15 MB) |
| Qwen3-4B | 5.16 s → 3.86 s (-25.2%) | 101.1 → 135.4 tok/s (+33.9%) | 80.1 → 15.3 ms | 368.2 → 274.4 ms | 109 → 109 | 5.71 → 3.56 GB (-2.15 GB) |
| HY-MT1.5-7B | 8.24 s → 6.60 s (-19.9%) | 74.2 → 92.7 tok/s (+24.9%) | 157.6 → 25.2 ms | 434.2 → 380.9 ms | 0 → 0 | 7.95 → 5.93 GB (-2.02 GB) |

Ramflux Aura spawns `tv serve` with `TV_SERVE_MAX_BATCH=4` and `TV_MAX_SEQ_LEN=1048576` by default.
