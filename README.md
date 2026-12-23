# Loom

English | [简体中文](./README.zh-CN.md)

**A local-only unified Rust model gateway and loopback observability console.**

Loom routes OpenAI, Anthropic, and multimodal/tool capabilities through a single loopback daemon (`127.0.0.1:4319`) while keeping upstream provider API keys in private local files (`0600` inside a `0700` data directory). Agents and SDKs only hold a local hub entry key (`hub.key`). Built in pure Rust (`edition = "2024"`, Rust `1.89+`), Loom requires no Python or Node.js at runtime.

---

## Overview & Non-Goals

- **Loopback-only surface**: Inference gateway on `127.0.0.1:4319`; management console on `127.0.0.1:4320`.
- **Strict billing isolation**: Different billing plans are configured separately; Loom never retries generation automatically or falls back across providers.
- **Explicit non-goals**: **No** vendor quota dashboards, account scraping, browser extensions, or agent auto-approval/permission-bypass launchers.
- **Compatibility naming**: Main binary/repo is `loom` (`xdlkc/loom`), keeping `modelhub` as an alias alongside the `hub/` client prefix, port `4319`, and `ModelHub` data directories.

---

## Quick Start

Requires the [Rust toolchain](https://rustup.rs/) and a C compiler (`cc` / Xcode Command Line Tools).

```sh
./setup.sh        # Checks toolchain, builds release binary, configures autostart, and builds macOS Loom.app
loom              # Opens interactive terminal control center
```

Or build manually and manage via CLI:

```sh
cargo build --release --locked
./target/release/loom init
./target/release/loom add             # Add providers or rotate keys via hidden prompt (--custom for custom HTTPS)
./target/release/loom serve           # Run gateway foreground (127.0.0.1:4319)
loom console                          # Open web workspace at http://loom.localhost:4320/
loom app                              # Open macOS native ~/Applications/Loom.app
loom doctor --ping                    # Verify permissions, client sync, and safe 1-token upstream probes
loom models                           # List configured providers and their gateway models offline
loom update                           # Build latest main and restart safely while preserving keys
loom --version                        # Package version, Git revision, and UTC build time
```

The console footer reports the build served by the running process. If it differs from the CLI, check the installed service and refresh the browser tab after updating. Builds from a source archive without Git metadata show an unknown commit. The revision identifies the source checkout’s HEAD, not uncommitted edits.

`loom models [PROVIDER] [--json]` reads the local provider registry without starting the gateway. It shows all configured providers, their enabled and key status, and the same model catalog as `GET /v1/models`, including bundled models. Disabled providers have empty model lists. Filter by route prefix or configuration ID (for example `loom models deepseek`). Use `--json` for a `providers` array with model IDs, context windows and maximum output tokens. Unknown limits appear as `-` in text or `null` in JSON. Key values are never printed.

---

## Supported Providers

| # | Preset ID | Provider | Required Credential | Typical Models / Catalog |
| --- | --- | --- | --- | --- |
| 1 | `zenmux` | ZenMux | Inference API Key | Claude 5.5 series + bundled catalog |
| 2 | `glm` | GLM Coding Plan | Coding Plan API Key | `glm-5.3`, `glm-5.3-flash`, `glm-5.3-flashx`, `glm-5.4` + bundled catalog |
| 3 | `minimax` | MiniMax Subscription | Subscription Key | `MiniMax-M3.1-Flash`, `MiniMax-M4` |
| 4 | `deepseek` | DeepSeek API Wallet | Open Platform API Key | `deepseek-flash`, `deepseek-v4-pro` |
| 5 | `kimi` | Kimi Code Subscription | Kimi Code API Key | `k3.1-pro`, `k3.1-pro-highspeed`, `k3.2-flash` + bundled catalog |
| 6 | `longcat` | LongCat Open Platform | LongCat API Key | `LongCat-2.5` |
| 7 | `openai` | OpenAI Official API | Platform API Key (`sk-...`) | `gpt-5.4-mini`, `gpt-5.4`, `gpt-6.2-sol` + bundled catalog |

There are 25 provider presets. The additional API-key routes include Qwen (Model Studio API / Coding Plan), Volcengine Ark Coding Plan, Moonshot API, Z.ai Coding Plan, SiliconFlow China, Xiaomi MiMo, Gemini API, xAI, OpenRouter, Groq, Mistral, Cerebras, Together, Fireworks, OpenCode Go and Ollama Cloud. See the [endpoint-specific model list](catalog/compatible.json). Use `loom add qwen-coding mimo openrouter` (or the web console) to configure selected routes; `loom models --json` lists only configured routes.

Use `loom add qwen-token` for BaiLian Token Plan (Beijing, requires its own `sk-sp-` key). The preset populates an [offline text/vision catalog](catalog/qwen-token.json) and supports OpenAI Chat Completions and Anthropic Messages for interactive tools; not for scripts, batch jobs, or app backends. The metered `qwen` and `qwen-coding` login/configuration routes remain separate.

New presets use OpenAI-compatible chat, not a subscription/OAuth login adapter or a guarantee of account-level model access. Existing vendor-native endpoints are unchanged. Manage custom HTTPS endpoints with `loom add --custom`. Hermes can use Loom as a custom OpenAI-compatible endpoint; Loom does not modify Hermes configuration.

See [docs/gateway-api.md](docs/gateway-api.md) for bundled multi-machine catalogs (`catalog/*.json`), `providers.json` schema, and `loom proxy` / service installation details.

---

## Gateway & Unified APIs

Loom exposes both **byte-for-byte passthrough** routes and a **provider-agnostic unified protocol**:

- **Passthrough OpenAI & Vendor Endpoints**: `http://127.0.0.1:4319/v1` (route via `<prefix>/<model>` or `x-loom-provider`) and `http://127.0.0.1:4319/p/<prefix>/v1` (native model IDs) — covers chat, responses, FIM (`/beta/completions`), embeddings, images, speech/transcriptions/realtime WS, files, batches, DeepSeek tools, GLM PaaS v4 tools, MiniMax HTTP/`wss` TTS/video/music, and Moonshot tokenizers/caching.
- **Native Anthropic Endpoint**: `http://127.0.0.1:4319` (`POST /v1/messages`, `POST /v1/messages/count_tokens`).
- **Loom Unified Capability Protocol**: `http://127.0.0.1:4319/u/v1` — one consistent schema across OpenAI, DeepSeek, GLM, MiniMax, and Moonshot for `capabilities`, `speech`, `voices`, `transcriptions`, `images`, `embeddings`, `videos`, self-routing async `tasks/{task_id}`, `music`, `search`, `fetch`, `ocr`, and `tokens`.

Full endpoint specifications and vendor support matrices live in [docs/gateway-api.md](docs/gateway-api.md) and [docs/unified-protocol.md](docs/unified-protocol.md).

---

## Observability & Client Sync

- **Local Workspace (`loom console` / `Loom.app`)**: Guided onboarding, provider/model management, outbound proxy settings, latency/TTFT/cache analytics, sanitized request/response inspection, and incremental native transcript replay (SQLite stored locally with `0600` permissions). See [docs/observability.md](docs/observability.md).
- **Client Sync (`loom sync`)**: Synchronizes `pi`, `OpenCode V2`, and `Claude Code` configs (including vendor-accurate thinking controls verified by `tests/pi-thinking.mjs`) with automatic backups while keeping upstream keys out of client files. See [docs/gateway-api.md](docs/gateway-api.md) and [prototypes/session-workspace/README.md](prototypes/session-workspace/README.md).

---

## Documentation

- [docs/gateway-api.md](docs/gateway-api.md) — Passthrough endpoints, vendor non-chat APIs, configuration schema, client sync, and security model
- [docs/unified-protocol.md](docs/unified-protocol.md) — Loom Unified Capability Protocol (`/u/v1/*`) specification and vendor matrix
- [docs/observability.md](docs/observability.md) — Local observability, telemetry metrics rules, and session correlation spec

---

## Verification & Ecosystem

```sh
cargo test --locked
cargo fmt --check
cargo clippy --locked -- -D warnings
```

In the local tool ecosystem, Loom serves as the unified loopback model gateway for applications such as [`verba`](https://github.com/xdlkc/verba), [`gloss`](https://github.com/xdlkc/gloss), and [`llm-texas-holdem`](https://github.com/xdlkc/llm-texas-holdem).
