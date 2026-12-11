use crate::config::{self, Result};
use crate::telemetry::{Flight, Store};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
#[derive(Clone)]
pub struct App {
    pub telemetry: Option<Store>,
    #[cfg(test)]
    pub upstream_override: Option<String>,
    pub dir: PathBuf,
    pub port: u16,
    pub permits: Arc<tokio::sync::Semaphore>,
}
fn err(native: bool, status: u16, code: &str) -> Response {
    err_message(native, status, code, code)
}
fn err_message(native: bool, status: u16, code: &str, message: &str) -> Response {
    let kind = match status {
        401 => "authentication_error",
        403 => "permission_error",
        429 => "rate_limit_error",
        500.. => "api_error",
        _ => "invalid_request_error",
    };
    (
        StatusCode::from_u16(status).unwrap(),
        Json(if native {
            json!({"type":"error","error":{"type":kind,"message":message}})
        } else {
            json!({"error":{"type":"local_hub_error","message":message,"code":code}})
        }),
    )
        .into_response()
}
// Never reflect upstream prose, arbitrary error types, or credential-bearing URLs.
// Only known machine-readable billing categories select a fixed explanation.
pub fn classify_402(body: &Value) -> (&'static str, &'static str) {
    let categories: Vec<&str> = ["/error/type", "/error/code", "/type", "/code"]
        .iter()
        .filter_map(|p| body.pointer(p).and_then(Value::as_str))
        .collect();
    let quota = ["quote_exceeded", "quota_exceeded", "usage_limit_reached"];
    let balance = [
        "insufficient_credit",
        "reject_no_credit",
        "insufficient_balance",
        "insufficient_balance_error",
    ];
    if categories.iter().any(|v| quota.contains(v)) {
        (
            "subscription_quota_exhausted",
            "UPSTREAM_402 [subscription_quota_exhausted]: 上游套餐额度已用尽，请在对应账号查看窗口重置时间。钱包有余额不代表套餐仍有额度。",
        )
    } else if categories.iter().any(|v| balance.contains(v)) {
        (
            "insufficient_credit",
            "UPSTREAM_402 [insufficient_credit]: 当前 Key 对应计费账户余额不足或欠费。请核对 Key 的计费范围，钱包余额与订阅额度分别计算。",
        )
    } else {
        (
            "payment_required",
            "UPSTREAM_402 [payment_required]: 上游返回计费或额度错误，具体原因尚未确认。请在 loom console 的请求详情核对上游错误、账号和 Key 所属通道。",
        )
    }
}
pub fn classify_429(body: &Value) -> Option<(&'static str, &'static str)> {
    let categories: Vec<&str> = ["/error/type", "/error/code", "/type", "/code"]
        .iter()
        .filter_map(|p| body.pointer(p).and_then(Value::as_str))
        .collect();
    if categories.contains(&"insufficient_quota") {
        Some((
            "insufficient_credit",
            "UPSTREAM_429 [insufficient_credit]: 上游账户余额或赠金已用尽（insufficient_quota），请前往对应平台账单页确认余额与计费上限。",
        ))
    } else {
        None
    }
}
fn upstream_error(native: bool, status: u16, body: &Value) -> Response {
    let code = format!("UPSTREAM_{status}");
    if status == 402 {
        let (_, message) = classify_402(body);
        return err_message(native, status, &code, message);
    }
    if status == 429
        && let Some((_, message)) = classify_429(body)
    {
        return err_message(native, status, &code, message);
    }
    err(native, status, &code)
}
pub(crate) fn recorded_error(
    trace: &mut Option<Flight>,
    native: bool,
    status: u16,
    code: &str,
) -> Response {
    if let Some(t) = trace {
        t.fail(status, code);
    }
    err(native, status, code)
}
pub(crate) fn transport_error(
    trace: &mut Option<Flight>,
    native: bool,
    status: u16,
    e: &reqwest::Error,
    proxy_configured: bool,
) -> Response {
    let (category, hint) = crate::network::failure(e);
    if let Some(t) = trace {
        t.error_response(
            json!({"transport_error":{"category":category,"proxy_configured":proxy_configured}}),
        );
        t.fail(status, "UPSTREAM_UNAVAILABLE");
    }
    err_message(
        native,
        status,
        "UPSTREAM_UNAVAILABLE",
        &format!("UPSTREAM_UNAVAILABLE [{category}]: {hint}"),
    )
}
pub(crate) fn build_http_client(
    registry: &Value,
) -> std::result::Result<(reqwest::Client, bool), (&'static str, Option<reqwest::Error>)> {
    let mut builder = crate::network::client_builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600));
    let proxy_configured = registry["proxy"].as_str().is_some_and(|v| !v.is_empty());
    if let Some(proxy) = registry["proxy"].as_str().filter(|v| !v.is_empty()) {
        builder = match reqwest::Proxy::all(proxy) {
            Ok(p) => builder.proxy(p),
            Err(_) => return Err(("PROXY_INVALID", None)),
        };
    }
    match builder.build() {
        Ok(c) => Ok((c, proxy_configured)),
        Err(e) => Err(("UPSTREAM_UNAVAILABLE", Some(e))),
    }
}
pub fn header<'a>(h: &'a HeaderMap, k: &str) -> Option<&'a str> {
    h.get(k).and_then(|v| v.to_str().ok())
}
fn extension_origin(h: &HeaderMap) -> bool {
    header(h, "origin")
        .is_some_and(|o| o.starts_with("chrome-extension://") || o.starts_with("moz-extension://"))
}
pub fn check_loopback_headers(h: &HeaderMap, port: u16) -> bool {
    [format!("127.0.0.1:{port}"), format!("localhost:{port}")]
        .iter()
        .any(|v| Some(v.as_str()) == header(h, "host"))
        && (!h.contains_key("origin") || extension_origin(h))
        && (header(h, "sec-fetch-site") != Some("cross-site") || extension_origin(h))
}
fn equal(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}
pub(crate) fn auth(h: &HeaderMap, key: &str, native: bool) -> bool {
    let raw = header(h, "authorization");
    let bearer = raw.and_then(|s| s.strip_prefix("Bearer "));
    let api = if native { header(h, "x-api-key") } else { None };
    if raw.is_some() && bearer.is_none() {
        return false;
    }
    if bearer.is_some_and(|v| !equal(v, key)) || api.is_some_and(|v| !equal(v, key)) {
        return false;
    }
    bearer.is_some_and(|v| equal(v, key)) || api.is_some_and(|v| equal(v, key))
}
pub fn normalize(v: &mut Value) -> Result<()> {
    if !v["max_tokens"].as_u64().is_some_and(|n| n > 0) {
        return Err("INVALID_MESSAGES_REQUEST".into());
    }
    let msgs = v["messages"].as_array().ok_or("INVALID_MESSAGES_REQUEST")?;
    let blocks = |v: &Value| -> Result<Vec<Value>> {
        if let Some(s) = v.as_str() {
            Ok(vec![json!({"type":"text","text":s})])
        } else {
            v.as_array()
                .cloned()
                .ok_or("INVALID_MESSAGES_REQUEST".into())
        }
    };
    let mut extra = vec![];
    let mut messages = vec![];
    for m in msgs {
        if m["role"] == "system" {
            extra.extend(blocks(&m["content"])?);
        } else {
            if m["role"] != "user" && m["role"] != "assistant" {
                return Err("INVALID_MESSAGES_REQUEST".into());
            }
            if !m["content"].is_string() && !m["content"].as_array().is_some_and(|a| !a.is_empty())
            {
                return Err("INVALID_MESSAGES_REQUEST".into());
            }
            messages.push(m.clone());
        }
    }
    if messages.is_empty() {
        return Err("INVALID_MESSAGES_REQUEST".into());
    }
    if v.get("system").is_some() && !v["system"].is_string() && !v["system"].is_array() {
        return Err("INVALID_MESSAGES_REQUEST".into());
    }
    if !extra.is_empty() {
        let mut system = if v.get("system").is_some() {
            blocks(&v["system"])?
        } else {
            vec![]
        };
        system.extend(extra);
        v["system"] = json!(system);
    }
    v["messages"] = json!(messages);
    Ok(())
}
pub fn router(app: App) -> Router {
    Router::new()
        .route("/health", get(handle))
        .route("/v1/realtime", get(crate::realtime::handle_ws))
        .route(
            "/p/{prefix}/v1/realtime",
            get(crate::realtime::handle_provider_ws),
        )
        .route("/ws/v1/t2a_v2", get(crate::realtime::handle_minimax_tts_ws))
        .route(
            "/p/{prefix}/ws/v1/t2a_v2",
            get(crate::realtime::handle_provider_minimax_tts_ws),
        )
        .route("/u/v1/{*path}", axum::routing::any(crate::unified::handle))
        .fallback(axum::routing::any(handle))
        .with_state(app)
}

#[derive(Debug, PartialEq, Eq)]
enum EndpointKind {
    ModelsList,
    Messages {
        count_tokens: bool,
    },
    ChatCompletions,
    Responses,
    ModelJson {
        proto: &'static str,
        apply_max_tokens: bool,
        model_optional_with_provider: bool,
    },
    ModelMultipart,
    ResourceProxy {
        proto: &'static str,
    },
}

fn is_single_segment(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains('/')
}

fn is_two_segments(s: &str) -> bool {
    let mut parts = s.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(a), Some(b), None) if is_single_segment(a) && is_single_segment(b)
    )
}

pub(crate) fn valid_prefix_str(s: &str) -> bool {
    !s.is_empty()
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn parse_gateway_path(raw: &str) -> std::result::Result<(Option<String>, String), &'static str> {
    let lower = raw.to_ascii_lowercase();
    if raw.contains("..")
        || raw.contains('\\')
        || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
        || lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
    {
        return Err("INVALID_PATH");
    }
    if let Some(rest) = raw.strip_prefix("/p/") {
        let Some((prefix, tail)) = rest.split_once("/v1/") else {
            return Err("ENDPOINT_NOT_SUPPORTED");
        };
        if !valid_prefix_str(prefix) || tail.is_empty() || tail.ends_with('/') {
            return Err("ENDPOINT_NOT_SUPPORTED");
        }
        Ok((Some(prefix.to_string()), tail.to_string()))
    } else if let Some(tail) = raw.strip_prefix("/v1/") {
        if tail.is_empty() || tail.ends_with('/') {
            return Err("ENDPOINT_NOT_SUPPORTED");
        }
        Ok((None, tail.to_string()))
    } else {
        Err("ENDPOINT_NOT_SUPPORTED")
    }
}

fn classify_endpoint(
    method: &str,
    path_prefix: Option<&str>,
    has_provider_header: bool,
    subpath: &str,
) -> Option<EndpointKind> {
    match (method, subpath) {
        ("GET", "models") => {
            if path_prefix.is_none() && !has_provider_header {
                Some(EndpointKind::ModelsList)
            } else {
                Some(EndpointKind::ResourceProxy { proto: "openai" })
            }
        }
        ("GET", s) if s.starts_with("models/") && s.len() > "models/".len() => {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        ("POST", "messages") if path_prefix.is_none() => Some(EndpointKind::Messages {
            count_tokens: false,
        }),
        ("POST", "messages/count_tokens") if path_prefix.is_none() => {
            Some(EndpointKind::Messages { count_tokens: true })
        }
        ("POST", "chat/completions") => Some(EndpointKind::ChatCompletions),
        ("POST", "responses") => Some(EndpointKind::Responses),
        ("POST", "completions" | "beta/completions") => Some(EndpointKind::ModelJson {
            proto: "openai",
            apply_max_tokens: true,
            model_optional_with_provider: false,
        }),
        (
            "POST",
            "embeddings"
            | "images/generations"
            | "audio/speech"
            | "moderations"
            | "videos/generations"
            | "images/generations-async"
            | "layout_parsing"
            | "tokenizer"
            | "rerank"
            | "voice/clone"
            | "t2a_v2"
            | "t2a_async_v2"
            | "voice_clone"
            | "music_generation"
            | "image_generation"
            | "video_generation"
            | "tokenizers/estimate-token-count"
            | "caching",
        ) => Some(EndpointKind::ModelJson {
            proto: "openai",
            apply_max_tokens: false,
            model_optional_with_provider: false,
        }),
        ("POST", "voice_design" | "lyrics_generation" | "video_template_generation") => {
            Some(EndpointKind::ModelJson {
                proto: "openai",
                apply_max_tokens: false,
                model_optional_with_provider: true,
            })
        }
        (
            "POST",
            "realtime/sessions" | "realtime/client_secrets" | "realtime/transcription_sessions",
        ) => Some(EndpointKind::ModelJson {
            proto: "openai-realtime",
            apply_max_tokens: false,
            model_optional_with_provider: true,
        }),
        ("POST", "responses/input_tokens" | "responses/compact") => Some(EndpointKind::ModelJson {
            proto: "openai-responses",
            apply_max_tokens: false,
            model_optional_with_provider: true,
        }),
        (
            "POST",
            "audio/transcriptions" | "audio/translations" | "images/edits" | "images/variations",
        ) => Some(EndpointKind::ModelMultipart),
        ("POST", "realtime/calls") => Some(EndpointKind::ResourceProxy {
            proto: "openai-realtime",
        }),
        // DeepSeek tools (no model field; multipart order preserved by ResourceProxy)
        ("POST", "tools/tts" | "tools/asr" | "tools/ocr" | "tools/search" | "tools/fetch") => {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        // GLM / BigModel & Z.AI non-model resource endpoints
        ("GET", s)
            if s.strip_prefix("async-result/")
                .is_some_and(is_single_segment) =>
        {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        ("GET", s)
            if s.strip_prefix("videos/generations/")
                .is_some_and(is_single_segment) =>
        {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        (
            "POST",
            "web_search"
            | "reader"
            | "files/parser/create"
            | "files/parser/sync"
            | "files/ocr"
            | "voice/delete",
        ) => Some(EndpointKind::ResourceProxy { proto: "openai" }),
        ("GET", "voice/list") => Some(EndpointKind::ResourceProxy { proto: "openai" }),
        ("GET", s)
            if s.strip_prefix("files/parser/result/")
                .is_some_and(is_two_segments) =>
        {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        // MiniMax non-model resource endpoints
        ("POST", "get_voice" | "delete_voice" | "files/upload" | "files/delete") => {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        (
            "GET",
            "files/list"
            | "files/retrieve"
            | "files/retrieve_content"
            | "query/t2a_async_query_v2"
            | "query/video_generation"
            | "query/video_template_generation",
        ) => Some(EndpointKind::ResourceProxy { proto: "openai" }),
        // Kimi / Moonshot caching resource endpoints
        ("GET", "caching") => Some(EndpointKind::ResourceProxy { proto: "openai" }),
        ("GET" | "PATCH" | "DELETE", s)
            if s.strip_prefix("caching/").is_some_and(is_single_segment) =>
        {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        ("GET" | "POST" | "DELETE", "caching/refs/tags") => {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        ("GET" | "POST" | "DELETE", s)
            if s.strip_prefix("caching/refs/tags/")
                .is_some_and(is_single_segment) =>
        {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        ("GET" | "POST", "files") => Some(EndpointKind::ResourceProxy { proto: "openai" }),
        ("GET" | "DELETE", s) if s.strip_prefix("files/").is_some_and(is_single_segment) => {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        ("GET", s)
            if s.strip_prefix("files/")
                .and_then(|r| r.strip_suffix("/content"))
                .is_some_and(is_single_segment) =>
        {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        ("GET" | "POST", "batches") => Some(EndpointKind::ResourceProxy { proto: "openai" }),
        ("GET", s) if s.strip_prefix("batches/").is_some_and(is_single_segment) => {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        ("POST", s)
            if s.strip_prefix("batches/")
                .and_then(|r| r.strip_suffix("/cancel"))
                .is_some_and(is_single_segment) =>
        {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        ("GET" | "DELETE", s) if s.strip_prefix("responses/").is_some_and(is_single_segment) => {
            Some(EndpointKind::ResourceProxy {
                proto: "openai-responses",
            })
        }
        ("POST", s)
            if s.strip_prefix("responses/")
                .and_then(|r| r.strip_suffix("/cancel"))
                .is_some_and(is_single_segment) =>
        {
            Some(EndpointKind::ResourceProxy {
                proto: "openai-responses",
            })
        }
        ("GET", s)
            if s.strip_prefix("responses/")
                .and_then(|r| r.strip_suffix("/input_items"))
                .is_some_and(is_single_segment) =>
        {
            Some(EndpointKind::ResourceProxy {
                proto: "openai-responses",
            })
        }
        ("GET" | "POST" | "DELETE", s)
            if s == "vector_stores"
                || s.starts_with("vector_stores/")
                || s == "uploads"
                || s.starts_with("uploads/")
                || s == "containers"
                || s.starts_with("containers/")
                || s.starts_with("fine_tuning/") =>
        {
            Some(EndpointKind::ResourceProxy { proto: "openai" })
        }
        _ => None,
    }
}

pub(crate) fn build_upstream_url(
    base_url: &str,
    subpath: &str,
    query: Option<&str>,
) -> Result<String> {
    let base = reqwest::Url::parse(base_url)?;
    if !base.username().is_empty() || base.password().is_some() {
        return Err("INVALID_PATH".into());
    }
    let origin = base.origin().ascii_serialization();
    let mut url = if base.host_str() == Some("api.deepseek.com") {
        if subpath == "completions" || subpath == "beta/completions" {
            format!("{origin}/beta/completions")
        } else if subpath.starts_with("tools/") {
            format!("{origin}/v1/{subpath}")
        } else {
            format!("{}/{}", base_url.trim_end_matches('/'), subpath)
        }
    } else {
        format!("{}/{}", base_url.trim_end_matches('/'), subpath)
    };
    if let Some(q) = query.filter(|s| !s.is_empty()) {
        if q.contains('#') || q.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err("INVALID_QUERY".into());
        }
        url.push('?');
        url.push_str(q);
    }
    let parsed = reqwest::Url::parse(&url)?;
    if parsed.scheme() != base.scheme()
        || parsed.host_str() != base.host_str()
        || parsed.port_or_known_default() != base.port_or_known_default()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("INVALID_PATH".into());
    }
    Ok(url)
}

fn model_pointer(subpath: &str, body: &Value) -> &'static str {
    match subpath {
        "realtime/client_secrets" if body.pointer("/session/model").is_some() => "/session/model",
        "realtime/transcription_sessions"
            if body.pointer("/input_audio_transcription/model").is_some() =>
        {
            "/input_audio_transcription/model"
        }
        _ => "/model",
    }
}

fn set_json_pointer(body: &mut Value, ptr: &str, val: Value) {
    match ptr {
        "/session/model" => {
            if let Some(obj) = body.get_mut("session").and_then(Value::as_object_mut) {
                obj.insert("model".into(), val);
            }
        }
        "/input_audio_transcription/model" => {
            if let Some(obj) = body
                .get_mut("input_audio_transcription")
                .and_then(Value::as_object_mut)
            {
                obj.insert("model".into(), val);
            }
        }
        _ => {
            if let Some(obj) = body.as_object_mut() {
                obj.insert("model".into(), val);
            }
        }
    }
}

pub(crate) fn resolve_explicit_provider(
    registry: &Value,
    prefix: &str,
) -> std::result::Result<(String, Value), &'static str> {
    if !valid_prefix_str(prefix) {
        return Err("UNKNOWN_PROVIDER");
    }
    match config::find_provider(registry, prefix) {
        Ok(Some(v)) => Ok(v),
        Ok(None) => Err("UNKNOWN_PROVIDER"),
        Err(_) => Err("REGISTRY_INVALID"),
    }
}

pub(crate) fn resolve_model_route(
    registry: &Value,
    explicit_prefix: Option<&str>,
    raw_model: &str,
) -> std::result::Result<(String, Value, String, String), &'static str> {
    if let Some(prefix) = explicit_prefix {
        let (pid, p) = resolve_explicit_provider(registry, prefix)?;
        let upstream_m = raw_model
            .strip_prefix(&format!("{prefix}/"))
            .unwrap_or(raw_model)
            .to_string();
        if !config::valid_model_id(&upstream_m) {
            return Err("UNKNOWN_MODEL");
        }
        if config::model_disabled(&p, &upstream_m) {
            return Err("MODEL_DISABLED");
        }
        let display = format!("{prefix}/{upstream_m}");
        Ok((pid, p, upstream_m, display))
    } else {
        let Some((prefix, upstream_m)) = raw_model.split_once('/') else {
            return Err("PROVIDER_REQUIRED");
        };
        if !valid_prefix_str(prefix) {
            return Err("UNKNOWN_MODEL");
        }
        let (pid, p) = match config::find_provider(registry, prefix) {
            Ok(Some(v)) => v,
            Ok(None) => return Err("UNKNOWN_MODEL"),
            Err(_) => return Err("REGISTRY_INVALID"),
        };
        if !config::valid_model_id(upstream_m) {
            return Err("UNKNOWN_MODEL");
        }
        if config::model_disabled(&p, upstream_m) {
            return Err("MODEL_DISABLED");
        }
        Ok((pid, p, upstream_m.to_string(), raw_model.to_string()))
    }
}

fn valid_openai_beta(beta: &str) -> bool {
    !beta.is_empty()
        && beta.len() <= 1024
        && beta
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_,.-=".contains(&b))
}

fn build_upstream_url_recorded(
    trace: &mut Option<Flight>,
    native: bool,
    base_url: &str,
    subpath: &str,
    query: Option<&str>,
) -> std::result::Result<String, Box<Response>> {
    build_upstream_url(base_url, subpath, query).map_err(|e| {
        let code = if e.to_string() == "INVALID_QUERY" {
            "INVALID_QUERY"
        } else {
            "INVALID_PATH"
        };
        Box::new(recorded_error(trace, native, 400, code))
    })
}

async fn handle(State(app): State<App>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let req_query = req.uri().query().map(String::from);
    let method = req.method().as_str().to_string();
    let h = req.headers().clone();
    let preliminary_native = path == "/v1/messages"
        || path == "/v1/messages/count_tokens"
        || h.contains_key("anthropic-version")
        || h.contains_key("x-api-key");
    if !check_loopback_headers(&h, app.port) {
        return err(preliminary_native, 403, "LOCAL_CLIENTS_ONLY");
    }
    if path == "/health" && method == "GET" {
        return Json(json!({"ok":true,"service":"local-model-hub","runtime":"rust"}))
            .into_response();
    }

    let (path_prefix, subpath) = match parse_gateway_path(&path) {
        Ok(v) => v,
        Err(code) => {
            let status = if code == "INVALID_PATH" { 400 } else { 404 };
            return err(preliminary_native, status, code);
        }
    };

    let header_prefix = header(&h, "x-loom-provider")
        .map(str::trim)
        .map(String::from);
    let endpoint = match classify_endpoint(
        &method,
        path_prefix.as_deref(),
        header_prefix.is_some(),
        &subpath,
    ) {
        Some(ep) => ep,
        None => return err(preliminary_native, 404, "ENDPOINT_NOT_SUPPORTED"),
    };

    let native = matches!(endpoint, EndpointKind::Messages { .. })
        || (matches!(endpoint, EndpointKind::ModelsList)
            && (h.contains_key("anthropic-version") || h.contains_key("x-api-key")));

    let telemetry_proto = match endpoint {
        EndpointKind::Messages { .. } => Some("anthropic"),
        EndpointKind::Responses => Some("openai-responses"),
        EndpointKind::ModelJson { proto, .. } | EndpointKind::ResourceProxy { proto } => {
            Some(proto)
        }
        EndpointKind::ChatCompletions | EndpointKind::ModelMultipart => Some("openai"),
        EndpointKind::ModelsList => None,
    };

    let mut trace = telemetry_proto.and_then(|proto| {
        app.telemetry
            .clone()
            .map(|store| Flight::start(store, &app.dir, &h, proto))
    });

    let key = match tokio::fs::read_to_string(app.dir.join("hub.key")).await {
        Ok(v) => v,
        Err(_) => return recorded_error(&mut trace, native, 503, "LOCAL_KEY_UNAVAILABLE"),
    };
    if !auth(&h, key.trim(), native) {
        return recorded_error(&mut trace, native, 401, "LOCAL_KEY_REQUIRED");
    }
    if let Some(t) = &mut trace {
        t.stage("authenticated");
    }

    let registry = match config::read(&app.dir.join("providers.json")) {
        Ok(v) => v,
        Err(_) => return recorded_error(&mut trace, native, 503, "REGISTRY_INVALID"),
    };

    if matches!(endpoint, EndpointKind::ModelsList) {
        let models = match config::catalog(&registry) {
            Ok(v) => v,
            Err(_) => return recorded_error(&mut trace, native, 503, "REGISTRY_INVALID"),
        };
        let data: Vec<_> = models
            .iter()
            .filter(|m| !native || config::anthropic(&m.p).ok().flatten().is_some())
            .map(|m| {
                if native {
                    json!({"id":m.id,"type":"model","display_name":m.m["name"],"created_at":"1970-01-01T00:00:00Z"})
                } else {
                    json!({"id":m.id,"object":"model","owned_by":m.p["name"],"name":m.m["name"],"billing":m.p["billing"],"context_window":m.m["contextWindow"],"max_output_tokens":m.m["maxTokens"]})
                }
            })
            .collect();
        return Json(if native {
            json!({"data":data,"has_more":false,"first_id":data.first().map(|v|&v["id"]),"last_id":data.last().map(|v|&v["id"])})
        } else {
            json!({"object":"list","data":data})
        })
        .into_response();
    }

    if let (Some(pp), Some(hp)) = (path_prefix.as_deref(), header_prefix.as_deref())
        && pp != hp
    {
        return recorded_error(&mut trace, native, 400, "PROVIDER_MISMATCH");
    }
    let explicit_prefix = path_prefix.as_deref().or(header_prefix.as_deref());
    if let Some(hp) = header_prefix.as_deref()
        && !valid_prefix_str(hp)
    {
        return recorded_error(&mut trace, native, 400, "UNKNOWN_PROVIDER");
    }

    let permit = if method == "POST" {
        match app.permits.clone().try_acquire_owned() {
            Ok(v) => Some(v),
            Err(_) => return recorded_error(&mut trace, native, 429, "LOCAL_CONCURRENCY_LIMIT"),
        }
    } else {
        None
    };

    enum ForwardBody {
        Json(Value),
        Raw {
            bytes: Vec<u8>,
            content_type: Option<String>,
        },
    }

    let (provider_id, provider, upstream_url, forward_body, streaming) = match endpoint {
        EndpointKind::ModelsList => unreachable!(),
        EndpointKind::Messages { .. } | EndpointKind::ChatCompletions | EndpointKind::Responses => {
            if !header(&h, "content-type").is_some_and(|s| s.starts_with("application/json")) {
                return recorded_error(&mut trace, native, 415, "JSON_REQUIRED");
            }
            let raw = match tokio::time::timeout(
                Duration::from_secs(30),
                to_bytes(req.into_body(), 20 * 1024 * 1024),
            )
            .await
            {
                Ok(Ok(v)) => v,
                _ => {
                    return recorded_error(&mut trace, native, 413, "REQUEST_TOO_LARGE_OR_TIMEOUT");
                }
            };
            let mut body: Value = match serde_json::from_slice(&raw) {
                Ok(v) => v,
                Err(_) => return recorded_error(&mut trace, native, 400, "INVALID_JSON"),
            };
            if let Some(t) = &mut trace {
                t.request_body(&body);
            }

            let count_tokens = matches!(endpoint, EndpointKind::Messages { count_tokens: true });
            let messages = matches!(endpoint, EndpointKind::Messages { .. });
            let responses = matches!(endpoint, EndpointKind::Responses);
            let raw_model = body["model"].as_str().unwrap_or("").to_string();

            let (pid, prov, upstream_model_id, model_cfg): (String, Value, String, Option<Value>) =
                if let Some(prefix) = explicit_prefix {
                    let (pid, prov, up_m, _) =
                        match resolve_model_route(&registry, Some(prefix), &raw_model) {
                            Ok(v) => v,
                            Err(code) => return recorded_error(&mut trace, native, 400, code),
                        };
                    let cfg = match config::find_provider_model(&prov, &up_m) {
                        Ok(v) => v,
                        Err(_) => {
                            return recorded_error(&mut trace, native, 503, "REGISTRY_INVALID");
                        }
                    };
                    (pid, prov, up_m, cfg)
                } else {
                    let models = match config::catalog(&registry) {
                        Ok(v) => v,
                        Err(_) => {
                            return recorded_error(&mut trace, native, 503, "REGISTRY_INVALID");
                        }
                    };
                    let route = match models.iter().find(|m| body["model"] == m.id) {
                        Some(v) => v,
                        None => return recorded_error(&mut trace, native, 400, "UNKNOWN_MODEL"),
                    };
                    let pid = registry["providers"]
                        .as_object()
                        .and_then(|p| p.iter().find(|(_, p)| **p == route.p))
                        .map(|(id, _)| id.clone())
                        .unwrap_or_else(|| "unknown".into());
                    let up_m = route.m["id"].as_str().unwrap_or("").to_string();
                    (pid, route.p.clone(), up_m, Some(route.m.clone()))
                };

            if responses {
                if !body
                    .get("input")
                    .is_some_and(|v| v.is_string() || v.as_array().is_some_and(|a| !a.is_empty()))
                    || body.get("stream").is_some_and(|v| !v.is_boolean())
                {
                    return recorded_error(&mut trace, native, 400, "INVALID_RESPONSES_REQUEST");
                }
            } else if count_tokens {
                if !body["messages"].as_array().is_some_and(|a| !a.is_empty())
                    || body.get("stream").is_some_and(|v| v != false)
                {
                    return recorded_error(&mut trace, native, 400, "INVALID_MESSAGES_REQUEST");
                }
            } else if !body["messages"].as_array().is_some_and(|a| !a.is_empty())
                || body.get("stream").is_some_and(|v| !v.is_boolean())
            {
                return recorded_error(&mut trace, native, 400, "INVALID_CHAT_REQUEST");
            }
            if messages && !count_tokens && normalize(&mut body).is_err() {
                return recorded_error(&mut trace, native, 400, "INVALID_MESSAGES_REQUEST");
            }
            if let Some(t) = &mut trace {
                t.stage("routed");
            }
            let url = if messages {
                let anthropic_url = match config::anthropic(&prov) {
                    Ok(Some(v)) => v,
                    _ => {
                        return recorded_error(
                            &mut trace,
                            native,
                            400,
                            "ANTHROPIC_NOT_SUPPORTED_BY_PROVIDER",
                        );
                    }
                };
                if count_tokens {
                    let count_base = anthropic_url
                        .strip_suffix("/messages")
                        .unwrap_or(&anthropic_url);
                    match build_upstream_url_recorded(
                        &mut trace,
                        native,
                        count_base,
                        "messages/count_tokens",
                        req_query.as_deref(),
                    ) {
                        Ok(u) => u,
                        Err(resp) => return *resp,
                    }
                } else {
                    anthropic_url
                }
            } else {
                match build_upstream_url_recorded(
                    &mut trace,
                    native,
                    prov["baseURL"].as_str().unwrap(),
                    &subpath,
                    req_query.as_deref(),
                ) {
                    Ok(u) => u,
                    Err(resp) => return *resp,
                }
            };

            let ceiling = model_cfg
                .as_ref()
                .map(|m| m["maxTokens"].as_u64().unwrap_or(8192));
            let model_json = model_cfg.unwrap_or(Value::Null);
            if responses {
                if let Some(v) = body.get("max_output_tokens") {
                    let Some(n) = v.as_u64().filter(|n| *n > 0) else {
                        return recorded_error(&mut trace, native, 400, "INVALID_MAX_TOKENS");
                    };
                    let final_n = ceiling.map_or(n, |max| n.min(max));
                    body["max_output_tokens"] = json!(final_n);
                } else if let Some(max) = ceiling {
                    body["max_output_tokens"] = json!(max);
                }
                body["model"] = json!(upstream_model_id);
            } else if count_tokens {
                body["model"] = json!(upstream_model_id);
            } else {
                let requested = if messages {
                    body.get("max_tokens")
                } else {
                    body.get("max_completion_tokens").or(body.get("max_tokens"))
                };
                let resolved_max = match requested {
                    Some(v) => {
                        let Some(n) = v.as_u64().filter(|n| *n > 0) else {
                            return recorded_error(&mut trace, native, 400, "INVALID_MAX_TOKENS");
                        };
                        Some(ceiling.map_or(n, |max| n.min(max)))
                    }
                    None => ceiling,
                };
                if let Some(clamped) = resolved_max {
                    if !messages && config::uses_max_completion_tokens(&prov, &model_json) {
                        body["max_completion_tokens"] = json!(clamped);
                        body.as_object_mut().unwrap().remove("max_tokens");
                    } else {
                        body["max_tokens"] = json!(clamped);
                        body.as_object_mut()
                            .unwrap()
                            .remove("max_completion_tokens");
                    }
                }
                body["model"] = json!(upstream_model_id);
                body.as_object_mut().unwrap().remove("store");
            }
            let streaming = !count_tokens && body["stream"] == true;
            if let Some(t) = &mut trace {
                t.forwarded(&pid, &body);
            }
            (pid, prov, url, ForwardBody::Json(body), streaming)
        }
        EndpointKind::ModelJson {
            apply_max_tokens,
            model_optional_with_provider,
            ..
        } => {
            if !header(&h, "content-type").is_some_and(|s| s.starts_with("application/json")) {
                return recorded_error(&mut trace, native, 415, "JSON_REQUIRED");
            }
            let raw = match tokio::time::timeout(
                Duration::from_secs(30),
                to_bytes(req.into_body(), 20 * 1024 * 1024),
            )
            .await
            {
                Ok(Ok(v)) => v,
                _ => {
                    return recorded_error(&mut trace, native, 413, "REQUEST_TOO_LARGE_OR_TIMEOUT");
                }
            };
            let mut body: Value = match serde_json::from_slice(&raw) {
                Ok(v) => v,
                Err(_) => return recorded_error(&mut trace, native, 400, "INVALID_JSON"),
            };
            if body.get("stream").is_some_and(|v| !v.is_boolean()) {
                return recorded_error(&mut trace, native, 400, "INVALID_JSON");
            }
            if let Some(t) = &mut trace {
                t.request_body(&body);
            }

            let ptr = model_pointer(&subpath, &body);
            let raw_model = body.pointer(ptr).and_then(Value::as_str).map(String::from);

            let (pid, prov, upstream_model_opt) = match raw_model {
                Some(ref rm) if !rm.trim().is_empty() => {
                    let (pid, prov, up_m, _) =
                        match resolve_model_route(&registry, explicit_prefix, rm.trim()) {
                            Ok(v) => v,
                            Err(code) => return recorded_error(&mut trace, native, 400, code),
                        };
                    set_json_pointer(&mut body, ptr, json!(up_m));
                    (pid, prov, Some(up_m))
                }
                _ if model_optional_with_provider => {
                    let Some(prefix) = explicit_prefix else {
                        return recorded_error(&mut trace, native, 400, "PROVIDER_REQUIRED");
                    };
                    let (pid, prov) = match resolve_explicit_provider(&registry, prefix) {
                        Ok(v) => v,
                        Err(code) => return recorded_error(&mut trace, native, 400, code),
                    };
                    (pid, prov, None)
                }
                _ => {
                    return recorded_error(&mut trace, native, 400, "UNKNOWN_MODEL");
                }
            };

            if apply_max_tokens
                && let Some(ref up_m) = upstream_model_opt
                && let Ok(Some(cfg)) = config::find_provider_model(&prov, up_m)
            {
                let max = cfg["maxTokens"].as_u64().unwrap_or(8192);
                if let Some(v) = body.get("max_tokens") {
                    let Some(n) = v.as_u64().filter(|n| *n > 0) else {
                        return recorded_error(&mut trace, native, 400, "INVALID_MAX_TOKENS");
                    };
                    body["max_tokens"] = json!(n.min(max));
                }
            }

            if let Some(t) = &mut trace {
                t.stage("routed");
                t.forwarded(&pid, &body);
            }
            let url = match build_upstream_url_recorded(
                &mut trace,
                native,
                prov["baseURL"].as_str().unwrap(),
                &subpath,
                req_query.as_deref(),
            ) {
                Ok(u) => u,
                Err(resp) => return *resp,
            };
            let streaming = body["stream"] == true;
            (pid, prov, url, ForwardBody::Json(body), streaming)
        }
        EndpointKind::ModelMultipart => {
            let ct = header(&h, "content-type").unwrap_or("").to_string();
            let Some(boundary) = crate::multipart::extract_boundary(&ct) else {
                return recorded_error(&mut trace, native, 415, "MULTIPART_REQUIRED");
            };
            let raw = match tokio::time::timeout(
                Duration::from_secs(60),
                to_bytes(req.into_body(), 25 * 1024 * 1024),
            )
            .await
            {
                Ok(Ok(v)) => v,
                _ => {
                    return recorded_error(&mut trace, native, 413, "REQUEST_TOO_LARGE_OR_TIMEOUT");
                }
            };

            let mut resolved: Option<(String, Value, String)> = None;
            let mut route_err: Option<&'static str> = None;
            let rewritten = match crate::multipart::rewrite_model(&raw, &boundary, |orig| {
                match resolve_model_route(&registry, explicit_prefix, orig) {
                    Ok((pid, prov, up_m, disp)) => {
                        resolved = Some((pid, prov, disp));
                        Ok(up_m)
                    }
                    Err(code) => {
                        route_err = Some(code);
                        Err(code.into())
                    }
                }
            }) {
                Ok(r) => r,
                Err(_) => {
                    return recorded_error(
                        &mut trace,
                        native,
                        400,
                        route_err.unwrap_or("INVALID_MULTIPART"),
                    );
                }
            };

            let Some((pid, prov, display_model)) = resolved else {
                return recorded_error(&mut trace, native, 400, "UNKNOWN_MODEL");
            };
            let streaming = rewritten.summary["fields"]["stream"]
                .as_str()
                .is_some_and(|s| s == "true");
            if let Some(t) = &mut trace {
                t.set_model_and_meta(Some(&display_model), rewritten.summary.clone(), streaming);
                t.stage("routed");
                t.forwarded(&pid, &rewritten.summary);
            }
            let url = match build_upstream_url_recorded(
                &mut trace,
                native,
                prov["baseURL"].as_str().unwrap(),
                &subpath,
                req_query.as_deref(),
            ) {
                Ok(u) => u,
                Err(resp) => return *resp,
            };
            (
                pid,
                prov,
                url,
                ForwardBody::Raw {
                    bytes: rewritten.body,
                    content_type: Some(ct),
                },
                streaming,
            )
        }
        EndpointKind::ResourceProxy { .. } => {
            let Some(prefix) = explicit_prefix else {
                return recorded_error(&mut trace, native, 400, "PROVIDER_REQUIRED");
            };
            let (pid, prov) = match resolve_explicit_provider(&registry, prefix) {
                Ok(v) => v,
                Err(code) => return recorded_error(&mut trace, native, 400, code),
            };
            let raw = match tokio::time::timeout(
                Duration::from_secs(60),
                to_bytes(req.into_body(), 25 * 1024 * 1024),
            )
            .await
            {
                Ok(Ok(v)) => v,
                _ => {
                    return recorded_error(&mut trace, native, 413, "REQUEST_TOO_LARGE_OR_TIMEOUT");
                }
            };
            let req_ct = header(&h, "content-type").map(String::from);
            let meta = if let Some(boundary) = req_ct
                .as_deref()
                .and_then(crate::multipart::extract_boundary)
            {
                crate::multipart::summarize(&raw, &boundary)
            } else if req_ct
                .as_deref()
                .is_some_and(|s| s.starts_with("application/json"))
                && !raw.is_empty()
            {
                serde_json::from_slice::<Value>(&raw).unwrap_or_else(
                    |_| json!({"method": method, "path": subpath, "bytes": raw.len()}),
                )
            } else {
                json!({"method": method, "path": subpath, "query": req_query, "bytes": raw.len()})
            };
            if let Some(t) = &mut trace {
                t.set_model_and_meta(None, meta.clone(), false);
                t.stage("routed");
                t.forwarded(&pid, &meta);
            }
            let url = match build_upstream_url_recorded(
                &mut trace,
                native,
                prov["baseURL"].as_str().unwrap(),
                &subpath,
                req_query.as_deref(),
            ) {
                Ok(u) => u,
                Err(resp) => return *resp,
            };
            (
                pid,
                prov,
                url,
                ForwardBody::Raw {
                    bytes: raw.to_vec(),
                    content_type: req_ct,
                },
                false,
            )
        }
    };

    #[cfg(test)]
    let url = match &app.upstream_override {
        Some(ovr) => {
            if let Some(q) = req_query.as_deref().filter(|s| !s.is_empty()) {
                format!("{ovr}?{q}")
            } else {
                ovr.clone()
            }
        }
        None => upstream_url,
    };
    #[cfg(not(test))]
    let url = upstream_url;

    let _ = &provider_id;
    let upstream_key = match tokio::fs::read_to_string(provider["keyFile"].as_str().unwrap()).await
    {
        Ok(v) => v,
        Err(_) => return recorded_error(&mut trace, native, 503, "PROVIDER_KEY_UNAVAILABLE"),
    };
    if config::validate_bailian_plan_key(
        provider["baseURL"].as_str().unwrap_or_default(),
        &upstream_key,
    )
    .is_err()
    {
        return recorded_error(&mut trace, native, 400, "BAILIAN_KEY_PLAN_MISMATCH");
    }
    let (client, proxy_configured) = match build_http_client(&registry) {
        Ok(v) => v,
        Err((code, None)) => return recorded_error(&mut trace, native, 503, code),
        Err((_, Some(e))) => {
            return transport_error(
                &mut trace,
                native,
                503,
                &e,
                registry["proxy"].as_str().is_some_and(|v| !v.is_empty()),
            );
        }
    };

    let messages = matches!(endpoint, EndpointKind::Messages { .. });
    let native_api_key = messages && !config::anthropic_bearer(&provider);
    let req_method = match method.as_str() {
        "GET" => reqwest::Method::GET,
        "DELETE" => reqwest::Method::DELETE,
        "PATCH" => reqwest::Method::PATCH,
        _ => reqwest::Method::POST,
    };
    let mut request = client.request(req_method, url).header(
        if native_api_key {
            "x-api-key"
        } else {
            "authorization"
        },
        if native_api_key {
            upstream_key.trim().to_string()
        } else {
            format!("Bearer {}", upstream_key.trim())
        },
    );
    match forward_body {
        ForwardBody::Json(v) => {
            request = request.json(&v);
        }
        ForwardBody::Raw {
            bytes,
            content_type,
        } => {
            if !bytes.is_empty() {
                if let Some(ct) = content_type {
                    request = request.header("content-type", ct);
                }
                request = request.body(bytes);
            } else if method == "POST"
                && let Some(ct) = content_type
            {
                request = request.header("content-type", ct);
            }
        }
    }
    if messages {
        let version = header(&h, "anthropic-version").unwrap_or("2023-06-01");
        if version != "2023-06-01" {
            return recorded_error(&mut trace, native, 400, "INVALID_ANTHROPIC_HEADERS");
        }
        request = request.header("anthropic-version", version);
        if let Some(beta) = header(&h, "anthropic-beta") {
            if beta.len() > 1024
                || beta.is_empty()
                || !beta
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_,.-".contains(&b))
            {
                return recorded_error(&mut trace, native, 400, "INVALID_ANTHROPIC_HEADERS");
            }
            request = request.header("anthropic-beta", beta);
        }
    } else if let Some(beta) = header(&h, "openai-beta") {
        if !valid_openai_beta(beta) {
            return recorded_error(&mut trace, native, 400, "INVALID_OPENAI_HEADERS");
        }
        request = request.header("openai-beta", beta);
    }

    if let Some(t) = &mut trace {
        t.stage("dispatch");
    }
    let mut response = match request.send().await {
        Ok(v) => v,
        Err(e) => return transport_error(&mut trace, native, 502, &e, proxy_configured),
    };
    if let Some(t) = &mut trace {
        t.headers(response.status().as_u16());
    }
    if !response.status().is_success() {
        let s = response.status().as_u16();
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
        if let Some(t) = &mut trace {
            t.error_response(json!({"upstream_error":upstream,"client_error":format!("UPSTREAM_{s}"),"error_body_incomplete":read.is_err()||bytes.len()>=16384}));
            t.fail(s, &format!("UPSTREAM_{s}"));
        }
        return upstream_error(native, s, &upstream);
    }

    let upstream_status = response.status();
    let fallback_ct = if streaming {
        "text/event-stream; charset=utf-8"
    } else {
        "application/json; charset=utf-8"
    };
    let response_ct = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or(fallback_ct)
        .to_string();
    if let Some(t) = &mut trace {
        t.response_content_type(&response_ct);
    }
    let request_id = trace
        .as_ref()
        .map(|t| t.record.id.clone())
        .unwrap_or_default();
    let mut bytes = response.bytes_stream();
    let stream = async_stream::stream! {
        let _permit=permit;
        let mut trace=trace;
        let mut total=0usize;
        while let Some(chunk)=bytes.next().await {
            match chunk {
                Ok(chunk)=> {
                    total+=chunk.len();
                    if total>64*1024*1024 {
                        if let Some(t)=&mut trace {t.finish(Some("RESPONSE_SIZE_LIMIT"));}
                        yield Err(std::io::Error::other("response too large"));break;
                    }
                    if let Some(t)=&mut trace {t.chunk(&chunk);}
                    yield Ok(chunk);
                },
                Err(_)=> {
                    if let Some(t)=&mut trace {t.finish(Some("UPSTREAM_STREAM_ERROR"));}
                    yield Err(std::io::Error::other("upstream stream failed"));break;
                }
            }
        }
        if let Some(t)=&mut trace {t.finish(None);}
    };
    Response::builder()
        .status(upstream_status)
        .header("x-loom-request-id", request_id)
        .header("content-type", response_ct)
        .header("cache-control", "no-store")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(stream))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use tower::ServiceExt;
    #[tokio::test]
    async fn transport_failure_keeps_502_protocol_and_only_records_safe_categories() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let e = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{address}/?key=PRIVATE_TRANSPORT_FIXTURE"))
            .send()
            .await
            .unwrap_err();
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let store = Store::open(d.path()).unwrap();
        for native in [false, true] {
            let mut trace = Some(Flight::start(
                store.clone(),
                d.path(),
                &HeaderMap::new(),
                if native { "anthropic" } else { "openai" },
            ));
            let id = trace.as_ref().unwrap().record.id.clone();
            let response = transport_error(&mut trace, native, 502, &e, true);
            assert_eq!(response.status(), 502);
            let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(text.contains("connect_failed") && text.contains("UPSTREAM_UNAVAILABLE"));
            assert!(
                !text.contains("PRIVATE_TRANSPORT_FIXTURE") && !text.contains(&address.to_string())
            );
            let detail = store.request(&id).unwrap();
            assert_eq!(
                detail["response"]["transport_error"]["category"],
                "connect_failed"
            );
            assert_eq!(
                detail["response"]["transport_error"]["proxy_configured"],
                true
            );
            assert!(!detail.to_string().contains("PRIVATE_TRANSPORT_FIXTURE"));
        }
    }
    #[tokio::test]
    async fn billing_errors_keep_protocol_status_and_never_echo_upstream_secrets() {
        for native in [false, true] {
            for (kind, expected) in [
                ("quote_exceeded", "subscription_quota_exhausted"),
                ("reject_no_credit", "insufficient_credit"),
                ("fixture-private-type", "payment_required"),
            ] {
                let response = upstream_error(
                    native,
                    402,
                    &json!({"error":{"type":kind,"message":"Bearer sk-fixture-private-secret https://private.example/?api_key=fixture-private-secret"}}),
                );
                assert_eq!(response.status(), 402);
                let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
                let text = String::from_utf8(bytes.to_vec()).unwrap();
                assert!(!text.contains("fixture-private") && !text.contains("private.example"));
                let v: Value = serde_json::from_slice(&bytes).unwrap();
                assert!(v["error"]["message"].as_str().unwrap().contains(expected));
                assert!(
                    v["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("UPSTREAM_402")
                );
                if native {
                    assert_eq!(v["type"], "error");
                } else {
                    assert_eq!(v["error"]["code"], "UPSTREAM_402");
                }
            }
        }
    }
    #[tokio::test]
    async fn billing_cause_is_available_without_body_capture_or_telemetry() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let keyfile = d.path().join("upstream.key");
        config::write(&keyfile, b"UPSTREAM_FIXTURE").unwrap();
        config::write(&d.path().join("providers.json"), &serde_json::to_vec(&json!({"proxy":"","providers":{"test":{"enabled":true,"prefix":"test","name":"Test","baseURL":"https://example.invalid/v1","anthropicBaseURL":"https://example.invalid","keyFile":keyfile,"models":[{"id":"coder","maxTokens":64}]}}})).unwrap()).unwrap();
        let upstream = Router::new().fallback(post(|| async {
            (
                StatusCode::PAYMENT_REQUIRED,
                Json(json!({"error":{"type":"quote_exceeded","message":"UPSTREAM_FIXTURE"}})),
            )
        }));
        let bind = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = bind.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(bind, upstream).await.unwrap() });
        let app = router(App {
            telemetry: None,
            upstream_override: Some(format!("http://{addr}/")),
            dir: d.path().into(),
            port: 4319,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        let token = std::fs::read_to_string(d.path().join("hub.key")).unwrap();
        for uri in ["/v1/chat/completions", "/v1/messages"] {
            let req = Request::builder().method("POST").uri(uri).header("host","localhost:4319").header("content-type","application/json").header("authorization",format!("Bearer {}",token.trim())).body(Body::from(json!({"model":"test/coder","max_tokens":32,"messages":[{"role":"user","content":"fixture"}]}).to_string())).unwrap();
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), 402);
            let text = String::from_utf8(
                to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(text.contains("subscription_quota_exhausted"));
            assert!(!text.contains("UPSTREAM_FIXTURE") && !text.contains(token.trim()));
        }
        task.abort();
    }
    #[test]
    fn conflicting_keys_fail() {
        let mut h = HeaderMap::new();
        h.insert("x-api-key", "fixture".parse().unwrap());
        assert!(auth(&h, "fixture", true));
        h.insert("authorization", "Bearer other".parse().unwrap());
        assert!(!auth(&h, "fixture", true));
    }
    #[test]
    fn native_blocks_preserved() {
        let mut b = json!({"max_tokens":12,"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"test","content":"ok"}]},{"role":"system","content":"policy"}],"thinking":{"type":"adaptive"}});
        normalize(&mut b).unwrap();
        assert_eq!(b["system"][0]["text"], "policy");
        assert_eq!(b["thinking"]["type"], "adaptive");
        assert_eq!(b["messages"].as_array().unwrap().len(), 1);
    }
    #[tokio::test]
    async fn loopback_auth_catalog_reload() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let app = router(App {
            telemetry: None,
            upstream_override: None,
            dir: d.path().into(),
            port: 4319,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        let req = |uri, host| {
            axum::http::Request::builder()
                .uri(uri)
                .header("host", host)
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            app.clone()
                .oneshot(req("/health", "evil:4319"))
                .await
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            app.clone()
                .oneshot(req("/health", "localhost:4319"))
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            app.oneshot(req("/v1/models", "localhost:4319"))
                .await
                .unwrap()
                .status(),
            401
        );
    }
    #[tokio::test]
    async fn bailian_token_plan_routes_both_protocols_with_the_same_isolated_key() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let keyfile = d.path().join("upstream.key");
        config::write(&keyfile, b"sk-sp-UPSTREAM_FIXTURE").unwrap();
        let provider = json!({"prefix":"qwen-token","enabled":true,
            "baseURL":config::BAILIAN_TOKEN_PLAN,"keyFile":keyfile,"models":[]});
        let coding_key = d.path().join("coding.key");
        config::write(&coding_key, b"sk-sp-CODING_FIXTURE").unwrap();
        config::save(
            &d.path().join("providers.json"),
            &json!({"providers":{
                "local-qwen-token":provider,
                "local-qwen-coding":{"prefix":"qwen-coding","enabled":true,
                    "baseURL":"https://coding.dashscope.aliyuncs.com/v1",
                    "keyFile":coding_key,"models":[]}
            }}),
        )
        .unwrap();
        assert_eq!(
            build_upstream_url(config::BAILIAN_TOKEN_PLAN, "chat/completions", None).unwrap(),
            "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/chat/completions"
        );
        assert_eq!(
            config::anthropic(&provider).unwrap().unwrap(),
            "https://token-plan.cn-beijing.maas.aliyuncs.com/apps/anthropic/v1/messages"
        );
        let upstream = Router::new().route(
            "/",
            post(|h: HeaderMap, Json(v): Json<Value>| async move {
                let want_key = match v["model"].as_str() {
                    Some("qwen4-max") => "Bearer sk-sp-UPSTREAM_FIXTURE",
                    Some("qwen3.7-plus") => "Bearer sk-sp-CODING_FIXTURE",
                    _ => panic!("unexpected fixture model"),
                };
                assert_eq!(header(&h, "authorization"), Some(want_key));
                assert_eq!(header(&h, "x-api-key"), None);
                assert_eq!(v["max_tokens"], 256);
                Json(json!({"id":"fixture"}))
            }),
        );
        let bind = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = bind.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(bind, upstream).await.unwrap() });
        let app = router(App {
            telemetry: None,
            upstream_override: Some(format!("http://{addr}/")),
            dir: d.path().into(),
            port: 4319,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        let token = std::fs::read_to_string(d.path().join("hub.key")).unwrap();
        let req = |uri: &str, model: &str| {
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("host", "localhost:4319")
                .header("authorization", format!("Bearer {}", token.trim()))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model":model,"input":"fixture",
                "messages":[{"role":"user","content":"fixture"}],"max_tokens":256})
                    .to_string(),
                ))
                .unwrap()
        };
        for uri in ["/v1/chat/completions", "/v1/messages"] {
            assert_eq!(
                app.clone()
                    .oneshot(req(uri, "qwen-token/qwen4-max"))
                    .await
                    .unwrap()
                    .status(),
                200
            );
        }
        assert_eq!(
            app.clone()
                .oneshot(req("/u/v1/speech", "qwen-token/qwen4-max"))
                .await
                .unwrap()
                .status(),
            501
        );
        assert_eq!(
            app.clone()
                .oneshot(req("/v1/chat/completions", "qwen-coding/qwen3.7-plus"))
                .await
                .unwrap()
                .status(),
            200
        );
        config::write(&keyfile, b"sk-ORDINARY_FIXTURE").unwrap();
        assert_eq!(
            app.oneshot(req("/v1/chat/completions", "qwen-token/qwen4-max"))
                .await
                .unwrap()
                .status(),
            400
        );
        task.abort();
    }

    #[tokio::test]
    async fn compatible_catalog_routes_namespaced_models_without_leaking_hub_auth() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let keyfile = d.path().join("upstream.key");
        config::write(&keyfile, b"UPSTREAM_FIXTURE").unwrap();
        config::save(
            &d.path().join("providers.json"),
            &json!({"providers":{"local-router":{
                "prefix":"router","enabled":true,"baseURL":"https://openrouter.ai/api/v1",
                "keyFile":keyfile,"models":[]
            }}}),
        )
        .unwrap();
        let upstream = Router::new().route(
            "/",
            post(|h: HeaderMap, Json(v): Json<Value>| async move {
                assert_eq!(header(&h, "authorization"), Some("Bearer UPSTREAM_FIXTURE"));
                assert_eq!(v["model"], "anthropic/claude-opus-5.5");
                assert_eq!(v["messages"][0]["content"], "fixture");
                assert!(v["tools"].is_array());
                Json(json!({"id":"fixture","choices":[]}))
            }),
        );
        let bind = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = bind.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(bind, upstream).await.unwrap() });
        let app = router(App {
            telemetry: None,
            upstream_override: Some(format!("http://{addr}/")),
            dir: d.path().into(),
            port: 4319,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        let token = std::fs::read_to_string(d.path().join("hub.key")).unwrap();
        for (uri, body) in [
            (
                "/v1/chat/completions",
                json!({"model":"router/anthropic/claude-opus-5.5",
                "messages":[{"role":"user","content":"fixture"}],
                "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]}),
            ),
            (
                "/u/v1/speech",
                json!({"model":"router/anthropic/claude-opus-5.5","input":"fixture"}),
            ),
        ] {
            let req = Request::builder()
                .method("POST")
                .uri(uri)
                .header("host", "localhost:4319")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token.trim()))
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                response.status(),
                if uri.starts_with("/u/") { 501 } else { 200 }
            );
        }
        task.abort();
    }

    #[tokio::test]
    async fn forwards_native_sse_and_thinking_with_local_auth_isolation() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let keyfile = d.path().join("upstream.key");
        config::write(&keyfile, b"UPSTREAM_FIXTURE").unwrap();
        config::save(&d.path().join("providers.json"),&json!({"proxy":"","providers":{"local-test":{"prefix":"test","name":"Test","enabled":true,"baseURL":"https://provider.invalid/v1","anthropicBaseURL":"https://provider.invalid/anthropic","keyFile":keyfile,"models":[{"id":"coder","name":"Coder","maxTokens":64}]}}})).unwrap();
        let gate = Arc::new(tokio::sync::Notify::new());
        let g = gate.clone();
        let upstream=Router::new().route("/",post(move |h:HeaderMap,Json(v):Json<Value>|{let g=g.clone();async move{
            assert_eq!(header(&h,"x-api-key"),Some("UPSTREAM_FIXTURE"));assert!(!h.contains_key("authorization"));
            assert_eq!(v["model"],"coder");assert_eq!(v["max_tokens"],64);assert_eq!(v["output_config"]["effort"],"high");assert_eq!(v["thinking"]["type"],"adaptive");
            let stream=async_stream::stream!{yield Ok::<_,std::io::Error>("event: message_start\ndata: {}\n\n");g.notified().await;yield Ok("event: message_stop\ndata: {}\n\n");};
            Response::builder().header("content-type","text/event-stream").body(Body::from_stream(stream)).unwrap()
        }}));
        let bind = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = bind.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(bind, upstream).await.unwrap() });
        let app = router(App {
            telemetry: None,
            upstream_override: Some(format!("http://{addr}/")),
            dir: d.path().into(),
            port: 4319,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        let token = std::fs::read_to_string(d.path().join("hub.key")).unwrap();
        let req=axum::http::Request::builder().method("POST").uri("/v1/messages").header("host","localhost:4319").header("content-type","application/json").header("x-api-key",token.trim()).body(Body::from(json!({"model":"test/coder","max_tokens":128,"stream":true,"messages":[{"role":"user","content":"fixture"}],"thinking":{"type":"adaptive"},"output_config":{"effort":"high"}}).to_string())).unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), 200);
        let mut stream = response.into_body().into_data_stream();
        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&first).contains("message_start"));
        gate.notify_one();
        let tail = stream.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&tail).contains("message_stop"));
        task.abort();
    }
    #[tokio::test]
    async fn longcat_uses_bearer_for_both_protocols_and_preserves_thinking() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let keyfile = d.path().join("upstream.key");
        config::write(&keyfile, b"LONGCAT_FIXTURE").unwrap();
        config::save(&d.path().join("providers.json"), &json!({"providers":{"custom-name":{"prefix":"meituan","enabled":true,"baseURL":"https://api.longcat.chat/openai/v1","keyFile":keyfile,"models":[{"id":"LongCat-2.5","maxTokens":128}]}}})).unwrap();
        let upstream = Router::new().route(
            "/",
            post(|h: HeaderMap, Json(v): Json<Value>| async move {
                assert_eq!(header(&h, "authorization"), Some("Bearer LONGCAT_FIXTURE"));
                assert!(!h.contains_key("x-api-key"));
                assert_eq!(v["model"], "LongCat-2.5");
                assert_eq!(v["thinking"]["type"], "disabled");
                assert_eq!(v["thinking_budget"], 64);
                assert_eq!(v["max_tokens"], 128);
                assert!(v.get("reasoning_effort").is_none());
                Json(json!({"id":"fixture","usage":{"input_tokens":1,"output_tokens":1}}))
            }),
        );
        let bind = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = bind.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(bind, upstream).await.unwrap() });
        let token = std::fs::read_to_string(d.path().join("hub.key")).unwrap();
        for (path, auth, value) in [
            (
                "/v1/chat/completions",
                "authorization",
                format!("Bearer {}", token.trim()),
            ),
            ("/v1/messages", "x-api-key", token.trim().to_owned()),
        ] {
            let app = router(App {
                telemetry: None,
                upstream_override: Some(format!("http://{address}/")),
                dir: d.path().into(),
                port: 4319,
                permits: Arc::new(tokio::sync::Semaphore::new(8)),
            });
            let req = axum::http::Request::builder().method("POST").uri(path).header("host","localhost:4319").header("content-type","application/json").header(auth,value).body(Body::from(json!({"model":"meituan/LongCat-2.5","max_tokens":256,"messages":[{"role":"user","content":"fixture"}],"thinking":{"type":"disabled"},"thinking_budget":64}).to_string())).unwrap();
            let response = app.oneshot(req).await.unwrap();
            assert_eq!(response.status(), 200);
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            assert!(!String::from_utf8_lossy(&body).contains("LONGCAT_FIXTURE"));
        }
        task.abort();
    }
    #[tokio::test]
    async fn observes_real_stream_without_altering_bytes_and_keeps_usage_tail() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let keyfile = d.path().join("upstream.key");
        config::write(&keyfile, b"UPSTREAM_FIXTURE").unwrap();
        config::save(&d.path().join("providers.json"),&json!({"providers":{"local-test":{"prefix":"test","name":"Test","enabled":true,"baseURL":"https://provider.invalid/v1","keyFile":keyfile,"models":[{"id":"coder","maxTokens":128}]}}})).unwrap();
        let wire = "data: {\"id\":\"response_fixture\",\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":80}}}\n\ndata: [DONE]\n\n";
        let upstream = Router::new().route(
            "/",
            post(move |h: HeaderMap| async move {
                assert_eq!(header(&h, "authorization"), Some("Bearer UPSTREAM_FIXTURE"));
                assert!(!h.contains_key("x-loom-session-id"));
                let parts = wire
                    .as_bytes()
                    .chunks(3)
                    .map(|v| Ok::<_, std::io::Error>(axum::body::Bytes::copy_from_slice(v)))
                    .collect::<Vec<_>>();
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(futures_util::stream::iter(parts)))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let store = Store::open(d.path()).unwrap();
        let app = router(App {
            telemetry: Some(store.clone()),
            upstream_override: Some(format!("http://{addr}/")),
            dir: d.path().into(),
            port: 4319,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        let key = std::fs::read_to_string(d.path().join("hub.key")).unwrap();
        let req=Request::builder().method("POST").uri("/v1/chat/completions").header("host","127.0.0.1:4319").header("content-type","application/json").header("authorization",format!("Bearer {}",key.trim())).header("x-loom-harness","pi").header("x-loom-session-id","pi_fixture").body(Body::from(json!({"model":"test/coder","messages":[{"role":"user","content":"hello"}],"stream":true}).to_string())).unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), 200);
        let id = response.headers()["x-loom-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(&bytes[..], wire.as_bytes());
        let saved = store.request(&id).unwrap();
        assert_eq!(saved["status"], "success");
        assert_eq!(saved["session"], "pi:pi_fixture");
        assert_eq!(saved["provider"], "local-test");
        assert_eq!(saved["usage"]["input"], 100);
        assert_eq!(saved["usage"]["cache_read"], 80);
        assert!(saved["ttft_ms"].is_number());
        assert!(
            !serde_json::to_string(&saved)
                .unwrap()
                .contains("UPSTREAM_FIXTURE")
        );
        server.abort();
    }
    #[tokio::test]
    async fn browser_extension_origins_allowed_with_local_key_while_web_origins_rejected() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let app = router(App {
            telemetry: None,
            upstream_override: None,
            dir: d.path().into(),
            port: 4319,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        let key = std::fs::read_to_string(d.path().join("hub.key")).unwrap();
        let bearer = format!("Bearer {}", key.trim());

        for origin in ["https://evil.example", "http://localhost:3000"] {
            let req = Request::builder()
                .method("GET")
                .uri("/v1/models")
                .header("host", "127.0.0.1:4319")
                .header("origin", origin)
                .header("authorization", &bearer)
                .body(Body::empty())
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), 403);
            let bytes = to_bytes(res.into_body(), 65536).await.unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["error"]["code"], "LOCAL_CLIENTS_ONLY");
        }

        let cross_site_req = Request::builder()
            .method("GET")
            .uri("/v1/models")
            .header("host", "127.0.0.1:4319")
            .header("sec-fetch-site", "cross-site")
            .header("authorization", &bearer)
            .body(Body::empty())
            .unwrap();
        let cross_site_res = app.clone().oneshot(cross_site_req).await.unwrap();
        assert_eq!(cross_site_res.status(), 403);
        let cross_site_bytes = to_bytes(cross_site_res.into_body(), 65536).await.unwrap();
        let cross_site_json: Value = serde_json::from_slice(&cross_site_bytes).unwrap();
        assert_eq!(cross_site_json["error"]["code"], "LOCAL_CLIENTS_ONLY");

        let ext_no_key_req = Request::builder()
            .method("GET")
            .uri("/v1/models")
            .header("host", "127.0.0.1:4319")
            .header("origin", "chrome-extension://abcdefghijklmnop")
            .header("sec-fetch-site", "cross-site")
            .body(Body::empty())
            .unwrap();
        let ext_no_key_res = app.clone().oneshot(ext_no_key_req).await.unwrap();
        assert_eq!(ext_no_key_res.status(), 401);
        let ext_no_key_bytes = to_bytes(ext_no_key_res.into_body(), 65536).await.unwrap();
        let ext_no_key_json: Value = serde_json::from_slice(&ext_no_key_bytes).unwrap();
        assert_eq!(ext_no_key_json["error"]["code"], "LOCAL_KEY_REQUIRED");

        let chrome_ok_req = Request::builder()
            .method("GET")
            .uri("/v1/models")
            .header("host", "127.0.0.1:4319")
            .header("origin", "chrome-extension://abcdefghijklmnop")
            .header("sec-fetch-site", "cross-site")
            .header("authorization", &bearer)
            .body(Body::empty())
            .unwrap();
        let chrome_ok_res = app.clone().oneshot(chrome_ok_req).await.unwrap();
        assert_eq!(chrome_ok_res.status(), 200);

        let moz_ok_req = Request::builder()
            .method("GET")
            .uri("/v1/models")
            .header("host", "127.0.0.1:4319")
            .header(
                "origin",
                "moz-extension://12345678-1234-1234-1234-1234567890ab",
            )
            .header("authorization", &bearer)
            .body(Body::empty())
            .unwrap();
        let moz_ok_res = app.oneshot(moz_ok_req).await.unwrap();
        assert_eq!(moz_ok_res.status(), 200);
    }

    #[tokio::test]
    async fn openai_chat_completions_uses_max_completion_tokens_and_clamps_ceiling() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let keyfile = d.path().join("openai.key");
        config::write(&keyfile, b"OPENAI_FIXTURE").unwrap();
        config::save(
            &d.path().join("providers.json"),
            &json!({
                "providers": {
                    "local-openai": {
                        "prefix": "openai",
                        "name": "OpenAI · 官方 API",
                        "enabled": true,
                        "baseURL": "https://api.openai.com/v1",
                        "keyFile": keyfile,
                        "models": [{"id": "gpt-5.4-mini", "maxTokens": 128}]
                    }
                }
            }),
        )
        .unwrap();
        let upstream = Router::new()
            .route(
                "/ok",
                post(|h: HeaderMap, Json(v): Json<Value>| async move {
                    assert_eq!(header(&h, "authorization"), Some("Bearer OPENAI_FIXTURE"));
                    assert_eq!(v["model"], "gpt-5.4-mini");
                    assert_eq!(v["max_completion_tokens"], 128);
                    assert!(v.get("max_tokens").is_none());
                    assert!(v.get("store").is_none());
                    Json(json!({
                        "id": "chatcmpl_fixture",
                        "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 2}
                    }))
                }),
            )
            .route(
                "/quota429",
                post(|| async {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({
                            "error": {
                                "type": "insufficient_quota",
                                "code": "insufficient_quota",
                                "message": "PRIVATE_OPENAI_QUOTA_PROSE"
                            }
                        })),
                    )
                }),
            );
        let bind = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = bind.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(bind, upstream).await.unwrap() });
        let token = std::fs::read_to_string(d.path().join("hub.key")).unwrap();

        let app_ok = router(App {
            telemetry: None,
            upstream_override: Some(format!("http://{addr}/ok")),
            dir: d.path().into(),
            port: 4319,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        let req_ok = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", token.trim()))
            .body(Body::from(
                json!({
                    "model": "openai/gpt-5.4-mini",
                    "max_tokens": 512,
                    "store": true,
                    "messages": [{"role": "user", "content": "hi"}]
                })
                .to_string(),
            ))
            .unwrap();
        let res_ok = app_ok.oneshot(req_ok).await.unwrap();
        assert_eq!(res_ok.status(), 200);

        let app_429 = router(App {
            telemetry: None,
            upstream_override: Some(format!("http://{addr}/quota429")),
            dir: d.path().into(),
            port: 4319,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        let req_429 = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", token.trim()))
            .body(Body::from(
                json!({
                    "model": "openai/gpt-5.4-mini",
                    "messages": [{"role": "user", "content": "hi"}]
                })
                .to_string(),
            ))
            .unwrap();
        let res_429 = app_429.oneshot(req_429).await.unwrap();
        assert_eq!(res_429.status(), 429);
        let bytes = to_bytes(res_429.into_body(), 65536).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("UPSTREAM_429") && text.contains("insufficient_credit"));
        assert!(!text.contains("PRIVATE_OPENAI_QUOTA_PROSE"));
        assert!(!text.contains("OPENAI_FIXTURE"));

        task.abort();
    }

    #[tokio::test]
    async fn responses_endpoint_streams_passthrough_clamps_max_output_tokens_and_records_telemetry()
    {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let keyfile = d.path().join("openai.key");
        config::write(&keyfile, b"OPENAI_RESP_FIXTURE").unwrap();
        config::save(
            &d.path().join("providers.json"),
            &json!({
                "providers": {
                    "local-openai": {
                        "prefix": "openai",
                        "name": "OpenAI · 官方 API",
                        "enabled": true,
                        "baseURL": "https://api.openai.com/v1",
                        "keyFile": keyfile,
                        "models": [{"id": "gpt-5.4-mini", "maxTokens": 256}]
                    }
                }
            }),
        )
        .unwrap();
        let wire = concat!(
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_fixture_1\",\"status\":\"in_progress\"}}\n\n",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_fixture_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":50,\"input_tokens_details\":{\"cached_tokens\":20},\"output_tokens\":9,\"output_tokens_details\":{\"reasoning_tokens\":3}}}}\n\n"
        );
        let upstream = Router::new().route(
            "/",
            post(move |h: HeaderMap, Json(v): Json<Value>| async move {
                assert_eq!(
                    header(&h, "authorization"),
                    Some("Bearer OPENAI_RESP_FIXTURE")
                );
                assert_eq!(v["model"], "gpt-5.4-mini");
                assert_eq!(v["max_output_tokens"], 256);
                assert_eq!(v["store"], false);
                let parts = wire
                    .as_bytes()
                    .chunks(7)
                    .map(|c| Ok::<_, std::io::Error>(axum::body::Bytes::copy_from_slice(c)))
                    .collect::<Vec<_>>();
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(futures_util::stream::iter(parts)))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let store = Store::open(d.path()).unwrap();
        let app = router(App {
            telemetry: Some(store.clone()),
            upstream_override: Some(format!("http://{addr}/")),
            dir: d.path().into(),
            port: 4319,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        let key = std::fs::read_to_string(d.path().join("hub.key")).unwrap();
        let req = Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", key.trim()))
            .body(Body::from(
                json!({
                    "model": "openai/gpt-5.4-mini",
                    "input": "say hello",
                    "max_output_tokens": 1000,
                    "store": false,
                    "stream": true
                })
                .to_string(),
            ))
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), 200);
        let id = response.headers()["x-loom-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(&bytes[..], wire.as_bytes());
        let saved = store.request(&id).unwrap();
        assert_eq!(saved["status"], "success");
        assert_eq!(saved["protocol"], "openai-responses");
        assert_eq!(saved["response_id"], "resp_fixture_1");
        assert_eq!(saved["usage"]["input"], 50);
        assert_eq!(saved["usage"]["output"], 9);
        assert_eq!(saved["usage"]["cache_read"], 20);
        assert_eq!(saved["usage"]["reasoning"], 3);
        assert!(saved["ttft_ms"].is_number());
        assert!(
            !serde_json::to_string(&saved)
                .unwrap()
                .contains("OPENAI_RESP_FIXTURE")
        );
        server.abort();
    }

    #[tokio::test]
    async fn full_openai_endpoints_route_rewrite_redact_and_reject_traversal() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let keyfile = d.path().join("openai.key");
        config::write(&keyfile, b"OPENAI_ALL_FIXTURE").unwrap();
        config::save(
            &d.path().join("providers.json"),
            &json!({
                "providers": {
                    "local-openai": {
                        "prefix": "openai",
                        "name": "OpenAI · 官方 API",
                        "enabled": true,
                        "baseURL": "https://api.openai.com/v1",
                        "keyFile": keyfile,
                        "models": [
                            {"id": "gpt-5.4-mini", "maxTokens": 256},
                            {"id": "disabled-model", "enabled": false}
                        ]
                    }
                }
            }),
        )
        .unwrap();

        let audio_bytes: Vec<u8> = vec![0x49, 0x44, 0x33, 0x03, 0x00, 0xFF, 0xFE, 0x01];
        let audio_for_server = audio_bytes.clone();
        let image_bytes: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0xAA];
        let image_for_server = image_bytes.clone();

        let upstream = Router::new()
            .route(
                "/embeddings",
                post(|h: HeaderMap, Json(v): Json<Value>| async move {
                    assert_eq!(header(&h, "authorization"), Some("Bearer OPENAI_ALL_FIXTURE"));
                    assert_eq!(v["model"], "text-embedding-3-small");
                    Json(json!({
                        "object": "list",
                        "data": [{"object": "embedding", "embedding": [0.1, 0.2], "index": 0}],
                        "usage": {"prompt_tokens": 3, "total_tokens": 3}
                    }))
                }),
            )
            .route(
                "/speech",
                post(move |Json(v): Json<Value>| {
                    let bytes = audio_for_server.clone();
                    async move {
                        assert_eq!(v["model"], "gpt-4o-mini-tts");
                        Response::builder()
                            .header("content-type", "audio/mpeg")
                            .body(Body::from(bytes))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/multipart",
                post(move |req: Request| {
                    let expected_img = image_for_server.clone();
                    async move {
                        let raw = to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
                        let text = String::from_utf8_lossy(&raw);
                        assert!(!text.contains("openai/"));
                        if text.contains("gpt-image-2") {
                            assert!(raw.windows(expected_img.len()).any(|w| w == expected_img.as_slice()));
                            Json(json!({"data": [{"b64_json": "AAAA"}]}))
                        } else {
                            assert!(text.contains("gpt-4o-mini-transcribe"));
                            Json(json!({"text": "ok"}))
                        }
                    }
                }),
            )
            .route(
                "/client_secrets",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["session"]["model"], "gpt-realtime-2.1-mini");
                    Json(json!({
                        "value": "ek_live_secret_token_1234567890",
                        "expires_at": 1800000000
                    }))
                }),
            )
            .route(
                "/files",
                get(|req: Request| async move {
                    assert_eq!(req.uri().query(), Some("purpose=batch"));
                    Json(json!({"object": "list", "data": []}))
                }),
            )
            .route(
                "/pchat",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "gpt-5.4-mini");
                    assert_eq!(v["max_completion_tokens"], 256);
                    assert!(v.get("max_tokens").is_none());
                    Json(json!({"id": "chatcmpl_p", "choices": [{"message": {"content": "ok"}}], "usage": {"prompt_tokens": 5, "completion_tokens": 1}}))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let store = Store::open(d.path()).unwrap();
        let hub_key = std::fs::read_to_string(d.path().join("hub.key"))
            .unwrap()
            .trim()
            .to_string();

        let make_app = |ovr: Option<String>| {
            router(App {
                telemetry: Some(store.clone()),
                upstream_override: ovr,
                dir: d.path().into(),
                port: 4319,
                permits: Arc::new(tokio::sync::Semaphore::new(8)),
            })
        };

        // 1. Embeddings
        let req = Request::builder()
            .method("POST")
            .uri("/v1/embeddings")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(
                json!({"model": "openai/text-embedding-3-small", "input": "hello"}).to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/embeddings")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let eid = res.headers()["x-loom-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let _ = to_bytes(res.into_body(), 65536).await.unwrap();
        let esaved = store.request(&eid).unwrap();
        assert_eq!(esaved["status"], "success");
        assert_eq!(esaved["usage"]["input"], 3);

        // 2. Binary audio/speech
        let req = Request::builder()
            .method("POST")
            .uri("/v1/audio/speech")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(
                json!({"model": "openai/gpt-4o-mini-tts", "voice": "alloy", "input": "hi"})
                    .to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/speech")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.headers()["content-type"], "audio/mpeg");
        let sid = res.headers()["x-loom-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let body_bytes = to_bytes(res.into_body(), 65536).await.unwrap();
        assert_eq!(&body_bytes[..], &audio_bytes[..]);
        let ssaved = store.request(&sid).unwrap();
        assert_eq!(ssaved["status"], "success");
        assert_eq!(ssaved["parse_errors"], 0);
        assert_eq!(ssaved["response"]["content_type"], "audio/mpeg");
        assert_eq!(ssaved["response"]["bytes"], audio_bytes.len());

        // 3. Multipart audio/transcriptions & images/edits
        let boundary = "----LoomTestBoundary";
        let mut mp_audio = Vec::new();
        mp_audio.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nopenai/gpt-4o-mini-transcribe\r\n").as_bytes());
        mp_audio.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes());
        mp_audio.extend_from_slice(&audio_bytes);
        mp_audio.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let req = Request::builder()
            .method("POST")
            .uri("/v1/audio/transcriptions")
            .header("host", "127.0.0.1:4319")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(mp_audio))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/multipart")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);

        let mut mp_img = Vec::new();
        mp_img.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nopenai/gpt-image-2\r\n").as_bytes());
        mp_img.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\n").as_bytes());
        mp_img.extend_from_slice(&image_bytes);
        mp_img.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let req = Request::builder()
            .method("POST")
            .uri("/v1/images/edits")
            .header("host", "127.0.0.1:4319")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(mp_img))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/multipart")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);

        // 4. Realtime client_secrets nested session.model + ek_ redaction
        let req = Request::builder()
            .method("POST")
            .uri("/v1/realtime/client_secrets")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(
                json!({"session": {"type": "realtime", "model": "openai/gpt-realtime-2.1-mini"}})
                    .to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/client_secrets")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let cid = res.headers()["x-loom-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let body_txt =
            String::from_utf8(to_bytes(res.into_body(), 65536).await.unwrap().to_vec()).unwrap();
        assert!(body_txt.contains("ek_live_secret_token_1234567890"));
        let csaved = store.request(&cid).unwrap();
        assert!(
            !csaved
                .to_string()
                .contains("ek_live_secret_token_1234567890")
        );

        // 5. Resource proxy: /v1/files without x-loom-provider -> 400 PROVIDER_REQUIRED; /p/openai/v1/files?purpose=batch -> 200
        let req = Request::builder()
            .method("GET")
            .uri("/v1/files")
            .header("host", "127.0.0.1:4319")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::empty())
            .unwrap();
        let res = make_app(None).oneshot(req).await.unwrap();
        assert_eq!(res.status(), 400);
        let v: Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(v["error"]["code"], "PROVIDER_REQUIRED");

        let req = Request::builder()
            .method("GET")
            .uri("/p/openai/v1/files?purpose=batch")
            .header("host", "127.0.0.1:4319")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::empty())
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/files")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);

        let req = Request::builder()
            .method("GET")
            .uri("/v1/files?purpose=batch")
            .header("host", "127.0.0.1:4319")
            .header("x-loom-provider", "openai")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::empty())
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/files")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);

        // 6. Path traversal rejection
        for bad in ["/p/openai/v1/../secrets", "/v1/files/%2e%2e/keys"] {
            let req = Request::builder()
                .method("GET")
                .uri(bad)
                .header("host", "127.0.0.1:4319")
                .header("authorization", format!("Bearer {hub_key}"))
                .body(Body::empty())
                .unwrap();
            let res = make_app(None).oneshot(req).await.unwrap();
            assert_eq!(res.status(), 400);
        }

        // 7. Provider-scoped /p/openai/v1/chat/completions with unprefixed model & disabled rejection
        let req = Request::builder()
            .method("POST")
            .uri("/p/openai/v1/chat/completions")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(
                json!({"model": "gpt-5.4-mini", "max_tokens": 999, "messages": [{"role": "user", "content": "hi"}]})
                    .to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/pchat")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);

        let req = Request::builder()
            .method("POST")
            .uri("/p/openai/v1/chat/completions")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(
                json!({"model": "disabled-model", "messages": [{"role": "user", "content": "hi"}]})
                    .to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/pchat")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
        let v: Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(v["error"]["code"], "MODEL_DISABLED");

        server.abort();
    }

    #[test]
    fn classify_endpoint_and_build_upstream_url_cover_providers_and_reject_unsafe_paths() {
        // DeepSeek
        assert_eq!(
            classify_endpoint("POST", None, false, "completions"),
            Some(EndpointKind::ModelJson {
                proto: "openai",
                apply_max_tokens: true,
                model_optional_with_provider: false,
            })
        );
        assert_eq!(
            classify_endpoint("POST", None, false, "beta/completions"),
            Some(EndpointKind::ModelJson {
                proto: "openai",
                apply_max_tokens: true,
                model_optional_with_provider: false,
            })
        );
        for tool in [
            "tools/tts",
            "tools/asr",
            "tools/ocr",
            "tools/search",
            "tools/fetch",
        ] {
            assert_eq!(
                classify_endpoint("POST", Some("deepseek"), false, tool),
                Some(EndpointKind::ResourceProxy { proto: "openai" })
            );
        }
        assert_eq!(
            classify_endpoint("GET", Some("deepseek"), false, "user/balance"),
            None
        );

        assert_eq!(
            build_upstream_url("https://api.deepseek.com", "completions", None).unwrap(),
            "https://api.deepseek.com/beta/completions"
        );
        assert_eq!(
            build_upstream_url("https://api.deepseek.com/v1", "completions", None).unwrap(),
            "https://api.deepseek.com/beta/completions"
        );
        assert_eq!(
            build_upstream_url("https://api.deepseek.com/v1", "beta/completions", None).unwrap(),
            "https://api.deepseek.com/beta/completions"
        );
        assert_eq!(
            build_upstream_url("https://api.deepseek.com", "tools/ocr", None).unwrap(),
            "https://api.deepseek.com/v1/tools/ocr"
        );
        assert_eq!(
            build_upstream_url("https://api.deepseek.com/v1", "tools/tts", None).unwrap(),
            "https://api.deepseek.com/v1/tools/tts"
        );
        assert_eq!(
            build_upstream_url("https://api.openai.com/v1", "completions", None).unwrap(),
            "https://api.openai.com/v1/completions"
        );
        assert!(
            build_upstream_url("https://user:pass@api.deepseek.com", "tools/tts", None).is_err()
        );
        assert!(
            build_upstream_url("https://api.deepseek.com", "tools/tts", Some("a=1#frag")).is_err()
        );

        // GLM / BigModel & Z.AI + separate billing routes
        for ep in [
            "videos/generations",
            "images/generations-async",
            "layout_parsing",
            "tokenizer",
            "rerank",
            "voice/clone",
        ] {
            assert_eq!(
                classify_endpoint("POST", None, false, ep),
                Some(EndpointKind::ModelJson {
                    proto: "openai",
                    apply_max_tokens: false,
                    model_optional_with_provider: false,
                })
            );
        }
        for (method, ep) in [
            ("GET", "async-result/task_1"),
            ("GET", "videos/generations/vid_1"),
            ("POST", "web_search"),
            ("POST", "reader"),
            ("POST", "files/parser/create"),
            ("POST", "files/parser/sync"),
            ("POST", "files/ocr"),
            ("GET", "files/parser/result/task_1/text"),
            ("GET", "voice/list"),
            ("POST", "voice/delete"),
        ] {
            assert_eq!(
                classify_endpoint(method, Some("glm-paas"), false, ep),
                Some(EndpointKind::ResourceProxy { proto: "openai" })
            );
        }
        for bad_glm in [
            ("GET", "async-result/a/b"),
            ("GET", "videos/generations/a/b"),
            ("GET", "files/parser/result/task_1"),
            ("GET", "files/parser/result/task_1/text/extra"),
            ("GET", "files/parser/result//text"),
        ] {
            assert_eq!(
                classify_endpoint(bad_glm.0, Some("glm-paas"), false, bad_glm.1),
                None
            );
        }
        assert_eq!(
            build_upstream_url(
                "https://open.bigmodel.cn/api/coding/paas/v4",
                "chat/completions",
                None
            )
            .unwrap(),
            "https://open.bigmodel.cn/api/coding/paas/v4/chat/completions"
        );
        assert_eq!(
            build_upstream_url(
                "https://api.z.ai/api/coding/paas/v4",
                "chat/completions",
                None
            )
            .unwrap(),
            "https://api.z.ai/api/coding/paas/v4/chat/completions"
        );

        // MiniMax
        for ep in [
            "t2a_v2",
            "t2a_async_v2",
            "voice_clone",
            "music_generation",
            "image_generation",
            "video_generation",
        ] {
            assert_eq!(
                classify_endpoint("POST", None, false, ep),
                Some(EndpointKind::ModelJson {
                    proto: "openai",
                    apply_max_tokens: false,
                    model_optional_with_provider: false,
                })
            );
        }
        for ep in [
            "voice_design",
            "lyrics_generation",
            "video_template_generation",
        ] {
            assert_eq!(
                classify_endpoint("POST", Some("minimax"), false, ep),
                Some(EndpointKind::ModelJson {
                    proto: "openai",
                    apply_max_tokens: false,
                    model_optional_with_provider: true,
                })
            );
        }
        for (method, ep) in [
            ("POST", "get_voice"),
            ("POST", "delete_voice"),
            ("POST", "files/upload"),
            ("POST", "files/delete"),
            ("GET", "files/list"),
            ("GET", "files/retrieve"),
            ("GET", "files/retrieve_content"),
            ("GET", "query/t2a_async_query_v2"),
            ("GET", "query/video_generation"),
            ("GET", "query/video_template_generation"),
        ] {
            assert_eq!(
                classify_endpoint(method, Some("minimax"), false, ep),
                Some(EndpointKind::ResourceProxy { proto: "openai" })
            );
        }

        // Kimi / Moonshot + separate billing routes
        for ep in ["tokenizers/estimate-token-count", "caching"] {
            assert_eq!(
                classify_endpoint("POST", None, false, ep),
                Some(EndpointKind::ModelJson {
                    proto: "openai",
                    apply_max_tokens: false,
                    model_optional_with_provider: false,
                })
            );
        }
        for (method, ep) in [
            ("GET", "caching"),
            ("GET", "caching/c_1"),
            ("PATCH", "caching/c_1"),
            ("DELETE", "caching/c_1"),
            ("GET", "caching/refs/tags"),
            ("POST", "caching/refs/tags"),
            ("DELETE", "caching/refs/tags"),
            ("GET", "caching/refs/tags/v1"),
            ("POST", "caching/refs/tags/v1"),
            ("DELETE", "caching/refs/tags/v1"),
        ] {
            assert_eq!(
                classify_endpoint(method, Some("moonshot"), false, ep),
                Some(EndpointKind::ResourceProxy { proto: "openai" })
            );
        }
        assert_eq!(
            classify_endpoint("POST", None, false, "messages/count_tokens"),
            Some(EndpointKind::Messages { count_tokens: true })
        );
        assert_eq!(
            classify_endpoint("POST", Some("kimi"), false, "messages/count_tokens"),
            None
        );
        for bad_kimi in [
            ("GET", "caching/a/b"),
            ("PATCH", "caching/refs/tags/a/b"),
            ("DELETE", "caching/refs/tags/.."),
            ("GET", "users/me/balance"),
            ("GET", "coding/v1/usages"),
            ("GET", "usages"),
        ] {
            assert_eq!(
                classify_endpoint(bad_kimi.0, Some("moonshot"), false, bad_kimi.1),
                None
            );
        }
        assert_eq!(
            build_upstream_url("https://api.kimi.com/coding/v1", "chat/completions", None).unwrap(),
            "https://api.kimi.com/coding/v1/chat/completions"
        );
        assert_eq!(
            build_upstream_url(
                "https://api.moonshot.cn/v1",
                "tokenizers/estimate-token-count",
                None
            )
            .unwrap(),
            "https://api.moonshot.cn/v1/tokenizers/estimate-token-count"
        );
    }

    #[tokio::test]
    async fn non_chat_providers_proxy_patch_multipart_sse_binary_and_record_telemetry() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let ds_key = d.path().join("ds.key");
        let glm_key = d.path().join("glm.key");
        let mm_key = d.path().join("mm.key");
        let kimi_key = d.path().join("kimi.key");
        config::write(&ds_key, b"DS_FIXTURE").unwrap();
        config::write(&glm_key, b"GLM_FIXTURE").unwrap();
        config::write(&mm_key, b"MM_FIXTURE").unwrap();
        config::write(&kimi_key, b"KIMI_FIXTURE").unwrap();
        config::save(
            &d.path().join("providers.json"),
            &json!({
                "providers": {
                    "local-deepseek": {
                        "prefix": "deepseek",
                        "enabled": true,
                        "baseURL": "https://api.deepseek.com",
                        "keyFile": ds_key,
                        "models": [{"id": "deepseek-flash", "maxTokens": 128}]
                    },
                    "local-glm-paas": {
                        "prefix": "glm",
                        "enabled": true,
                        "baseURL": "https://open.bigmodel.cn/api/paas/v4",
                        "keyFile": glm_key,
                        "models": [{"id": "cogvideox-3", "maxTokens": 128}, {"id": "glm-tts", "maxTokens": 128}]
                    },
                    "local-minimax": {
                        "prefix": "minimax",
                        "enabled": true,
                        "baseURL": "https://api.minimax.cn/v1",
                        "keyFile": mm_key,
                        "models": [{"id": "speech-2.8-hd", "maxTokens": 128}, {"id": "image-01", "maxTokens": 128}]
                    },
                    "local-kimi": {
                        "prefix": "kimi",
                        "enabled": true,
                        "baseURL": "https://api.kimi.com/coding/v1",
                        "anthropicBaseURL": "https://api.kimi.com/coding",
                        "keyFile": kimi_key,
                        "models": [{"id": "k3.1-pro", "maxTokens": 128}]
                    }
                }
            }),
        )
        .unwrap();

        let big_b64 = "C".repeat(2048);
        let big_b64_for_glm = big_b64.clone();
        let big_b64_for_mm_design = big_b64.clone();
        let big_b64_for_mm_img = big_b64.clone();
        let wav_bytes = b"RIFF\x00\x00\x00\x00WAVEfmt ".to_vec();
        let wav_for_ds = wav_bytes.clone();
        let bin_for_mm = vec![0x01u8, 0x02, 0xFE, 0xFF];
        let bin_for_mm_route = bin_for_mm.clone();
        let mm_sse = concat!(
            "data: {\"data\":{\"audio\":\"494433\",\"status\":1},\"trace_id\":\"mm_trace_1\"}\n\n",
            "data: {\"data\":{\"audio\":\"\",\"status\":2},\"extra_info\":{\"usage_characters\":19},\"base_resp\":{\"status_code\":0,\"status_msg\":\"success\"}}\n\n"
        );

        let upstream = Router::new()
            .route(
                "/ds-fim",
                post(|h: HeaderMap, Json(v): Json<Value>| async move {
                    assert_eq!(header(&h, "authorization"), Some("Bearer DS_FIXTURE"));
                    assert_eq!(v["model"], "deepseek-flash");
                    assert_eq!(v["max_tokens"], 128);
                    Json(json!({
                        "id": "cmpl_ds",
                        "object": "text_completion",
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                    }))
                }),
            )
            .route(
                "/ds-ocr",
                post(|req: Request| async move {
                    let raw = to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
                    let text = String::from_utf8_lossy(&raw);
                    let purpose_pos = text.find("name=\"purpose\"").unwrap();
                    let file_pos = text.find("name=\"file\"").unwrap();
                    assert!(purpose_pos < file_pos);
                    Json(json!({"ocr": {"result": "ok"}, "usage": {"input_tokens": 7, "output_tokens": 3}}))
                }),
            )
            .route(
                "/ds-tts",
                post(move || {
                    let b = wav_for_ds.clone();
                    async move {
                        Response::builder()
                            .header("content-type", "audio/wav")
                            .body(Body::from(b))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/glm-video",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "cogvideox-3");
                    Json(json!({"id": "vid_task_1", "task_status": "PROCESSING"}))
                }),
            )
            .route(
                "/glm-tts",
                post(move |Json(v): Json<Value>| {
                    let b64 = big_b64_for_glm.clone();
                    async move {
                        assert_eq!(v["model"], "glm-tts");
                        let sse = format!(
                            "data: {{\"choices\":[{{\"delta\":{{\"return_sample_rate\":24000,\"content\":\"{b64}\"}}}}]}}\n\ndata: [DONE]\n\n"
                        );
                        Response::builder()
                            .header("content-type", "text/event-stream")
                            .body(Body::from(sse))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/glm-parser-result",
                get(|| async { Json(json!({"status": "done", "content": "parsed"})) }),
            )
            .route(
                "/mm-t2a-sse",
                post(move |Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "speech-2.8-hd");
                    Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(Body::from(mm_sse))
                        .unwrap()
                }),
            )
            .route(
                "/mm-voice-design",
                post(move |Json(v): Json<Value>| {
                    let b64 = big_b64_for_mm_design.clone();
                    async move {
                        assert!(v.get("model").is_none());
                        Json(json!({"voice_id": "vd_1", "trial_audio": b64, "base_resp": {"status_code": 0}}))
                    }
                }),
            )
            .route(
                "/mm-img-err",
                post(move |Json(v): Json<Value>| {
                    let b64 = big_b64_for_mm_img.clone();
                    async move {
                        assert_eq!(v["model"], "image-01");
                        Json(json!({
                            "data": {"image_base64": [b64]},
                            "base_resp": {"status_code": 2061, "status_msg": "model unsupported"}
                        }))
                    }
                }),
            )
            .route(
                "/mm-file-content",
                get(move |req: Request| {
                    let b = bin_for_mm_route.clone();
                    async move {
                        assert_eq!(req.uri().query(), Some("file_id=123"));
                        Response::builder()
                            .header("content-type", "application/octet-stream")
                            .body(Body::from(b))
                            .unwrap()
                    }
                }),
            )
            .route(
                "/kimi-patch",
                axum::routing::patch(|h: HeaderMap, Json(v): Json<Value>| async move {
                    assert_eq!(header(&h, "authorization"), Some("Bearer KIMI_FIXTURE"));
                    assert_eq!(v["ttl"], 3600);
                    Json(json!({"id": "cache_1", "ttl": 3600}))
                }),
            )
            .route(
                "/kimi-tok",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "k3.1-pro");
                    Json(json!({"data": {"total_tokens": 42}}))
                }),
            )
            .route(
                "/kimi-count-tokens",
                post(|h: HeaderMap, Json(v): Json<Value>| async move {
                    assert_eq!(header(&h, "x-api-key"), Some("KIMI_FIXTURE"));
                    assert_eq!(header(&h, "anthropic-version"), Some("2023-06-01"));
                    assert_eq!(v["model"], "k3.1-pro");
                    assert!(v.get("max_tokens").is_none());
                    Json(json!({"input_tokens": 17}))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let store = Store::open(d.path()).unwrap();
        let hub_key = std::fs::read_to_string(d.path().join("hub.key"))
            .unwrap()
            .trim()
            .to_string();

        let make_app = |ovr: Option<String>| {
            router(App {
                telemetry: Some(store.clone()),
                upstream_override: ovr,
                dir: d.path().into(),
                port: 4319,
                permits: Arc::new(tokio::sync::Semaphore::new(8)),
            })
        };

        // 1. DeepSeek FIM + OCR multipart order preserved + TTS binary + search missing provider
        let req = Request::builder()
            .method("POST")
            .uri("/v1/completions")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(
                json!({"model": "deepseek/deepseek-flash", "prompt": "fn main() {", "max_tokens": 999})
                    .to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/ds-fim")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let _ = to_bytes(res.into_body(), 65536).await.unwrap();

        let boundary = "----DsOcrBoundary";
        let mut ocr_body = Vec::new();
        ocr_body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\ntext_recognition\r\n").as_bytes());
        ocr_body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"doc.pdf\"\r\nContent-Type: application/pdf\r\n\r\n%PDF-1.4\r\n--{boundary}--\r\n").as_bytes());
        let req = Request::builder()
            .method("POST")
            .uri("/p/deepseek/v1/tools/ocr")
            .header("host", "127.0.0.1:4319")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(ocr_body))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/ds-ocr")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let _ = to_bytes(res.into_body(), 65536).await.unwrap();

        let req = Request::builder()
            .method("POST")
            .uri("/p/deepseek/v1/tools/tts")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(json!({"text": "hello"}).to_string()))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/ds-tts")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.headers()["content-type"], "audio/wav");
        assert_eq!(
            &to_bytes(res.into_body(), 65536).await.unwrap()[..],
            &wav_bytes[..]
        );

        let req = Request::builder()
            .method("POST")
            .uri("/v1/tools/search")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(json!({"query": "loom"}).to_string()))
            .unwrap();
        let res = make_app(None).oneshot(req).await.unwrap();
        assert_eq!(res.status(), 400);

        // 2. GLM videos/generations (image_url redaction) + parser/result + GLM TTS SSE delta redaction
        let req = Request::builder()
            .method("POST")
            .uri("/v1/videos/generations")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(
                json!({
                    "model": "glm/cogvideox-3",
                    "prompt": "animate",
                    "image_url": ["https://cdn.example.com/a.png", big_b64]
                })
                .to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/glm-video")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let vid_req_id = res.headers()["x-loom-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let _ = to_bytes(res.into_body(), 65536).await.unwrap();
        let vid_saved = store.request(&vid_req_id).unwrap();
        assert_eq!(
            vid_saved["request"]["image_url"][0],
            "https://cdn.example.com/a.png"
        );
        assert_eq!(
            vid_saved["request"]["image_url"][1],
            "[OMITTED_BASE64 len=2048]"
        );

        let req = Request::builder()
            .method("GET")
            .uri("/p/glm/v1/files/parser/result/task1/text")
            .header("host", "127.0.0.1:4319")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::empty())
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/glm-parser-result")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let _ = to_bytes(res.into_body(), 65536).await.unwrap();

        let req = Request::builder()
            .method("POST")
            .uri("/p/glm/v1/audio/speech")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(
                json!({"model": "glm-tts", "input": "hi", "stream": true}).to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/glm-tts")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let glm_tts_id = res.headers()["x-loom-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let _ = to_bytes(res.into_body(), 65536).await.unwrap();
        let glm_tts_saved = store.request(&glm_tts_id).unwrap();
        assert_eq!(glm_tts_saved["status"], "success");
        assert!(glm_tts_saved["ttft_ms"].is_number());
        assert_eq!(
            glm_tts_saved["response"][0]["choices"][0]["delta"]["content"],
            "[OMITTED_BASE64 len=2048]"
        );

        // 3. MiniMax: SSE status==2, optional-model voice_design + trial_audio redaction, base_resp!=0 HTTP 200 failure + image_base64 redaction, binary retrieve_content
        let req = Request::builder()
            .method("POST")
            .uri("/v1/t2a_v2")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(
                json!({"model": "minimax/speech-2.8-hd", "text": "hi", "stream": true}).to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/mm-t2a-sse")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let mm_sse_id = res.headers()["x-loom-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let body = to_bytes(res.into_body(), 65536).await.unwrap();
        assert_eq!(&body[..], mm_sse.as_bytes());
        let mm_sse_saved = store.request(&mm_sse_id).unwrap();
        assert_eq!(mm_sse_saved["status"], "success");
        assert!(mm_sse_saved["ttft_ms"].is_number());
        assert!(mm_sse_saved["usage"]["input"].is_null());
        assert!(mm_sse_saved["usage"]["output"].is_null());

        let req = Request::builder()
            .method("POST")
            .uri("/p/minimax/v1/voice_design")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(
                json!({"prompt": "warm voice", "preview_text": "hi"}).to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/mm-voice-design")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let vd_id = res.headers()["x-loom-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let _ = to_bytes(res.into_body(), 65536).await.unwrap();
        let vd_saved = store.request(&vd_id).unwrap();
        assert_eq!(
            vd_saved["response"][0]["trial_audio"],
            "[OMITTED_BASE64 len=2048]"
        );

        let req = Request::builder()
            .method("POST")
            .uri("/v1/image_generation")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(
                json!({"model": "minimax/image-01", "prompt": "cat"}).to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/mm-img-err")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let img_err_id = res.headers()["x-loom-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let img_body: Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(img_body["base_resp"]["status_code"], 2061);
        assert_eq!(img_body["data"]["image_base64"][0], big_b64);
        let img_saved = store.request(&img_err_id).unwrap();
        assert_eq!(img_saved["status"], "failed");
        assert_eq!(
            img_saved["response"][0]["data"]["image_base64"][0],
            "[OMITTED_BASE64 len=2048]"
        );

        let req = Request::builder()
            .method("GET")
            .uri("/p/minimax/v1/files/retrieve_content?file_id=123")
            .header("host", "127.0.0.1:4319")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::empty())
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/mm-file-content")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(
            &to_bytes(res.into_body(), 65536).await.unwrap()[..],
            &bin_for_mm[..]
        );

        // 4. Kimi: PATCH caching/{id}, tokenizer estimate not billed, messages/count_tokens without max_tokens, and negative checks
        let req = Request::builder()
            .method("PATCH")
            .uri("/p/kimi/v1/caching/cache_1")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(json!({"ttl": 3600}).to_string()))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/kimi-patch")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let _ = to_bytes(res.into_body(), 65536).await.unwrap();

        let req = Request::builder()
            .method("POST")
            .uri("/v1/tokenizers/estimate-token-count")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::from(
                json!({"model": "kimi/k3.1-pro", "messages": [{"role": "user", "content": "hi"}]})
                    .to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/kimi-tok")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let tok_id = res.headers()["x-loom-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let _ = to_bytes(res.into_body(), 65536).await.unwrap();
        let tok_saved = store.request(&tok_id).unwrap();
        assert!(tok_saved["usage"]["input"].is_null());
        assert!(tok_saved["usage"]["output"].is_null());

        let req = Request::builder()
            .method("POST")
            .uri("/v1/messages/count_tokens")
            .header("host", "127.0.0.1:4319")
            .header("content-type", "application/json")
            .header("x-api-key", &hub_key)
            .header("anthropic-version", "2023-06-01")
            .body(Body::from(
                json!({"model": "kimi/k3.1-pro", "messages": [{"role": "user", "content": "hi"}]})
                    .to_string(),
            ))
            .unwrap();
        let res = make_app(Some(format!("http://{addr}/kimi-count-tokens")))
            .oneshot(req)
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let ct_id = res.headers()["x-loom-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let ct_body: Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(ct_body["input_tokens"], 17);
        let ct_saved = store.request(&ct_id).unwrap();
        assert_eq!(ct_saved["protocol"], "anthropic");
        assert!(ct_saved["usage"]["input"].is_null());

        // Negative origin, auth, traversal, and disallowed nested caching tags
        let evil = Request::builder()
            .method("POST")
            .uri("/v1/t2a_v2")
            .header("host", "127.0.0.1:4319")
            .header("origin", "https://evil.example")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(make_app(None).oneshot(evil).await.unwrap().status(), 403);

        let unauth = Request::builder()
            .method("POST")
            .uri("/v1/t2a_v2")
            .header("host", "127.0.0.1:4319")
            .body(Body::empty())
            .unwrap();
        assert_eq!(make_app(None).oneshot(unauth).await.unwrap().status(), 401);

        let traversal = Request::builder()
            .method("GET")
            .uri("/p/kimi/v1/caching/refs/tags/..%2fsecret")
            .header("host", "127.0.0.1:4319")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            make_app(None).oneshot(traversal).await.unwrap().status(),
            400
        );

        let nested = Request::builder()
            .method("GET")
            .uri("/p/kimi/v1/caching/refs/tags/a/b")
            .header("host", "127.0.0.1:4319")
            .header("authorization", format!("Bearer {hub_key}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(make_app(None).oneshot(nested).await.unwrap().status(), 404);

        server.abort();
    }
}
