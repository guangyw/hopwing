//! Wire conversions without transport or model policy. Chat is the intermediate dialect.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

mod gemini;
mod history;
mod messages;
mod openai;
mod response_stream;
mod stream;
#[cfg(test)]
mod tests;

pub use stream::{Aggregate, Stream};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Wire {
    Chat,
    Responses,
    Messages,
    Gemini,
}

pub fn request(from: Wire, to: Wire, body: Value) -> Result<Value> {
    ensure!(body.is_object(), "expected a request object");
    if from == to {
        return Ok(body);
    }
    let chat = match from {
        Wire::Chat => body,
        Wire::Responses => openai::to_chat(body)?,
        Wire::Messages => messages::to_chat(&body)?,
        Wire::Gemini => gemini::to_chat(&body)?,
    };
    match to {
        Wire::Chat => Ok(chat),
        Wire::Responses => openai::to_responses(&chat),
        _ => bail!("unsupported upstream request dialect"),
    }
}

pub fn response(from: Wire, to: Wire, body: Value, model: &str) -> Result<Value> {
    check_upstream(&body)?;
    if from == to {
        return Ok(body);
    }
    let chat = match from {
        Wire::Chat => body,
        Wire::Responses => openai::chat_response(&body, model)?,
        _ => bail!("unsupported upstream response dialect"),
    };
    match to {
        Wire::Chat => Ok(chat),
        Wire::Responses => openai::responses_response(&chat, model),
        Wire::Messages => messages::response(&chat, model),
        Wire::Gemini => gemini::response(&chat),
    }
}

const EMPTY: &str = "The upstream model returned no visible output.";
const FILTERED: &str = "The upstream model declined to provide this response.";

fn check_upstream(value: &Value) -> Result<()> {
    ensure!(value.is_object(), "expected an upstream JSON object");
    let error = &value["error"];
    let nested = &value["response"]["error"];
    if !error.is_null()
        || !nested.is_null()
        || matches!(
            kind(value),
            "response.failed" | "response.cancelled" | "error"
        )
        || matches!(value["status"].as_str(), Some("failed" | "cancelled"))
        || value["choices"][0]["finish_reason"] == "error"
    {
        let message = [
            &error["message"],
            error,
            &nested["message"],
            nested,
            &value["message"],
        ]
        .into_iter()
        .find_map(nonempty)
        .unwrap_or("upstream response failed");
        bail!("{message}");
    }
    Ok(())
}

fn id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

fn id_or(value: &Value, prefix: &str) -> String {
    nonempty(value)
        .map(str::to_owned)
        .unwrap_or_else(|| id(prefix))
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn kind(value: &Value) -> &str {
    value["type"].as_str().unwrap_or_default()
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part.as_str().or_else(|| {
                    ["text", "input_text", "output_text", "refusal"]
                        .iter()
                        .find_map(|key| part[*key].as_str())
                })
            })
            .collect(),
        _ => value.to_string(),
    }
}

fn content(parts: Vec<Value>) -> Value {
    if parts.len() == 1 && kind(&parts[0]) == "text" {
        parts[0]["text"].clone()
    } else {
        Value::Array(parts)
    }
}

fn copy(source: &Value, target: &mut Value, keys: &[&str]) {
    for key in keys {
        if let Some(value) = source.get(*key) {
            target[*key] = value.clone();
        }
    }
}

fn arguments(function: &Value) -> String {
    match function.get("arguments") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => "{}".into(),
    }
}

// Tool history is model-visible text. Keep the separators used by Python's json.dumps.
fn spaced_json(value: &Value) -> String {
    use serde::Serialize;
    use serde_json::ser::{Formatter, Serializer};
    use std::io::{self, Write};
    struct Spaced;
    impl Formatter for Spaced {
        fn begin_array_value<W: Write + ?Sized>(
            &mut self,
            out: &mut W,
            first: bool,
        ) -> io::Result<()> {
            if !first {
                out.write_all(b", ")?;
            }
            Ok(())
        }
        fn begin_object_key<W: Write + ?Sized>(
            &mut self,
            out: &mut W,
            first: bool,
        ) -> io::Result<()> {
            self.begin_array_value(out, first)
        }
        fn begin_object_value<W: Write + ?Sized>(&mut self, out: &mut W) -> io::Result<()> {
            out.write_all(b": ")
        }
    }
    let mut bytes = Vec::new();
    value
        .serialize(&mut Serializer::with_formatter(&mut bytes, Spaced))
        .expect("serializing JSON to Vec");
    String::from_utf8(bytes).expect("JSON is UTF-8")
}

fn object_args(args: &str) -> Result<Value> {
    serde_json::from_str::<Value>(args)
        .ok()
        .filter(Value::is_object)
        .context("upstream emitted invalid tool arguments")
}

fn reasoning(message: &Value) -> Option<&str> {
    nonempty(&message["reasoning_text"]).or_else(|| nonempty(&message["reasoning_content"]))
}

fn truncated(finish: &str) -> bool {
    matches!(finish, "length" | "content_filter")
}

fn notice(finish: &str) -> &'static str {
    if finish == "content_filter" {
        FILTERED
    } else {
        EMPTY
    }
}

fn tokens(usage: &Value) -> (u64, u64, u64) {
    let count = |a: &str, b: &str| usage.get(a).unwrap_or(&usage[b]).as_u64().unwrap_or(0);
    let details = usage
        .get("prompt_tokens_details")
        .unwrap_or(&usage["input_tokens_details"]);
    (
        count("prompt_tokens", "input_tokens"),
        count("completion_tokens", "output_tokens"),
        details["cached_tokens"].as_u64().unwrap_or(0),
    )
}
