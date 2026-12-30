use crate::bridge::Wire;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::LazyLock};

pub const NEON: &str = "gemini-4-neon";

#[derive(Deserialize, Serialize)]
pub struct Model {
    pub alias: String,
    pub upstream: String,
    mode: Mode,
    pub input: u64,
    pub output: u64,
    prefix: bool,
    display: Option<String>,
    pub tools: Vec<String>,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Chat,
    Responses,
}

pub static MODELS: LazyLock<Vec<Model>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("models.json")).expect("validated model registry")
});

pub fn resolve(name: &str) -> Option<&'static Model> {
    MODELS
        .iter()
        .filter(|m| {
            if m.alias == name {
                return true;
            }
            if !m.prefix {
                return false;
            }
            let Some(suffix) = name.strip_prefix(&m.alias) else {
                return false;
            };
            suffix.starts_with('[')
                || (suffix.starts_with('-')
                    && (!matches!(m.alias.as_str(), "gpt-5" | "gpt-6")
                        || suffix.starts_with("-20")))
        })
        .max_by_key(|m| m.alias.len())
}

pub fn target(from: Wire, model: Option<&Model>, force_chat: bool) -> Wire {
    if from == Wire::Gemini {
        return Wire::Chat;
    }
    if model.is_some_and(|m| m.mode == Mode::Responses) {
        return Wire::Responses;
    }
    if from == Wire::Messages && force_chat {
        return Wire::Chat;
    }
    match model {
        None => from,
        Some(m) if from == Wire::Messages && m.upstream.starts_with("claude-") => Wire::Messages,
        Some(_) => Wire::Chat,
    }
}

pub fn catalog(anthropic: bool) -> Value {
    let data: Vec<_> = MODELS
        .iter()
        .map(|m| {
            if anthropic {
                json!({
                    "type": "model", "id": m.alias,
                    "display_name": m.display.as_ref().unwrap_or(&m.alias),
                    "created_at": "2026-01-01T00:00:00Z"
                })
            } else {
                json!({"id":m.alias,"object":"model","created":0,"owned_by":"github-copilot"})
            }
        })
        .collect();
    if anthropic {
        json!({"first_id":data[0]["id"],"last_id":data[data.len()-1]["id"],"has_more":false,"data":data})
    } else {
        json!({"object":"list","data":data})
    }
}

pub fn gemini() -> Value {
    let m = resolve(NEON).expect("Neon must be registered");
    json!({"name":format!("models/{NEON}"),"displayName":m.display,"inputTokenLimit":m.input,"outputTokenLimit":m.output,"supportedGenerationMethods":["generateContent"]})
}

fn scaffold_model(id: &str, model: &Value) -> Model {
    let limit = |keys: &[&str], default: u64| {
        keys.iter()
            .find_map(|k| {
                [
                    model,
                    &model["capabilities"],
                    &model["capabilities"]["limits"],
                    &model["limits"],
                ]
                .iter()
                .find_map(|v| v[*k].as_u64().filter(|x| *x > 0))
            })
            .unwrap_or(default)
    };
    let name = id.to_ascii_lowercase();
    Model {
        alias: id.into(),
        upstream: id.into(),
        mode: if name.contains("codex") || name.starts_with("gpt-5") || name.starts_with("gpt-6") {
            Mode::Responses
        } else {
            Mode::Chat
        },
        input: limit(
            &[
                "max_input_tokens",
                "max_context_window_tokens",
                "max_prompt_tokens",
                "context_window",
            ],
            128_000,
        ),
        output: limit(&["max_output_tokens"], 16_384),
        prefix: false,
        display: None,
        tools: vec!["function".into(), "namespace".into()],
    }
}

pub fn report(value: &Value, scaffold: bool) -> Result<()> {
    let items = value
        .as_array()
        .or_else(|| value["data"].as_array())
        .or_else(|| value["models"].as_array())
        .context("Invalid upstream catalog")?;
    let live: BTreeMap<_, _> = items
        .iter()
        .filter_map(|m| Some((m["id"].as_str().or(m["slug"].as_str())?, m)))
        .collect();
    let registered: std::collections::BTreeSet<_> =
        MODELS.iter().map(|m| m.upstream.as_str()).collect();
    let missing = live.keys().copied().filter(|id| !registered.contains(id));
    if scaffold {
        let entries: Vec<_> = missing.map(|id| scaffold_model(id, live[id])).collect();
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }
    println!("Missing upstream models:");
    for id in missing {
        println!("  {id}");
    }
    println!("Stale registry models:");
    for id in registered {
        if !live.contains_key(id) {
            println!("  {id}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_produces_registry_entries_with_upstream_limits() {
        let model = scaffold_model(
            "gpt-6-new",
            &json!({"capabilities":{"limits":{
                "max_context_window_tokens": 1_050_000, "max_output_tokens": 128_000
            }}}),
        );
        let entry: Model = serde_json::from_value(serde_json::to_value(model).unwrap()).unwrap();
        assert_eq!(entry.upstream, "gpt-6-new");
        assert_eq!((entry.input, entry.output), (1_050_000, 128_000));
        assert_eq!(target(Wire::Chat, Some(&entry), false), Wire::Responses);
        let other = scaffold_model("new-claude", &json!({"context_window":200_000}));
        assert_eq!((other.input, other.output), (200_000, 16_384));
        assert_eq!(target(Wire::Responses, Some(&other), false), Wire::Chat);
    }

    #[test]
    fn aliases_resolve_snapshots_without_rerouting_unknown_models() {
        for (alias, expected) in [
            ("gpt-5-20250807", "gpt-6.2-sol"),
            ("gpt-5-mini-2026", "gpt-5-mini"),
            ("gpt-6-3-astra-20261213", "gpt-6.3-astra"),
            ("claude-3-5-sonnet-20241022", "claude-sonnet-4.5"),
            ("gemini-3.1-pro-preview", "gemini-3.1-pro"),
        ] {
            assert_eq!(resolve(alias).unwrap().upstream, expected);
        }
        for id in ["future-model", "gpt-6.4-astra", "gpt-6-new", "gpt-50"] {
            assert!(resolve(id).is_none());
            for wire in [Wire::Messages, Wire::Chat, Wire::Responses] {
                assert_eq!(target(wire, resolve(id), false), wire);
            }
        }
    }
}
