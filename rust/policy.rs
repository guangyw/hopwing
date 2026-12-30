//! Route-specific transformations. The bridge owns wire-format changes.
use crate::{
    bridge::Wire,
    models::{Model, NEON},
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
    time::{Duration, Instant},
};
use uuid::Uuid;

fn text(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        return s.to_owned();
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            v.as_str()
                .or_else(|| v["text"].as_str())
                .or_else(|| v["input_text"].as_str())
        })
        .collect()
}

#[derive(Default)]
pub struct Sessions(Mutex<HashMap<[u8; 32], (Uuid, Instant)>>);

impl Sessions {
    pub fn signals(&self, body: &Value) -> (&'static str, Uuid) {
        let input = body.get("input").unwrap_or(&body["messages"]);
        let mut system = text(body.get("instructions").unwrap_or(&body["system"]));
        let mut user = input.as_str().unwrap_or_default().to_owned();
        let mut agent = false;
        for item in input.as_array().into_iter().flatten() {
            match item["role"].as_str() {
                Some("system" | "developer") if system.is_empty() => {
                    system = text(&item["content"])
                }
                Some("user") if user.is_empty() => user = text(&item["content"]),
                Some("assistant" | "tool" | "function") => agent = true,
                _ => {}
            }
            if item["tool_calls"].as_array().is_some_and(|v| !v.is_empty())
                || matches!(
                    item["type"].as_str(),
                    Some(
                        "function_call"
                            | "function_call_output"
                            | "custom_tool_call"
                            | "custom_tool_call_output"
                            | "tool_search_call"
                            | "tool_search_output"
                            | "web_search_call"
                            | "additional_tools"
                            | "computer_call"
                            | "computer_call_output"
                            | "tool_call"
                            | "tool_result"
                    )
                )
            {
                agent = true;
            }
        }
        let key: [u8; 32] = Sha256::new()
            .chain_update(system)
            .chain_update([0])
            .chain_update(user)
            .finalize()
            .into();
        let mut sessions = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if sessions.len() >= 1000
            && !sessions.contains_key(&key)
            && let Some(oldest) = sessions.iter().min_by_key(|(_, (_, t))| t).map(|(k, _)| *k)
        {
            sessions.remove(&oldest);
        }
        let id = sessions
            .get(&key)
            .filter(|(_, t)| now.duration_since(*t) < Duration::from_secs(3600))
            .map(|(id, _)| *id)
            .unwrap_or_else(Uuid::new_v4);
        sessions.insert(key, (id, now));
        (if agent { "agent" } else { "user" }, id)
    }
}

fn result_item(v: &Value) -> bool {
    matches!(v["role"].as_str(), Some("tool" | "function"))
}

fn chat(body: &mut Value, model: &str) -> Result<()> {
    if model == NEON {
        if let Some(effort) = body["reasoning_effort"].as_str() {
            match effort {
                "minimal" | "none" => body["reasoning_effort"] = json!("low"),
                "low" | "medium" | "high" | "xhigh" => {}
                _ => body["reasoning_effort"] = json!("xhigh"),
            }
        }
    } else if !model.starts_with("claude-") {
        for field in ["thinking", "reasoning_effort", "reasoning"] {
            if let Some(obj) = body.as_object_mut() {
                obj.remove(field);
            }
        }
    }
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        anyhow::bail!("messages must be an array")
    };
    ensure!(
        messages.iter().all(|m| m["role"].is_string()),
        "messages must have roles"
    );
    let mut systems = vec![];
    let mut started = false;
    messages.retain(|m| {
        if !started {
            match m["role"].as_str() {
                Some("user") => started = true,
                Some("assistant") => return false,
                Some("system" | "developer") => {
                    let s = text(&m["content"]);
                    if !s.is_empty() {
                        systems.push(s);
                    }
                    return false;
                }
                _ => {}
            }
        }
        true
    });
    if !systems.is_empty() {
        let prompt = format!(
            "<system_instructions>\n{}\n</system_instructions>",
            systems.join("\n\n")
        );
        if let Some(first) = messages.iter_mut().find(|m| m["role"] == "user") {
            match &mut first["content"] {
                Value::Array(parts) => {
                    parts.insert(0, json!({"type":"text","text":format!("{prompt}\n\n")}))
                }
                Value::String(s) if !s.is_empty() => s.insert_str(0, &format!("{prompt}\n\n")),
                v => *v = json!(prompt),
            }
        } else {
            messages.insert(0, json!({"role":"user","content":prompt}));
        }
    }
    let ids: HashSet<_> = messages
        .iter()
        .filter(|v| result_item(v))
        .filter_map(|v| v["tool_call_id"].as_str().map(str::to_owned))
        .collect();
    let mut kept = HashSet::new();
    messages.retain_mut(|m| {
        if m["role"] == "assistant"
            && let Some(calls) = m.get_mut("tool_calls").and_then(Value::as_array_mut)
        {
            calls.retain(|call| call["id"].as_str().is_some_and(|id| ids.contains(id)));
            kept.extend(
                calls
                    .iter()
                    .filter_map(|v| v["id"].as_str().map(str::to_owned)),
            );
            if calls.is_empty() {
                m.as_object_mut().unwrap().remove("tool_calls");
                return !m["content"].is_null() || m["refusal"].is_string();
            }
        }
        true
    });
    messages.retain(|m| {
        !result_item(m)
            || m["tool_call_id"]
                .as_str()
                .is_some_and(|id| kept.contains(id))
    });
    let mut remaining = messages.as_mut_slice();
    while let Some((m, tail)) = remaining.split_first_mut() {
        if let Some(calls) = m["tool_calls"].as_array() {
            let len = tail.iter().take_while(|v| result_item(v)).count();
            if len > 1 {
                let order: HashMap<_, _> = calls
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| Some((c["id"].as_str()?, i)))
                    .collect();
                tail[..len].sort_by_key(|v| {
                    order
                        .get(v["tool_call_id"].as_str().unwrap_or_default())
                        .copied()
                        .unwrap_or(usize::MAX)
                });
            }
        }
        remaining = tail;
    }
    Ok(())
}

fn tools(container: &mut Value, m: &Model, native_search: bool) {
    let Some(tools) = container.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    tools.retain_mut(|t| {
        let Some(kind) = t["type"].as_str() else {
            return false;
        };
        if !m.tools.iter().any(|k| k == kind) {
            return false;
        }
        if matches!(kind, "web_search" | "web_search_preview") {
            return t["external_web_access"] != false;
        }
        if native_search
            && kind == "namespace"
            && matches!(
                t["name"].as_str(),
                Some("hopwing" | "mcp__hopwing" | "agentmux" | "mcp__agentmux")
            )
            && let Some(members) = t.get_mut("tools").and_then(Value::as_array_mut)
        {
            members.retain(|x| x["type"] != "function" || x["name"] != "web_search");
            return !members.is_empty();
        }
        true
    });
    if tools.is_empty() {
        container.as_object_mut().unwrap().remove("tools");
    }
}

fn responses(body: &mut Value, m: &Model) {
    let search = std::iter::once(&*body)
        .chain(
            body["input"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["type"] == "additional_tools"),
        )
        .flat_map(|v| v["tools"].as_array().into_iter().flatten())
        .any(|v| {
            matches!(
                v["type"].as_str(),
                Some("web_search" | "web_search_preview")
            ) && v["external_web_access"] != false
                && m.tools.iter().any(|k| v["type"] == k.as_str())
        });
    tools(body, m, search);
    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        input.retain_mut(|item| {
            if item["type"] == "additional_tools" {
                tools(item, m, search);
                if item.get("tools").is_none() {
                    return false;
                }
            }
            if !matches!(
                item["type"].as_str(),
                Some("function_call" | "custom_tool_call")
            ) && let Some(obj) = item.as_object_mut()
            {
                obj.remove("namespace");
            }
            true
        });
    }
}

pub fn apply(body: &mut Value, target: Wire, model: Option<&Model>) -> Result<()> {
    let Some(m) = model else { return Ok(()) };
    if let Some(obj) = body.as_object_mut() {
        obj.remove("service_tier");
    }
    match target {
        Wire::Chat => chat(body, &m.upstream)?,
        Wire::Responses => responses(body, m),
        _ => {}
    }
    Ok(())
}
