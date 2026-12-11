//! Loom Unified Capability Protocol (`/u/v1/*`): provider-agnostic capability translation layer.
use crate::{
    config::{self, Result},
    gateway::{
        self, App, build_http_client, build_upstream_url, check_loopback_headers, classify_402,
        classify_429, header, resolve_explicit_provider, resolve_model_route, valid_prefix_str,
    },
    multipart::{MultipartPart, extract_boundary, extract_parts, summarize},
    telemetry::{Flight, usage::Usage},
};
use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};
use std::time::Duration;

const MAX_JSON_BYTES: usize = 25 * 1024 * 1024;
const MAX_MULTIPART_BYTES: usize = 25 * 1024 * 1024;
const MAX_UPSTREAM_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Vendor {
    OpenAi,
    DeepSeek,
    Glm,
    MiniMax,
    Moonshot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProviderKind {
    vendor: Vendor,
    coding_plan: bool,
}

impl Vendor {
    fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::DeepSeek => "deepseek",
            Self::Glm => "glm",
            Self::MiniMax => "minimax",
            Self::Moonshot => "moonshot",
        }
    }
}

fn detect_provider_kind(base_url: &str) -> ProviderKind {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return ProviderKind {
            vendor: Vendor::OpenAi,
            coding_plan: false,
        };
    };
    let host = url.host_str().unwrap_or("");
    let path = url.path();
    match host {
        "api.deepseek.com" => ProviderKind {
            vendor: Vendor::DeepSeek,
            coding_plan: false,
        },
        "open.bigmodel.cn" | "api.z.ai" => ProviderKind {
            vendor: Vendor::Glm,
            coding_plan: path.contains("/api/coding/"),
        },
        "api.minimax.cn" | "api.minimaxi.com" | "api.minimax.io" => ProviderKind {
            vendor: Vendor::MiniMax,
            coding_plan: false,
        },
        "api.moonshot.cn" | "api.moonshot.ai" => ProviderKind {
            vendor: Vendor::Moonshot,
            coding_plan: false,
        },
        "api.kimi.com" | "api.kimi.ai" => ProviderKind {
            vendor: Vendor::Moonshot,
            coding_plan: path.contains("/coding"),
        },
        _ => ProviderKind {
            vendor: Vendor::OpenAi,
            coding_plan: false,
        },
    }
}

fn vendor_capabilities(kind: ProviderKind, has_anthropic: bool) -> Vec<&'static str> {
    if kind.coding_plan {
        return vec![];
    }
    match kind.vendor {
        Vendor::OpenAi => vec!["speech", "transcriptions", "images", "embeddings", "tokens"],
        Vendor::DeepSeek => {
            let mut caps = vec!["speech", "transcriptions", "search", "fetch", "ocr"];
            if has_anthropic {
                caps.push("tokens");
            }
            caps
        }
        Vendor::Glm => vec![
            "speech",
            "voices",
            "transcriptions",
            "images",
            "embeddings",
            "videos",
            "tasks",
            "search",
            "fetch",
            "ocr",
            "tokens",
        ],
        Vendor::MiniMax => {
            let mut caps = vec![
                "speech",
                "voices",
                "images",
                "embeddings",
                "videos",
                "music",
                "tasks",
            ];
            if has_anthropic {
                caps.push("tokens");
            }
            caps
        }
        Vendor::Moonshot => vec!["tokens"],
    }
}

fn unified_error(status: u16, code: &str, message: &str) -> Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
        Json(json!({
            "error": {
                "type": "loom_unified_error",
                "code": code,
                "message": message,
            }
        })),
    )
        .into_response()
}

fn recorded_error(trace: &mut Option<Flight>, status: u16, code: &str, message: &str) -> Response {
    if let Some(t) = trace {
        t.fail(status, code);
    }
    unified_error(status, code, message)
}

fn recorded_code_error(trace: &mut Option<Flight>, status: u16, code: &str) -> Response {
    recorded_error(trace, status, code, code)
}

fn upstream_unified_error(status: u16, body: &Value) -> Response {
    let code = format!("UPSTREAM_{status}");
    if status == 402 {
        let (_, message) = classify_402(body);
        return unified_error(status, &code, message);
    }
    if status == 429
        && let Some((_, message)) = classify_429(body)
    {
        return unified_error(status, &code, message);
    }
    unified_error(status, &code, &code)
}

fn has_unsafe_path(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    raw.contains("..")
        || raw.contains('\\')
        || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
        || lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
}

fn audio_content_type(format: &str) -> &'static str {
    match format.to_ascii_lowercase().as_str() {
        "wav" => "audio/wav",
        "pcm" => "audio/pcm",
        "opus" => "audio/opus",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        _ => "audio/mpeg",
    }
}

fn minimax_error_status(status_code: i64) -> u16 {
    match status_code {
        1004 | 2049 => 401,
        1008 | 2061 => 402,
        2013 => 400,
        _ => 502,
    }
}

fn check_minimax_base_resp(body: &Value) -> std::result::Result<(), (u16, String)> {
    let Some(sc) = body
        .pointer("/base_resp/status_code")
        .and_then(Value::as_i64)
    else {
        return Ok(());
    };
    if sc == 0 {
        return Ok(());
    }
    Err((minimax_error_status(sc), format!("UPSTREAM_MINIMAX_{sc}")))
}

fn parse_extra_object(
    body: &Value,
) -> std::result::Result<Option<Map<String, Value>>, &'static str> {
    let Some(v) = body.get("extra") else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    v.as_object().cloned().map(Some).ok_or("INVALID_JSON")
}

fn merge_extra(target: &mut Value, extra: Option<Map<String, Value>>, protected_keys: &[&str]) {
    let Some(extra_map) = extra else {
        return;
    };
    let Some(obj) = target.as_object_mut() else {
        return;
    };
    for (k, v) in extra_map {
        if protected_keys.contains(&k.as_str()) {
            continue;
        }
        if matches!(k.as_str(), "voice_setting" | "audio_setting")
            && let Some(ext_inner) = v.as_object()
            && let Some(dst_inner) = obj.get_mut(&k).and_then(Value::as_object_mut)
        {
            for (ik, iv) in ext_inner {
                dst_inner.insert(ik.clone(), iv.clone());
            }
            continue;
        }
        obj.insert(k, v);
    }
}

fn hex_decode(input: &str) -> Result<Vec<u8>> {
    let s = input.trim();
    if !s.len().is_multiple_of(2) {
        return Err("INVALID_HEX_PAYLOAD".into());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let (pairs, _) = s.as_bytes().as_chunks::<2>();
    for pair in pairs {
        let hi = hex_nibble(pair[0]).ok_or("INVALID_HEX_PAYLOAD")?;
        let lo = hex_nibble(pair[1]).ok_or("INVALID_HEX_PAYLOAD")?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn b64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = *chunk.get(1).unwrap_or(&0) as usize;
        let b2 = *chunk.get(2).unwrap_or(&0) as usize;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(triple >> 18) & 0x3F] as char);
        out.push(TABLE[(triple >> 12) & 0x3F] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(triple >> 6) & 0x3F] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[triple & 0x3F] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_decode(input: &str) -> Result<Vec<u8>> {
    let trimmed = input.trim();
    let payload = trimmed
        .strip_prefix("data:")
        .and_then(|s| s.split_once(";base64,").map(|(_, d)| d))
        .unwrap_or(trimmed);
    let filtered: Vec<u8> = payload
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if filtered.is_empty() || !filtered.len().is_multiple_of(4) {
        return Err("INVALID_BASE64_PAYLOAD".into());
    }
    let mut out = Vec::with_capacity(filtered.len() / 4 * 3);
    let (chunks, _) = filtered.as_chunks::<4>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunks.len();
        let a = b64_val(chunk[0]).ok_or("INVALID_BASE64_PAYLOAD")?;
        let b = b64_val(chunk[1]).ok_or("INVALID_BASE64_PAYLOAD")?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if (pad2 && !pad3) || ((pad2 || pad3) && !is_last) {
            return Err("INVALID_BASE64_PAYLOAD".into());
        }
        let c = if pad2 {
            0
        } else {
            b64_val(chunk[2]).ok_or("INVALID_BASE64_PAYLOAD")?
        };
        let d = if pad3 {
            0
        } else {
            b64_val(chunk[3]).ok_or("INVALID_BASE64_PAYLOAD")?
        };
        let triple = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | (d as u32);
        out.push(((triple >> 16) & 0xFF) as u8);
        if !pad2 {
            out.push(((triple >> 8) & 0xFF) as u8);
        }
        if !pad3 {
            out.push((triple & 0xFF) as u8);
        }
    }
    Ok(out)
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn sanitize_disposition_token(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '"' | '\r' | '\n' | '\\'))
        .collect()
}

fn build_multipart(parts: &[MultipartPart]) -> (String, Vec<u8>) {
    let boundary = format!("----LoomUnified{:032x}", rand::random::<u128>());
    let mut body = Vec::new();
    for p in parts {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        let name = sanitize_disposition_token(&p.name);
        if let Some(fname) = &p.filename {
            let clean_fname = sanitize_disposition_token(fname);
            body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{clean_fname}\"\r\n"
                )
                .as_bytes(),
            );
            let ct = p
                .content_type
                .as_deref()
                .map(|v| v.replace(['\r', '\n'], ""))
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "application/octet-stream".into());
            body.extend_from_slice(format!("Content-Type: {ct}\r\n\r\n").as_bytes());
        } else {
            body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            );
        }
        body.extend_from_slice(&p.data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[derive(Clone, Debug)]
struct ResolvedTarget {
    prefix: String,
    provider_id: String,
    provider: Value,
    kind: ProviderKind,
    upstream_model: Option<String>,
    display_model: Option<String>,
}

fn resolve_target(
    registry: &Value,
    header_prefix: Option<&str>,
    body_provider: Option<&str>,
    raw_model: Option<&str>,
    require_model: bool,
) -> std::result::Result<ResolvedTarget, &'static str> {
    if let Some(hp) = header_prefix
        && !valid_prefix_str(hp)
    {
        return Err("UNKNOWN_PROVIDER");
    }
    if let Some(bp) = body_provider
        && !valid_prefix_str(bp)
    {
        return Err("UNKNOWN_PROVIDER");
    }
    if let (Some(hp), Some(bp)) = (header_prefix, body_provider)
        && hp != bp
    {
        return Err("PROVIDER_MISMATCH");
    }
    let explicit_prefix = header_prefix.or(body_provider);
    let model_trimmed = raw_model.map(str::trim).filter(|s| !s.is_empty());

    if let Some(rm) = model_trimmed {
        if let Some(ep) = explicit_prefix
            && let Some((mp, _)) = rm.split_once('/')
            && mp != ep
        {
            return Err("PROVIDER_MISMATCH");
        }
        let (pid, prov, up_m, disp) = resolve_model_route(registry, explicit_prefix, rm)?;
        let prefix = config::provider_prefix(&pid, &prov).to_string();
        let base = prov["baseURL"].as_str().unwrap_or("");
        if crate::bundled::chat_only(base) {
            return Err("CAPABILITY_NOT_SUPPORTED");
        }
        let kind = detect_provider_kind(base);
        Ok(ResolvedTarget {
            prefix,
            provider_id: pid,
            provider: prov,
            kind,
            upstream_model: Some(up_m),
            display_model: Some(disp),
        })
    } else if require_model {
        Err("UNKNOWN_MODEL")
    } else {
        let Some(ep) = explicit_prefix else {
            return Err("PROVIDER_REQUIRED");
        };
        let (pid, prov) = resolve_explicit_provider(registry, ep)?;
        let base = prov["baseURL"].as_str().unwrap_or("");
        if crate::bundled::chat_only(base) {
            return Err("CAPABILITY_NOT_SUPPORTED");
        }
        let kind = detect_provider_kind(base);
        Ok(ResolvedTarget {
            prefix: ep.to_string(),
            provider_id: pid,
            provider: prov,
            kind,
            upstream_model: None,
            display_model: None,
        })
    }
}

fn target_error_status(code: &str) -> u16 {
    if code == "CAPABILITY_NOT_SUPPORTED" {
        501
    } else {
        400
    }
}

fn text_field<'a>(body: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| body.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn non_empty_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn multipart_field_str(parts: &[MultipartPart], name: &str) -> Option<String> {
    parts
        .iter()
        .find(|p| p.filename.is_none() && p.name == name)
        .and_then(|p| std::str::from_utf8(&p.data).ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn parse_query_pairs(
    query: Option<&str>,
) -> std::result::Result<Vec<(String, String)>, &'static str> {
    let Some(q) = query.filter(|s| !s.is_empty()) else {
        return Ok(Vec::new());
    };
    if q.contains('#') || q.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("INVALID_QUERY");
    }
    let parsed =
        reqwest::Url::parse(&format!("http://localhost/?{q}")).map_err(|_| "INVALID_QUERY")?;
    Ok(parsed.query_pairs().into_owned().collect())
}

fn encode_query_pairs(pairs: &[(String, String)]) -> Option<String> {
    if pairs.is_empty() {
        return None;
    }
    let mut url = reqwest::Url::parse("http://localhost/").ok()?;
    {
        let mut qp = url.query_pairs_mut();
        for (k, v) in pairs {
            qp.append_pair(k, v);
        }
    }
    url.query().map(String::from)
}

#[cfg(test)]
fn apply_test_override(app: &App, upstream_url: String) -> String {
    let Some(ovr) = &app.upstream_override else {
        return upstream_url;
    };
    let Ok(mut ovr_url) = reqwest::Url::parse(ovr) else {
        return upstream_url;
    };
    let Ok(up) = reqwest::Url::parse(&upstream_url) else {
        return upstream_url;
    };
    ovr_url.set_path(up.path());
    ovr_url.set_query(up.query());
    ovr_url.into()
}

#[cfg(not(test))]
fn apply_test_override(_app: &App, upstream_url: String) -> String {
    upstream_url
}

struct UpstreamOutcome {
    content_type: String,
    bytes: Vec<u8>,
}

enum UpstreamBody {
    Json(Value),
    Raw {
        bytes: Vec<u8>,
        content_type: String,
    },
    Empty,
}

type RespErr = Box<Response>;

struct UpstreamReq<'a> {
    app: &'a App,
    registry: &'a Value,
    target: &'a ResolvedTarget,
    method: reqwest::Method,
    url: String,
    body: UpstreamBody,
    use_x_api_key: bool,
}

async fn send_upstream(
    req_spec: UpstreamReq<'_>,
    trace: &mut Option<Flight>,
) -> std::result::Result<UpstreamOutcome, RespErr> {
    let UpstreamReq {
        app,
        registry,
        target,
        method,
        url: upstream_url,
        body,
        use_x_api_key,
    } = req_spec;
    let final_url = apply_test_override(app, upstream_url);
    let Some(key_file) = target.provider["keyFile"].as_str() else {
        return Err(Box::new(recorded_code_error(
            trace,
            503,
            "PROVIDER_KEY_UNAVAILABLE",
        )));
    };
    let upstream_key = match tokio::fs::read_to_string(key_file).await {
        Ok(v) => v,
        Err(_) => {
            return Err(Box::new(recorded_code_error(
                trace,
                503,
                "PROVIDER_KEY_UNAVAILABLE",
            )));
        }
    };
    let proxy_configured = registry["proxy"].as_str().is_some_and(|v| !v.is_empty());
    let (client, _) = match build_http_client(registry) {
        Ok(v) => v,
        Err((code, None)) => return Err(Box::new(recorded_code_error(trace, 503, code))),
        Err((_, Some(e))) => {
            let (cat, hint) = crate::network::failure(&e);
            if let Some(t) = trace {
                t.error_response(
                    json!({"transport_error":{"category":cat,"proxy_configured":proxy_configured}}),
                );
                t.fail(503, "UPSTREAM_UNAVAILABLE");
            }
            return Err(Box::new(unified_error(
                503,
                "UPSTREAM_UNAVAILABLE",
                &format!("UPSTREAM_UNAVAILABLE [{cat}]: {hint}"),
            )));
        }
    };

    let mut req = client.request(method, final_url);
    req = if use_x_api_key {
        req.header("x-api-key", upstream_key.trim())
            .header("anthropic-version", "2023-06-01")
    } else {
        req.header("authorization", format!("Bearer {}", upstream_key.trim()))
    };
    match body {
        UpstreamBody::Json(v) => req = req.json(&v),
        UpstreamBody::Raw {
            bytes,
            content_type,
        } => {
            req = req.header("content-type", content_type).body(bytes);
        }
        UpstreamBody::Empty => {}
    }

    if let Some(t) = trace {
        t.stage("dispatch");
    }
    let mut response = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            let (cat, hint) = crate::network::failure(&e);
            if let Some(t) = trace {
                t.error_response(
                    json!({"transport_error":{"category":cat,"proxy_configured":proxy_configured}}),
                );
                t.fail(502, "UPSTREAM_UNAVAILABLE");
            }
            return Err(Box::new(unified_error(
                502,
                "UPSTREAM_UNAVAILABLE",
                &format!("UPSTREAM_UNAVAILABLE [{cat}]: {hint}"),
            )));
        }
    };
    let status = response.status().as_u16();
    if let Some(t) = trace {
        t.headers(status);
    }
    if !response.status().is_success() {
        let mut bytes = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(Some(chunk)) = response.chunk().await {
                let count = (16384 - bytes.len()).min(chunk.len());
                bytes.extend_from_slice(&chunk[..count]);
                if bytes.len() >= 16384 {
                    break;
                }
            }
        })
        .await;
        let upstream = serde_json::from_slice::<Value>(&bytes)
            .unwrap_or_else(|_| json!({"non_json":true,"captured_bytes":bytes.len()}));
        if let Some(t) = trace {
            t.error_response(json!({
                "upstream_error": upstream,
                "client_error": format!("UPSTREAM_{status}"),
                "error_body_incomplete": read.is_err() || bytes.len() >= 16384
            }));
            t.fail(status, &format!("UPSTREAM_{status}"));
        }
        return Err(Box::new(upstream_unified_error(status, &upstream)));
    }

    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    let mut out = Vec::new();
    while let Some(chunk) = match response.chunk().await {
        Ok(c) => c,
        Err(e) => {
            let (cat, hint) = crate::network::failure(&e);
            if let Some(t) = trace {
                t.error_response(
                    json!({"transport_error":{"category":cat,"proxy_configured":proxy_configured}}),
                );
                t.fail(502, "UPSTREAM_UNAVAILABLE");
            }
            return Err(Box::new(unified_error(
                502,
                "UPSTREAM_UNAVAILABLE",
                &format!("UPSTREAM_UNAVAILABLE [{cat}]: {hint}"),
            )));
        }
    } {
        if out.len() + chunk.len() > MAX_UPSTREAM_BYTES {
            return Err(Box::new(recorded_code_error(
                trace,
                502,
                "RESPONSE_SIZE_LIMIT",
            )));
        }
        out.extend_from_slice(&chunk);
    }

    Ok(UpstreamOutcome {
        content_type,
        bytes: out,
    })
}

fn parse_upstream_json(
    outcome: &UpstreamOutcome,
    trace: &mut Option<Flight>,
) -> std::result::Result<Value, RespErr> {
    let Ok(v) = serde_json::from_slice::<Value>(&outcome.bytes) else {
        return Err(Box::new(recorded_code_error(
            trace,
            502,
            "UPSTREAM_INVALID_JSON",
        )));
    };
    if let Err((status, code)) = check_minimax_base_resp(&v) {
        if let Some(t) = trace {
            t.error_response(json!({
                "upstream_error": {
                    "base_resp": v.get("base_resp").cloned().unwrap_or(Value::Null)
                },
                "client_error": code,
            }));
            t.fail(status, &code);
        }
        return Err(Box::new(unified_error(
            status,
            &code,
            "Upstream provider returned an API status error.",
        )));
    }
    Ok(v)
}

fn finish_json_response(
    trace: &mut Option<Flight>,
    usage: Usage,
    response_id: Option<String>,
    body: Value,
) -> Response {
    if let Some(t) = trace {
        t.set_usage_and_response(response_id, usage, body.clone());
        t.finish(None);
    }
    Json(body).into_response()
}

struct BinaryReply<'a> {
    meta: Value,
    content_type: &'a str,
    provider_prefix: &'a str,
    model: Option<&'a str>,
    format: &'a str,
    bytes: Vec<u8>,
}

fn finish_binary_response(trace: &mut Option<Flight>, reply: BinaryReply<'_>) -> Response {
    if let Some(t) = trace {
        t.set_usage_and_response(None, Usage::default(), reply.meta);
        t.finish(None);
    }
    let mut builder = Response::builder()
        .status(200)
        .header("content-type", reply.content_type)
        .header("x-loom-provider", reply.provider_prefix)
        .header("x-loom-audio-format", reply.format);
    if let Some(m) = reply.model {
        builder = builder.header("x-loom-model", m);
    }
    builder
        .body(Body::from(reply.bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn read_json_body(
    req: Request,
    h: &HeaderMap,
    trace: &mut Option<Flight>,
) -> std::result::Result<Value, RespErr> {
    if !header(h, "content-type").is_some_and(|s| s.starts_with("application/json")) {
        return Err(Box::new(recorded_code_error(trace, 415, "JSON_REQUIRED")));
    }
    let raw = match tokio::time::timeout(
        Duration::from_secs(30),
        to_bytes(req.into_body(), MAX_JSON_BYTES),
    )
    .await
    {
        Ok(Ok(v)) => v,
        _ => {
            return Err(Box::new(recorded_code_error(
                trace,
                413,
                "REQUEST_TOO_LARGE_OR_TIMEOUT",
            )));
        }
    };
    serde_json::from_slice::<Value>(&raw)
        .map_err(|_| Box::new(recorded_code_error(trace, 400, "INVALID_JSON")))
}

fn resolve_from_json(
    registry: &Value,
    header_prefix: Option<&str>,
    body: &Value,
    require_model: bool,
    trace: &mut Option<Flight>,
) -> std::result::Result<ResolvedTarget, RespErr> {
    resolve_target(
        registry,
        header_prefix,
        non_empty_str(body, "provider"),
        non_empty_str(body, "model"),
        require_model,
    )
    .map_err(|code| Box::new(recorded_code_error(trace, target_error_status(code), code)))
}

fn prepare_trace(
    trace: &mut Option<Flight>,
    target: &ResolvedTarget,
    req_meta: Value,
    fwd_meta: Value,
) {
    if let Some(t) = trace {
        t.set_model_and_meta(target.display_model.as_deref(), req_meta, false);
        t.stage("routed");
        t.forwarded(&target.provider_id, &fwd_meta);
    }
}

fn upstream_url_recorded(
    base_url: &str,
    subpath: &str,
    query: Option<&str>,
    trace: &mut Option<Flight>,
) -> std::result::Result<String, RespErr> {
    build_upstream_url(base_url, subpath, query).map_err(|e| {
        let code = if e.to_string() == "INVALID_QUERY" {
            "INVALID_QUERY"
        } else {
            "INVALID_PATH"
        };
        Box::new(recorded_code_error(trace, 400, code))
    })
}

struct Ctx<'a> {
    app: &'a App,
    registry: &'a Value,
    h: &'a HeaderMap,
    header_prefix: Option<&'a str>,
    query: Option<&'a str>,
}

async fn post_json_upstream(
    ctx: &Ctx<'_>,
    target: &ResolvedTarget,
    base_url: &str,
    subpath: &str,
    req_meta: Value,
    up_body: Value,
    trace: &mut Option<Flight>,
) -> std::result::Result<Value, RespErr> {
    prepare_trace(trace, target, req_meta, up_body.clone());
    let url = upstream_url_recorded(base_url, subpath, ctx.query, trace)?;
    let outcome = send_upstream(
        UpstreamReq {
            app: ctx.app,
            registry: ctx.registry,
            target,
            method: reqwest::Method::POST,
            url,
            body: UpstreamBody::Json(up_body),
            use_x_api_key: false,
        },
        trace,
    )
    .await?;
    parse_upstream_json(&outcome, trace)
}

fn emit_minimax_audio(
    target: &ResolvedTarget,
    output_mode: &str,
    fmt: &str,
    v: &Value,
    usage_json: Value,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let raw_audio = v
        .pointer("/data/audio")
        .and_then(Value::as_str)
        .unwrap_or("");
    if output_mode == "url" {
        return Ok(finish_json_response(
            trace,
            Usage::default(),
            None,
            json!({
                "provider": target.prefix,
                "model": target.display_model,
                "format": fmt,
                "url": raw_audio,
                "usage": usage_json,
            }),
        ));
    }
    let Some(decoded) = hex_decode(raw_audio).ok().filter(|b| !b.is_empty()) else {
        return Err(Box::new(recorded_code_error(
            trace,
            502,
            "UPSTREAM_INVALID_MEDIA",
        )));
    };
    let ct = audio_content_type(fmt);
    if output_mode == "base64" {
        Ok(finish_json_response(
            trace,
            Usage::default(),
            None,
            json!({
                "provider": target.prefix,
                "model": target.display_model,
                "format": fmt,
                "content_type": ct,
                "b64_audio": b64_encode(&decoded),
                "usage": usage_json,
            }),
        ))
    } else {
        let meta = json!({
            "content_type": ct,
            "bytes": decoded.len(),
            "format": fmt,
            "usage": usage_json,
        });
        Ok(finish_binary_response(
            trace,
            BinaryReply {
                meta,
                content_type: ct,
                provider_prefix: &target.prefix,
                model: target.display_model.as_deref(),
                format: fmt,
                bytes: decoded,
            },
        ))
    }
}

fn emit_binary_or_b64(
    target: &ResolvedTarget,
    output_mode: &str,
    fmt: &str,
    outcome: UpstreamOutcome,
    trace: &mut Option<Flight>,
) -> Response {
    let ct = if outcome.content_type.starts_with("application/json") {
        audio_content_type(fmt).to_string()
    } else {
        outcome.content_type
    };
    if output_mode == "base64" {
        finish_json_response(
            trace,
            Usage::default(),
            None,
            json!({
                "provider": target.prefix,
                "model": target.display_model,
                "format": fmt,
                "content_type": ct,
                "b64_audio": b64_encode(&outcome.bytes),
                "usage": Value::Null,
            }),
        )
    } else {
        let meta = json!({
            "content_type": ct,
            "bytes": outcome.bytes.len(),
            "format": fmt,
        });
        finish_binary_response(
            trace,
            BinaryReply {
                meta,
                content_type: &ct,
                provider_prefix: &target.prefix,
                model: target.display_model.as_deref(),
                format: fmt,
                bytes: outcome.bytes,
            },
        )
    }
}

fn parse_task_id(task_id: &str) -> std::result::Result<(&str, &str, &str), &'static str> {
    let rest = task_id.strip_prefix("lt1_").ok_or("INVALID_TASK_ID")?;
    let mut parts = rest.splitn(3, '_');
    let prefix = parts.next().ok_or("INVALID_TASK_ID")?;
    let kind = parts.next().ok_or("INVALID_TASK_ID")?;
    let upstream_id = parts.next().ok_or("INVALID_TASK_ID")?;
    if !valid_prefix_str(prefix) {
        return Err("INVALID_TASK_ID");
    }
    if !matches!(kind, "glm-async" | "mm-video" | "mm-tts") {
        return Err("INVALID_TASK_ID");
    }
    if upstream_id.is_empty()
        || upstream_id.len() > 256
        || !upstream_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err("INVALID_TASK_ID");
    }
    Ok((prefix, kind, upstream_id))
}

fn make_task_id(prefix: &str, kind: &str, upstream_id: &str) -> String {
    format!("lt1_{prefix}_{kind}_{upstream_id}")
}

pub async fn handle(State(app): State<App>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let req_query = req.uri().query().map(String::from);
    let method = req.method().as_str().to_string();
    let h = req.headers().clone();

    if !check_loopback_headers(&h, app.port) {
        return unified_error(403, "LOCAL_CLIENTS_ONLY", "LOCAL_CLIENTS_ONLY");
    }
    if has_unsafe_path(&path) {
        return unified_error(400, "INVALID_PATH", "INVALID_PATH");
    }
    let Some(subpath) = path.strip_prefix("/u/v1/") else {
        return unified_error(404, "ENDPOINT_NOT_SUPPORTED", "ENDPOINT_NOT_SUPPORTED");
    };
    if subpath.is_empty() || subpath.ends_with('/') {
        return unified_error(404, "ENDPOINT_NOT_SUPPORTED", "ENDPOINT_NOT_SUPPORTED");
    }

    let is_capabilities = method == "GET" && subpath == "capabilities";
    let mut trace = if is_capabilities {
        None
    } else {
        app.telemetry
            .clone()
            .map(|store| Flight::start(store, &app.dir, &h, "loom-unified"))
    };

    let key = match tokio::fs::read_to_string(app.dir.join("hub.key")).await {
        Ok(v) => v,
        Err(_) => return recorded_code_error(&mut trace, 503, "LOCAL_KEY_UNAVAILABLE"),
    };
    if !gateway::auth(&h, key.trim(), false) {
        return recorded_code_error(&mut trace, 401, "LOCAL_KEY_REQUIRED");
    }
    if let Some(t) = &mut trace {
        t.stage("authenticated");
    }

    let registry = match config::read(&app.dir.join("providers.json")) {
        Ok(v) => v,
        Err(_) => return recorded_code_error(&mut trace, 503, "REGISTRY_INVALID"),
    };

    if is_capabilities {
        return handle_capabilities(&registry);
    }

    let header_prefix = header(&h, "x-loom-provider")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let _permit = if method == "POST" {
        match app.permits.clone().try_acquire_owned() {
            Ok(p) => Some(p),
            Err(_) => return recorded_code_error(&mut trace, 429, "LOCAL_CONCURRENCY_LIMIT"),
        }
    } else {
        None
    };

    let ctx = Ctx {
        app: &app,
        registry: &registry,
        h: &h,
        header_prefix: header_prefix.as_deref(),
        query: req_query.as_deref(),
    };

    let res = match (method.as_str(), subpath) {
        ("POST", "speech") => handle_speech(&ctx, req, &mut trace).await,
        ("GET", "voices") => handle_voices(&ctx, &mut trace).await,
        ("POST", "transcriptions") => handle_transcriptions(&ctx, req, &mut trace).await,
        ("POST", "images") => handle_images(&ctx, req, &mut trace).await,
        ("POST", "embeddings") => handle_embeddings(&ctx, req, &mut trace).await,
        ("POST", "videos") => handle_videos(&ctx, req, &mut trace).await,
        ("GET", s) if s.starts_with("tasks/") => {
            handle_tasks(&ctx, &s["tasks/".len()..], &mut trace).await
        }
        ("POST", "music") => handle_music(&ctx, req, &mut trace).await,
        ("POST", "search") => handle_search(&ctx, req, &mut trace).await,
        ("POST", "fetch") => handle_fetch(&ctx, req, &mut trace).await,
        ("POST", "ocr") => handle_ocr(&ctx, req, &mut trace).await,
        ("POST", "tokens") => handle_tokens(&ctx, req, &mut trace).await,
        _ => Err(Box::new(recorded_code_error(
            &mut trace,
            404,
            "ENDPOINT_NOT_SUPPORTED",
        ))),
    };
    res.unwrap_or_else(|e| *e)
}

fn handle_capabilities(registry: &Value) -> Response {
    let Some(providers) = registry["providers"].as_object() else {
        return unified_error(503, "REGISTRY_INVALID", "REGISTRY_INVALID");
    };
    let mut entries = Vec::new();
    for (pid, p) in providers {
        if p["enabled"] != true {
            continue;
        }
        let base = p["baseURL"].as_str().unwrap_or("");
        let prefix = config::provider_prefix(pid, p);
        let kind = detect_provider_kind(base);
        let has_anthropic = config::anthropic(p).ok().flatten().is_some();
        let mode = if kind.coding_plan {
            "coding_plan"
        } else {
            "standard"
        };
        entries.push(json!({
            "prefix": prefix,
            "name": p["name"],
            "vendor": if crate::bundled::chat_only(base) { "openai-compatible" } else { kind.vendor.as_str() },
            "mode": mode,
            "capabilities": if crate::bundled::chat_only(base) { vec![] } else { vendor_capabilities(kind, has_anthropic) },
        }));
    }
    Json(json!({
        "protocol": "loom-unified/v1",
        "providers": entries,
    }))
    .into_response()
}

async fn handle_speech(
    ctx: &Ctx<'_>,
    req: Request,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let body = read_json_body(req, ctx.h, trace).await?;
    let Some(input) = text_field(&body, &["input", "text"]).map(String::from) else {
        return Err(Box::new(recorded_code_error(trace, 400, "INPUT_REQUIRED")));
    };
    let output_mode = body["output"]
        .as_str()
        .unwrap_or("binary")
        .to_ascii_lowercase();
    if !matches!(output_mode.as_str(), "binary" | "base64" | "url") {
        return Err(Box::new(recorded_code_error(
            trace,
            400,
            "UNSUPPORTED_OUTPUT_MODE",
        )));
    }
    let extra =
        parse_extra_object(&body).map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;
    let target = resolve_from_json(ctx.registry, ctx.header_prefix, &body, false, trace)?;
    let require_model = matches!(
        target.kind.vendor,
        Vendor::OpenAi | Vendor::Glm | Vendor::MiniMax
    );
    if require_model && target.upstream_model.is_none() {
        return Err(Box::new(recorded_code_error(trace, 400, "UNKNOWN_MODEL")));
    }
    let base_url = target.provider["baseURL"].as_str().unwrap_or("");
    let voice = non_empty_str(&body, "voice");
    let format = non_empty_str(&body, "format");
    let speed = body.get("speed").and_then(Value::as_f64);

    match target.kind.vendor {
        Vendor::Moonshot => Err(Box::new(recorded_code_error(
            trace,
            501,
            "CAPABILITY_NOT_SUPPORTED",
        ))),
        Vendor::DeepSeek => {
            if output_mode == "url" {
                return Err(Box::new(recorded_code_error(
                    trace,
                    400,
                    "UNSUPPORTED_OUTPUT_MODE",
                )));
            }
            let fmt = format.unwrap_or("wav").to_string();
            let mut up_body = json!({
                "text": input,
                "voice_id": voice.unwrap_or("stella"),
                "format": fmt,
            });
            merge_extra(&mut up_body, extra, &[]);
            prepare_trace(trace, &target, body.clone(), up_body.clone());
            let url = upstream_url_recorded(base_url, "tools/tts", ctx.query, trace)?;
            let outcome = send_upstream(
                UpstreamReq {
                    app: ctx.app,
                    registry: ctx.registry,
                    target: &target,
                    method: reqwest::Method::POST,
                    url,
                    body: UpstreamBody::Json(up_body),
                    use_x_api_key: false,
                },
                trace,
            )
            .await?;
            Ok(emit_binary_or_b64(
                &target,
                &output_mode,
                &fmt,
                outcome,
                trace,
            ))
        }
        Vendor::OpenAi | Vendor::Glm => {
            if output_mode == "url" {
                return Err(Box::new(recorded_code_error(
                    trace,
                    400,
                    "UNSUPPORTED_OUTPUT_MODE",
                )));
            }
            let up_model = target.upstream_model.as_deref().unwrap();
            let default_voice = if target.kind.vendor == Vendor::Glm {
                "tongtong"
            } else {
                "alloy"
            };
            let default_fmt = if target.kind.vendor == Vendor::Glm {
                "wav"
            } else {
                "mp3"
            };
            let fmt = format.unwrap_or(default_fmt).to_string();
            let mut up_body = json!({
                "model": up_model,
                "input": input,
                "voice": voice.unwrap_or(default_voice),
                "response_format": fmt,
            });
            if let Some(sp) = speed {
                up_body["speed"] = json!(sp);
            }
            merge_extra(&mut up_body, extra, &["model"]);
            prepare_trace(trace, &target, body.clone(), up_body.clone());
            let url = upstream_url_recorded(base_url, "audio/speech", ctx.query, trace)?;
            let outcome = send_upstream(
                UpstreamReq {
                    app: ctx.app,
                    registry: ctx.registry,
                    target: &target,
                    method: reqwest::Method::POST,
                    url,
                    body: UpstreamBody::Json(up_body),
                    use_x_api_key: false,
                },
                trace,
            )
            .await?;
            Ok(emit_binary_or_b64(
                &target,
                &output_mode,
                &fmt,
                outcome,
                trace,
            ))
        }
        Vendor::MiniMax => {
            let up_model = target.upstream_model.as_deref().unwrap();
            let fmt = format.unwrap_or("mp3").to_string();
            let mm_out_fmt = if output_mode == "url" { "url" } else { "hex" };
            let mut voice_setting = json!({
                "voice_id": voice.unwrap_or("male-qn-qingse"),
            });
            if let Some(sp) = speed {
                voice_setting["speed"] = json!(sp);
            }
            let mut up_body = json!({
                "model": up_model,
                "text": input,
                "stream": false,
                "output_format": mm_out_fmt,
                "voice_setting": voice_setting,
                "audio_setting": { "format": fmt },
            });
            merge_extra(&mut up_body, extra, &["model"]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "t2a_v2",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let chars = v.pointer("/extra_info/usage_characters").cloned();
            let usage_json = chars
                .as_ref()
                .map(|c| json!({ "characters": c }))
                .unwrap_or(Value::Null);
            let actual_fmt = v
                .pointer("/extra_info/audio_format")
                .and_then(Value::as_str)
                .unwrap_or(&fmt)
                .to_string();
            emit_minimax_audio(&target, &output_mode, &actual_fmt, &v, usage_json, trace)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VoiceFilter {
    All,
    System,
    Cloned,
    Generated,
}

impl VoiceFilter {
    fn parse(raw: Option<&str>) -> std::result::Result<Self, &'static str> {
        let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(Self::All);
        };
        match s.to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "system" | "official" => Ok(Self::System),
            "cloned" | "private" | "voice_cloning" => Ok(Self::Cloned),
            "generated" | "voice_generation" => Ok(Self::Generated),
            _ => Err("INVALID_VOICE_TYPE"),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::System => "system",
            Self::Cloned => "cloned",
            Self::Generated => "generated",
        }
    }
}

fn minimax_voice_description(raw: Option<&Value>) -> Value {
    match raw {
        Some(Value::Array(arr)) => {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                Value::Null
            } else {
                json!(parts.join("\n"))
            }
        }
        Some(Value::String(s)) if !s.trim().is_empty() => json!(s.trim()),
        _ => Value::Null,
    }
}

fn normalize_minimax_voices(v: &Value, name_filter: Option<&str>) -> Vec<Value> {
    let needle = name_filter.map(str::to_lowercase);
    let mut voices = Vec::new();
    for (field, kind) in [
        ("system_voice", "system"),
        ("voice_cloning", "cloned"),
        ("voice_generation", "generated"),
    ] {
        let Some(arr) = v.get(field).and_then(Value::as_array) else {
            continue;
        };
        for item in arr {
            let Some(id) = non_empty_str(item, "voice_id") else {
                continue;
            };
            let name = non_empty_str(item, "voice_name").unwrap_or(id);
            let description = minimax_voice_description(item.get("description"));
            let created_at = non_empty_str(item, "created_time")
                .map(|s| json!(s))
                .unwrap_or(Value::Null);
            if let Some(ref q) = needle {
                let desc_match = description
                    .as_str()
                    .is_some_and(|d| d.to_lowercase().contains(q));
                if !id.to_lowercase().contains(q) && !name.to_lowercase().contains(q) && !desc_match
                {
                    continue;
                }
            }
            voices.push(json!({
                "id": id,
                "name": name,
                "type": kind,
                "description": description,
                "created_at": created_at,
                "preview_url": Value::Null,
            }));
        }
    }
    voices
}

fn normalize_glm_voice_type(raw: Option<&str>) -> Value {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return json!("unknown");
    };
    match s.to_ascii_lowercase().as_str() {
        "official" | "system" | "public" => json!("system"),
        "private" | "cloned" | "custom" => json!("cloned"),
        other => json!(other),
    }
}

fn normalize_glm_voices(v: &Value) -> Vec<Value> {
    let Some(arr) = v.get("voice_list").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut voices = Vec::new();
    for item in arr {
        let Some(id) = non_empty_str(item, "voice") else {
            continue;
        };
        let name = non_empty_str(item, "voice_name").unwrap_or(id);
        let voice_type = normalize_glm_voice_type(non_empty_str(item, "voice_type"));
        let created_at = non_empty_str(item, "create_time")
            .map(|s| json!(s))
            .unwrap_or(Value::Null);
        let preview_url = non_empty_str(item, "download_url")
            .map(|s| json!(s))
            .unwrap_or(Value::Null);
        voices.push(json!({
            "id": id,
            "name": name,
            "type": voice_type,
            "description": Value::Null,
            "created_at": created_at,
            "preview_url": preview_url,
        }));
    }
    voices
}

async fn handle_voices(
    ctx: &Ctx<'_>,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let pairs =
        parse_query_pairs(ctx.query).map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;
    let first_non_empty = |key: &str| {
        pairs
            .iter()
            .find(|(k, v)| k == key && !v.trim().is_empty())
            .map(|(_, v)| v.trim().to_string())
    };
    let provider = first_non_empty("provider");
    let voice_type_raw = first_non_empty("type").or_else(|| first_non_empty("voice_type"));
    let name_filter = first_non_empty("name").or_else(|| first_non_empty("voice_name"));
    let passthrough_pairs: Vec<(String, String)> = pairs
        .into_iter()
        .filter(|(k, _)| {
            !matches!(
                k.as_str(),
                "provider" | "type" | "voice_type" | "name" | "voice_name"
            )
        })
        .collect();

    let target = resolve_target(
        ctx.registry,
        ctx.header_prefix,
        provider.as_deref(),
        None,
        false,
    )
    .map_err(|c| Box::new(recorded_code_error(trace, target_error_status(c), c)))?;

    if target.kind.coding_plan {
        return Err(Box::new(recorded_code_error(
            trace,
            501,
            "CAPABILITY_NOT_SUPPORTED",
        )));
    }

    let filter = VoiceFilter::parse(voice_type_raw.as_deref())
        .map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;

    let base_url = target.provider["baseURL"].as_str().unwrap_or("");
    let req_meta = json!({
        "provider": target.prefix,
        "type": filter.as_str(),
        "name": name_filter,
    });

    match target.kind.vendor {
        Vendor::OpenAi | Vendor::DeepSeek | Vendor::Moonshot => Err(Box::new(recorded_code_error(
            trace,
            501,
            "CAPABILITY_NOT_SUPPORTED",
        ))),
        Vendor::MiniMax => {
            let mm_voice_type = match filter {
                VoiceFilter::All => "all",
                VoiceFilter::System => "system",
                VoiceFilter::Cloned => "voice_cloning",
                VoiceFilter::Generated => "voice_generation",
            };
            let up_body = json!({ "voice_type": mm_voice_type });
            let up_query = encode_query_pairs(&passthrough_pairs);
            prepare_trace(trace, &target, req_meta, up_body.clone());
            let url = upstream_url_recorded(base_url, "get_voice", up_query.as_deref(), trace)?;
            let outcome = send_upstream(
                UpstreamReq {
                    app: ctx.app,
                    registry: ctx.registry,
                    target: &target,
                    method: reqwest::Method::POST,
                    url,
                    body: UpstreamBody::Json(up_body),
                    use_x_api_key: false,
                },
                trace,
            )
            .await?;
            let v = parse_upstream_json(&outcome, trace)?;
            let voices = normalize_minimax_voices(&v, name_filter.as_deref());
            Ok(finish_json_response(
                trace,
                Usage::default(),
                None,
                json!({
                    "provider": target.prefix,
                    "vendor": "minimax",
                    "voices": voices,
                }),
            ))
        }
        Vendor::Glm => {
            let glm_voice_type = match filter {
                VoiceFilter::All => None,
                VoiceFilter::System => Some("OFFICIAL"),
                VoiceFilter::Cloned => Some("PRIVATE"),
                VoiceFilter::Generated => {
                    return Err(Box::new(recorded_code_error(
                        trace,
                        400,
                        "INVALID_VOICE_TYPE",
                    )));
                }
            };
            let mut glm_pairs = passthrough_pairs;
            if let Some(vt) = glm_voice_type {
                glm_pairs.push(("voice_type".to_string(), vt.to_string()));
            }
            if let Some(ref nf) = name_filter {
                glm_pairs.push(("voice_name".to_string(), nf.clone()));
            }
            let up_query = encode_query_pairs(&glm_pairs);
            prepare_trace(
                trace,
                &target,
                req_meta,
                json!({
                    "voice_type": glm_voice_type,
                    "voice_name": name_filter,
                }),
            );
            let url = upstream_url_recorded(base_url, "voice/list", up_query.as_deref(), trace)?;
            let outcome = send_upstream(
                UpstreamReq {
                    app: ctx.app,
                    registry: ctx.registry,
                    target: &target,
                    method: reqwest::Method::GET,
                    url,
                    body: UpstreamBody::Empty,
                    use_x_api_key: false,
                },
                trace,
            )
            .await?;
            let v = parse_upstream_json(&outcome, trace)?;
            let voices = normalize_glm_voices(&v);
            Ok(finish_json_response(
                trace,
                Usage::default(),
                None,
                json!({
                    "provider": target.prefix,
                    "vendor": "glm",
                    "voices": voices,
                }),
            ))
        }
    }
}

async fn handle_transcriptions(
    ctx: &Ctx<'_>,
    req: Request,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let ct = header(ctx.h, "content-type").unwrap_or("");
    let Some(boundary) = extract_boundary(ct) else {
        return Err(Box::new(recorded_code_error(
            trace,
            415,
            "MULTIPART_REQUIRED",
        )));
    };
    let raw = tokio::time::timeout(
        Duration::from_secs(60),
        to_bytes(req.into_body(), MAX_MULTIPART_BYTES),
    )
    .await
    .map_err(|_| {
        Box::new(recorded_code_error(
            trace,
            413,
            "REQUEST_TOO_LARGE_OR_TIMEOUT",
        ))
    })?
    .map_err(|_| {
        Box::new(recorded_code_error(
            trace,
            413,
            "REQUEST_TOO_LARGE_OR_TIMEOUT",
        ))
    })?;
    let req_meta = summarize(&raw, &boundary);
    let parts = extract_parts(&raw, &boundary)
        .map_err(|_| Box::new(recorded_code_error(trace, 400, "INVALID_MULTIPART")))?;
    let Some(file_part) = parts
        .iter()
        .find(|p| p.filename.is_some() || p.name == "file")
        .cloned()
    else {
        return Err(Box::new(recorded_code_error(trace, 400, "FILE_REQUIRED")));
    };
    let body_provider = multipart_field_str(&parts, "provider");
    let raw_model = multipart_field_str(&parts, "model");
    let target = resolve_target(
        ctx.registry,
        ctx.header_prefix,
        body_provider.as_deref(),
        raw_model.as_deref(),
        false,
    )
    .map_err(|c| Box::new(recorded_code_error(trace, target_error_status(c), c)))?;
    if matches!(target.kind.vendor, Vendor::OpenAi | Vendor::Glm) && target.upstream_model.is_none()
    {
        return Err(Box::new(recorded_code_error(trace, 400, "UNKNOWN_MODEL")));
    }
    let base_url = target.provider["baseURL"].as_str().unwrap_or("");

    let mut out_parts = Vec::new();
    let subpath = match target.kind.vendor {
        Vendor::MiniMax | Vendor::Moonshot => {
            return Err(Box::new(recorded_code_error(
                trace,
                501,
                "CAPABILITY_NOT_SUPPORTED",
            )));
        }
        Vendor::DeepSeek => {
            out_parts.push(MultipartPart {
                name: "file".into(),
                filename: Some(file_part.filename.unwrap_or_else(|| "audio.wav".into())),
                content_type: file_part.content_type,
                data: file_part.data,
            });
            "tools/asr"
        }
        Vendor::OpenAi | Vendor::Glm => {
            out_parts.push(MultipartPart {
                name: "model".into(),
                filename: None,
                content_type: None,
                data: target.upstream_model.clone().unwrap().into_bytes(),
            });
            for p in parts {
                if p.name == "provider" || p.name == "model" {
                    continue;
                }
                if p.filename.is_some() || p.name == "file" {
                    out_parts.push(MultipartPart {
                        name: "file".into(),
                        filename: Some(p.filename.unwrap_or_else(|| "audio.wav".into())),
                        content_type: p.content_type,
                        data: p.data,
                    });
                } else if matches!(p.name.as_str(), "language" | "prompt" | "temperature") {
                    out_parts.push(p);
                }
            }
            "audio/transcriptions"
        }
    };

    let (up_ct, up_bytes) = build_multipart(&out_parts);
    let fwd_meta = json!({
        "multipart": true,
        "provider": target.provider_id,
        "subpath": subpath,
        "bytes": up_bytes.len(),
    });
    prepare_trace(trace, &target, req_meta, fwd_meta);
    let url = upstream_url_recorded(base_url, subpath, ctx.query, trace)?;
    let outcome = send_upstream(
        UpstreamReq {
            app: ctx.app,
            registry: ctx.registry,
            target: &target,
            method: reqwest::Method::POST,
            url,
            body: UpstreamBody::Raw {
                bytes: up_bytes,
                content_type: up_ct,
            },
            use_x_api_key: false,
        },
        trace,
    )
    .await?;
    let v = parse_upstream_json(&outcome, trace)?;
    let usage = v
        .get("usage")
        .map(|u| Usage::from_json(u, false))
        .unwrap_or_default();
    Ok(finish_json_response(
        trace,
        usage,
        None,
        json!({
            "provider": target.prefix,
            "model": target.display_model,
            "text": v["text"].as_str().unwrap_or(""),
            "duration_ms": v["duration_ms"].clone(),
            "request_id": v["request_id"].clone(),
            "usage": v["usage"].clone(),
        }),
    ))
}

async fn handle_images(
    ctx: &Ctx<'_>,
    req: Request,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let body = read_json_body(req, ctx.h, trace).await?;
    let Some(prompt) = non_empty_str(&body, "prompt").map(String::from) else {
        return Err(Box::new(recorded_code_error(trace, 400, "PROMPT_REQUIRED")));
    };
    let extra =
        parse_extra_object(&body).map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;
    let target = resolve_from_json(ctx.registry, ctx.header_prefix, &body, true, trace)?;
    let up_model = target.upstream_model.clone().unwrap();
    let base_url = target.provider["baseURL"].as_str().unwrap_or("");
    let resp_fmt = non_empty_str(&body, "response_format").unwrap_or("url");

    match target.kind.vendor {
        Vendor::DeepSeek | Vendor::Moonshot => Err(Box::new(recorded_code_error(
            trace,
            501,
            "CAPABILITY_NOT_SUPPORTED",
        ))),
        Vendor::OpenAi | Vendor::Glm => {
            let mut up_body = json!({
                "model": up_model,
                "prompt": prompt,
                "response_format": resp_fmt,
            });
            if let Some(n) = body.get("n").and_then(Value::as_u64) {
                up_body["n"] = json!(n);
            }
            if let Some(size) = non_empty_str(&body, "size") {
                up_body["size"] = json!(size);
            }
            merge_extra(&mut up_body, extra, &["model"]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "images/generations",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let images: Vec<Value> = v["data"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|item| {
                            json!({
                                "url": item["url"].clone(),
                                "b64_json": item["b64_json"].clone(),
                                "revised_prompt": item["revised_prompt"].clone(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let usage = v
                .get("usage")
                .map(|u| Usage::from_json(u, false))
                .unwrap_or_default();
            Ok(finish_json_response(
                trace,
                usage,
                None,
                json!({
                    "provider": target.prefix,
                    "model": target.display_model,
                    "images": images,
                    "usage": v["usage"].clone(),
                }),
            ))
        }
        Vendor::MiniMax => {
            let mm_fmt = if resp_fmt.eq_ignore_ascii_case("b64_json")
                || resp_fmt.eq_ignore_ascii_case("base64")
            {
                "base64"
            } else {
                "url"
            };
            let mut up_body = json!({
                "model": up_model,
                "prompt": prompt,
                "response_format": mm_fmt,
            });
            if let Some(n) = body.get("n").and_then(Value::as_u64) {
                up_body["n"] = json!(n);
            }
            if let Some(size) = non_empty_str(&body, "size") {
                if size.contains(':') {
                    up_body["aspect_ratio"] = json!(size);
                } else if let Some((w, h_s)) = size.split_once('x')
                    && let (Ok(wi), Ok(hi)) = (w.parse::<u64>(), h_s.parse::<u64>())
                {
                    up_body["width"] = json!(wi);
                    up_body["height"] = json!(hi);
                }
            }
            merge_extra(&mut up_body, extra, &["model"]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "image_generation",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let mut images = Vec::new();
            if let Some(urls) = v.pointer("/data/image_urls").and_then(Value::as_array) {
                for u in urls {
                    images.push(json!({ "url": u, "b64_json": Value::Null }));
                }
            } else if let Some(b64s) = v.pointer("/data/image_base64").and_then(Value::as_array) {
                for b in b64s {
                    images.push(json!({ "url": Value::Null, "b64_json": b }));
                }
            }
            let rid = v["id"].as_str().map(String::from);
            Ok(finish_json_response(
                trace,
                Usage::default(),
                rid,
                json!({
                    "provider": target.prefix,
                    "model": target.display_model,
                    "images": images,
                    "metadata": v["metadata"].clone(),
                }),
            ))
        }
    }
}

async fn handle_embeddings(
    ctx: &Ctx<'_>,
    req: Request,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let body = read_json_body(req, ctx.h, trace).await?;
    let Some(input_val) = body.get("input").filter(|v| !v.is_null()).cloned() else {
        return Err(Box::new(recorded_code_error(trace, 400, "INPUT_REQUIRED")));
    };
    let extra =
        parse_extra_object(&body).map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;
    let target = resolve_from_json(ctx.registry, ctx.header_prefix, &body, true, trace)?;
    let up_model = target.upstream_model.clone().unwrap();
    let base_url = target.provider["baseURL"].as_str().unwrap_or("");

    match target.kind.vendor {
        Vendor::DeepSeek | Vendor::Moonshot => Err(Box::new(recorded_code_error(
            trace,
            501,
            "CAPABILITY_NOT_SUPPORTED",
        ))),
        Vendor::OpenAi | Vendor::Glm => {
            let mut up_body = json!({
                "model": up_model,
                "input": input_val,
            });
            if let Some(dim) = body.get("dimensions").and_then(Value::as_u64) {
                up_body["dimensions"] = json!(dim);
            }
            merge_extra(&mut up_body, extra, &["model"]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "embeddings",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let embeddings: Vec<Value> = v["data"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .enumerate()
                        .map(|(i, item)| {
                            json!({
                                "index": item["index"].as_u64().unwrap_or(i as u64),
                                "vector": item["embedding"].clone(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let usage = v
                .get("usage")
                .map(|u| Usage::from_json(u, false))
                .unwrap_or_default();
            let usage_out = v.get("usage").map(|u| {
                json!({
                    "input_tokens": u["prompt_tokens"].as_u64().or_else(|| u["input_tokens"].as_u64()),
                    "total_tokens": u["total_tokens"].as_u64(),
                })
            });
            Ok(finish_json_response(
                trace,
                usage,
                None,
                json!({
                    "provider": target.prefix,
                    "model": target.display_model,
                    "embeddings": embeddings,
                    "usage": usage_out.unwrap_or(Value::Null),
                }),
            ))
        }
        Vendor::MiniMax => {
            let texts: Vec<String> = if let Some(s) = input_val.as_str() {
                vec![s.to_string()]
            } else if let Some(arr) = input_val.as_array() {
                let mut v = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(Box::new(recorded_code_error(trace, 400, "INVALID_JSON")));
                    };
                    v.push(s.to_string());
                }
                v
            } else {
                return Err(Box::new(recorded_code_error(trace, 400, "INVALID_JSON")));
            };
            let mm_type = match non_empty_str(&body, "input_type") {
                Some("document") | Some("db") => "db",
                _ => "query",
            };
            let mut up_body = json!({
                "model": up_model,
                "texts": texts,
                "type": mm_type,
            });
            merge_extra(&mut up_body, extra, &["model"]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "embeddings",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let embeddings: Vec<Value> = v["vectors"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .enumerate()
                        .map(|(i, vec)| json!({ "index": i, "vector": vec }))
                        .collect()
                })
                .unwrap_or_default();
            let total_tokens = v["total_tokens"].as_u64();
            let usage = Usage {
                input: total_tokens,
                ..Usage::default()
            };
            Ok(finish_json_response(
                trace,
                usage,
                None,
                json!({
                    "provider": target.prefix,
                    "model": target.display_model,
                    "embeddings": embeddings,
                    "usage": {
                        "input_tokens": total_tokens,
                        "total_tokens": total_tokens,
                    },
                }),
            ))
        }
    }
}

async fn handle_videos(
    ctx: &Ctx<'_>,
    req: Request,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let body = read_json_body(req, ctx.h, trace).await?;
    let Some(prompt) = non_empty_str(&body, "prompt").map(String::from) else {
        return Err(Box::new(recorded_code_error(trace, 400, "PROMPT_REQUIRED")));
    };
    let extra =
        parse_extra_object(&body).map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;
    let target = resolve_from_json(ctx.registry, ctx.header_prefix, &body, true, trace)?;
    let up_model = target.upstream_model.clone().unwrap();
    let base_url = target.provider["baseURL"].as_str().unwrap_or("");

    match target.kind.vendor {
        Vendor::OpenAi | Vendor::DeepSeek | Vendor::Moonshot => Err(Box::new(recorded_code_error(
            trace,
            501,
            "CAPABILITY_NOT_SUPPORTED",
        ))),
        Vendor::Glm => {
            let mut up_body = json!({
                "model": up_model,
                "prompt": prompt,
            });
            if let Some(img) = body.get("image_url").filter(|v| !v.is_null()) {
                up_body["image_url"] = img.clone();
            }
            if let Some(dur) = body.get("duration").and_then(Value::as_u64) {
                up_body["duration"] = json!(dur);
            }
            if let Some(res) = non_empty_str(&body, "resolution") {
                up_body["size"] = json!(res);
            }
            merge_extra(&mut up_body, extra, &["model"]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "videos/generations",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let Some(upstream_id) = non_empty_str(&v, "id") else {
                return Err(Box::new(recorded_code_error(
                    trace,
                    502,
                    "UPSTREAM_INVALID_TASK",
                )));
            };
            let task_id = make_task_id(&target.prefix, "glm-async", upstream_id);
            let status = match v["task_status"].as_str() {
                Some("SUCCESS") => "succeeded",
                Some("FAIL") => "failed",
                _ => "running",
            };
            Ok(finish_json_response(
                trace,
                Usage::default(),
                Some(upstream_id.to_string()),
                json!({
                    "task_id": task_id,
                    "provider": target.prefix,
                    "model": target.display_model,
                    "status": status,
                    "upstream_id": upstream_id,
                }),
            ))
        }
        Vendor::MiniMax => {
            let mut up_body = json!({
                "model": up_model,
                "prompt": prompt,
            });
            if let Some(img) = body.get("image_url").filter(|v| !v.is_null()) {
                up_body["first_frame_image"] = img.clone();
            }
            if let Some(dur) = body.get("duration").and_then(Value::as_u64) {
                up_body["duration"] = json!(dur);
            }
            if let Some(res) = non_empty_str(&body, "resolution") {
                up_body["resolution"] = json!(res);
            }
            merge_extra(&mut up_body, extra, &["model"]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "video_generation",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let Some(upstream_id) = non_empty_str(&v, "task_id") else {
                return Err(Box::new(recorded_code_error(
                    trace,
                    502,
                    "UPSTREAM_INVALID_TASK",
                )));
            };
            let task_id = make_task_id(&target.prefix, "mm-video", upstream_id);
            Ok(finish_json_response(
                trace,
                Usage::default(),
                Some(upstream_id.to_string()),
                json!({
                    "task_id": task_id,
                    "provider": target.prefix,
                    "model": target.display_model,
                    "status": "queued",
                    "upstream_id": upstream_id,
                }),
            ))
        }
    }
}

async fn handle_tasks(
    ctx: &Ctx<'_>,
    task_id: &str,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let (prefix, kind, upstream_id) =
        parse_task_id(task_id).map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;
    if let Some(hp) = ctx.header_prefix
        && hp != prefix
    {
        return Err(Box::new(recorded_code_error(
            trace,
            400,
            "PROVIDER_MISMATCH",
        )));
    }
    let (pid, prov) = resolve_explicit_provider(ctx.registry, prefix)
        .map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;
    let target = ResolvedTarget {
        prefix: prefix.to_string(),
        provider_id: pid,
        provider: prov.clone(),
        kind: detect_provider_kind(prov["baseURL"].as_str().unwrap_or("")),
        upstream_model: None,
        display_model: None,
    };
    let base_url = prov["baseURL"].as_str().unwrap_or("");
    let meta = json!({ "task_id": task_id, "kind": kind, "upstream_id": upstream_id });
    prepare_trace(trace, &target, meta.clone(), meta);

    let (subpath, q) = match (kind, target.kind.vendor) {
        ("glm-async", Vendor::Glm) => (format!("async-result/{upstream_id}"), None),
        ("mm-video", Vendor::MiniMax) => (
            "query/video_generation".to_string(),
            Some(format!("task_id={upstream_id}")),
        ),
        ("mm-tts", Vendor::MiniMax) => (
            "query/t2a_async_query_v2".to_string(),
            Some(format!("task_id={upstream_id}")),
        ),
        _ => return Err(Box::new(recorded_code_error(trace, 400, "INVALID_TASK_ID"))),
    };

    let url = upstream_url_recorded(base_url, &subpath, q.as_deref(), trace)?;
    let outcome = send_upstream(
        UpstreamReq {
            app: ctx.app,
            registry: ctx.registry,
            target: &target,
            method: reqwest::Method::GET,
            url,
            body: UpstreamBody::Empty,
            use_x_api_key: false,
        },
        trace,
    )
    .await?;
    let v = parse_upstream_json(&outcome, trace)?;

    match kind {
        "glm-async" => {
            let status = match v["task_status"].as_str() {
                Some("SUCCESS") => "succeeded",
                Some("FAIL") => "failed",
                _ => "running",
            };
            let mut urls = Vec::new();
            let mut cover_urls = Vec::new();
            for key in ["video_result", "image_result"] {
                if let Some(arr) = v[key].as_array() {
                    for item in arr {
                        if let Some(u) = item["url"].as_str() {
                            urls.push(json!(u));
                        }
                        if let Some(c) = item["cover_image_url"].as_str() {
                            cover_urls.push(json!(c));
                        }
                    }
                }
            }
            let usage = v
                .get("usage")
                .map(|u| Usage::from_json(u, false))
                .unwrap_or_default();
            Ok(finish_json_response(
                trace,
                usage,
                Some(upstream_id.to_string()),
                json!({
                    "task_id": task_id,
                    "provider": prefix,
                    "upstream_id": upstream_id,
                    "status": status,
                    "output": { "urls": urls, "cover_urls": cover_urls },
                    "usage": v["usage"].clone(),
                }),
            ))
        }
        _ => {
            let status = match v["status"].as_str() {
                Some("Queueing") | Some("Preparing") => "queued",
                Some("Processing") => "running",
                Some("Success") => "succeeded",
                Some("Fail") => "failed",
                _ => "running",
            };
            let (output, usage_val) = if kind == "mm-video" {
                (
                    json!({
                        "file_id": v["file_id"].clone(),
                        "video_width": v["video_width"].clone(),
                        "video_height": v["video_height"].clone(),
                    }),
                    Value::Null,
                )
            } else {
                let chars = v.pointer("/extra_info/usage_characters").cloned();
                (
                    json!({ "file_id": v["file_id"].clone() }),
                    chars
                        .map(|c| json!({ "characters": c }))
                        .unwrap_or(Value::Null),
                )
            };
            Ok(finish_json_response(
                trace,
                Usage::default(),
                Some(upstream_id.to_string()),
                json!({
                    "task_id": task_id,
                    "provider": prefix,
                    "upstream_id": upstream_id,
                    "status": status,
                    "output": output,
                    "usage": usage_val,
                }),
            ))
        }
    }
}

async fn handle_music(
    ctx: &Ctx<'_>,
    req: Request,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let body = read_json_body(req, ctx.h, trace).await?;
    let output_mode = body["output"]
        .as_str()
        .unwrap_or("binary")
        .to_ascii_lowercase();
    if !matches!(output_mode.as_str(), "binary" | "base64" | "url") {
        return Err(Box::new(recorded_code_error(
            trace,
            400,
            "UNSUPPORTED_OUTPUT_MODE",
        )));
    }
    let extra =
        parse_extra_object(&body).map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;
    let target = resolve_from_json(ctx.registry, ctx.header_prefix, &body, true, trace)?;
    if target.kind.vendor != Vendor::MiniMax {
        return Err(Box::new(recorded_code_error(
            trace,
            501,
            "CAPABILITY_NOT_SUPPORTED",
        )));
    }
    let prompt = non_empty_str(&body, "prompt");
    let lyrics = non_empty_str(&body, "lyrics");
    if prompt.is_none() && lyrics.is_none() {
        return Err(Box::new(recorded_code_error(
            trace,
            400,
            "PROMPT_OR_LYRICS_REQUIRED",
        )));
    }
    let up_model = target.upstream_model.clone().unwrap();
    let base_url = target.provider["baseURL"].as_str().unwrap_or("");
    let fmt = non_empty_str(&body, "format").unwrap_or("mp3").to_string();
    let mm_out_fmt = if output_mode == "url" { "url" } else { "hex" };
    let mut up_body = json!({
        "model": up_model,
        "stream": false,
        "output_format": mm_out_fmt,
        "audio_setting": { "format": fmt },
    });
    if let Some(p) = prompt {
        up_body["prompt"] = json!(p);
    }
    if let Some(l) = lyrics {
        up_body["lyrics"] = json!(l);
    }
    merge_extra(&mut up_body, extra, &["model"]);
    let v = post_json_upstream(
        ctx,
        &target,
        base_url,
        "music_generation",
        body.clone(),
        up_body,
        trace,
    )
    .await?;
    let usage_json = v.get("extra_info").cloned().unwrap_or(Value::Null);
    emit_minimax_audio(&target, &output_mode, &fmt, &v, usage_json, trace)
}

async fn handle_search(
    ctx: &Ctx<'_>,
    req: Request,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let body = read_json_body(req, ctx.h, trace).await?;
    let Some(query_str) = non_empty_str(&body, "query").map(String::from) else {
        return Err(Box::new(recorded_code_error(trace, 400, "QUERY_REQUIRED")));
    };
    let extra =
        parse_extra_object(&body).map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;
    let target = resolve_from_json(ctx.registry, ctx.header_prefix, &body, false, trace)?;
    let base_url = target.provider["baseURL"].as_str().unwrap_or("");
    let count = body.get("count").and_then(Value::as_u64);

    match target.kind.vendor {
        Vendor::OpenAi | Vendor::MiniMax | Vendor::Moonshot => Err(Box::new(recorded_code_error(
            trace,
            501,
            "CAPABILITY_NOT_SUPPORTED",
        ))),
        Vendor::DeepSeek => {
            let mut up_body = json!({ "query": query_str });
            if let Some(c) = count {
                up_body["count"] = json!(c);
            }
            merge_extra(&mut up_body, extra, &[]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "tools/search",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let results: Vec<Value> = v["results"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|r| {
                            json!({
                                "title": r["title"].clone(),
                                "url": r["url"].clone(),
                                "snippet": r["snippet"].clone(),
                                "content": r["content"].clone(),
                                "score": r["rerank_score"].clone(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(finish_json_response(
                trace,
                Usage::default(),
                None,
                json!({ "provider": target.prefix, "results": results }),
            ))
        }
        Vendor::Glm => {
            let mut up_body = json!({
                "search_query": query_str,
                "search_engine": "search_std",
            });
            if let Some(c) = count {
                up_body["count"] = json!(c);
            }
            merge_extra(&mut up_body, extra, &[]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "web_search",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let results: Vec<Value> = v["search_result"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|r| {
                            json!({
                                "title": r["title"].clone(),
                                "url": r["link"].clone(),
                                "snippet": r["content"].clone(),
                                "content": r["content"].clone(),
                                "published_at": r["publish_date"].clone(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(finish_json_response(
                trace,
                Usage::default(),
                None,
                json!({ "provider": target.prefix, "results": results }),
            ))
        }
    }
}

async fn handle_fetch(
    ctx: &Ctx<'_>,
    req: Request,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let body = read_json_body(req, ctx.h, trace).await?;
    let Some(target_url) = non_empty_str(&body, "url").map(String::from) else {
        return Err(Box::new(recorded_code_error(trace, 400, "URL_REQUIRED")));
    };
    let extra =
        parse_extra_object(&body).map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;
    let target = resolve_from_json(ctx.registry, ctx.header_prefix, &body, false, trace)?;
    let base_url = target.provider["baseURL"].as_str().unwrap_or("");

    match target.kind.vendor {
        Vendor::OpenAi | Vendor::MiniMax | Vendor::Moonshot => Err(Box::new(recorded_code_error(
            trace,
            501,
            "CAPABILITY_NOT_SUPPORTED",
        ))),
        Vendor::DeepSeek => {
            let mut up_body = json!({ "url": target_url });
            merge_extra(&mut up_body, extra, &[]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "tools/fetch",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            Ok(finish_json_response(
                trace,
                Usage::default(),
                None,
                json!({
                    "provider": target.prefix,
                    "url": target_url,
                    "title": v["title"].clone(),
                    "content": v["content"].as_str().unwrap_or(""),
                }),
            ))
        }
        Vendor::Glm => {
            let fmt = non_empty_str(&body, "format").unwrap_or("markdown");
            let mut up_body = json!({
                "url": target_url,
                "return_format": fmt,
            });
            merge_extra(&mut up_body, extra, &[]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "reader",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let reader_res = v.get("reader_result").unwrap_or(&v);
            Ok(finish_json_response(
                trace,
                Usage::default(),
                None,
                json!({
                    "provider": target.prefix,
                    "url": target_url,
                    "title": reader_res["title"].clone(),
                    "content": reader_res["content"].as_str().unwrap_or(""),
                }),
            ))
        }
    }
}

async fn handle_ocr(
    ctx: &Ctx<'_>,
    req: Request,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let ct = header(ctx.h, "content-type").unwrap_or("");
    if let Some(boundary) = extract_boundary(ct) {
        let raw = tokio::time::timeout(
            Duration::from_secs(60),
            to_bytes(req.into_body(), MAX_MULTIPART_BYTES),
        )
        .await
        .map_err(|_| {
            Box::new(recorded_code_error(
                trace,
                413,
                "REQUEST_TOO_LARGE_OR_TIMEOUT",
            ))
        })?
        .map_err(|_| {
            Box::new(recorded_code_error(
                trace,
                413,
                "REQUEST_TOO_LARGE_OR_TIMEOUT",
            ))
        })?;
        let req_meta = summarize(&raw, &boundary);
        let parts = extract_parts(&raw, &boundary)
            .map_err(|_| Box::new(recorded_code_error(trace, 400, "INVALID_MULTIPART")))?;
        let Some(file_part) = parts
            .iter()
            .find(|p| p.filename.is_some() || p.name == "file")
            .cloned()
        else {
            return Err(Box::new(recorded_code_error(trace, 400, "FILE_REQUIRED")));
        };
        let body_provider = multipart_field_str(&parts, "provider");
        let raw_model = multipart_field_str(&parts, "model");
        let mode = multipart_field_str(&parts, "mode");
        let tool_type = multipart_field_str(&parts, "tool_type");
        let target = resolve_target(
            ctx.registry,
            ctx.header_prefix,
            body_provider.as_deref(),
            raw_model.as_deref(),
            false,
        )
        .map_err(|c| Box::new(recorded_code_error(trace, target_error_status(c), c)))?;
        let filename = file_part.filename.unwrap_or_else(|| "document.png".into());
        return run_ocr(
            ctx,
            &target,
            OcrInput::Multipart {
                bytes: file_part.data,
                filename,
                content_type: file_part.content_type,
                mode,
                tool_type,
            },
            req_meta,
            trace,
        )
        .await;
    }

    let body = read_json_body(req, ctx.h, trace).await?;
    let target = resolve_from_json(ctx.registry, ctx.header_prefix, &body, false, trace)?;
    run_ocr(ctx, &target, OcrInput::Json(body.clone()), body, trace).await
}

enum OcrInput {
    Json(Value),
    Multipart {
        bytes: Vec<u8>,
        filename: String,
        content_type: Option<String>,
        mode: Option<String>,
        tool_type: Option<String>,
    },
}

async fn run_ocr(
    ctx: &Ctx<'_>,
    target: &ResolvedTarget,
    input: OcrInput,
    req_meta: Value,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let base_url = target.provider["baseURL"].as_str().unwrap_or("");
    match target.kind.vendor {
        Vendor::OpenAi | Vendor::MiniMax | Vendor::Moonshot => Err(Box::new(recorded_code_error(
            trace,
            501,
            "CAPABILITY_NOT_SUPPORTED",
        ))),
        Vendor::DeepSeek => {
            let (mode, filename, content_type, file_bytes) = match input {
                OcrInput::Multipart {
                    bytes,
                    filename,
                    content_type,
                    mode,
                    ..
                } => (mode, filename, content_type, bytes),
                OcrInput::Json(body) => {
                    let Some(b64) = non_empty_str(&body, "b64_file") else {
                        return Err(Box::new(recorded_code_error(trace, 400, "FILE_REQUIRED")));
                    };
                    let Ok(bytes) = b64_decode(b64) else {
                        return Err(Box::new(recorded_code_error(trace, 400, "INVALID_JSON")));
                    };
                    let mode = non_empty_str(&body, "mode").map(String::from);
                    let filename = non_empty_str(&body, "filename")
                        .unwrap_or("document.pdf")
                        .to_string();
                    let content_type = non_empty_str(&body, "content_type").map(String::from);
                    (mode, filename, content_type, bytes)
                }
            };
            let purpose = if mode.as_deref() == Some("layout") {
                "rich_layout_recognition"
            } else {
                "text_recognition"
            };
            // DeepSeek requires `purpose` before `file` in multipart order.
            let parts = vec![
                MultipartPart {
                    name: "purpose".into(),
                    filename: None,
                    content_type: None,
                    data: purpose.as_bytes().to_vec(),
                },
                MultipartPart {
                    name: "file".into(),
                    filename: Some(filename),
                    content_type,
                    data: file_bytes,
                },
            ];
            let (up_ct, up_bytes) = build_multipart(&parts);
            prepare_trace(
                trace,
                target,
                req_meta,
                json!({ "multipart": true, "purpose": purpose, "bytes": up_bytes.len() }),
            );
            let url = upstream_url_recorded(base_url, "tools/ocr", ctx.query, trace)?;
            let outcome = send_upstream(
                UpstreamReq {
                    app: ctx.app,
                    registry: ctx.registry,
                    target,
                    method: reqwest::Method::POST,
                    url,
                    body: UpstreamBody::Raw {
                        bytes: up_bytes,
                        content_type: up_ct,
                    },
                    use_x_api_key: false,
                },
                trace,
            )
            .await?;
            let v = parse_upstream_json(&outcome, trace)?;
            let usage = v
                .get("usage")
                .map(|u| Usage::from_json(u, true))
                .unwrap_or_default();
            let text = v
                .pointer("/ocr/result")
                .and_then(Value::as_str)
                .or_else(|| v["text"].as_str())
                .unwrap_or("");
            Ok(finish_json_response(
                trace,
                usage,
                None,
                json!({
                    "provider": target.prefix,
                    "model": target.display_model,
                    "text": text,
                    "pages": v["pages"].clone(),
                    "usage": v["usage"].clone(),
                }),
            ))
        }
        Vendor::Glm => match input {
            OcrInput::Multipart {
                bytes,
                filename,
                content_type,
                tool_type,
                ..
            } if target.upstream_model.is_none() => {
                let tt = tool_type.unwrap_or_else(|| "hand_write".into());
                let parts = vec![
                    MultipartPart {
                        name: "tool_type".into(),
                        filename: None,
                        content_type: None,
                        data: tt.as_bytes().to_vec(),
                    },
                    MultipartPart {
                        name: "file".into(),
                        filename: Some(filename),
                        content_type,
                        data: bytes,
                    },
                ];
                let (up_ct, up_bytes) = build_multipart(&parts);
                prepare_trace(
                    trace,
                    target,
                    req_meta,
                    json!({ "multipart": true, "tool_type": tt, "bytes": up_bytes.len() }),
                );
                let url = upstream_url_recorded(base_url, "files/ocr", ctx.query, trace)?;
                let outcome = send_upstream(
                    UpstreamReq {
                        app: ctx.app,
                        registry: ctx.registry,
                        target,
                        method: reqwest::Method::POST,
                        url,
                        body: UpstreamBody::Raw {
                            bytes: up_bytes,
                            content_type: up_ct,
                        },
                        use_x_api_key: false,
                    },
                    trace,
                )
                .await?;
                let v = parse_upstream_json(&outcome, trace)?;
                let joined = v["words_result"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|w| w["words"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                Ok(finish_json_response(
                    trace,
                    Usage::default(),
                    None,
                    json!({
                        "provider": target.prefix,
                        "model": Value::Null,
                        "text": joined,
                        "words_result": v["words_result"].clone(),
                    }),
                ))
            }
            OcrInput::Multipart { bytes, .. } => {
                let model = target.upstream_model.as_deref().unwrap_or("glm-ocr");
                let up_body = json!({
                    "model": model,
                    "file": b64_encode(&bytes),
                });
                dispatch_glm_layout_parsing(ctx, target, up_body, req_meta, trace).await
            }
            OcrInput::Json(body) => {
                let extra = parse_extra_object(&body)
                    .map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;
                let Some(file_val) = text_field(&body, &["url", "b64_file"]).map(String::from)
                else {
                    return Err(Box::new(recorded_code_error(trace, 400, "FILE_REQUIRED")));
                };
                let model = target.upstream_model.as_deref().unwrap_or("glm-ocr");
                let mut up_body = json!({
                    "model": model,
                    "file": file_val,
                });
                merge_extra(&mut up_body, extra, &["model"]);
                dispatch_glm_layout_parsing(ctx, target, up_body, req_meta, trace).await
            }
        },
    }
}

async fn dispatch_glm_layout_parsing(
    ctx: &Ctx<'_>,
    target: &ResolvedTarget,
    up_body: Value,
    req_meta: Value,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let base_url = target.provider["baseURL"].as_str().unwrap_or("");
    let v = post_json_upstream(
        ctx,
        target,
        base_url,
        "layout_parsing",
        req_meta,
        up_body,
        trace,
    )
    .await?;
    let usage = v
        .get("usage")
        .map(|u| Usage::from_json(u, false))
        .unwrap_or_default();
    let text = v["md_results"]
        .as_str()
        .or_else(|| v["text"].as_str())
        .unwrap_or("");
    Ok(finish_json_response(
        trace,
        usage,
        None,
        json!({
            "provider": target.prefix,
            "model": target.display_model,
            "text": text,
            "pages": v["layout_details"].clone(),
            "usage": v["usage"].clone(),
        }),
    ))
}

async fn handle_tokens(
    ctx: &Ctx<'_>,
    req: Request,
    trace: &mut Option<Flight>,
) -> std::result::Result<Response, RespErr> {
    let body = read_json_body(req, ctx.h, trace).await?;
    let Some(messages) = body.get("messages").filter(|v| v.is_array()).cloned() else {
        return Err(Box::new(recorded_code_error(
            trace,
            400,
            "MESSAGES_REQUIRED",
        )));
    };
    let extra =
        parse_extra_object(&body).map_err(|c| Box::new(recorded_code_error(trace, 400, c)))?;
    let target = resolve_from_json(ctx.registry, ctx.header_prefix, &body, true, trace)?;
    let up_model = target.upstream_model.clone().unwrap();
    let base_url = target.provider["baseURL"].as_str().unwrap_or("");
    let tools = body.get("tools").filter(|v| !v.is_null()).cloned();

    match target.kind.vendor {
        Vendor::Moonshot => {
            if target.kind.coding_plan {
                return Err(Box::new(recorded_code_error(
                    trace,
                    501,
                    "CAPABILITY_NOT_SUPPORTED",
                )));
            }
            let mut up_body = json!({
                "model": up_model,
                "messages": messages,
            });
            if let Some(t) = tools {
                up_body["tools"] = t;
            }
            merge_extra(&mut up_body, extra, &["model"]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "tokenizers/estimate-token-count",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let total = v.pointer("/data/total_tokens").and_then(Value::as_u64);
            // Token estimates must never be written into billed SQLite token columns.
            Ok(finish_json_response(
                trace,
                Usage::default(),
                None,
                json!({
                    "provider": target.prefix,
                    "model": target.display_model,
                    "total_tokens": total,
                }),
            ))
        }
        Vendor::Glm => {
            let mut up_body = json!({
                "model": up_model,
                "messages": messages,
            });
            if let Some(t) = tools {
                up_body["tools"] = t;
            }
            merge_extra(&mut up_body, extra, &["model"]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "tokenizer",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let input = v
                .pointer("/usage/prompt_tokens")
                .and_then(Value::as_u64)
                .or_else(|| v.pointer("/usage/input_tokens").and_then(Value::as_u64));
            let total = v
                .pointer("/usage/total_tokens")
                .and_then(Value::as_u64)
                .or(input);
            Ok(finish_json_response(
                trace,
                Usage::default(),
                None,
                json!({
                    "provider": target.prefix,
                    "model": target.display_model,
                    "total_tokens": total,
                    "input_tokens": input,
                    "usage": v["usage"].clone(),
                }),
            ))
        }
        Vendor::OpenAi => {
            let mut up_body = json!({
                "model": up_model,
                "input": messages,
            });
            if let Some(t) = tools {
                up_body["tools"] = t;
            }
            merge_extra(&mut up_body, extra, &["model"]);
            let v = post_json_upstream(
                ctx,
                &target,
                base_url,
                "responses/input_tokens",
                body.clone(),
                up_body,
                trace,
            )
            .await?;
            let input = v["input_tokens"].as_u64();
            Ok(finish_json_response(
                trace,
                Usage::default(),
                None,
                json!({
                    "provider": target.prefix,
                    "model": target.display_model,
                    "total_tokens": input,
                    "input_tokens": input,
                }),
            ))
        }
        Vendor::DeepSeek | Vendor::MiniMax => {
            let Ok(Some(messages_url)) = config::anthropic(&target.provider) else {
                return Err(Box::new(recorded_code_error(
                    trace,
                    501,
                    "CAPABILITY_NOT_SUPPORTED",
                )));
            };
            let Some(anth_base) = messages_url.strip_suffix("/messages") else {
                return Err(Box::new(recorded_code_error(
                    trace,
                    501,
                    "CAPABILITY_NOT_SUPPORTED",
                )));
            };
            let mut up_body = json!({
                "model": up_model,
                "messages": messages,
            });
            if let Some(t) = tools {
                up_body["tools"] = t;
            }
            merge_extra(&mut up_body, extra, &["model"]);
            prepare_trace(trace, &target, body.clone(), up_body.clone());
            let url = upstream_url_recorded(anth_base, "messages/count_tokens", ctx.query, trace)?;
            let use_x_api_key = !config::anthropic_bearer(&target.provider);
            let outcome = send_upstream(
                UpstreamReq {
                    app: ctx.app,
                    registry: ctx.registry,
                    target: &target,
                    method: reqwest::Method::POST,
                    url,
                    body: UpstreamBody::Json(up_body),
                    use_x_api_key,
                },
                trace,
            )
            .await?;
            let v = parse_upstream_json(&outcome, trace)?;
            let input = v["input_tokens"].as_u64();
            Ok(finish_json_response(
                trace,
                Usage::default(),
                None,
                json!({
                    "provider": target.prefix,
                    "model": target.display_model,
                    "total_tokens": input,
                    "input_tokens": input,
                }),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{Filter, Store};
    use axum::{
        Router,
        extract::Query,
        routing::{get, post},
    };
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[derive(Clone)]
    struct RecordedReq {
        query: Option<String>,
        body: Vec<u8>,
    }

    fn setup_hub(include_telemetry: bool) -> (tempfile::TempDir, App, String) {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let kf = d.path().join("up.key");
        config::write(&kf, b"UPSTREAM_SECRET_KEY").unwrap();
        config::save(
            &d.path().join("providers.json"),
            &json!({
                "proxy": "",
                "providers": {
                    "local-openai": {
                        "prefix": "openai",
                        "name": "OpenAI",
                        "enabled": true,
                        "baseURL": "https://api.openai.com/v1",
                        "keyFile": kf,
                        "models": [{"id": "gpt-4.1-mini", "name": "GPT-4.1 Mini"}]
                    },
                    "local-deepseek": {
                        "prefix": "deepseek",
                        "name": "DeepSeek",
                        "enabled": true,
                        "baseURL": "https://api.deepseek.com",
                        "keyFile": kf,
                        "models": [{"id": "deepseek-flash", "name": "DeepSeek Flash"}]
                    },
                    "local-glm": {
                        "prefix": "glm",
                        "name": "GLM PaaS",
                        "enabled": true,
                        "baseURL": "https://open.bigmodel.cn/api/paas/v4",
                        "keyFile": kf,
                        "models": [{"id": "cogvideox-3", "name": "CogVideoX-3"}]
                    },
                    "local-glm-plan": {
                        "prefix": "glmplan",
                        "name": "GLM Coding Plan",
                        "enabled": true,
                        "baseURL": "https://open.bigmodel.cn/api/coding/paas/v4",
                        "keyFile": kf,
                        "models": [{"id": "glm-5.3", "name": "GLM 5.3"}]
                    },
                    "local-minimax": {
                        "prefix": "minimax",
                        "name": "MiniMax",
                        "enabled": true,
                        "baseURL": "https://api.minimax.cn/v1",
                        "keyFile": kf,
                        "models": [{"id": "speech-2.8-hd", "name": "Speech 2.8 HD"}]
                    },
                    "local-moonshot": {
                        "prefix": "moonshot",
                        "name": "Moonshot Open",
                        "enabled": true,
                        "baseURL": "https://api.moonshot.cn/v1",
                        "keyFile": kf,
                        "models": [{"id": "moonshot-v1-8k", "name": "Moonshot 8K"}]
                    },
                    "local-kimi": {
                        "prefix": "kimi",
                        "name": "Kimi Code",
                        "enabled": true,
                        "baseURL": "https://api.kimi.com/coding/v1",
                        "keyFile": kf,
                        "models": [{"id": "k3.1-pro", "name": "K3.1 Pro"}]
                    }
                }
            }),
        )
        .unwrap();
        let telemetry = include_telemetry.then(|| Store::open(d.path()).unwrap());
        let token = std::fs::read_to_string(d.path().join("hub.key"))
            .unwrap()
            .trim()
            .to_string();
        let app = App {
            telemetry,
            upstream_override: None,
            dir: d.path().into(),
            port: 4319,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        };
        (d, app, token)
    }

    async fn spawn_mock(router: Router) -> (String, tokio::task::JoinHandle<()>) {
        let bind = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = bind.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(bind, router).await.unwrap() });
        (format!("http://{addr}/"), task)
    }

    #[tokio::test]
    async fn unified_security_and_capabilities_endpoints() {
        let (_d, app, token) = setup_hub(false);
        let router = gateway::router(app);

        // Non-loopback host rejected
        let r_host = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/u/v1/capabilities")
                    .header("host", "evil.local:4319")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_host.status(), 403);

        // Browser Origin rejected
        let r_origin = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/u/v1/capabilities")
                    .header("host", "127.0.0.1:4319")
                    .header("origin", "https://example.com")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_origin.status(), 403);

        // Missing key rejected
        let r_unauth = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/u/v1/capabilities")
                    .header("host", "127.0.0.1:4319")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), 401);

        // Valid capabilities response
        let r_ok = router
            .oneshot(
                Request::builder()
                    .uri("/u/v1/capabilities")
                    .header("host", "127.0.0.1:4319")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ok.status(), 200);
        let v: Value =
            serde_json::from_slice(&to_bytes(r_ok.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(v["protocol"], "loom-unified/v1");
        let list = v["providers"].as_array().unwrap();
        let find = |prefix: &str| list.iter().find(|p| p["prefix"] == prefix).unwrap();
        assert_eq!(find("glm")["mode"], "standard");
        assert!(
            find("glm")["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!("videos"))
        );
        assert!(
            find("glm")["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!("voices"))
        );
        assert!(
            find("minimax")["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!("voices"))
        );
        for non_voice_prefix in ["openai", "deepseek", "moonshot", "glmplan", "kimi"] {
            assert!(
                !find(non_voice_prefix)["capabilities"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("voices")),
                "{non_voice_prefix} should not advertise voices"
            );
        }
        assert_eq!(find("glmplan")["mode"], "coding_plan");
        assert!(
            find("glmplan")["capabilities"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(find("moonshot")["capabilities"], json!(["tokens"]));
        assert_eq!(find("kimi")["mode"], "coding_plan");
        assert!(find("kimi")["capabilities"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unified_speech_and_music_hex_binary_base64_and_errors() {
        let recorded: Arc<Mutex<Vec<RecordedReq>>> = Arc::new(Mutex::new(Vec::new()));
        let rec = recorded.clone();
        let mock = Router::new()
            .route(
                "/v1/t2a_v2",
                post({
                    let rec = rec.clone();
                    move |req: Request| async move {
                        let q = req.uri().query().map(String::from);
                        let body = to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        rec.lock().unwrap().push(RecordedReq {
                            query: q,
                            body: body.to_vec(),
                        });
                        if v["text"] == "fail2061" {
                            return Json(
                                json!({"base_resp":{"status_code":2061,"status_msg":"plan error"}}),
                            )
                            .into_response();
                        }
                        if v["output_format"] == "url" {
                            return Json(json!({
                                "data":{"audio":"https://cdn.example.com/a.mp3","status":2},
                                "extra_info":{"usage_characters":9,"audio_format":"mp3"},
                                "base_resp":{"status_code":0,"status_msg":"success"}
                            }))
                            .into_response();
                        }
                        Json(json!({
                            "data":{"audio":"49443303","status":2},
                            "extra_info":{"usage_characters":5,"audio_format":"mp3"},
                            "base_resp":{"status_code":0,"status_msg":"success"}
                        }))
                        .into_response()
                    }
                }),
            )
            .route(
                "/v1/music_generation",
                post(move |Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "music-3.0");
                    Json(json!({
                        "data":{"audio":"49443304"},
                        "extra_info":{"music_duration":12000},
                        "base_resp":{"status_code":0,"status_msg":"success"}
                    }))
                }),
            )
            .route(
                "/v1/tools/tts",
                post(move |Json(v): Json<Value>| async move {
                    assert_eq!(v["text"], "hi deepseek");
                    assert_eq!(v["voice_id"], "tide");
                    Response::builder()
                        .header("content-type", "audio/wav")
                        .body(Body::from(b"RIFFdemo".to_vec()))
                        .unwrap()
                }),
            )
            .route(
                "/api/paas/v4/audio/speech",
                post(move |Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "glm-tts");
                    assert_eq!(v["voice"], "tongtong");
                    assert_eq!(v["volume"], 1.5);
                    Response::builder()
                        .header("content-type", "audio/wav")
                        .body(Body::from(b"GLMWAV".to_vec()))
                        .unwrap()
                }),
            );
        let (ovr, task) = spawn_mock(mock).await;
        let (_d, mut app, token) = setup_hub(true);
        app.upstream_override = Some(ovr);
        let store = app.telemetry.clone().unwrap();
        let router = gateway::router(app);

        // MiniMax speech -> binary audio bytes decoded from hex
        let r_mm = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/speech?GroupId=g1")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        json!({"model":"minimax/speech-2.8-hd","input":"hello","extra":{"voice_setting":{"emotion":"happy"}}}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_mm.status(), 200);
        assert_eq!(r_mm.headers()["content-type"], "audio/mpeg");
        assert_eq!(r_mm.headers()["x-loom-provider"], "minimax");
        assert_eq!(
            to_bytes(r_mm.into_body(), 1024).await.unwrap().as_ref(),
            &[0x49, 0x44, 0x33, 0x03]
        );
        {
            let recs = recorded.lock().unwrap();
            assert_eq!(recs[0].query.as_deref(), Some("GroupId=g1"));
            let sent: Value = serde_json::from_slice(&recs[0].body).unwrap();
            assert_eq!(sent["voice_setting"]["voice_id"], "male-qn-qingse");
            assert_eq!(sent["voice_setting"]["emotion"], "happy");
        }

        // MiniMax base64 + telemetry redaction check
        let big_hex = "ab".repeat(900); // > 1024 chars when decoded base64? 900 bytes = 1200 base64 chars!
        let _ = big_hex;
        let r_url = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/speech")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        json!({"model":"minimax/speech-2.8-hd","input":"hello","output":"url"})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_url.status(), 200);
        let v_url: Value =
            serde_json::from_slice(&to_bytes(r_url.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(v_url["url"], "https://cdn.example.com/a.mp3");
        assert_eq!(v_url["usage"]["characters"], 9);

        // MiniMax base_resp logical failure maps to 402 UPSTREAM_MINIMAX_2061
        let r_err = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/speech")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        json!({"model":"minimax/speech-2.8-hd","input":"fail2061"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_err.status(), 402);
        let v_err: Value =
            serde_json::from_slice(&to_bytes(r_err.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(v_err["error"]["code"], "UPSTREAM_MINIMAX_2061");

        // DeepSeek TTS via provider header, base64 output
        let r_ds = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/speech")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .header("x-loom-provider", "deepseek")
                    .body(Body::from(
                        json!({"input":"hi deepseek","voice":"tide","output":"base64"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ds.status(), 200);
        let v_ds: Value =
            serde_json::from_slice(&to_bytes(r_ds.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(
            b64_decode(v_ds["b64_audio"].as_str().unwrap()).unwrap(),
            b"RIFFdemo"
        );

        // GLM speech with extra merge
        let r_glm = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/speech")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        json!({"model":"glm/glm-tts","input":"hello","extra":{"volume":1.5}})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_glm.status(), 200);
        assert_eq!(
            to_bytes(r_glm.into_body(), 1024).await.unwrap().as_ref(),
            b"GLMWAV"
        );

        // MiniMax music + Moonshot 501
        let r_mus = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/music")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        json!({"model":"minimax/music-3.0","prompt":"upbeat jazz"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_mus.status(), 200);
        assert_eq!(
            to_bytes(r_mus.into_body(), 1024).await.unwrap().as_ref(),
            &[0x49, 0x44, 0x33, 0x04]
        );

        let r_ms_501 = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/speech")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .header("x-loom-provider", "moonshot")
                    .body(Body::from(json!({"input":"unsupported"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ms_501.status(), 501);

        // Verify telemetry recorded loom-unified properly and did not pollute billed token columns
        let list = store.requests(&Filter::default()).unwrap();
        let records: Vec<Value> = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| store.request(item["id"].as_str().unwrap()).unwrap())
            .collect();
        assert!(records.iter().any(|r| r["protocol"] == "loom-unified"
            && r["status"] == "success"
            && r["parse_errors"] == 0
            && r["usage"]["input"].is_null()));
        assert!(
            records
                .iter()
                .any(|r| r["error"].as_str() == Some("UPSTREAM_MINIMAX_2061"))
        );
        task.abort();
    }

    #[tokio::test]
    async fn unified_transcriptions_images_embeddings_videos_tasks_and_tools() {
        let mock = Router::new()
            .route(
                "/v1/tools/asr",
                post(|req: Request| async move {
                    let ct = header(req.headers(), "content-type").unwrap().to_string();
                    let boundary = extract_boundary(&ct).unwrap();
                    let body = to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
                    let parts = extract_parts(&body, &boundary).unwrap();
                    assert!(!parts.iter().any(|p| p.name == "model"));
                    assert_eq!(parts[0].name, "file");
                    assert_eq!(parts[0].data, b"WAVDATA");
                    Json(json!({"text":"hello asr","duration_ms":420,"request_id":"asr_1"}))
                }),
            )
            .route(
                "/api/paas/v4/audio/transcriptions",
                post(|req: Request| async move {
                    let ct = header(req.headers(), "content-type").unwrap().to_string();
                    let boundary = extract_boundary(&ct).unwrap();
                    let body = to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
                    let parts = extract_parts(&body, &boundary).unwrap();
                    assert_eq!(parts[0].name, "model");
                    assert_eq!(parts[0].data, b"glm-asr-2512");
                    Json(json!({"text":"glm asr"}))
                }),
            )
            .route(
                "/v1/image_generation",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "image-01");
                    assert_eq!(v["aspect_ratio"], "16:9");
                    assert_eq!(v["response_format"], "base64");
                    Json(json!({
                        "id":"img_1",
                        "data":{"image_base64":["QUJD"]},
                        "metadata":{"success_count":1,"failed_count":0},
                        "base_resp":{"status_code":0,"status_msg":"ok"}
                    }))
                }),
            )
            .route(
                "/v1/embeddings",
                post(|Json(v): Json<Value>| async move {
                    if v["model"] == "embo-01" {
                        assert_eq!(v["texts"], json!(["hello"]));
                        assert_eq!(v["type"], "db");
                        Json(json!({"vectors":[[0.1,0.2]],"total_tokens":4,"base_resp":{"status_code":0}}))
                    } else {
                        assert_eq!(v["model"], "gpt-4.1-mini");
                        assert_eq!(v["input"], "hello");
                        Json(json!({"data":[{"index":0,"embedding":[0.3,0.4]}],"usage":{"prompt_tokens":3,"total_tokens":3}}))
                    }
                }),
            )
            .route(
                "/api/paas/v4/videos/generations",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "cogvideox-3");
                    Json(json!({"id":"task_glm_1","task_status":"PROCESSING"}))
                }),
            )
            .route(
                "/api/paas/v4/async-result/task_glm_1",
                get(|| async {
                    Json(json!({
                        "id":"task_glm_1",
                        "task_status":"SUCCESS",
                        "video_result":[{"url":"https://cdn.example.com/v.mp4","cover_image_url":"https://cdn.example.com/c.jpg"}],
                        "usage":{"prompt_tokens":10,"completion_tokens":20,"total_tokens":30}
                    }))
                }),
            )
            .route(
                "/v1/video_generation",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "MiniMax-Hailuo-2.3");
                    Json(json!({"task_id":"mm_vid_99","base_resp":{"status_code":0}}))
                }),
            )
            .route(
                "/v1/query/video_generation",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    assert_eq!(q.get("task_id").map(String::as_str), Some("mm_vid_99"));
                    Json(json!({"task_id":"mm_vid_99","status":"Success","file_id":"file_99","video_width":1280,"video_height":720,"base_resp":{"status_code":0}}))
                }),
            )
            .route(
                "/v1/tools/search",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["query"], "rust");
                    Json(json!({"results":[{"title":"Rust","url":"https://rust-lang.org","snippet":"lang","rerank_score":0.99}]}))
                }),
            )
            .route(
                "/api/paas/v4/web_search",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["search_query"], "rust");
                    Json(json!({"search_result":[{"title":"GLM Rust","link":"https://example.com","content":"docs","publish_date":"2026-01-01"}]}))
                }),
            )
            .route(
                "/v1/tools/fetch",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["url"], "https://example.com");
                    Json(json!({"title":"Example","content":"# Heading"}))
                }),
            )
            .route(
                "/api/paas/v4/reader",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["return_format"], "text");
                    Json(json!({"reader_result":{"title":"Reader","content":"plain"}}))
                }),
            )
            .route(
                "/v1/tools/ocr",
                post(|req: Request| async move {
                    let ct = header(req.headers(), "content-type").unwrap().to_string();
                    let boundary = extract_boundary(&ct).unwrap();
                    let body = to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
                    let parts = extract_parts(&body, &boundary).unwrap();
                    // Verify strict `purpose` before `file` ordering!
                    assert_eq!(parts.len(), 2);
                    assert_eq!(parts[0].name, "purpose");
                    assert_eq!(parts[0].data, b"rich_layout_recognition");
                    assert_eq!(parts[1].name, "file");
                    assert_eq!(parts[1].data, b"PDFBYTES");
                    Json(json!({"ocr":{"result":"ocr text"},"pages":[{"page":1}],"usage":{"input_tokens":12,"output_tokens":5}}))
                }),
            )
            .route(
                "/api/paas/v4/layout_parsing",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "glm-ocr");
                    assert_eq!(v["file"], "https://example.com/a.pdf");
                    Json(json!({"md_results":"# PDF","layout_details":[{"p":1}],"usage":{"prompt_tokens":8,"completion_tokens":4}}))
                }),
            )
            .route(
                "/v1/tokenizers/estimate-token-count",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "moonshot-v1-8k");
                    Json(json!({"data":{"total_tokens":42}}))
                }),
            )
            .route(
                "/api/paas/v4/tokenizer",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "glm-5");
                    Json(json!({"usage":{"prompt_tokens":11,"total_tokens":11}}))
                }),
            )
            .route(
                "/v1/responses/input_tokens",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "gpt-4.1-mini");
                    assert!(v["input"].is_array());
                    Json(json!({"input_tokens":7}))
                }),
            )
            .route(
                "/anthropic/v1/messages/count_tokens",
                post(|req: Request| async move {
                    assert_eq!(header(req.headers(), "x-api-key"), Some("UPSTREAM_SECRET_KEY"));
                    Json(json!({"input_tokens":15}))
                }),
            );

        let (ovr, task) = spawn_mock(mock).await;
        let (_d, mut app, token) = setup_hub(true);
        app.upstream_override = Some(ovr);
        let store = app.telemetry.clone().unwrap();
        let router = gateway::router(app);

        // 1. Transcriptions (DeepSeek & GLM)
        let (mp_ct, mp_body) = build_multipart(&[
            MultipartPart {
                name: "provider".into(),
                filename: None,
                content_type: None,
                data: b"deepseek".to_vec(),
            },
            MultipartPart {
                name: "file".into(),
                filename: Some("clip.wav".into()),
                content_type: Some("audio/wav".into()),
                data: b"WAVDATA".to_vec(),
            },
        ]);
        let r_asr = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/transcriptions")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", mp_ct)
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(mp_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_asr.status(), 200);
        let v_asr: Value =
            serde_json::from_slice(&to_bytes(r_asr.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(v_asr["text"], "hello asr");

        let (mp_ct2, mp_body2) = build_multipart(&[
            MultipartPart {
                name: "model".into(),
                filename: None,
                content_type: None,
                data: b"glm/glm-asr-2512".to_vec(),
            },
            MultipartPart {
                name: "file".into(),
                filename: Some("clip.wav".into()),
                content_type: Some("audio/wav".into()),
                data: b"WAVDATA".to_vec(),
            },
        ]);
        let r_gasr = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/transcriptions")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", mp_ct2)
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(mp_body2))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_gasr.status(), 200);

        // 2. Images (MiniMax)
        let r_img = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/images")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(json!({"model":"minimax/image-01","prompt":"sunset","size":"16:9","response_format":"b64_json"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_img.status(), 200);
        let v_img: Value =
            serde_json::from_slice(&to_bytes(r_img.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(v_img["images"][0]["b64_json"], "QUJD");

        // 3. Embeddings (MiniMax & OpenAI)
        let r_emb = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/embeddings")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        json!({"model":"minimax/embo-01","input":"hello","input_type":"document"})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_emb.status(), 200);
        let v_emb: Value =
            serde_json::from_slice(&to_bytes(r_emb.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(v_emb["embeddings"][0]["vector"], json!([0.1, 0.2]));

        let r_emb_oai = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/embeddings")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        json!({"model":"openai/gpt-4.1-mini","input":"hello"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_emb_oai.status(), 200);

        // 4. Videos + Unified Tasks (GLM & MiniMax + malformed/mismatch security)
        let r_vid_g = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/videos")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        json!({"model":"glm/cogvideox-3","prompt":"cat"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_vid_g.status(), 200);
        let v_vg: Value =
            serde_json::from_slice(&to_bytes(r_vid_g.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(v_vg["task_id"], "lt1_glm_glm-async_task_glm_1");

        let r_tg = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/u/v1/tasks/lt1_glm_glm-async_task_glm_1")
                    .header("host", "127.0.0.1:4319")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_tg.status(), 200);
        let v_tg: Value =
            serde_json::from_slice(&to_bytes(r_tg.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(v_tg["status"], "succeeded");
        assert_eq!(v_tg["output"]["urls"][0], "https://cdn.example.com/v.mp4");

        let r_vid_m = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/videos")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        json!({"model":"minimax/MiniMax-Hailuo-2.3","prompt":"dog"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_vid_m.status(), 200);
        let v_vm: Value =
            serde_json::from_slice(&to_bytes(r_vid_m.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(v_vm["task_id"], "lt1_minimax_mm-video_mm_vid_99");

        let r_tm = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/u/v1/tasks/lt1_minimax_mm-video_mm_vid_99")
                    .header("host", "127.0.0.1:4319")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_tm.status(), 200);
        let v_tm: Value =
            serde_json::from_slice(&to_bytes(r_tm.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(v_tm["status"], "succeeded");
        assert_eq!(v_tm["output"]["file_id"], "file_99");

        // Task ID injection & provider mismatch rejected
        let r_t_bad = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/u/v1/tasks/lt1_glm_glm-async_foo%3Fbar")
                    .header("host", "127.0.0.1:4319")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_t_bad.status(), 400);

        let r_t_mm = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/u/v1/tasks/lt1_glm_glm-async_task_glm_1")
                    .header("host", "127.0.0.1:4319")
                    .header("authorization", format!("Bearer {token}"))
                    .header("x-loom-provider", "minimax")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_t_mm.status(), 400);

        // 5. Search & Fetch (DeepSeek & GLM)
        for uri in ["/u/v1/search", "/u/v1/fetch"] {
            for (prov, body) in [
                (
                    "deepseek",
                    json!({"query":"rust","url":"https://example.com"}),
                ),
                (
                    "glm",
                    json!({"query":"rust","url":"https://example.com","format":"text"}),
                ),
            ] {
                let r = router
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(uri)
                            .header("host", "127.0.0.1:4319")
                            .header("content-type", "application/json")
                            .header("authorization", format!("Bearer {token}"))
                            .header("x-loom-provider", prov)
                            .body(Body::from(body.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(r.status(), 200);
            }
        }

        // 6. OCR (DeepSeek b64_file JSON -> ordered multipart; GLM layout_parsing)
        let r_ds_ocr = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/ocr")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(json!({"provider":"deepseek","mode":"layout","b64_file":b64_encode(b"PDFBYTES")}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ds_ocr.status(), 200);
        let v_ocr: Value =
            serde_json::from_slice(&to_bytes(r_ds_ocr.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(v_ocr["text"], "ocr text");

        let r_glm_ocr = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/ocr")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(
                        json!({"model":"glm/glm-ocr","url":"https://example.com/a.pdf"})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_glm_ocr.status(), 200);

        // 7. Tokens (Moonshot, GLM, OpenAI, DeepSeek Anthropic count_tokens, Kimi Code 501)
        for (model, expected) in [
            ("moonshot/moonshot-v1-8k", 42u64),
            ("glm/glm-5", 11u64),
            ("openai/gpt-4.1-mini", 7u64),
            ("deepseek/deepseek-flash", 15u64),
        ] {
            let r_tok = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/u/v1/tokens")
                        .header("host", "127.0.0.1:4319")
                        .header("content-type", "application/json")
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::from(
                            json!({"model":model,"messages":[{"role":"user","content":"hi"}]})
                                .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_tok.status(), 200);
            let v_tok: Value =
                serde_json::from_slice(&to_bytes(r_tok.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(v_tok["total_tokens"], expected);
        }

        let r_kimi_tok = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/u/v1/tokens")
                    .header("host", "127.0.0.1:4319")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(json!({"model":"kimi/k3.1-pro","messages":[{"role":"user","content":"hi"}]}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_kimi_tok.status(), 501);

        // Ensure tokenizer estimates did NOT write billed token usage rows
        let rows = store.requests(&Filter::default()).unwrap();
        let moonshot_item = rows["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["model"].as_str() == Some("moonshot/moonshot-v1-8k"))
            .unwrap();
        assert_eq!(moonshot_item["status"], "success");
        assert!(moonshot_item["input"].is_null());

        task.abort();
    }

    #[tokio::test]
    async fn unified_voices_minimax_glm_and_errors() {
        let recorded: Arc<Mutex<Vec<(String, RecordedReq)>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_mm = recorded.clone();
        let rec_glm = recorded.clone();
        let mock = Router::new()
            .route(
                "/v1/get_voice",
                post({
                    move |req: Request| async move {
                        let q = req.uri().query().map(String::from);
                        let body = to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        rec_mm.lock().unwrap().push((
                            "minimax".to_string(),
                            RecordedReq {
                                query: q.clone(),
                                body: body.to_vec(),
                            },
                        ));
                        if q.as_deref() == Some("trigger=2049") {
                            return Json(json!({
                                "base_resp": { "status_code": 2049, "status_msg": "invalid api key" }
                            }))
                            .into_response();
                        }
                        if v["voice_type"] == "system" {
                            return Json(json!({
                                "system_voice": [
                                    {
                                        "voice_id": "Chinese (Mandarin)_News_Anchor",
                                        "voice_name": "News Anchor",
                                        "description": ["Broadcast Mandarin voice", "Clear articulation"],
                                        "created_time": "1970-01-01"
                                    },
                                    {
                                        "voice_id": "English_expressive_narrator",
                                        "voice_name": "Expressive Narrator",
                                        "description": [],
                                        "created_time": "1970-01-01"
                                    }
                                ],
                                "base_resp": { "status_code": 0, "status_msg": "success" }
                            }))
                            .into_response();
                        }
                        Json(json!({
                            "system_voice": [
                                {
                                    "voice_id": "Chinese (Mandarin)_Reliable_Executive",
                                    "voice_name": "Steady Executive",
                                    "description": ["Calm executive tone"],
                                    "created_time": "1970-01-01"
                                }
                            ],
                            "voice_cloning": [
                                {
                                    "voice_id": "clone_voice_1",
                                    "description": [],
                                    "created_time": "2026-01-15"
                                }
                            ],
                            "voice_generation": [
                                {
                                    "voice_id": "ttv_voice_1",
                                    "voice_name": "Designed Voice",
                                    "description": "Warm storyteller",
                                    "created_time": "2026-02-01"
                                }
                            ],
                            "base_resp": { "status_code": 0, "status_msg": "success" }
                        }))
                        .into_response()
                    }
                }),
            )
            .route(
                "/api/paas/v4/voice/list",
                get({
                    move |req: Request| async move {
                        let q = req.uri().query().map(String::from);
                        rec_glm.lock().unwrap().push((
                            "glm".to_string(),
                            RecordedReq {
                                query: q,
                                body: Vec::new(),
                            },
                        ));
                        Json(json!({
                            "voice_list": [
                                {
                                    "voice": "tongtong",
                                    "voice_name": "彤彤",
                                    "voice_type": "OFFICIAL",
                                    "download_url": "https://cdn.bigmodel.cn/tongtong.wav",
                                    "create_time": "2025-01-01 00:00:00"
                                },
                                {
                                    "voice": "voice_clone_001",
                                    "voice_name": "小晴",
                                    "voice_type": "PRIVATE",
                                    "download_url": "https://cdn.bigmodel.cn/xiaoqing.mp3",
                                    "create_time": "2026-03-10 12:30:00"
                                }
                            ]
                        }))
                        .into_response()
                    }
                }),
            );
        let (mock_url, task) = spawn_mock(mock).await;
        let (_d, mut app, token) = setup_hub(false);
        app.upstream_override = Some(mock_url);
        let router = gateway::router(app);

        // 1. MiniMax all voices with GroupId preserved and unified params stripped from upstream query
        let r_mm_all = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/u/v1/voices?provider=minimax&GroupId=g1")
                    .header("host", "127.0.0.1:4319")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_mm_all.status(), 200);
        let v_mm_all: Value =
            serde_json::from_slice(&to_bytes(r_mm_all.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(v_mm_all["provider"], "minimax");
        assert_eq!(v_mm_all["vendor"], "minimax");
        let mm_voices = v_mm_all["voices"].as_array().unwrap();
        assert_eq!(mm_voices.len(), 3);
        assert_eq!(
            mm_voices[0],
            json!({
                "id": "Chinese (Mandarin)_Reliable_Executive",
                "name": "Steady Executive",
                "type": "system",
                "description": "Calm executive tone",
                "created_at": "1970-01-01",
                "preview_url": null
            })
        );
        assert_eq!(
            mm_voices[1],
            json!({
                "id": "clone_voice_1",
                "name": "clone_voice_1",
                "type": "cloned",
                "description": null,
                "created_at": "2026-01-15",
                "preview_url": null
            })
        );
        assert_eq!(
            mm_voices[2],
            json!({
                "id": "ttv_voice_1",
                "name": "Designed Voice",
                "type": "generated",
                "description": "Warm storyteller",
                "created_at": "2026-02-01",
                "preview_url": null
            })
        );

        // 2. MiniMax via x-loom-provider header + type=system + name=anchor
        let r_mm_sys = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/u/v1/voices?type=system&name=anchor")
                    .header("host", "127.0.0.1:4319")
                    .header("authorization", format!("Bearer {token}"))
                    .header("x-loom-provider", "minimax")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_mm_sys.status(), 200);
        let v_mm_sys: Value =
            serde_json::from_slice(&to_bytes(r_mm_sys.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        let sys_voices = v_mm_sys["voices"].as_array().unwrap();
        assert_eq!(sys_voices.len(), 1);
        assert_eq!(sys_voices[0]["id"], "Chinese (Mandarin)_News_Anchor");
        assert_eq!(
            sys_voices[0]["description"],
            "Broadcast Mandarin voice\nClear articulation"
        );

        // 3. MiniMax base_resp 2049 -> 401 UPSTREAM_MINIMAX_2049
        let r_mm_err = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/u/v1/voices?provider=minimax&trigger=2049")
                    .header("host", "127.0.0.1:4319")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_mm_err.status(), 401);
        let v_mm_err: Value =
            serde_json::from_slice(&to_bytes(r_mm_err.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(v_mm_err["error"]["code"], "UPSTREAM_MINIMAX_2049");

        // 4. GLM PaaS v4 with type=cloned and non-ASCII name=小晴
        let r_glm = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/u/v1/voices?provider=glm&type=cloned&name=%E5%B0%8F%E6%99%B4")
                    .header("host", "127.0.0.1:4319")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_glm.status(), 200);
        let v_glm: Value =
            serde_json::from_slice(&to_bytes(r_glm.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(v_glm["provider"], "glm");
        assert_eq!(v_glm["vendor"], "glm");
        let glm_voices = v_glm["voices"].as_array().unwrap();
        assert_eq!(glm_voices.len(), 2);
        assert_eq!(glm_voices[0]["type"], "system");
        assert_eq!(
            glm_voices[1],
            json!({
                "id": "voice_clone_001",
                "name": "小晴",
                "type": "cloned",
                "description": null,
                "created_at": "2026-03-10 12:30:00",
                "preview_url": "https://cdn.bigmodel.cn/xiaoqing.mp3"
            })
        );

        // Verify recorded upstream queries & bodies
        {
            let log = recorded.lock().unwrap();
            assert_eq!(log[0].0, "minimax");
            assert_eq!(log[0].1.query.as_deref(), Some("GroupId=g1"));
            let mm_body_0: Value = serde_json::from_slice(&log[0].1.body).unwrap();
            assert_eq!(mm_body_0, json!({ "voice_type": "all" }));

            assert_eq!(log[1].0, "minimax");
            assert_eq!(log[1].1.query, None);
            let mm_body_1: Value = serde_json::from_slice(&log[1].1.body).unwrap();
            assert_eq!(mm_body_1, json!({ "voice_type": "system" }));

            assert_eq!(log[3].0, "glm");
            assert_eq!(
                log[3].1.query.as_deref(),
                Some("voice_type=PRIVATE&voice_name=%E5%B0%8F%E6%99%B4")
            );
        }

        // 5. Validation & unsupported-provider errors
        let check_err = |uri: &'static str,
                         header_prov: Option<&'static str>,
                         expected_status: u16,
                         expected_code: &'static str| {
            let router = router.clone();
            let token = token.clone();
            async move {
                let mut builder = Request::builder()
                    .uri(uri)
                    .header("host", "127.0.0.1:4319")
                    .header("authorization", format!("Bearer {token}"));
                if let Some(hp) = header_prov {
                    builder = builder.header("x-loom-provider", hp);
                }
                let resp = router
                    .oneshot(builder.body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), expected_status, "uri={uri}");
                let v: Value =
                    serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap())
                        .unwrap();
                assert_eq!(v["error"]["code"], expected_code, "uri={uri}");
            }
        };

        check_err("/u/v1/voices", None, 400, "PROVIDER_REQUIRED").await;
        check_err(
            "/u/v1/voices?provider=minimax",
            Some("glm"),
            400,
            "PROVIDER_MISMATCH",
        )
        .await;
        check_err(
            "/u/v1/voices?provider=minimax&type=bogus",
            None,
            400,
            "INVALID_VOICE_TYPE",
        )
        .await;
        check_err(
            "/u/v1/voices?provider=glm&type=generated",
            None,
            400,
            "INVALID_VOICE_TYPE",
        )
        .await;
        for unsupported in ["glmplan", "openai", "deepseek", "moonshot"] {
            let uri = format!("/u/v1/voices?provider={unsupported}");
            let resp = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(&uri)
                        .header("host", "127.0.0.1:4319")
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), 501, "provider={unsupported}");
            let v: Value =
                serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(v["error"]["code"], "CAPABILITY_NOT_SUPPORTED");
        }

        task.abort();
    }
}
