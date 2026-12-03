# Loom Unified Capability Protocol (`/u/v1/*`)

When you want one provider-agnostic request/response contract across vendors instead of each upstream's native schema, connect to `http://127.0.0.1:4319/u/v1`.

`/u/v1/*` sits strictly alongside (and never modifies) Loom's byte-for-byte passthrough gateway ([docs/gateway-api.md](gateway-api.md)).

---

## 1. Design Principles

- **Authentication & Loopback Guard**: Uses the same loopback `Host` / `Origin` checks and `Authorization: Bearer <hub-key>` authentication as `/v1/*`.
- **Target Resolution**: Specify the provider via `<prefix>/<model>` in `model`, or `"provider": "<prefix>"` / `x-loom-provider: <prefix>` (conflicting prefixes return `400 PROVIDER_MISMATCH`).
- **Strict Billing & Vendor Isolation**: Loom detects the upstream vendor solely from the configured `baseURL` in `providers.json` — never from user-chosen prefix names, and never silently falls back or rewrites between Coding Plan / Token Plan and Pay-As-You-Go routes.
- **No Silent Degradation**: Unsupported capabilities for a valid provider return HTTP `501` (`CAPABILITY_NOT_SUPPORTED`).

---

## 2. Endpoint Specification

| Endpoint | Request | Unified Response / Notes | Supported Vendors |
| --- | --- | --- | --- |
| `GET /u/v1/capabilities` | No body | `{ protocol: "loom-unified/v1", providers: [{ prefix, name, vendor, mode, capabilities }] }`; Coding Plan entries report `mode: "coding_plan"` and `capabilities: []` | All enabled providers |
| `POST /u/v1/speech` | JSON `{ model?, provider?, input, voice?, format?, speed?, output?: "binary" \| "base64" \| "url", extra? }` | `binary` returns raw audio bytes + `x-loom-{provider,model,audio-format}` headers; `base64` returns `{ b64_audio, content_type, format, usage }`; `url` returns `{ url, format, usage }` (`output: "url"` requires MiniMax) | OpenAI, GLM (PaaS v4), MiniMax (`t2a_v2` hex-decoded), DeepSeek (`/v1/tools/tts`) |
| `GET /u/v1/voices` | Query `provider?`, `type?: "all" \| "system" \| "cloned" \| "generated"`, `name?` (or `x-loom-provider` header; preserves vendor query params such as MiniMax `GroupId`) | `{ provider, vendor, voices: [{ id, name, type, description?, created_at?, preview_url? }] }` | MiniMax (`POST /v1/get_voice`), GLM PaaS v4 (`GET /voice/list`) |
| `POST /u/v1/transcriptions` | Multipart `file`, optional `model`/`provider`/`language`/`prompt` | `{ provider, model, text, duration_ms, request_id, usage }` | OpenAI, GLM (PaaS v4), DeepSeek (`/v1/tools/asr` without `model`) |
| `POST /u/v1/images` | JSON `{ model, prompt, n?, size?, response_format?: "url" \| "b64_json", extra? }` | `{ provider, model, images: [{ url, b64_json, revised_prompt? }], usage? }` | OpenAI, GLM (PaaS v4), MiniMax (`image_generation`) |
| `POST /u/v1/embeddings` | JSON `{ model, input, dimensions?, input_type?: "query" \| "document", extra? }` | `{ provider, model, embeddings: [{ index, vector }], usage }` | OpenAI, GLM (PaaS v4), MiniMax (`embo-01` `texts`/`vectors` translation) |
| `POST /u/v1/videos` | JSON `{ model, prompt, image_url?, duration?, resolution?, extra? }` | Async submit returning `{ task_id: "lt1_<prefix>_<kind>_<upstream_id>", provider, model, status, upstream_id }` | GLM (`videos/generations`), MiniMax (`video_generation`) |
| `GET /u/v1/tasks/{task_id}` | Self-routing handle `lt1_<prefix>_<kind>_<upstream_id>` | `{ task_id, provider, upstream_id, status: "queued" \| "running" \| "succeeded" \| "failed", output, usage }` | GLM (`glm-async`), MiniMax (`mm-video`, `mm-tts`) |
| `POST /u/v1/music` | JSON `{ model, prompt?, lyrics?, format?, output?: "binary" \| "base64" \| "url", extra? }` | Same `binary` / `base64` / `url` output modes as `/u/v1/speech` | MiniMax (`music_generation`) |
| `POST /u/v1/search` | JSON `{ provider?, query, count?, extra? }` | `{ provider, results: [{ title, url, snippet, content?, score?, published_at? }] }` | DeepSeek (`/v1/tools/search`), GLM (`web_search`) |
| `POST /u/v1/fetch` | JSON `{ provider?, url, format?: "markdown" \| "text", extra? }` | `{ provider, url, title, content }` | DeepSeek (`/v1/tools/fetch`), GLM (`reader`) |
| `POST /u/v1/ocr` | JSON `{ provider?, model?, url?, b64_file?, filename?, mode?: "text" \| "layout", extra? }` or multipart `file` | `{ provider, model?, text, pages?, words_result?, usage? }`; DeepSeek enforces `purpose` before `file` | DeepSeek (`/v1/tools/ocr`), GLM (`layout_parsing` or multipart `files/ocr` without `model`) |
| `POST /u/v1/tokens` | JSON `{ model, messages, tools?, extra? }` | `{ provider, model, total_tokens, input_tokens?, usage? }` (never persisted into billed SQLite token columns) | OpenAI (`responses/input_tokens`), GLM (`tokenizer`), Moonshot (`tokenizers/estimate-token-count`), DeepSeek & MiniMax (`messages/count_tokens`) |

---

## 3. Escape Hatch, Task Handles & Errors

- **`extra` Escape Hatch**: Any JSON endpoint accepts an optional `"extra": { ... }` object merged into the upstream payload without overwriting `"model"`. On MiniMax, `"voice_setting"` and `"audio_setting"` objects inside `extra` are merged 1-level deep with the translated unified settings.
- **Self-Routing Task Handles (`lt1_<prefix>_<kind>_<upstream_id>`)**: Encodes the originating provider prefix and upstream task type (`glm-async`, `mm-video`, `mm-tts`) with strict character validation (`[a-z0-9._-]`) so `GET /u/v1/tasks/{task_id}` routes directly without requiring `x-loom-provider`.
- **Error Envelope**: Failures return:
  ```json
  {
    "error": {
      "type": "loom_unified_error",
      "code": "...",
      "message": "..."
    }
  }
  ```
  - MiniMax HTTP `200` logical errors (`base_resp.status_code != 0`) are mapped to non-2xx unified status codes (`401` for `1004`/`2049`, `402` for `1008`/`2061`, `400` for `2013`, `502` otherwise) with code `UPSTREAM_MINIMAX_<code>`.
  - Upstream HTTP `402` and `429 insufficient_quota` responses share Loom's whitelisted diagnostic categories without leaking raw upstream prose.
- **Observability & Payload Omission**: Requests are logged under `protocol = "loom-unified"` with `>1024`-character inline media fields (`b64_audio`, `b64_file`, `b64_json`, `audio`, `data`, `image_base64`, `trial_audio`, `demo_audio`, `file_base64`, `file`, `image_url`) omitted as `[OMITTED_BASE64 len=...]`. Character counts and tokenizer estimates never overwrite billed token columns.
