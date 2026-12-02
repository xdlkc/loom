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

fn auth_ws(h: &HeaderMap, key: &str) -> bool {
    let raw = header(h, "authorization");
    let bearer = raw.and_then(|s| s.strip_prefix("Bearer "));
    if raw.is_some() && bearer.is_none() {
        return false;
    }
    let proto_keys: Vec<String> = subprotocols(h)
        .into_iter()
        .filter_map(|p| p.strip_prefix("openai-insecure-api-key.").map(String::from))
        .collect();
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
    handle_inner(app, None, req).await
}

pub async fn handle_provider_ws(
    State(app): State<App>,
    Path(prefix): Path<String>,
    req: Request,
) -> Response {
    handle_inner(app, Some(prefix), req).await
}

async fn handle_inner(app: App, path_prefix: Option<String>, req: Request) -> Response {
    let (mut parts, _) = req.into_parts();
    let h = parts.headers.clone();
    if !check_loopback_headers(&h, app.port) {
        return ws_err(403, "LOCAL_CLIENTS_ONLY");
    }

    let mut trace = app
        .telemetry
        .clone()
        .map(|store| Flight::start(store, &app.dir, &h, "openai-realtime"));

    let key = match tokio::fs::read_to_string(app.dir.join("hub.key")).await {
        Ok(v) => v,
        Err(_) => return recorded_ws_err(&mut trace, 503, "LOCAL_KEY_UNAVAILABLE"),
    };
    if !auth_ws(&h, key.trim()) {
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
        && (hp.is_empty()
            || !hp.as_bytes()[0].is_ascii_lowercase()
            || !hp
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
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

    let (provider_id, provider, upstream_model, display_model) =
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
        };

    if let Some(t) = &mut trace {
        t.set_model_and_meta(
            display_model.as_deref(),
            json!({"realtime": true, "query": parts.uri.query().unwrap_or("")}),
            true,
        );
        t.stage("routed");
        t.forwarded(
            &provider_id,
            &json!({"realtime": true, "model": upstream_model}),
        );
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

    let base_url = provider["baseURL"].as_str().unwrap().trim_end_matches('/');
    let ws_base = if let Some(rest) = base_url.strip_prefix("https://") {
        format!("wss://{rest}/realtime")
    } else {
        return recorded_ws_err(&mut trace, 503, "REGISTRY_INVALID");
    };

    let mut parsed_ws = match reqwest::Url::parse(&ws_base) {
        Ok(u) => u,
        Err(_) => return recorded_ws_err(&mut trace, 503, "REGISTRY_INVALID"),
    };
    {
        let mut qp = parsed_ws.query_pairs_mut();
        for (k, v) in &query_pairs {
            if k == "model" {
                if let Some(ref up_m) = upstream_model {
                    qp.append_pair("model", up_m);
                }
            } else {
                qp.append_pair(k, v);
            }
        }
    }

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
    let has_realtime_proto = offered_protos.iter().any(|p| p == "realtime");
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
    upgrade.on_upgrade(move |client_ws| bridge(client_ws, upstream_ws, trace, permit))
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

async fn bridge(
    client_ws: WebSocket,
    upstream_ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    mut trace: Option<Flight>,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    let (mut c_tx, mut c_rx) = client_ws.split();
    let (mut u_tx, mut u_rx) = upstream_ws.split();
    let mut session_id: Option<String> = None;
    let mut last_response_id: Option<String> = None;
    let mut usage = Usage::default();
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
                        if let Some(w) = axum_to_ws(msg)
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
                            if let Some(sid) = v.pointer("/session/id").and_then(Value::as_str) {
                                session_id = Some(sid.to_string());
                            }
                            if v["type"] == "response.done" {
                                if let Some(rid) = v.pointer("/response/id").and_then(Value::as_str) {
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
        t.set_usage_and_response(
            last_response_id.or_else(|| session_id.clone()),
            usage,
            json!({
                "realtime": true,
                "session_id": session_id,
                "messages_in": messages_in,
                "messages_out": messages_out
            }),
        );
        t.finish(None);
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
}
