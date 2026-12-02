//! Loopback WebSocket proxy for OpenAI Realtime API (`/v1/realtime` and `/p/{prefix}/v1/realtime`).
use crate::{
    config,
    gateway::{App, check_loopback_headers, header},
    network,
    telemetry::{Flight, usage::Usage},
};
use axum::{
    Json,
    extract::{
        FromRequestParts, Path, Request, State,
        ws::{CloseFrame as AxumCloseFrame, Message as AxumMsg, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream,
    tungstenite::{
        Message as WsMsg,
        client::IntoClientRequest,
        protocol::{CloseFrame as WsCloseFrame, frame::coding::CloseCode},
    },
};

fn ws_err(status: u16, code: &str) -> Response {
    (
        StatusCode::from_u16(status).unwrap(),
        Json(json!({"error":{"type":"local_hub_error","message":code,"code":code}})),
    )
        .into_response()
}

fn recorded_ws_err(trace: &mut Option<Flight>, status: u16, code: &str) -> Response {
    if let Some(t) = trace {
        t.fail(status, code);
    }
    ws_err(status, code)
}

fn equal(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

fn subprotocols(h: &HeaderMap) -> Vec<String> {
    header(h, "sec-websocket-protocol")
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WsRoute {
    OpenAiRealtime,
    MiniMaxTts,
}

fn valid_prefix_str(s: &str) -> bool {
    !s.is_empty()
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn auth_ws(h: &HeaderMap, key: &str, allow_subproto_key: bool) -> bool {
    let raw = header(h, "authorization");
    let bearer = raw.and_then(|s| s.strip_prefix("Bearer "));
    if raw.is_some() && bearer.is_none() {
        return false;
    }
    let proto_keys: Vec<String> = if allow_subproto_key {
        subprotocols(h)
            .into_iter()
            .filter_map(|p| p.strip_prefix("openai-insecure-api-key.").map(String::from))
            .collect()
    } else {
        Vec::new()
    };
    if bearer.is_some_and(|v| !equal(v, key)) || proto_keys.iter().any(|v| !equal(v, key)) {
        return false;
    }
    bearer.is_some_and(|v| equal(v, key)) || proto_keys.iter().any(|v| equal(v, key))
}

fn valid_openai_beta(val: &str) -> bool {
    !val.is_empty()
        && val.len() <= 1024
        && val
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_,.-=".contains(&b))
}

pub async fn handle_ws(State(app): State<App>, req: Request) -> Response {
    handle_inner(app, None, WsRoute::OpenAiRealtime, req).await
}

pub async fn handle_provider_ws(
    State(app): State<App>,
    Path(prefix): Path<String>,
    req: Request,
) -> Response {
    handle_inner(app, Some(prefix), WsRoute::OpenAiRealtime, req).await
}

pub async fn handle_minimax_tts_ws(State(app): State<App>, req: Request) -> Response {
    handle_inner(app, None, WsRoute::MiniMaxTts, req).await
}

pub async fn handle_provider_minimax_tts_ws(
    State(app): State<App>,
    Path(prefix): Path<String>,
    req: Request,
) -> Response {
    handle_inner(app, Some(prefix), WsRoute::MiniMaxTts, req).await
}

fn build_upstream_ws_url(
    base_url: &str,
    route: WsRoute,
    query_pairs: &[(String, String)],
    upstream_model: Option<&str>,
) -> std::result::Result<reqwest::Url, &'static str> {
    let base =
        reqwest::Url::parse(base_url.trim_end_matches('/')).map_err(|_| "REGISTRY_INVALID")?;
    if base.scheme() != "https"
        || !base.username().is_empty()
        || base.password().is_some()
        || base.host_str().is_none()
    {
        return Err("REGISTRY_INVALID");
    }
    let mut ws_url = base.clone();
    ws_url.set_scheme("wss").map_err(|_| "REGISTRY_INVALID")?;
    ws_url.set_query(None);
    ws_url.set_fragment(None);
    match route {
        WsRoute::OpenAiRealtime => {
            let path = format!("{}/realtime", base.path().trim_end_matches('/'));
            ws_url.set_path(&path);
            let has_query = query_pairs
                .iter()
                .any(|(k, _)| k != "model" || upstream_model.is_some());
            if has_query {
                let mut qp = ws_url.query_pairs_mut();
                for (k, v) in query_pairs {
                    if k == "model" {
                        if let Some(up_m) = upstream_model {
                            qp.append_pair("model", up_m);
                        }
                    } else {
                        qp.append_pair(k, v);
                    }
                }
            }
        }
        WsRoute::MiniMaxTts => {
            ws_url.set_path("/ws/v1/t2a_v2");
            if !query_pairs.is_empty() {
                let mut qp = ws_url.query_pairs_mut();
                for (k, v) in query_pairs {
                    qp.append_pair(k, v);
                }
            }
        }
    }
    if ws_url.scheme() != "wss"
        || ws_url.host_str() != base.host_str()
        || ws_url.port_or_known_default() != base.port_or_known_default()
        || !ws_url.username().is_empty()
        || ws_url.password().is_some()
    {
        return Err("REGISTRY_INVALID");
    }
    Ok(ws_url)
}

async fn handle_inner(
    app: App,
    path_prefix: Option<String>,
    route: WsRoute,
    req: Request,
) -> Response {
    let (mut parts, _) = req.into_parts();
    let h = parts.headers.clone();
    if !check_loopback_headers(&h, app.port) {
        return ws_err(403, "LOCAL_CLIENTS_ONLY");
    }

    let proto = match route {
        WsRoute::OpenAiRealtime => "openai-realtime",
        WsRoute::MiniMaxTts => "minimax-tts",
    };
    let mut trace = app
        .telemetry
        .clone()
        .map(|store| Flight::start(store, &app.dir, &h, proto));

    let key = match tokio::fs::read_to_string(app.dir.join("hub.key")).await {
        Ok(v) => v,
        Err(_) => return recorded_ws_err(&mut trace, 503, "LOCAL_KEY_UNAVAILABLE"),
    };
    if !auth_ws(&h, key.trim(), route == WsRoute::OpenAiRealtime) {
        return recorded_ws_err(&mut trace, 401, "LOCAL_KEY_REQUIRED");
    }
    if let Some(t) = &mut trace {
        t.stage("authenticated");
    }

    let registry = match config::read(&app.dir.join("providers.json")) {
        Ok(v) => v,
        Err(_) => return recorded_ws_err(&mut trace, 503, "REGISTRY_INVALID"),
    };

    let header_prefix = header(&h, "x-loom-provider").map(str::trim);
    if let Some(hp) = header_prefix
        && !valid_prefix_str(hp)
    {
        return recorded_ws_err(&mut trace, 400, "UNKNOWN_PROVIDER");
    }
    if let Some(pp) = path_prefix.as_deref()
        && !valid_prefix_str(pp)
    {
        return recorded_ws_err(&mut trace, 400, "UNKNOWN_PROVIDER");
    }
    let explicit_prefix = path_prefix.as_deref().or(header_prefix);
    if let (Some(pp), Some(hp)) = (path_prefix.as_deref(), header_prefix)
        && pp != hp
    {
        return recorded_ws_err(&mut trace, 400, "PROVIDER_MISMATCH");
    }

    let query_pairs: Vec<(String, String)> =
        parts.uri.query().map(url_parse_query).unwrap_or_default();

    let requested_model = query_pairs
        .iter()
        .find(|(k, _)| k == "model")
        .map(|(_, v)| v.clone());

    let (provider_id, provider, upstream_model, display_model) = match route {
        WsRoute::MiniMaxTts => {
            let Some(prefix) = explicit_prefix else {
                return recorded_ws_err(&mut trace, 400, "PROVIDER_REQUIRED");
            };
            let (pid, p) = match config::find_provider(&registry, prefix) {
                Ok(Some(v)) => v,
                Ok(None) => return recorded_ws_err(&mut trace, 400, "UNKNOWN_PROVIDER"),
                Err(_) => return recorded_ws_err(&mut trace, 503, "REGISTRY_INVALID"),
            };
            (pid, p, None, None)
        }
        WsRoute::OpenAiRealtime => {
            if let Some(prefix) = explicit_prefix {
                let Ok(Some((pid, p))) = config::find_provider(&registry, prefix) else {
                    return recorded_ws_err(&mut trace, 400, "UNKNOWN_PROVIDER");
                };
                let upstream_m = requested_model.as_deref().map(|m| {
                    m.strip_prefix(&format!("{prefix}/"))
                        .unwrap_or(m)
                        .to_string()
                });
                if let Some(ref m) = upstream_m {
                    if !config::valid_model_id(m) {
                        return recorded_ws_err(&mut trace, 400, "UNKNOWN_MODEL");
                    }
                    if config::model_disabled(&p, m) {
                        return recorded_ws_err(&mut trace, 400, "MODEL_DISABLED");
                    }
                }
                let disp = upstream_m.as_ref().map(|m| format!("{prefix}/{m}"));
                (pid, p, upstream_m, disp)
            } else {
                let Some(ref raw_m) = requested_model else {
                    return recorded_ws_err(&mut trace, 400, "PROVIDER_REQUIRED");
                };
                let Some((prefix, up_m)) = raw_m.split_once('/') else {
                    return recorded_ws_err(&mut trace, 400, "PROVIDER_REQUIRED");
                };
                let Ok(Some((pid, p))) = config::find_provider(&registry, prefix) else {
                    return recorded_ws_err(&mut trace, 400, "UNKNOWN_MODEL");
                };
                if !config::valid_model_id(up_m) {
                    return recorded_ws_err(&mut trace, 400, "UNKNOWN_MODEL");
                }
                if config::model_disabled(&p, up_m) {
                    return recorded_ws_err(&mut trace, 400, "MODEL_DISABLED");
                }
                (pid, p, Some(up_m.to_string()), Some(raw_m.clone()))
            }
        }
    };

    if let Some(t) = &mut trace {
        let meta = match route {
            WsRoute::OpenAiRealtime => {
                json!({"realtime": true, "query": parts.uri.query().unwrap_or("")})
            }
            WsRoute::MiniMaxTts => {
                json!({"minimax_tts": true, "query": parts.uri.query().unwrap_or("")})
            }
        };
        t.set_model_and_meta(display_model.as_deref(), meta, true);
        t.stage("routed");
        let fwd = match route {
            WsRoute::OpenAiRealtime => json!({"realtime": true, "model": upstream_model}),
            WsRoute::MiniMaxTts => json!({"minimax_tts": true}),
        };
        t.forwarded(&provider_id, &fwd);
    }

    let permit = match app.permits.clone().try_acquire_owned() {
        Ok(v) => v,
        Err(_) => return recorded_ws_err(&mut trace, 429, "LOCAL_CONCURRENCY_LIMIT"),
    };

    let upstream_key = match tokio::fs::read_to_string(provider["keyFile"].as_str().unwrap()).await
    {
        Ok(v) => v,
        Err(_) => return recorded_ws_err(&mut trace, 503, "PROVIDER_KEY_UNAVAILABLE"),
    };

    let base_url = provider["baseURL"].as_str().unwrap_or("");
    let parsed_ws =
        match build_upstream_ws_url(base_url, route, &query_pairs, upstream_model.as_deref()) {
            Ok(u) => u,
            Err(code) => return recorded_ws_err(&mut trace, 503, code),
        };

    #[cfg(test)]
    let upstream_url = if let Some(ref ovr) = app.upstream_override {
        let mut u = reqwest::Url::parse(ovr).unwrap();
        if let Some(q) = parsed_ws.query() {
            u.set_query(Some(q));
        }
        u.to_string()
    } else {
        parsed_ws.to_string()
    };
    #[cfg(not(test))]
    let upstream_url = parsed_ws.to_string();

    let mut ws_req = match upstream_url.as_str().into_client_request() {
        Ok(r) => r,
        Err(_) => return recorded_ws_err(&mut trace, 503, "REGISTRY_INVALID"),
    };
    let Ok(auth_hdr) = format!("Bearer {}", upstream_key.trim()).parse() else {
        return recorded_ws_err(&mut trace, 503, "PROVIDER_KEY_UNAVAILABLE");
    };
    ws_req.headers_mut().insert("authorization", auth_hdr);

    let offered_protos = subprotocols(&h);
    let has_realtime_proto =
        route == WsRoute::OpenAiRealtime && offered_protos.iter().any(|p| p == "realtime");
    if route == WsRoute::OpenAiRealtime {
        if has_realtime_proto {
            ws_req
                .headers_mut()
                .insert("sec-websocket-protocol", "realtime".parse().unwrap());
        }
        let beta_from_header = header(&h, "openai-beta").map(str::trim).map(String::from);
        let beta_from_proto = offered_protos
            .iter()
            .find_map(|p| p.strip_prefix("openai-beta."))
            .map(|s| format!("realtime={}", s.trim_start_matches("realtime-")));
        if let Some(beta) = beta_from_header {
            if !valid_openai_beta(&beta) {
                return recorded_ws_err(&mut trace, 400, "INVALID_OPENAI_HEADERS");
            }
            ws_req
                .headers_mut()
                .insert("openai-beta", beta.parse().unwrap());
        } else if let Some(beta) = beta_from_proto
            && valid_openai_beta(&beta)
        {
            ws_req
                .headers_mut()
                .insert("openai-beta", beta.parse().unwrap());
        }
    }

    if let Some(t) = &mut trace {
        t.stage("dispatch");
    }

    let proxy = registry["proxy"]
        .as_str()
        .filter(|v| !v.is_empty())
        .map(String::from);

    let upstream_ws = match tokio::time::timeout(
        Duration::from_secs(15),
        connect_upstream(ws_req, &upstream_url, proxy.as_deref()),
    )
    .await
    {
        Ok(Ok(ws)) => {
            if let Some(t) = &mut trace {
                t.headers(101);
            }
            ws
        }
        Ok(Err(ConnectFailure::Http(status))) => {
            let code = format!("UPSTREAM_{status}");
            return recorded_ws_err(&mut trace, status, &code);
        }
        Ok(Err(ConnectFailure::Transport)) | Err(_) => {
            return recorded_ws_err(&mut trace, 502, "UPSTREAM_UNAVAILABLE");
        }
    };

    let mut upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &app).await {
        Ok(u) => u,
        Err(_) => return recorded_ws_err(&mut trace, 400, "WEBSOCKET_UPGRADE_REQUIRED"),
    };
    if has_realtime_proto {
        upgrade = upgrade.protocols(["realtime"]);
    }
    let prefix_owned = explicit_prefix.map(String::from);
    upgrade.on_upgrade(move |client_ws| {
        bridge(client_ws, upstream_ws, route, prefix_owned, trace, permit)
    })
}

fn url_parse_query(q: &str) -> Vec<(String, String)> {
    reqwest::Url::parse(&format!("http://localhost/?{q}"))
        .map(|u| u.query_pairs().into_owned().collect())
        .unwrap_or_default()
}

enum ConnectFailure {
    Http(u16),
    Transport,
}

async fn connect_upstream(
    ws_req: tokio_tungstenite::tungstenite::handshake::client::Request,
    upstream_url: &str,
    proxy: Option<&str>,
) -> std::result::Result<WebSocketStream<MaybeTlsStream<TcpStream>>, ConnectFailure> {
    let parsed = reqwest::Url::parse(upstream_url).map_err(|_| ConnectFailure::Transport)?;
    let is_tls = parsed.scheme() == "wss";
    let connector = if is_tls {
        Connector::Rustls(network::upstream_tls_config())
    } else {
        Connector::Plain
    };

    if let Some(proxy_url) = proxy
        && is_tls
    {
        let p = reqwest::Url::parse(proxy_url).map_err(|_| ConnectFailure::Transport)?;
        let phost = p.host_str().ok_or(ConnectFailure::Transport)?;
        let pport = p.port_or_known_default().ok_or(ConnectFailure::Transport)?;
        let uhost = parsed.host_str().ok_or(ConnectFailure::Transport)?;
        let uport = parsed
            .port_or_known_default()
            .ok_or(ConnectFailure::Transport)?;

        let mut tcp = TcpStream::connect((phost, pport))
            .await
            .map_err(|_| ConnectFailure::Transport)?;
        let target = format!("{uhost}:{uport}");
        let connect_req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
        tcp.write_all(connect_req.as_bytes())
            .await
            .map_err(|_| ConnectFailure::Transport)?;
        let mut reader = BufReader::new(&mut tcp);
        let mut status_line = String::new();
        reader
            .read_line(&mut status_line)
            .await
            .map_err(|_| ConnectFailure::Transport)?;
        let ok = status_line.split_whitespace().nth(1) == Some("200");
        if !ok {
            return Err(ConnectFailure::Transport);
        }
        loop {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|_| ConnectFailure::Transport)?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
        }
        drop(reader);

        let (ws, _) =
            tokio_tungstenite::client_async_tls_with_config(ws_req, tcp, None, Some(connector))
                .await
                .map_err(map_ws_err)?;
        Ok(ws)
    } else {
        let (ws, _) =
            tokio_tungstenite::connect_async_tls_with_config(ws_req, None, false, Some(connector))
                .await
                .map_err(map_ws_err)?;
        Ok(ws)
    }
}

fn map_ws_err(e: tokio_tungstenite::tungstenite::Error) -> ConnectFailure {
    if let tokio_tungstenite::tungstenite::Error::Http(resp) = e {
        ConnectFailure::Http(resp.status().as_u16())
    } else {
        ConnectFailure::Transport
    }
}

fn axum_to_ws(msg: AxumMsg) -> Option<WsMsg> {
    match msg {
        AxumMsg::Text(t) => Some(WsMsg::Text(t.as_str().into())),
        AxumMsg::Binary(b) => Some(WsMsg::Binary(b)),
        AxumMsg::Ping(b) => Some(WsMsg::Ping(b)),
        AxumMsg::Pong(b) => Some(WsMsg::Pong(b)),
        AxumMsg::Close(c) => Some(WsMsg::Close(c.map(|f| WsCloseFrame {
            code: CloseCode::from(f.code),
            reason: f.reason.as_str().into(),
        }))),
    }
}

fn ws_to_axum(msg: WsMsg) -> Option<AxumMsg> {
    match msg {
        WsMsg::Text(t) => Some(AxumMsg::Text(t.as_str().into())),
        WsMsg::Binary(b) => Some(AxumMsg::Binary(b)),
        WsMsg::Ping(b) => Some(AxumMsg::Ping(b)),
        WsMsg::Pong(b) => Some(AxumMsg::Pong(b)),
        WsMsg::Close(c) => Some(AxumMsg::Close(c.map(|f| AxumCloseFrame {
            code: u16::from(f.code),
            reason: f.reason.to_string().into(),
        }))),
        WsMsg::Frame(_) => None,
    }
}

fn add_opt(acc: &mut Option<u64>, add: Option<u64>) {
    if let Some(v) = add {
        *acc = Some(acc.unwrap_or(0).saturating_add(v));
    }
}

fn rewrite_minimax_task_start(msg: AxumMsg, prefix: Option<&str>) -> Option<WsMsg> {
    if let (AxumMsg::Text(txt), Some(prefix)) = (&msg, prefix)
        && let Ok(mut v) = serde_json::from_str::<Value>(txt.as_str())
        && v["event"] == "task_start"
        && let Some(raw_model) = v["model"].as_str()
        && let Some(stripped) = raw_model.strip_prefix(&format!("{prefix}/"))
    {
        v["model"] = json!(stripped);
        return Some(WsMsg::Text(v.to_string().into()));
    }
    axum_to_ws(msg)
}

async fn bridge(
    client_ws: WebSocket,
    upstream_ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    route: WsRoute,
    explicit_prefix: Option<String>,
    mut trace: Option<Flight>,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    let (mut c_tx, mut c_rx) = client_ws.split();
    let (mut u_tx, mut u_rx) = upstream_ws.split();
    let mut session_id: Option<String> = None;
    let mut last_response_id: Option<String> = None;
    let mut usage = Usage::default();
    let mut usage_characters: Option<u64> = None;
    let mut ws_failed = false;
    let mut messages_in = 0u64;
    let mut messages_out = 0u64;
    let mut recorded_first = false;

    loop {
        tokio::select! {
            c_msg = c_rx.next() => {
                match c_msg {
                    Some(Ok(msg)) => {
                        messages_in += 1;
                        let is_close = matches!(msg, AxumMsg::Close(_));
                        let out = match route {
                            WsRoute::MiniMaxTts => {
                                rewrite_minimax_task_start(msg, explicit_prefix.as_deref())
                            }
                            WsRoute::OpenAiRealtime => axum_to_ws(msg),
                        };
                        if let Some(w) = out
                            && u_tx.send(w).await.is_err()
                        {
                            break;
                        }
                        if is_close {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            u_msg = u_rx.next() => {
                match u_msg {
                    Some(Ok(msg)) => {
                        messages_out += 1;
                        if !recorded_first
                            && let Some(t) = &mut trace
                        {
                            recorded_first = true;
                            t.chunk(b"");
                        }
                        if let WsMsg::Text(ref txt) = msg
                            && let Ok(v) = serde_json::from_str::<Value>(txt.as_str())
                        {
                            match route {
                                WsRoute::OpenAiRealtime => {
                                    if let Some(sid) =
                                        v.pointer("/session/id").and_then(Value::as_str)
                                    {
                                        session_id = Some(sid.to_string());
                                    }
                                    if v["type"] == "response.done" {
                                        if let Some(rid) =
                                            v.pointer("/response/id").and_then(Value::as_str)
                                        {
                                            last_response_id = Some(rid.to_string());
                                        }
                                        if let Some(u) = v.pointer("/response/usage") {
                                            let parsed = Usage::from_json(u, false);
                                            add_opt(&mut usage.input, parsed.input);
                                            add_opt(&mut usage.output, parsed.output);
                                            add_opt(&mut usage.cache_read, parsed.cache_read);
                                            add_opt(&mut usage.cache_write, parsed.cache_write);
                                            add_opt(&mut usage.reasoning, parsed.reasoning);
                                        }
                                    }
                                }
                                WsRoute::MiniMaxTts => {
                                    if let Some(sid) =
                                        v.get("session_id").and_then(Value::as_str)
                                    {
                                        session_id = Some(sid.to_string());
                                    }
                                    if let Some(tid) = v.get("trace_id").and_then(Value::as_str) {
                                        last_response_id = Some(tid.to_string());
                                    }
                                    if v.pointer("/base_resp/status_code")
                                        .and_then(Value::as_i64)
                                        .is_some_and(|c| c != 0)
                                    {
                                        ws_failed = true;
                                    }
                                    if let Some(chars) = v
                                        .pointer("/extra_info/usage_characters")
                                        .and_then(Value::as_u64)
                                    {
                                        usage_characters = Some(chars);
                                    }
                                }
                            }
                        }
                        let is_close = matches!(msg, WsMsg::Close(_));
                        if let Some(a) = ws_to_axum(msg)
                            && c_tx.send(a).await.is_err()
                        {
                            break;
                        }
                        if is_close {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
    }

    if let Some(t) = &mut trace {
        let mut meta = match route {
            WsRoute::OpenAiRealtime => json!({
                "realtime": true,
                "session_id": session_id,
                "messages_in": messages_in,
                "messages_out": messages_out
            }),
            WsRoute::MiniMaxTts => json!({
                "minimax_tts": true,
                "session_id": session_id,
                "messages_in": messages_in,
                "messages_out": messages_out
            }),
        };
        if let Some(chars) = usage_characters {
            meta["usage_characters"] = json!(chars);
        }
        t.set_usage_and_response(last_response_id.or(session_id), usage, meta);
        t.finish(if ws_failed {
            Some("UPSTREAM_EVENT_ERROR")
        } else {
            None
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::Store;
    use std::sync::Arc;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::{
        Request as ServerReq, Response as ServerResp,
    };

    #[tokio::test]
    async fn realtime_ws_enforces_auth_bridges_text_and_binary_and_records_telemetry() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let keyfile = d.path().join("openai.key");
        config::write(&keyfile, b"OPENAI_RT_FIXTURE").unwrap();
        config::save(
            &d.path().join("providers.json"),
            &json!({
                "providers": {
                    "local-openai": {
                        "prefix": "openai",
                        "enabled": true,
                        "baseURL": "https://api.openai.com/v1",
                        "keyFile": keyfile,
                        "models": [{"id": "gpt-5.4-mini", "maxTokens": 128}]
                    }
                }
            }),
        )
        .unwrap();

        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            while let Ok((stream, _)) = mock_listener.accept().await {
                tokio::spawn(async move {
                    let mut captured_auth = String::new();
                    let mut captured_uri = String::new();
                    let ws = accept_hdr_async(stream, |req: &ServerReq, mut resp: ServerResp| {
                        captured_auth = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        captured_uri = req.uri().to_string();
                        if let Some(proto) = req.headers().get("sec-websocket-protocol") {
                            resp.headers_mut()
                                .insert("sec-websocket-protocol", proto.clone());
                        }
                        Ok(resp)
                    })
                    .await
                    .unwrap();
                    assert_eq!(captured_auth, "Bearer OPENAI_RT_FIXTURE");
                    assert!(captured_uri.contains("model=gpt-realtime-2.1-mini"));
                    assert!(!captured_uri.contains("openai%2F"));
                    let (mut tx, mut rx) = ws.split();
                    tx.send(WsMsg::Text(
                        json!({"type":"session.created","session":{"id":"sess_rt_1"}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                    while let Some(Ok(msg)) = rx.next().await {
                        match msg {
                            WsMsg::Text(t) => {
                                assert!(t.as_str().contains("ping"));
                                tx.send(WsMsg::Text(
                                    json!({
                                        "type": "response.done",
                                        "response": {
                                            "id": "resp_rt_1",
                                            "usage": {"input_tokens": 12, "output_tokens": 4}
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            }
                            WsMsg::Binary(b) => {
                                tx.send(WsMsg::Binary(b)).await.unwrap();
                            }
                            WsMsg::Close(_) => break,
                            _ => {}
                        }
                    }
                });
            }
        });

        let store = Store::open(d.path()).unwrap();
        let gw_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_port = gw_listener.local_addr().unwrap().port();
        let app = crate::gateway::router(App {
            telemetry: Some(store.clone()),
            upstream_override: Some(format!("ws://{mock_addr}/v1/realtime")),
            dir: d.path().into(),
            port: gw_port,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        let gw_task = tokio::spawn(async move { axum::serve(gw_listener, app).await.unwrap() });

        let hub_key = std::fs::read_to_string(d.path().join("hub.key")).unwrap();
        let hub_key = hub_key.trim().to_string();

        // Reject bad host (403) and missing key (401)
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(
            client
                .get(format!(
                    "http://127.0.0.1:{gw_port}/v1/realtime?model=openai/gpt-realtime-2.1-mini"
                ))
                .header("origin", "https://evil.example")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            client
                .get(format!(
                    "http://127.0.0.1:{gw_port}/v1/realtime?model=openai/gpt-realtime-2.1-mini"
                ))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );

        // Test both /v1/realtime (Bearer) and /p/openai/v1/realtime (Sec-WebSocket-Protocol)
        for (path, use_subproto) in [
            ("/v1/realtime?model=openai/gpt-realtime-2.1-mini", false),
            ("/p/openai/v1/realtime?model=gpt-realtime-2.1-mini", true),
        ] {
            let mut req = format!("ws://127.0.0.1:{gw_port}{path}")
                .into_client_request()
                .unwrap();
            if use_subproto {
                req.headers_mut().insert(
                    "sec-websocket-protocol",
                    format!("realtime, openai-insecure-api-key.{hub_key}")
                        .parse()
                        .unwrap(),
                );
            } else {
                req.headers_mut().insert(
                    "authorization",
                    format!("Bearer {hub_key}").parse().unwrap(),
                );
            }
            let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
            let (mut tx, mut rx) = ws.split();
            let first = rx.next().await.unwrap().unwrap();
            assert!(first.to_text().unwrap().contains("sess_rt_1"));
            tx.send(WsMsg::Text("{\"type\":\"ping\"}".into()))
                .await
                .unwrap();
            let second = rx.next().await.unwrap().unwrap();
            assert!(second.to_text().unwrap().contains("resp_rt_1"));
            tx.send(WsMsg::Binary(vec![0x01, 0x02, 0xFF].into()))
                .await
                .unwrap();
            let bin = rx.next().await.unwrap().unwrap();
            assert_eq!(bin.into_data(), vec![0x01, 0x02, 0xFF]);
            tx.send(WsMsg::Close(None)).await.unwrap();
            // Drain until stream ends so server bridge completes telemetry save.
            while rx.next().await.is_some() {}
        }

        let mut items = vec![];
        let mut all_len = 0usize;
        for _ in 0..40 {
            let list = store
                .requests(&crate::telemetry::Filter::default())
                .unwrap();
            let all_items = list["items"].as_array().cloned().unwrap_or_default();
            all_len = all_items.len();
            items = all_items
                .into_iter()
                .filter(|it| it["status"] == "success")
                .collect();
            if items.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(all_len, 3);
        assert_eq!(items.len(), 2);
        for item in items {
            assert_eq!(item["status"], "success");
            assert_eq!(item["provider"], "local-openai");
            assert_eq!(item["input"], 12);
            assert_eq!(item["output"], 4);
            let detail = store.request(item["id"].as_str().unwrap()).unwrap();
            assert_eq!(detail["protocol"], "openai-realtime");
            assert_eq!(detail["response_id"], "resp_rt_1");
            let s = detail.to_string();
            assert!(!s.contains("OPENAI_RT_FIXTURE") && !s.contains(&hub_key));
        }

        gw_task.abort();
        mock_server.abort();
    }

    #[test]
    fn build_upstream_ws_url_maps_origins_and_rejects_unsafe_bases() {
        let rt = build_upstream_ws_url(
            "https://api.openai.com/v1",
            WsRoute::OpenAiRealtime,
            &[("model".into(), "openai/gpt-rt".into())],
            Some("gpt-rt"),
        )
        .unwrap();
        assert_eq!(rt.as_str(), "wss://api.openai.com/v1/realtime?model=gpt-rt");

        let mm = build_upstream_ws_url(
            "https://api.minimax.cn/v1",
            WsRoute::MiniMaxTts,
            &[("GroupId".into(), "g123".into())],
            None,
        )
        .unwrap();
        assert_eq!(
            mm.as_str(),
            "wss://api.minimax.cn/ws/v1/t2a_v2?GroupId=g123"
        );

        let mm_port = build_upstream_ws_url(
            "https://api.minimax.io:8443/v1",
            WsRoute::MiniMaxTts,
            &[],
            None,
        )
        .unwrap();
        assert_eq!(mm_port.as_str(), "wss://api.minimax.io:8443/ws/v1/t2a_v2");

        assert!(
            build_upstream_ws_url("http://api.minimax.cn/v1", WsRoute::MiniMaxTts, &[], None)
                .is_err()
        );
        assert!(
            build_upstream_ws_url(
                "https://user:pass@api.minimax.cn/v1",
                WsRoute::MiniMaxTts,
                &[],
                None,
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn minimax_ws_tts_enforces_explicit_provider_proxies_and_records_telemetry() {
        let d = tempfile::tempdir().unwrap();
        config::init(d.path()).unwrap();
        let keyfile = d.path().join("minimax.key");
        config::write(&keyfile, b"MINIMAX_WS_FIXTURE").unwrap();
        config::save(
            &d.path().join("providers.json"),
            &json!({
                "providers": {
                    "local-minimax": {
                        "prefix": "minimax",
                        "enabled": true,
                        "baseURL": "https://api.minimax.cn/v1",
                        "keyFile": keyfile,
                        "models": [{"id": "speech-2.8-hd", "maxTokens": 128}]
                    }
                }
            }),
        )
        .unwrap();

        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_server = tokio::spawn(async move {
            while let Ok((stream, _)) = mock_listener.accept().await {
                tokio::spawn(async move {
                    let mut captured_auth = String::new();
                    let mut captured_uri = String::new();
                    let mut has_openai_beta = false;
                    let ws = accept_hdr_async(stream, |req: &ServerReq, resp: ServerResp| {
                        captured_auth = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        captured_uri = req.uri().to_string();
                        has_openai_beta = req.headers().contains_key("openai-beta");
                        Ok(resp)
                    })
                    .await
                    .unwrap();
                    assert_eq!(captured_auth, "Bearer MINIMAX_WS_FIXTURE");
                    assert_eq!(captured_uri, "/ws/v1/t2a_v2?GroupId=g123");
                    assert!(!has_openai_beta);
                    let (mut tx, mut rx) = ws.split();
                    tx.send(WsMsg::Text(
                        json!({"event": "connected_success", "session_id": "mm_sess_1"})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                    while let Some(Ok(msg)) = rx.next().await {
                        match msg {
                            WsMsg::Text(t) => {
                                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                                if v["event"] == "task_start" {
                                    assert_eq!(v["model"], "speech-2.8-hd");
                                    tx.send(WsMsg::Text(
                                        json!({"event": "task_started"}).to_string().into(),
                                    ))
                                    .await
                                    .unwrap();
                                } else if v["event"] == "task_continue" {
                                    tx.send(WsMsg::Text(
                                        json!({"event": "task_continued", "data": {"audio": "494433"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await
                                    .unwrap();
                                } else if v["event"] == "task_finish" {
                                    let fail = v["trigger_error"] == true;
                                    tx.send(WsMsg::Text(
                                        json!({
                                            "event": "task_finished",
                                            "trace_id": "trace_ws_1",
                                            "extra_info": {"usage_characters": 42},
                                            "base_resp": {"status_code": if fail { 2061 } else { 0 }, "status_msg": "ok"}
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await
                                    .unwrap();
                                }
                            }
                            WsMsg::Close(_) => break,
                            _ => {}
                        }
                    }
                });
            }
        });

        let store = Store::open(d.path()).unwrap();
        let gw_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_port = gw_listener.local_addr().unwrap().port();
        let app = crate::gateway::router(App {
            telemetry: Some(store.clone()),
            upstream_override: Some(format!("ws://{mock_addr}/ws/v1/t2a_v2")),
            dir: d.path().into(),
            port: gw_port,
            permits: Arc::new(tokio::sync::Semaphore::new(8)),
        });
        let gw_task = tokio::spawn(async move { axum::serve(gw_listener, app).await.unwrap() });

        let hub_key = std::fs::read_to_string(d.path().join("hub.key"))
            .unwrap()
            .trim()
            .to_string();

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        // Missing provider -> 400 PROVIDER_REQUIRED
        assert_eq!(
            client
                .get(format!(
                    "http://127.0.0.1:{gw_port}/ws/v1/t2a_v2?GroupId=g123"
                ))
                .header("authorization", format!("Bearer {hub_key}"))
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
        // Provider mismatch -> 400 PROVIDER_MISMATCH
        assert_eq!(
            client
                .get(format!("http://127.0.0.1:{gw_port}/p/minimax/ws/v1/t2a_v2"))
                .header("authorization", format!("Bearer {hub_key}"))
                .header("x-loom-provider", "other")
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
        // Evil origin -> 403
        assert_eq!(
            client
                .get(format!("http://127.0.0.1:{gw_port}/p/minimax/ws/v1/t2a_v2"))
                .header("origin", "https://evil.example")
                .header("authorization", format!("Bearer {hub_key}"))
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        // Missing key -> 401
        assert_eq!(
            client
                .get(format!("http://127.0.0.1:{gw_port}/p/minimax/ws/v1/t2a_v2"))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );

        for (path, use_header, trigger_error) in [
            ("/ws/v1/t2a_v2?GroupId=g123", true, false),
            ("/p/minimax/ws/v1/t2a_v2?GroupId=g123", false, true),
        ] {
            let mut req = format!("ws://127.0.0.1:{gw_port}{path}")
                .into_client_request()
                .unwrap();
            req.headers_mut().insert(
                "authorization",
                format!("Bearer {hub_key}").parse().unwrap(),
            );
            if use_header {
                req.headers_mut()
                    .insert("x-loom-provider", "minimax".parse().unwrap());
            }
            let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
            let (mut tx, mut rx) = ws.split();
            let first = rx.next().await.unwrap().unwrap();
            assert!(first.to_text().unwrap().contains("connected_success"));
            tx.send(WsMsg::Text(
                json!({"event": "task_start", "model": "minimax/speech-2.8-hd"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            assert!(
                rx.next()
                    .await
                    .unwrap()
                    .unwrap()
                    .to_text()
                    .unwrap()
                    .contains("task_started")
            );
            tx.send(WsMsg::Text(
                json!({"event": "task_continue", "text": "hello"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            assert!(
                rx.next()
                    .await
                    .unwrap()
                    .unwrap()
                    .to_text()
                    .unwrap()
                    .contains("task_continued")
            );
            tx.send(WsMsg::Text(
                json!({"event": "task_finish", "trigger_error": trigger_error})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            assert!(
                rx.next()
                    .await
                    .unwrap()
                    .unwrap()
                    .to_text()
                    .unwrap()
                    .contains("task_finished")
            );
            tx.send(WsMsg::Close(None)).await.unwrap();
            while rx.next().await.is_some() {}
        }

        let mut tts_items = vec![];
        for _ in 0..40 {
            let list = store
                .requests(&crate::telemetry::Filter::default())
                .unwrap();
            let all_items = list["items"].as_array().cloned().unwrap_or_default();
            tts_items = all_items
                .into_iter()
                .filter(|it| it["status"] == "success" || it["status"] == "failed")
                .filter(|it| it["provider"] == "local-minimax")
                .collect();
            if tts_items.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(tts_items.len(), 2);
        let success_count = tts_items
            .iter()
            .filter(|it| it["status"] == "success")
            .count();
        let failed_count = tts_items
            .iter()
            .filter(|it| it["status"] == "failed")
            .count();
        assert_eq!(success_count, 1);
        assert_eq!(failed_count, 1);
        for item in tts_items {
            assert!(item["input"].is_null());
            assert!(item["output"].is_null());
            let detail = store.request(item["id"].as_str().unwrap()).unwrap();
            assert_eq!(detail["protocol"], "minimax-tts");
            assert_eq!(detail["response_id"], "trace_ws_1");
            assert_eq!(detail["response"]["usage_characters"], 42);
            let s = detail.to_string();
            assert!(!s.contains("MINIMAX_WS_FIXTURE") && !s.contains(&hub_key));
        }

        gw_task.abort();
        mock_server.abort();
    }
}
