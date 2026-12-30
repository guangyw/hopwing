//! Captured from the Python reference's synthetic HTTP tests. Neither client credentials
//! nor live API traffic are used. Compare both sides of the proxy, not just status codes.
use super::*;
use std::sync::{Arc, Mutex};

fn canonical(value: &mut Value) {
    match value {
        Value::Object(obj) => {
            for (key, item) in obj {
                if matches!(key.as_str(), "created" | "created_at")
                    && item.as_u64().is_some_and(|s| s > 1_000_000_000)
                {
                    *item = json!("@timestamp");
                } else {
                    canonical(item);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(canonical),
        Value::String(s) => {
            if let Some((prefix, id)) = s.split_once('_')
                && matches!(prefix, "resp" | "msg" | "fc")
                && id.len() == 32
                && id.bytes().all(|b| b.is_ascii_hexdigit())
            {
                *s = format!("@{prefix}_id");
            }
        }
        _ => {}
    }
}

fn events(data: &[u8]) -> Value {
    let text = std::str::from_utf8(data).unwrap().replace("\r\n", "\n");
    Value::Array(
        text.split("\n\n")
            .filter_map(|frame| {
                let payload = frame
                    .lines()
                    .filter_map(|l| l.strip_prefix("data:"))
                    .collect::<Vec<_>>()
                    .join("\n");
                match payload.trim() {
                    "" => None,
                    "[DONE]" => Some(json!("[DONE]")),
                    other => Some(serde_json::from_str(other).unwrap()),
                }
            })
            .collect(),
    )
}

#[tokio::test]
async fn python_http_contracts() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../../tests/http_contracts.json")).unwrap();
    let mut failures = vec![];
    for (i, case) in cases.iter().enumerate() {
        let tmp = TempDir::new().unwrap();
        let calls = Arc::new(Mutex::new(vec![]));
        let observed = calls.clone();
        let reply = case.clone();
        let mock = Router::new().fallback(
            move |uri: axum::http::Uri, headers: HeaderMap, Json(payload): Json<Value>| {
                let reply = reply.clone();
                let observed = observed.clone();
                async move {
                    observed.lock().unwrap().push(json!([
                        uri.path(),
                        headers["x-initiator"].to_str().unwrap(),
                        payload
                    ]));
                    let status = StatusCode::from_u16(
                        reply["upstream_status"].as_u64().unwrap_or(200) as u16,
                    )
                    .unwrap();
                    if let Some(data) = reply["upstream_stream"].as_str() {
                        (
                            status,
                            [("content-type", "text/event-stream")],
                            data.to_owned(),
                        )
                            .into_response()
                    } else {
                        (status, Json(reply["upstream_response"].clone())).into_response()
                    }
                }
            },
        );
        let router = pair(&tmp, mock).await;
        let mut req = request(case["path"].as_str().unwrap(), case["request"].to_string());
        if case["chat"] == true {
            req.headers_mut()
                .insert("x-hopwing-messages-mode", "chat".parse().unwrap());
        }
        let response = router.oneshot(req).await.unwrap();
        let status = response.status().as_u16();
        let data = collect(response).await;
        let (mut actual, expected) = if case["response_stream"].is_array() && status == 200 {
            (events(&data), &case["response_stream"])
        } else {
            (serde_json::from_slice(&data).unwrap(), &case["response"])
        };
        canonical(&mut actual);
        let expected_calls = if case.get("upstream_path").is_none() {
            vec![]
        } else {
            vec![json!([
                case["upstream_path"],
                case["initiator"],
                case["upstream_request"]
            ])]
        };
        let calls = calls.lock().unwrap();
        if *calls != expected_calls {
            failures.push(format!(
                "{i}: {} upstream {:?} vs {:?}",
                case["name"], calls, expected_calls
            ));
        }
        if case["response_status"] != status || actual != *expected {
            failures.push(format!(
                "{i}: {} status {status}, actual {actual} vs expected {expected}",
                case["name"]
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
