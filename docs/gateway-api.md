# Loom Gateway API, Configuration & Security Reference

Detailed technical reference for Loom's passthrough gateway endpoints (`/v1/*`, `/p/<prefix>/v1/*`, `/v1/messages`), provider-specific non-chat routing, configuration schemas, bundled catalogs, client sync metadata, and security guarantees.

For the provider-agnostic unified API (`/u/v1/*`), see [docs/unified-protocol.md](unified-protocol.md). For loopback observability and session capture details, see [docs/observability.md](observability.md).

---

## 1. Passthrough Gateway Endpoints

- **Unified OpenAI Base URL**: `http://127.0.0.1:4319/v1`
  - **Model-routed JSON & SSE endpoints** (routed by `<prefix>/<model>`, or `<model>` with `x-loom-provider: <prefix>`):
    - `POST /v1/chat/completions`
    - `POST /v1/responses`, `POST /v1/responses/input_tokens`, `POST /v1/responses/compact`
    - `POST /v1/completions`, `POST /v1/beta/completions`
    - `POST /v1/embeddings`, `POST /v1/images/generations`, `POST /v1/audio/speech`, `POST /v1/moderations`
    - `POST /v1/realtime/sessions`, `POST /v1/realtime/client_secrets`, `POST /v1/realtime/transcription_sessions`
  - **Multipart upload endpoints** (rewrites `model` cleanly while preserving binary files byte-for-byte):
    - `POST /v1/audio/transcriptions`, `POST /v1/audio/translations`, `POST /v1/images/edits`, `POST /v1/images/variations`
  - **Realtime WebSocket**: `GET ws://127.0.0.1:4319/v1/realtime?model=<prefix>/<model>` (accepts `Authorization: Bearer <hub-key>` or `Sec-WebSocket-Protocol: openai-insecure-api-key.<hub-key>`)
  - **Stateful & resource endpoints** (require `x-loom-provider: <prefix>` on `/v1/*`, or use `/p/<prefix>/v1/*`):
    - `/v1/files*`, `/v1/batches*`, `/v1/vector_stores*`, `/v1/fine_tuning/*`, `/v1/uploads*`, `/v1/containers*`, `/v1/responses/{id}*`, `POST /v1/realtime/calls`, `GET /v1/models/{id}`
- **Provider-Scoped Base URL**: `http://127.0.0.1:4319/p/<prefix>/v1` (e.g. `http://127.0.0.1:4319/p/openai/v1`)
  - Exposes all endpoints above (including `GET /models`, `GET/POST/PATCH/DELETE` on stateful resources such as `files`, `batches`, `vector_stores`, `fine_tuning`, `uploads`, `containers`, `responses/{id}`, `caching/{id}`, provider-specific tools/queries, and WebSocket `realtime`) with standard unprefixed model IDs and strict billing isolation.
- **Anthropic Base URL**: `http://127.0.0.1:4319` (`POST /v1/messages`, `POST /v1/messages/count_tokens`)
- **Model Directory**: `GET /v1/models` returns Anthropic-native model list format when Anthropic headers (`anthropic-version` or `x-api-key`) are present and OpenAI format otherwise; `GET /p/<prefix>/v1/models` proxies the upstream provider's `/models` list.
- **Health Check**: `GET /health` (unauthenticated loopback probe returning `{"ok":true,"service":"local-model-hub","runtime":"rust"}`).
- **Gateway Authentication**: Local hub key (`hub.key`) via `Authorization: Bearer <hub-key>`. `/v1/messages` (and `/v1/messages/count_tokens`) also accepts `x-api-key`, and `/v1/realtime` (`/p/<prefix>/v1/realtime`) also accepts `Sec-WebSocket-Protocol: openai-insecure-api-key.<hub-key>`, while `/ws/v1/t2a_v2` (`/p/<prefix>/ws/v1/t2a_v2`) uses `Authorization: Bearer <hub-key>`. Conflicting credentials are rejected with `401`.
- **Model Routing**: Address models by central ID such as `zenmux/anthropic/claude-sonnet-5.5` (`hub/<provider>/<model>` under synced clients), or use `/p/<prefix>/v1` with native upstream model IDs.

---

## 2. Provider-Specific Non-Chat APIs

- **DeepSeek (`https://api.deepseek.com`)**:
  - **FIM Completions**: `POST /v1/completions` and `POST /v1/beta/completions` (or `/p/<prefix>/v1/...`) automatically rewrite to upstream `/beta/completions` on `api.deepseek.com` with configured `maxTokens` clamping.
  - **Responses & Files**: `POST /v1/responses` (stateless upstream; `responses/{id}` lifecycle endpoints are not offered) and `/v1/files*` (via `x-loom-provider: <prefix>` or `/p/<prefix>/v1/files*`, preserving multipart field order such as `purpose` before `file`; `GET /files/{id}/content` is not supported by DeepSeek).
  - **DeepSeek Tools**: `POST /p/<prefix>/v1/tools/{ocr,tts,asr,search,fetch}` (or `/v1/tools/*` with `x-loom-provider: <prefix>`) proxies to upstream `<origin>/v1/tools/{ocr,tts,asr,search,fetch}` regardless of whether `baseURL` includes `/v1`. Balance endpoints such as `/user/balance` are intentionally omitted.
- **GLM (BigModel & Z.AI)**:
  - **Billing separation**: **Coding Plan** (`https://open.bigmodel.cn/api/coding/paas/v4` and `https://api.z.ai/api/coding/paas/v4`) serves coding chat/messages/responses traffic only. **General PaaS v4** (`https://open.bigmodel.cn/api/paas/v4` and `https://api.z.ai/api/paas/v4`) serves non-chat APIs. Separate billing keys require separate provider entries in `providers.json` — Loom never rewrites `coding/paas/v4` to `paas/v4` or cross-routes between them.
  - **General PaaS v4 non-chat endpoints** (`/v1/*` or `/p/<prefix>/v1/*`):
    - **Model-routed JSON & multipart**: `POST /v1/embeddings`, `POST /v1/images/generations`, `POST /v1/images/generations-async`, `POST /v1/videos/generations`, `POST /v1/audio/speech` (binary or SSE), `POST /v1/audio/transcriptions` (multipart), `POST /v1/voice/clone`, `POST /v1/moderations`, `POST /v1/rerank`, `POST /v1/tokenizer`, `POST /v1/layout_parsing`.
    - **Resource & async polling** (`x-loom-provider: <prefix>` or `/p/<prefix>/v1/*`): `GET /v1/async-result/{id}`, `GET /v1/videos/generations/{id}`, `GET /v1/voice/list`, `POST /v1/voice/delete`, `/v1/files*`, `POST /v1/files/parser/create`, `POST /v1/files/parser/sync`, `GET /v1/files/parser/result/{taskId}/{format_type}`, `POST /v1/files/ocr`, `/v1/batches*`, `POST /v1/web_search`, `POST /v1/reader`, and Realtime WebSocket `/v1/realtime` (`/p/<prefix>/v1/realtime`).
- **MiniMax (`https://api.minimax.cn/v1`, `api.minimaxi.com/v1`, `api.minimax.io/v1`)**:
  - **Billing separation & query forwarding**: Token / M Plan subscription keys and Pay-As-You-Go API keys must use separate provider entries (never cross-routed). Query parameters such as `?GroupId=<id>` are preserved on both HTTP and WebSocket routes.
  - **Model-routed JSON**: `POST /v1/t2a_v2`, `POST /v1/t2a_async_v2`, `POST /v1/voice_clone`, `POST /v1/music_generation`, `POST /v1/image_generation`, `POST /v1/video_generation`, `POST /v1/embeddings` (`embo-01`), plus provider-optional routes `POST /v1/voice_design`, `POST /v1/lyrics_generation`, and `POST /v1/video_template_generation` (allowing `model` to be omitted when `x-loom-provider: <prefix>` or `/p/<prefix>/v1/*` is set).
  - **WebSocket TTS**: `GET ws://127.0.0.1:4319/ws/v1/t2a_v2` (with `x-loom-provider: <prefix>`) and `GET ws://127.0.0.1:4319/p/<prefix>/ws/v1/t2a_v2` proxy to upstream `wss://<host>/ws/v1/t2a_v2`, stripping `<prefix>/` from `model` in `task_start` frames.
  - **Resource, file & async query** (`x-loom-provider: <prefix>` or `/p/<prefix>/v1/*`): `POST /v1/get_voice`, `POST /v1/delete_voice`, `GET /v1/query/t2a_async_query_v2`, `GET /v1/query/video_generation`, `GET /v1/query/video_template_generation`, and `/v1/files/{upload,list,retrieve,retrieve_content,delete}`.
- **Kimi / Moonshot**:
  - **Billing & endpoint separation**: **Kimi Code Subscription** (`https://api.kimi.com/coding/v1`, `https://api.kimi.ai/coding/v1`; Anthropic `https://api.kimi.com/coding`) and **Moonshot Open Platform** (`https://api.moonshot.cn/v1`, `https://api.moonshot.ai/v1`) use separate keys and are never rerouted or fallen back across each other.
  - **Moonshot Open Platform non-chat endpoints** (`/v1/*` with explicit provider or `/p/<prefix>/v1/*`): `/v1/files*` (`files`, `files/{id}`, `files/{id}/content`), `/v1/batches*`, `POST /v1/tokenizers/estimate-token-count` (model-routed), Anthropic `POST /v1/messages/count_tokens` (forwarded without injecting `max_tokens`), and legacy `/v1/caching*` (`POST /v1/caching` model-routed; `GET /v1/caching`, `GET`/`PATCH`/`DELETE /v1/caching/{id}`, `GET`/`POST`/`DELETE /v1/caching/refs/tags`, and `/v1/caching/refs/tags/{tag}`). Balance/quota endpoints such as `/users/me/balance` and `/coding/v1/usages` are omitted.

---

## 3. Protocol & Diagnostic Behavior

- **Byte-for-byte streaming passthrough**: SSE chunks, binary audio (`audio/*`), multipart files, WebSocket frames, reasoning fields, tool calls, images, cache hints, and vendor fields are forwarded untouched. `max_tokens` / `max_completion_tokens` (or `max_output_tokens` on `/v1/responses`) is clamped to the model's configured `maxTokens` ceiling when configured (`POST /v1/messages/count_tokens` does not inject `max_tokens`). For direct OpenAI (`api.openai.com`) or models with `maxTokensField: "max_completion_tokens"`, `/v1/chat/completions` forwards `max_completion_tokens` and omits `max_tokens`. Request bodies are capped at `20 MiB` (`30s` read timeout) for JSON and `25 MiB` (`60s` read timeout) for multipart/resource uploads, responses at `64 MiB`, and concurrent in-flight inference requests at `8` semaphore permits (`429 LOCAL_CONCURRENCY_LIMIT`).
- **Native Anthropic routes**: Mapped automatically for ZenMux (`https://zenmux.ai/api/anthropic`), GLM (`https://open.bigmodel.cn/api/anthropic`, `https://api.z.ai/api/anthropic`), MiniMax (`https://api.minimax.cn/anthropic`, `.minimaxi.com`, `.minimax.io`), DeepSeek (`https://api.deepseek.com/anthropic`), Kimi Code (`https://api.kimi.com/coding`), and LongCat (`https://api.longcat.chat/anthropic`, using Bearer authentication per upstream requirement), or via custom `anthropicBaseURL`.
- **Upstream `402` & `429 insufficient_quota` explanations**: Returns HTTP `402` (`UPSTREAM_402`) with whitelisted category hints (`subscription_quota_exhausted`, `insufficient_credit`, `payment_required`), and classifies HTTP `429` errors with `insufficient_quota` as `UPSTREAM_429` (`insufficient_credit`) without reflecting raw upstream prose.
- **Upstream TLS**: Uses the system trust store and bundled Mozilla WebPKI roots; if a corporate CA is required, add it to the system trust store or set `SSL_CERT_FILE` / `SSL_CERT_DIR` in the Loom process environment and restart the service (`loom doctor` reports loaded system roots).
- **Transport `502` diagnostics**: Returns HTTP `502` (`UPSTREAM_UNAVAILABLE`) classified into fixed categories (`timeout`, `request_invalid`, `tls_error`, `dns_error`, `connect_failed`, `transport_failed`) without exposing upstream URLs or credentials.

---

## 4. Bundled Catalogs, Configuration & Proxy Rules

### Bundled Multi-Machine Catalogs

Loom embeds the public JSON files in [catalog/](../catalog), including the curated [compatible catalog](../catalog/compatible.json). The compatible snapshot records the source digest, catalog provider ID and the corresponding provider docs. It includes tool-capable text-output models and exposes only text/image inputs supported by Loom's client catalog. Context/output limits are catalog metadata, not account entitlements. [models.dev attribution and license](../catalog/MODELS-DEV-LICENSE).

- Existing providers matching those official `baseURL` endpoints receive newly bundled models at runtime without modifying `providers.json` or key files.
- Machines without a configured provider will not auto-create one.
- Local entries with the same `id` always take precedence (preserving custom names, limits, and `"enabled": false` overrides).
- Set `"includeBundledModels": false` on a provider to opt out completely.

- A preset matches the exact configured upstream base URL (allowing only trailing slash differences). Separate account plans and endpoints remain independent. A preset cannot change the key of an existing route with the same prefix but a different base URL.
- The snapshot requires no runtime catalog network request. Update it through source review, not through automatic activation of all upstream model entries. Presets marked `chatOnly` expose Chat Completions; they do not advertise native `/u/v1` capabilities. A vendor may offer additional APIs outside the verified scope of Loom's preset.

### BaiLian Token Plan

Run `loom add qwen-token` or use the matching console preset. It accepts a Token Plan `sk-sp-` key for the Beijing endpoint pair. `qwen` (metered) and `qwen-coding` use different credentials and base URLs. Token Plan and Coding Plan keys can both start with `sk-sp-`; the prefix verifies format, not subscription. The [offline catalog](../catalog/qwen-token.json) lists a subset shared by personal and team plans. The Qwen4 Max output cap defaults to the 131,072 token non-thinking limit so requests work in either mode. Actual model access depends on the subscription.

OpenAI Chat Completions and Anthropic Messages use the Token Plan key; no unified media, tool-service or metered fallback is advertised. Keep this configuration to interactive developer tools as required by the [Token Plan usage policy](https://help.aliyun.com/zh/model-studio/token-plan-permissions-and-usage).

### Central Configuration & Service Commands

Default data directory locations (override via `--data-dir <path>` or `MODEL_HUB_DATA_DIR`):

- **macOS**: `~/Library/Application Support/ModelHub/.local`
- **Linux**: `~/.local/share/ModelHub/.local`

Example `providers.json`:

```json
{
  "proxy": "",
  "providers": {
    "local-demo": {
      "prefix": "demo",
      "name": "My provider",
      "baseURL": "https://provider.example/v1",
      "anthropicBaseURL": "https://provider.example/anthropic",
      "billing": "API Wallet",
      "enabled": true,
      "keyFile": "/absolute/path/to/local/key",
      "models": [
        {
          "id": "model-id",
          "name": "Model",
          "contextWindow": 128000,
          "maxTokens": 8192,
          "input": ["text"],
          "reasoning": true
        }
      ]
    }
  }
}
```

Proxy & Key Management:

```sh
loom proxy                        # Show current outbound mode (direct or persistent proxy)
loom proxy http://127.0.0.1:7890  # Set persistent HTTP/HTTPS proxy (takes effect on next request)
loom proxy off                    # Restore direct upstream connections
loom set-key local-demo           # Rotate upstream API key via hidden prompt (backs up old key)
loom check                        # Validate providers.json and confirm every keyFile exists
```

Loom builds upstream HTTP clients with `.no_proxy()` and **ignores** shell `HTTP_PROXY` / `HTTPS_PROXY` environment variables so background services behave consistently. `loom proxy` rejects URLs containing credentials, query strings, fragments, non-root paths, or non-HTTP(S) schemes, and never echoes the full proxy URL.

The installer (`loom install`) registers `local.model-access.hub` under macOS `launchctl` (`~/Library/LaunchAgents/local.model-access.hub.plist`) or Linux `systemctl --user` (`~/.config/systemd/user/local.model-access.hub.service`), backing up existing binaries/configs and rolling back on failed health checks. `loom update` builds inside `<data-dir>/updates/` under an exclusive lockfile (`update.lock`) without modifying your local Git checkout.

---

## 5. Client Sync & Reasoning Compatibility

`loom sync` (and background 2-second config watching during `loom serve`) updates synced client files after writing private backups to `<data-dir>/backups/`:

- **pi** (`~/.pi/agent/models.json`, `~/.pi/agent/settings.json`, `~/.pi/agent/extensions/loom-observability.ts` from [integrations/pi.ts](../integrations/pi.ts))
- **OpenCode V2** (`~/.config/opencode/opencode.json` or comment-free `opencode.jsonc`, plus `~/.config/opencode/plugins/loom-observability/index.ts` from [integrations/opencode2.ts](../integrations/opencode2.ts))
- **Claude Code** (`~/.claude/settings.json`, updated only if already present, preserving themes, permissions, and unrelated OAuth/providers)

Thinking capability mappings injected by `loom sync` based on upstream `baseURL`:

- **DeepSeek (`api.deepseek.com`)**: `compat.thinkingFormat: "deepseek"` and `thinkingLevelMap` (`minimal/low -> low`, `medium/high/xhigh -> high`, `max -> max`) for `pi`; `capabilities.reasoning` plus `none`/`low`/`high`/`max` `variants` (`thinking.type`) for OpenCode V2.
- **LongCat (`api.longcat.chat`)**: Preset configures `piCompat: {"thinkingFormat": "deepseek", "supportsReasoningEffort": false}` so `pi` toggles `thinking.type` without sending unsupported `reasoning_effort`.
- **OpenAI (`api.openai.com`)**: `compat.maxTokensField: "max_completion_tokens"`, `supportsDeveloperRole: true`, `requiresReasoningContentOnAssistantMessages: false`, and `supportsReasoningEffort: true` with `thinkingLevelMap` (`minimal/low -> low`, `medium -> medium`, `high/xhigh/max -> high`) for `pi`.

Verify real `pi-ai` SDK outbound thinking parameters against a mock server (no real keys or upstream calls):

```sh
node tests/pi-thinking.mjs target/debug/loom /path/to/@earendil-works/pi-ai
```

---

## 6. Security Model

- **Permissions**: Private data directories are enforced at `0700`; `hub.key`, `providers.json`, upstream key files, backups, and `observability/traces.sqlite3` are written atomically with `0600` (`PRAGMA journal_mode=DELETE; PRAGMA secure_delete=ON`).
- **Host & Origin isolation**:
  - Gateway (`4319`) enforces loopback `Host` (`127.0.0.1:4319` / `localhost:4319`) and rejects browser `Origin` and `sec-fetch-site: cross-site` requests except `chrome-extension://` and `moz-extension://` origins carrying `hub.key`.
  - Console (`4320`) enforces exact `Host` (`loom.localhost:4320`, `localhost:4320`, `127.0.0.1:4320`), strict same-origin `Origin == http://<Host>`, no CORS headers, strict CSP (`default-src 'self'; script-src 'self'; ...`), and `X-Frame-Options: DENY`.
- **Upstream validation**: Only `https://` URLs without credentials, query parameters, or fragments are accepted; HTTP redirects are disabled (`Policy::none()`). Upstream keys are never written to client configs, telemetry databases, or terminal output.
