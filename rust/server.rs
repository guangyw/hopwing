use crate::{
    auth::{Auth, ReauthRequired, Session},
    bridge::{self, Wire},
    config::{BUILD_ID, Config},
    media, models, policy, sse,
    usage::Usage,
};
use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, uri::Authority},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io::ErrorKind, sync::Arc};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::Semaphore};
use uuid::Uuid;

const BUFFER_LIMIT: usize = 32 * 1024 * 1024;

#[cfg(test)]
mod tests;

struct App {
    cfg: Config,
    id: String,
    client: reqwest::Client,
    auth: Auth,
    sessions: policy::Sessions,
    slots: Option<Arc<Semaphore>>,
    #[cfg(test)]
    upstream: Option<String>,
}

impl App {
    fn new(cfg: Config) -> Result<Self> {
        let client = cfg.client()?;
        Self::with_client(cfg, client)
    }

    fn with_client(cfg: Config, client: reqwest::Client) -> Result<Self> {
        cfg.validate_server()?;
        Ok(Self {
            id: cfg.id()?,
            auth: cfg.auth(client.clone()),
            client,
            sessions: policy::Sessions::default(),
            slots: (cfg.concurrency != 0).then(|| Arc::new(Semaphore::new(cfg.concurrency))),
            cfg,
            #[cfg(test)]
            upstream: None,
        })
    }
    fn router(self) -> Router {
        Router::new().fallback(handle).with_state(Arc::new(self))
    }
}

pub async fn bind(cfg: &mut Config) -> Result<TcpListener> {
    cfg.validate_server()?;
    let last = cfg.port.saturating_add(if cfg.fallback { 20 } else { 0 });
    for port in cfg.port..=last {
        match TcpListener::bind((cfg.host, port)).await {
            Ok(listener) => {
                cfg.port = port;
                return Ok(listener);
            }
            Err(e) if e.kind() == ErrorKind::AddrInUse && port < last => continue,
            Err(e) => {
                return Err(e).context(format!(
                    "Cannot listen on {}:{port}; check HOPWING_PORT",
                    cfg.host
                ));
            }
        }
    }
    unreachable!()
}

pub async fn serve(mut cfg: Config) -> Result<()> {
    let listener = bind(&mut cfg).await?;
    let addr = listener.local_addr()?;
    let router = App::new(cfg)?.router();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tracing::info!("Listening on {addr}");
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            tokio::select! { _=tokio::signal::ctrl_c()=>{},_=term.recv()=>{} }
        })
        .await?;
    Ok(())
}

#[derive(Deserialize, Default)]
struct Params {
    challenge: Option<String>,
    client_version: Option<String>,
}

struct Failure(StatusCode, &'static str, String);
impl Failure {
    fn bad(message: impl Into<String>) -> Self {
        Self(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            message.into(),
        )
    }
    fn upstream(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_GATEWAY, "upstream_error", message.into())
    }
    fn large() -> Self {
        Self(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            "request body is too large".into(),
        )
    }
    fn render(self, wire: Wire) -> Response {
        let Self(status, kind, message) = self;
        let body = match wire {
            Wire::Messages => {
                let kind = match kind {
                    "upstream_error" if status == StatusCode::TOO_MANY_REQUESTS => {
                        "rate_limit_error"
                    }
                    "upstream_error" | "upstream_authentication_error" => "api_error",
                    _ => kind,
                };
                json!({"type":"error","error":{"message":message,"type":kind}})
            }
            Wire::Gemini => {
                let label = match status.as_u16() {
                    400 => "INVALID_ARGUMENT",
                    401 => "UNAUTHENTICATED",
                    403 => "PERMISSION_DENIED",
                    404 => "NOT_FOUND",
                    429 => "RESOURCE_EXHAUSTED",
                    503 => "UNAVAILABLE",
                    _ => "INTERNAL",
                };
                json!({"error":{"code":status.as_u16(),"status":label,"message":message}})
            }
            _ => json!({"error":{"type":kind,"message":message}}),
        };
        (status, Json(body)).into_response()
    }
}

fn local(authority: &str) -> bool {
    authority.parse::<Authority>().is_ok_and(|a| {
        !a.as_str().contains('@')
            && (matches!(a.host(), "127.0.0.1" | "[::1]")
                || a.host().eq_ignore_ascii_case("localhost"))
    })
}

fn authorize(cfg: &Config, headers: &HeaderMap, path: &str, wire: Wire) -> Result<(), Failure> {
    let field = |key: &str| headers.get(key).and_then(|v| v.to_str().ok());
    if headers.get_all("host").iter().count() != 1 || !field("host").is_some_and(local) {
        return Err(Failure(
            StatusCode::FORBIDDEN,
            "permission_error",
            "forbidden host".into(),
        ));
    }
    for origin in headers.get_all("origin") {
        let allowed = origin
            .to_str()
            .ok()
            .and_then(|s| {
                s.strip_prefix("http://")
                    .or_else(|| s.strip_prefix("https://"))
            })
            .is_some_and(local);
        if !allowed {
            return Err(Failure(
                StatusCode::FORBIDDEN,
                "permission_error",
                "forbidden origin".into(),
            ));
        }
    }
    if let Some(length) = headers.get("content-length") {
        let declared = length
            .to_str()
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .ok_or_else(|| Failure::bad("invalid content-length"))?;
        if cfg.max_body > 0 && declared > cfg.max_body {
            return Err(Failure::large());
        }
    }
    if matches!(path, "/" | "/health") {
        return Ok(());
    }
    let supplied = field("authorization")
        .and_then(|s| s.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, v)| v)
        .or_else(|| field("x-api-key"))
        .or_else(|| {
            if wire == Wire::Gemini || path == "/v1/models" {
                field("x-goog-api-key")
            } else {
                None
            }
        });
    if !supplied.is_some_and(|s| bool::from(s.as_bytes().ct_eq(cfg.key.as_bytes()))) {
        return Err(Failure(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid API key".into(),
        ));
    }
    Ok(())
}

async fn handle(State(app): State<Arc<App>>, req: Request) -> Response {
    let path = req.uri().path();
    let wire = if path.starts_with("/v1/messages") {
        Wire::Messages
    } else if path == "/v1/responses" {
        Wire::Responses
    } else if path.starts_with("/v1beta/models") || path.starts_with("/v1/models/") {
        Wire::Gemini
    } else {
        Wire::Chat
    };
    dispatch(app, req, wire)
        .await
        .unwrap_or_else(|e| e.render(wire))
}

async fn dispatch(app: Arc<App>, req: Request, wire: Wire) -> Result<Response, Failure> {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path();
    let headers = &parts.headers;
    authorize(&app.cfg, headers, path, wire)?;
    let not_found = || {
        let message = match wire {
            Wire::Gemini if path.contains("/models/gemini-4-neon:") => {
                "Unsupported generation method"
            }
            Wire::Gemini => "Model not found",
            _ => "Not found",
        };
        Failure(StatusCode::NOT_FOUND, "not_found_error", message.into())
    };
    if parts.method == Method::GET {
        let params = Query::<Params>::try_from_uri(&parts.uri)
            .map_err(|_| Failure::bad("Invalid query"))?
            .0;
        let data = match path {
            "/" => json!({"status":"ok","service":"hopwing","build_id":BUILD_ID}),
            "/health" => {
                let mut result = json!({"status":"ok","build_id":BUILD_ID,"config_id":app.id,"port":app.cfg.port});
                if let Some(challenge) = params.challenge.filter(|v| !v.is_empty()) {
                    result["proof"] = json!(
                        app.cfg
                            .proof(format!("{}:{challenge}", app.cfg.port).as_bytes())
                    );
                }
                result
            }
            "/v1/models" if params.client_version.is_some() => json!({"models":[]}),
            "/v1/models" => models::catalog(
                headers.contains_key("anthropic-version") || headers.contains_key("x-api-key"),
            ),
            "/v1beta/models" => json!({"models":[models::gemini()]}),
            "/v1/models/gemini-4-neon" | "/v1beta/models/gemini-4-neon" => models::gemini(),
            _ => return Err(not_found()),
        };
        return Ok(Json(data).into_response());
    }
    if parts.method != Method::POST {
        return Err(not_found());
    }
    let gemini_stream = match path {
        "/v1/chat/completions" | "/v1/responses" | "/v1/messages" | "/v1/messages/count_tokens" => {
            false
        }
        "/v1/models/gemini-4-neon:generateContent"
        | "/v1beta/models/gemini-4-neon:generateContent" => false,
        "/v1/models/gemini-4-neon:streamGenerateContent"
        | "/v1beta/models/gemini-4-neon:streamGenerateContent" => true,
        _ => return Err(not_found()),
    };
    let permit = match &app.slots {
        Some(s) => Some(
            s.clone()
                .acquire_owned()
                .await
                .map_err(|_| Failure::upstream("Proxy shutting down"))?,
        ),
        None => None,
    };
    let limit = match app.cfg.max_body {
        0 => usize::MAX,
        n => n,
    };
    let bytes = tokio::time::timeout(app.cfg.read_timeout, to_bytes(body, limit))
        .await
        .map_err(|_| {
            Failure(
                StatusCode::REQUEST_TIMEOUT,
                "invalid_request_error",
                "Request timed out".into(),
            )
        })?
        .map_err(|e| {
            if std::error::Error::source(&e)
                .is_some_and(|e| e.is::<http_body_util::LengthLimitError>())
            {
                Failure::large()
            } else {
                Failure::bad("Could not read request body")
            }
        })?;
    let force_chat = headers
        .get("x-hopwing-messages-mode")
        .or_else(|| headers.get("x-agentmux-messages-mode"))
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"chat"));
    let count = path == "/v1/messages/count_tokens";
    let state = app.clone();
    // Dropping an HTTP request does not cancel CPU work already running on this pool.
    // Keep the permit with that work until it finishes, even on client disconnect.
    let (work, permit) = tokio::task::spawn_blocking(move || {
        (
            prepare(&state, wire, bytes, force_chat, gemini_stream, count),
            permit,
        )
    })
    .await
    .map_err(|_| Failure::upstream("Request processing failed"))?;
    let job = match work? {
        Prepared::Count(n) => return Ok(Json(json!({"input_tokens":n})).into_response()),
        Prepared::Inference(job) => job,
    };
    let session = app.auth.session(false).await.map_err(|e| {
        let msg = if e.is::<ReauthRequired>() {
            "Copilot authentication expired; run `hopwing login`"
        } else {
            "Could not obtain Copilot session"
        };
        Failure(
            StatusCode::BAD_GATEWAY,
            "upstream_authentication_error",
            msg.into(),
        )
    })?;
    let route = match job.upstream {
        Wire::Chat => "/chat/completions",
        Wire::Responses => "/responses",
        Wire::Messages => "/v1/messages",
        Wire::Gemini => unreachable!(),
    };
    let base = session.api_base.trim_end_matches('/');
    #[cfg(test)]
    let base = app.upstream.as_deref().unwrap_or(base);
    let request = app.client.post(format!("{base}{route}")).body(job.body);
    let request = upstream_headers(
        request,
        &app.cfg,
        &session,
        job.upstream,
        job.signals,
        job.vision,
        headers,
    );
    let response = tokio::time::timeout(app.cfg.read_timeout, request.send())
        .await
        .map_err(|_| Failure::upstream("Upstream timed out"))?
        .map_err(|_| Failure::upstream("Could not reach upstream"))?;
    if !response.status().is_success() {
        let status = response.status();
        if matches!(status.as_u16(), 401 | 403)
            && app.auth.invalidate(&session.token).await.is_err()
        {
            tracing::warn!("Could not invalidate rejected Copilot session");
        }
        let value = sse::read(response, 1024 * 1024)
            .await
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or(Value::Null);
        if wire == Wire::Messages
            && job.upstream == wire
            && !matches!(status.as_u16(), 401 | 403)
            && value.is_object()
            && (status.is_client_error() || status.is_server_error())
        {
            return Ok((status, Json(value)).into_response());
        }
        let message = value["error"]["message"]
            .as_str()
            .or(value["message"].as_str())
            .or(value["error"].as_str())
            .unwrap_or("Upstream request failed");
        let code = if matches!(status.as_u16(), 401 | 403 | 404) || status.is_redirection() {
            StatusCode::BAD_GATEWAY
        } else {
            status
        };
        return Err(Failure(code, "upstream_error", message.into()));
    }
    let mut usage = Usage::new(app.cfg.usage_file.clone(), job.model.clone());
    if job.streaming {
        let output = sse::Output {
            from: job.upstream,
            to: wire,
            model: job.model,
            alias_target: job.alias_target,
            thinking: job.thinking,
            usage,
            permit,
        };
        return Ok((
            [
                ("content-type", "text/event-stream"),
                ("cache-control", "no-cache"),
            ],
            output.body(response),
        )
            .into_response());
    }
    let mut result = if job.aggregate {
        sse::aggregate(response, &mut usage)
            .await
            .map_err(|_| Failure::upstream("Invalid or incomplete tool stream"))?
    } else {
        let raw = sse::read(response, BUFFER_LIMIT)
            .await
            .map_err(|_| Failure::upstream("Could not read upstream response"))?;
        let v: Value =
            serde_json::from_slice(&raw).map_err(|_| Failure::upstream("Invalid upstream JSON"))?;
        if !v.is_object() {
            return Err(Failure::upstream("Expected an upstream object"));
        }
        usage.observe(job.upstream, &v);
        if job.upstream == wire && (job.alias_target.is_none() || wire == Wire::Messages) {
            usage.save().await;
            return Ok(([("content-type", "application/json")], raw).into_response());
        }
        v
    };
    usage.save().await;
    if job.upstream != wire {
        result = bridge::response(job.upstream, wire, result, &job.model)
            .map_err(|_| Failure::upstream("Invalid upstream response"))?;
    } else if job.alias_target.is_some() {
        result["model"] = json!(job.model);
    }
    Ok(Json(result).into_response())
}

struct Job {
    upstream: Wire,
    body: Vec<u8>,
    model: String,
    alias_target: Option<&'static str>,
    signals: (&'static str, Uuid),
    vision: bool,
    streaming: bool,
    aggregate: bool,
    thinking: bool,
}
enum Prepared {
    Count(u64),
    Inference(Job),
}

fn prepare(
    app: &App,
    wire: Wire,
    bytes: bytes::Bytes,
    force_chat: bool,
    gemini_stream: bool,
    count: bool,
) -> Result<Prepared, Failure> {
    let invalid_body = |message| {
        Failure::bad(if wire == Wire::Gemini {
            "Invalid or unsupported Gemini request"
        } else {
            message
        })
    };
    let mut body: Value = serde_json::from_slice(&bytes)
        .map_err(|_| invalid_body("request body must be valid JSON"))?;
    drop(bytes);
    if !body.is_object() {
        return Err(invalid_body("request body must be a JSON object"));
    }
    if wire == Wire::Gemini {
        body["model"] = json!(models::NEON);
        body["stream"] = json!(gemini_stream);
    }
    let model = body["model"]
        .as_str()
        .filter(|m| !m.is_empty())
        .ok_or_else(|| Failure::bad("model must be a non-empty string"))?
        .to_owned();
    let entry = models::resolve(&model);
    let resolved = entry.map_or(model.as_str(), |m| m.upstream.as_str());
    if count {
        return media::count_tokens(&body, resolved)
            .map(Prepared::Count)
            .map_err(|e| Failure::bad(e.to_string()));
    }
    if wire == Wire::Responses && body["background"] == true {
        return Err(Failure::bad("background Responses are not supported"));
    }
    if wire == Wire::Messages
        && !body["messages"]
            .as_array()
            .is_some_and(|a| a.iter().all(|v| v["role"].is_string()))
    {
        return Err(Failure::bad(
            "messages must be a list of messages with roles",
        ));
    }
    let streaming = body["stream"].as_bool().unwrap_or(false);
    let thinking = body["thinking"]["type"] == "enabled"
        || (body["thinking"]["type"] == "adaptive"
            && matches!(
                body["thinking"]["display"].as_str(),
                None | Some("summarized")
            ));
    let upstream = models::target(wire, entry, force_chat);
    let alias_target = entry.map(|m| m.upstream.as_str()).filter(|s| *s != model);
    if alias_target.is_some() {
        body["model"] = json!(resolved);
    }
    let signals = (wire != Wire::Gemini).then(|| app.sessions.signals(&body));
    if upstream != wire {
        body = bridge::request(wire, upstream, body).map_err(|e| {
            let message = e.to_string();
            if wire == Wire::Gemini && !message.starts_with("Unsupported Gemini tool:") {
                Failure::bad("Invalid or unsupported Gemini request")
            } else {
                Failure::bad(message)
            }
        })?;
    }
    let signals = signals.unwrap_or_else(|| app.sessions.signals(&body));
    policy::apply(&mut body, upstream, entry).map_err(|e| Failure::bad(e.to_string()))?;
    let vision = media::harden(&mut body, app.cfg.images, app.cfg.max_pixels).map_err(|e| {
        let message = e.to_string();
        if wire == Wire::Messages && upstream == wire {
            Failure::bad("image processing failed")
        } else if message.contains("too large") || message.contains("exceeds") {
            Failure(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request_error",
                message,
            )
        } else {
            Failure::bad(message)
        }
    })?;
    let aggregate = upstream == Wire::Chat
        && !streaming
        && entry.is_some()
        && body["tools"].as_array().is_some_and(|a| !a.is_empty());
    if aggregate
        || wire == Wire::Gemini
        || (upstream == Wire::Chat && streaming && wire != Wire::Chat)
    {
        body["stream"] = json!(streaming || aggregate);
        if streaming || aggregate {
            body["stream_options"] = json!({"include_usage":true});
        }
    }
    let body = serde_json::to_vec(&body).map_err(|_| Failure::bad("Invalid payload"))?;
    Ok(Prepared::Inference(Job {
        upstream,
        body,
        model,
        alias_target,
        signals,
        vision,
        streaming,
        aggregate,
        thinking,
    }))
}

pub fn upstream_headers(
    mut req: reqwest::RequestBuilder,
    cfg: &Config,
    session: &Session,
    wire: Wire,
    signals: (&str, Uuid),
    vision: bool,
    local: &HeaderMap,
) -> reqwest::RequestBuilder {
    req = req
        .bearer_auth(&session.token)
        .header("content-type", "application/json")
        .header("editor-version", &cfg.editor)
        .header("editor-plugin-version", "copilot-chat/0.35.0")
        .header("user-agent", "GitHubCopilotChat/0.35.0")
        .header("openai-intent", "conversation-panel")
        .header("x-github-api-version", "2025-04-01")
        .header("x-request-id", Uuid::new_v4().to_string())
        .header("x-vscode-user-agent-library-version", "electron-fetch")
        .header("x-initiator", signals.0)
        .header("x-interaction-id", signals.1.to_string());
    if vision {
        req = req.header("copilot-vision-request", "true");
    }
    if wire != Wire::Responses {
        req = req.header("copilot-integration-id", "vscode-chat");
    } else if let Some(id) = &cfg.integration {
        req = req.header("copilot-integration-id", id);
    }
    if wire == Wire::Messages {
        let connection = local
            .get_all("connection")
            .iter()
            .filter_map(|h| h.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(|s| s.trim().to_ascii_lowercase())
            .collect::<Vec<_>>();
        let mut version = false;
        for key in local.keys() {
            let name = key.as_str();
            if !(name.starts_with("anthropic-")
                || name.starts_with("x-claude-")
                || name.starts_with("x-stainless-")
                || name == "accept")
                || connection.iter().any(|n| n == name)
            {
                continue;
            }
            let value = local
                .get_all(key)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .collect::<Vec<_>>()
                .join(", ");
            if !value.is_empty()
                && let Ok(val) = HeaderValue::from_str(&value)
            {
                version |= name == "anthropic-version";
                req = req.header(key, val);
            }
        }
        if !version {
            req = req.header("anthropic-version", "2023-06-01");
        }
    }
    req
}
