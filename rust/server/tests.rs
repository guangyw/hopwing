use super::*;
use axum::{body::Body, http::Request, routing::post};
use futures_util::stream;
use std::{convert::Infallible, fs, os::unix::fs::PermissionsExt, time::Duration};
use tempfile::TempDir;
use tower::ServiceExt;

const KEY: &str = "test-only-0123456789abcdef0123456789abcdef";
#[path = "parity.rs"]
mod parity;
fn config(tmp: &TempDir) -> Config {
    Config {
        host: "127.0.0.1".parse().unwrap(),
        port: 4141,
        key: KEY.into(),
        max_body: 1024 * 1024,
        token_dir: tmp.path().join("cache"),
        usage_file: tmp.path().join("state/usage.json"),
        concurrency: 1,
        device_flow: false,
        skew: 300,
        read_timeout: Duration::from_secs(3),
        connect_timeout: Duration::from_secs(1),
        max_pixels: 40_000_000,
        images: true,
        fallback: false,
        api_base: "https://api.githubcopilot.com".into(),
        integration: None,
        editor: "test".into(),
    }
}

fn request(path: &str, body: impl Into<Body>) -> Request<Body> {
    Request::post(path)
        .header("host", "localhost:4141")
        .header("x-api-key", KEY)
        .body(body.into())
        .unwrap()
}

async fn collect(response: Response) -> bytes::Bytes {
    to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap()
}

async fn post_json(router: &Router, path: &str, body: Value) -> Value {
    let response = router
        .clone()
        .oneshot(request(path, body.to_string()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&collect(response).await).unwrap()
}

// Only test builds can target this in-process loopback server. Never use real sessions.
async fn pair(tmp: &TempDir, mock: Router) -> Router {
    pair_with_concurrency(tmp, mock, 1).await
}

async fn pair_with_concurrency(tmp: &TempDir, mock: Router, concurrency: usize) -> Router {
    let mut cfg = config(tmp);
    cfg.concurrency = concurrency;
    fs::create_dir(&cfg.token_dir).unwrap();
    fs::set_permissions(&cfg.token_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let cache = cfg.token_dir.join("api-key.json");
    fs::write(
        &cache,
        r#"{"token":"test-session","expires_at":9999999999}"#,
    )
    .unwrap();
    fs::set_permissions(cache, fs::Permissions::from_mode(0o600)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .tls_built_in_root_certs(false)
        .build()
        .unwrap();
    let mut app = App::with_client(cfg, client).unwrap();
    app.upstream = Some(format!("http://{}", listener.local_addr().unwrap()));
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    app.router()
}

#[tokio::test]
async fn busy_port_requires_explicit_fallback_and_stays_reserved() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = config(&tmp);
    let busy = TcpListener::bind((cfg.host, 0)).await.unwrap();
    cfg.port = busy.local_addr().unwrap().port();
    assert!(bind(&mut cfg).await.is_err());
    let original = cfg.port;
    cfg.fallback = true;
    let bound = bind(&mut cfg).await.unwrap();
    assert!(cfg.port > original && cfg.port <= original.saturating_add(20));
    assert_eq!(cfg.port, bound.local_addr().unwrap().port());
    assert!(TcpListener::bind((cfg.host, cfg.port)).await.is_err());
    let proof = cfg.proof(format!("{}:test", cfg.port).as_bytes());
    let req = Request::get("/health?challenge=test")
        .header("host", "localhost")
        .body(Body::empty())
        .unwrap();
    let router = App::new(cfg).unwrap().router();
    let value: Value =
        serde_json::from_slice(&collect(router.oneshot(req).await.unwrap()).await).unwrap();
    assert_eq!(value["proof"], proof);
}

#[tokio::test]
async fn concurrent_streams_have_independent_ids_and_no_replayed_requests() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let tmp = TempDir::new().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let mock = Router::new().route(
        "/responses",
        post(move |Json(body): Json<Value>| {
            seen.fetch_add(1, Ordering::Relaxed);
            async move {
                let id = &body["input"];
                let added =
                    json!({"type":"response.output_item.added","output_index":0,"item":{"id":id}});
                let done =
                    json!({"type":"response.completed","response":{"output":[{"id":"changed"}]}});
                let parts = [format!("data: {added}\n\n"), format!("data: {done}\n\n")];
                Body::from_stream(stream::iter(parts.into_iter().map(Ok::<_, Infallible>)))
            }
        }),
    );
    let router = pair_with_concurrency(&tmp, mock, 4).await;
    let requests = (0..32).map(|i| {
        let service = router.clone();
        async move {
            let id = format!("item-{i}");
            let req = request(
                "/v1/responses",
                json!({"model":"gpt-6.3-astra","input":id,"stream":true}).to_string(),
            );
            let response = service.oneshot(req).await.unwrap();
            assert_eq!(response.status(), 200);
            let bytes = collect(response).await;
            let text = std::str::from_utf8(&bytes).unwrap();
            assert_eq!(text.matches(&format!("\"{id}\"")).count(), 2);
            assert!(!text.contains("changed"));
        }
    });
    tokio::time::timeout(
        Duration::from_secs(10),
        futures_util::future::join_all(requests),
    )
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 32);
}

#[tokio::test]
async fn checks_access_limits_and_catalog_negotiation() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = config(&tmp);
    cfg.max_body = 8;
    let router = App::new(cfg.clone()).unwrap().router();
    for (host, origin, status) in [
        ("localhost", "https://evil.example", 403),
        ("bad.example", "http://localhost", 403),
        ("[::1]:4141", "http://[::1]", 401),
    ] {
        let r = Request::get("/v1/models")
            .header("host", host)
            .header("origin", origin)
            .body(Body::empty())
            .unwrap();
        assert_eq!(router.clone().oneshot(r).await.unwrap().status(), status);
    }
    let r = Request::post("/v1/responses")
        .header("host", "localhost")
        .header("content-length", "9")
        .body(Body::empty())
        .unwrap();
    assert_eq!(router.clone().oneshot(r).await.unwrap().status(), 413);
    for (max, status) in [(8, 413), (0, 400)] {
        cfg.max_body = max;
        let r = request(
            "/v1/responses",
            Body::from_stream(stream::iter([Ok::<_, Infallible>("       "), Ok("{}")])),
        );
        assert_eq!(
            App::new(cfg.clone())
                .unwrap()
                .router()
                .oneshot(r)
                .await
                .unwrap()
                .status(),
            status
        );
    }
    for (path, key, expected) in [
        (
            "/v1/models?client_version=0.177.4",
            "x-api-key",
            json!({"models":[]}),
        ),
        (
            "/v1beta/models",
            "x-goog-api-key",
            json!({"models":[models::gemini()]}),
        ),
    ] {
        let r = Request::get(path)
            .header("host", "127.0.0.1")
            .header(key, KEY)
            .body(Body::empty())
            .unwrap();
        let bytes = collect(router.clone().oneshot(r).await.unwrap()).await;
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
    }
}

#[tokio::test]
async fn upstream_auth_rejection_is_not_a_local_challenge_or_a_replay() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        let tmp = TempDir::new().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let mock = Router::new().route(
            "/responses",
            post(move || {
                seen.fetch_add(1, Ordering::Relaxed);
                async move { (status, Json(json!({"error":{"message":"rejected"}}))) }
            }),
        );
        let router = pair(&tmp, mock).await;
        let cache = config(&tmp).token_dir.join("api-key.json");
        fs::File::open(&cache)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(120))
            .unwrap();
        for message in ["rejected", "hopwing login"] {
            let req = request(
                "/v1/responses",
                r#"{"model":"gpt-6.3-astra","input":"hi","stream":true}"#,
            );
            let response = router.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), 502);
            let error: Value = serde_json::from_slice(&collect(response).await).unwrap();
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(message)
            );
            assert!(!cache.exists());
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
    }
}

#[tokio::test]
async fn invalid_bodies_stop_before_login_and_use_the_client_error_format() {
    let tmp = TempDir::new().unwrap();
    let cfg = config(&tmp);
    let router = App::new(cfg.clone()).unwrap().router();
    for path in [
        "/v1/chat/completions",
        "/v1/responses",
        "/v1/messages",
        "/v1/messages/count_tokens",
        "/v1beta/models/gemini-4-neon:generateContent",
    ] {
        for payload in ["{", "null", "[]"] {
            let response = router
                .clone()
                .oneshot(request(path, payload))
                .await
                .unwrap();
            assert_eq!(response.status(), 400);
            let data: Value = serde_json::from_slice(&collect(response).await).unwrap();
            if path.starts_with("/v1beta/") {
                assert_eq!(data["error"]["status"], "INVALID_ARGUMENT");
                assert_eq!(
                    data["error"]["message"],
                    "Invalid or unsupported Gemini request"
                );
            } else {
                assert_eq!(data["error"]["type"], "invalid_request_error");
                if path.starts_with("/v1/messages") {
                    assert_eq!(data["type"], "error");
                }
            }
        }
    }
    assert!(!cfg.token_dir.exists());
}

#[tokio::test]
async fn messages_mode_accepts_older_clients_but_prefers_hopwing() {
    let tmp = TempDir::new().unwrap();
    let mock = Router::new()
        .route("/v1/messages", post(|| async {Json(json!({"id":"native"}))}))
        .route("/chat/completions",post(||async {Json(json!({
            "id":"bridged","choices":[{"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]
        }))}));
    let router = pair(&tmp, mock).await;
    for (mode, expected) in [(None, "bridged"), (Some("native"), "native")] {
        let mut req = request(
            "/v1/messages",
            r#"{"model":"sonnet","messages":[{"role":"user","content":"hi"}]}"#,
        );
        req.headers_mut()
            .insert("x-agentmux-messages-mode", "chat".parse().unwrap());
        if let Some(value) = mode {
            req.headers_mut()
                .insert("x-hopwing-messages-mode", value.parse().unwrap());
        }
        let response = router.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), 200);
        let value: Value = serde_json::from_slice(&collect(response).await).unwrap();
        assert_eq!(value["id"], expected);
    }
}

#[tokio::test]
async fn native_messages_preserve_metadata_and_separate_auth() {
    let tmp = TempDir::new().unwrap();
    let mock=Router::new().route("/v1/messages",post(|headers:HeaderMap,Json(body):Json<Value>|async move{
        assert_eq!(headers["authorization"],"Bearer test-session");
        assert!(!headers.contains_key("x-api-key")&&!headers.contains_key("cookie"));
        assert_eq!(headers["anthropic-beta"],"one, two");
        assert_eq!(body["model"],"claude-sonnet-5.5");
        assert_eq!(body["max_tokens"],999999);
        assert_eq!(body["system"],"prompt");
        Json(json!({"type":"message","opaque":true,"usage":{"input_tokens":7,"cache_read_input_tokens":2,"output_tokens":3}}))
    }));
    let router = pair(&tmp, mock).await;
    let mut r=request("/v1/messages",json!({"model":"sonnet","system":"prompt","messages":[{"role":"user","content":"hi"}],"max_tokens":999999}).to_string());
    for v in ["one", "two"] {
        r.headers_mut().append("anthropic-beta", v.parse().unwrap());
    }
    r.headers_mut().append("cookie", "local".parse().unwrap());
    let response = router.oneshot(r).await.unwrap();
    let data: Value = serde_json::from_slice(&collect(response).await).unwrap();
    assert_eq!(data["opaque"], true);
    let usage: Value = serde_json::from_slice(&fs::read(config(&tmp).usage_file).unwrap()).unwrap();
    assert_eq!(usage["prompt_tokens"], 9);
}

#[tokio::test]
async fn responses_native_and_bridged() {
    let tmp = TempDir::new().unwrap();
    let mock=Router::new().route("/responses",post(|Json(body):Json<Value>|async move{
        if body["model"]=="next-model"{
            assert_eq!(body["previous_response_id"],"prev");
            assert_eq!(body["tools"][0]["type"],"future");
        }else{
            assert_eq!(body["model"],"gpt-6.2-sol");
            assert_eq!(body["instructions"],"policy");
            assert_eq!(body["input"][0]["content"][0]["text"],"hello");
        }
        Json(json!({"id":"resp_1","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]}))
    }));
    let router = pair(&tmp, mock).await;
    let native = post_json(
        &router,
        "/v1/responses",
        json!({"model":"next-model","previous_response_id":"prev","tools":[{"type":"future"}]}),
    )
    .await;
    assert_eq!(native["id"], "resp_1");
    let chat=post_json(&router,"/v1/chat/completions",json!({"model":"gpt-5.5","messages":[{"role":"developer","content":"policy"},{"role":"user","content":"hello"}]})).await;
    assert_eq!(chat["choices"][0]["message"]["content"], "ok");
    let msg=post_json(&router,"/v1/messages",json!({"model":"gpt-6.2-sol","system":"policy","messages":[{"role":"user","content":"hello"}]})).await;
    assert_eq!(msg["content"][0]["text"], "ok");
}

#[tokio::test]
async fn chat_native_and_bridged() {
    let tmp = TempDir::new().unwrap();
    let mock=Router::new().route("/chat/completions",post(|Json(body):Json<Value>|async move{
        assert!(body["messages"].is_array());
        Json(json!({"id":"chat-1","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}))
    }));
    let router = pair(&tmp, mock).await;
    let chat = post_json(
        &router,
        "/v1/chat/completions",
        json!({"model":"gpt-4.1","messages":[{"role":"user","content":"hello"}]}),
    )
    .await;
    assert_eq!(chat["id"], "chat-1");
    let responses = post_json(
        &router,
        "/v1/responses",
        json!({"model":"gpt-4.1","input":"hello"}),
    )
    .await;
    assert_eq!(responses["output"][0]["content"][0]["text"], "ok");
    let gemini = post_json(
        &router,
        "/v1beta/models/gemini-4-neon:generateContent",
        json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}]}),
    )
    .await;
    assert_eq!(gemini["candidates"][0]["content"]["parts"][0]["text"], "ok");
}

#[tokio::test]
async fn first_frame_arrives_before_eof_and_cancellation_releases_slot() {
    let tmp = TempDir::new().unwrap();
    let mock = Router::new().route(
        "/responses",
        post(|| async {
            Body::from_stream(async_stream::stream! {
                yield Ok::<_,Infallible>(": ready\n\n");
                std::future::pending::<()>().await;
            })
        }),
    );
    let router = pair(&tmp, mock).await;
    let stream_request = || {
        request(
            "/v1/responses",
            r#"{"model":"gpt-6.3-astra","input":"hi","stream":true}"#,
        )
    };
    let first = router.clone().oneshot(stream_request()).await.unwrap();
    let mut stream = first.into_body().into_data_stream();
    use futures_util::StreamExt;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        ": ready\n\n"
    );
    let mut second = Box::pin(router.oneshot(stream_request()));
    assert!(
        tokio::time::timeout(Duration::from_millis(40), &mut second)
            .await
            .is_err()
    );
    drop(stream);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), second)
            .await
            .unwrap()
            .unwrap()
            .status(),
        200
    );
}

#[tokio::test]
async fn cancelled_messages_save_observed_usage_without_waiting_for_eof() {
    use futures_util::StreamExt;
    let tmp = TempDir::new().unwrap();
    let mock = Router::new().route("/v1/messages", post(|| async {
        Body::from_stream(async_stream::stream! {
            yield Ok::<_, Infallible>(concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":",
                "{\"usage\":{\"input_tokens\":12,\"cache_read_input_tokens\":4}}}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":5}}\n\n"
            ));
            std::future::pending::<()>().await;
        })
    }));
    let router = pair(&tmp, mock).await;
    let req = request(
        "/v1/messages",
        r#"{"model":"sonnet","messages":[],"stream":true}"#,
    );
    let mut body = router
        .oneshot(req)
        .await
        .unwrap()
        .into_body()
        .into_data_stream();
    for _ in 0..2 {
        body.next().await.unwrap().unwrap();
    }
    drop(body);
    let file = config(&tmp).usage_file;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !file.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let saved: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(saved["prompt_tokens"], 16);
    assert_eq!(saved["completion_tokens"], 5);
}

#[tokio::test]
async fn chat_terminator_cannot_hide_invalid_tool_data() {
    let tmp = TempDir::new().unwrap();
    let mock = Router::new().route(
        "/chat/completions",
        post(|| async {
            concat!(
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"late text\"}}]}\n\n"
            )
        }),
    );
    let router = pair(&tmp, mock).await;
    for streaming in [true, false] {
        let req = request(
            "/v1/chat/completions",
            json!({
                "model":"gpt-4.1","messages":[{"role":"user","content":"hi"}],
                "tools":[{"type":"function","function":{"name":"read"}}],"stream":streaming
            })
            .to_string(),
        );
        let response = router.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), if streaming { 200 } else { 502 });
        let data = collect(response).await;
        let text = std::str::from_utf8(&data).unwrap();
        assert!(!text.contains("late text"));
        assert!(text.contains("upstream_error"));
        assert_eq!(text.matches("[DONE]").count(), usize::from(streaming));
    }
}

#[tokio::test]
async fn native_responses_keep_bytes_and_reset_item_ids_between_responses() {
    let tmp = TempDir::new().unwrap();
    const RAW: &str = "{ \"status\": \"completed\", \"output\": [], \"future_field\": true }\n";
    const FRAMES: &str = concat!(
        "id: 1\r\nevent: response.completed\r\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"id\":\"first\"}]}}\r\n\r\n",
        "data: {\"type\":\"response.created\",\"response\":{\"output\":[{\"id\":\"second\"}]}}\n\n",
        "data: [DONE]\n\n"
    );
    let mock =
        Router::new().route(
            "/responses",
            post(|Json(body): Json<Value>| async move {
                if body["stream"] == true { FRAMES } else { RAW }
            }),
        );
    let router = pair(&tmp, mock).await;
    for streaming in [false, true] {
        let req = request(
            "/v1/responses",
            json!({"model":"next-model","stream":streaming}).to_string(),
        );
        let data = collect(router.clone().oneshot(req).await.unwrap()).await;
        let text = std::str::from_utf8(&data).unwrap();
        if streaming {
            assert!(text.starts_with(FRAMES.strip_suffix("data: [DONE]\n\n").unwrap()));
            assert!(text.contains("event: error"));
            assert_eq!(text.matches("[DONE]").count(), 1);
        } else {
            assert_eq!(text, RAW);
        }
    }
}

#[tokio::test]
async fn truncated_stream_and_upstream_status_are_not_successes() {
    let tmp = TempDir::new().unwrap();
    let mock = Router::new().route(
        "/responses",
        post(|Json(body): Json<Value>| async move {
            if body["input"] == "busy" {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"busy"}})),
                )
                    .into_response();
            }

            "event: response.created\ndata: {\"type\":\"response.created\"}\n\ndata: partial"
                .into_response()
        }),
    );
    let router = pair(&tmp, mock).await;
    let input = |text| {
        request(
            "/v1/responses",
            json!({"model":"gpt-6.3-astra","input":text,"stream":true}).to_string(),
        )
    };
    assert_eq!(
        router
            .clone()
            .oneshot(input("busy"))
            .await
            .unwrap()
            .status(),
        429
    );
    let bytes = collect(router.oneshot(input("cut")).await.unwrap()).await;
    let s = std::str::from_utf8(&bytes).unwrap();
    assert!(
        s.contains("event: error") && !s.contains("partial") && s.ends_with("data: [DONE]\n\n")
    );
}

#[tokio::test]
async fn chat_stream_reaches_each_downstream_dialect() {
    const WIRE: &str = concat!(
        ": hi\r\n\r\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\r\n\r\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\r\n\r\n",
        "data: [DONE]\r\n\r\n"
    );
    let tmp = TempDir::new().unwrap();
    let mock = Router::new().route(
        "/chat/completions",
        post(|Json(v): Json<Value>| async move {
            assert_eq!(v["stream"], true);
            WIRE
        }),
    );
    let router = pair(&tmp, mock).await;
    let chat = json!({"model":"gpt-4.1","messages":[{"role":"user","content":"hi"}],"stream":true});
    for (path, body, terminal) in [
        ("/v1/chat/completions", chat.clone(), "data: [DONE]"),
        ("/v1/messages", chat, "event: message_stop"),
        (
            "/v1/responses",
            json!({"model":"gpt-4.1","input":"hi","stream":true}),
            "event: response.completed",
        ),
        (
            "/v1beta/models/gemini-4-neon:streamGenerateContent",
            json!({"contents":[{"parts":[{"text":"hi"}]}]}),
            "\"finishReason\":\"STOP\"",
        ),
    ] {
        let response = router
            .clone()
            .oneshot(request(path, body.to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let bytes = collect(response).await;
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(
            text.contains(terminal) && text.contains("hello"),
            "{path}: {text}"
        );
        if path == "/v1/chat/completions" {
            assert_eq!(text, WIRE);
        }
        let usage: Value =
            serde_json::from_slice(&fs::read(config(&tmp).usage_file).unwrap()).unwrap();
        assert_eq!(usage["completion_tokens"], 2);
    }
}

#[tokio::test]
async fn interrupted_bridge_fails_the_original_response() {
    let tmp = TempDir::new().unwrap();
    let mock = Router::new().route(
        "/chat/completions",
        post(|| async {
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: [DONE]\n\n"
        }),
    );
    let router = pair(&tmp, mock).await;
    let request = request(
        "/v1/responses",
        r#"{"model":"gpt-4.1","input":"go","stream":true}"#,
    );
    let bytes = collect(router.oneshot(request).await.unwrap()).await;
    let text = std::str::from_utf8(&bytes).unwrap();
    let events: Vec<Value> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|s| *s != "[DONE]")
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let last = events.last().unwrap();
    assert_eq!(events[0]["type"], "response.created");
    assert_eq!(last["type"], "response.failed");
    assert_eq!(last["response"]["id"], events[0]["response"]["id"]);
    assert_eq!(last["sequence_number"], events.len() - 1);
    assert!(!text.contains("response.completed"));
    assert_eq!(text.matches("[DONE]").count(), 1);
}

#[tokio::test]
async fn buffered_tools_reassemble_arguments_and_late_usage() {
    let tmp = TempDir::new().unwrap();
    let mock=Router::new().route("/chat/completions",post(|Json(v):Json<Value>|async move {
                    assert_eq!(v["stream_options"]["include_usage"],true);
                    let chunks=[
                        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call","function":{"name":"read","arguments":"{"}}]}}]}),
                        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"}"}}]},"finish_reason":"tool_calls"}]}),
                        json!({"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2}}),
                    ];
                    chunks.iter().map(|v|format!("data: {v}\n\n")).collect::<String>()+"data: [DONE]\n\n"
                }));
    let router = pair(&tmp, mock).await;
    let v=post_json(&router,"/v1/responses",json!({"model":"gpt-4.1","input":"go","tools":[{"type":"function","name":"read","parameters":{}}]})).await;
    assert_eq!(v["output"][0]["call_id"], "call");
    assert_eq!(v["output"][0]["arguments"], "{}");
    assert_eq!(v["usage"]["output_tokens"], 2);
}
