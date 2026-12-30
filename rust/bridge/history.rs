//! Replay unsupported Responses tools as function calls without breaking parallel batches.
use super::*;
use std::collections::{HashMap, HashSet, VecDeque};

const HISTORY_LIMIT: usize = 4_000;
const MISSING: &str = "No output was recorded.";

fn clip(mut value: String) -> String {
    if let Some((at, _)) = value.char_indices().nth(HISTORY_LIMIT) {
        let omitted = value[at..].chars().count();
        value.truncate(at);
        value.push_str(&format!("\n[{omitted} more characters omitted]"));
    }
    value
}

fn discovered(tools: &Value) -> String {
    let mut names = vec![];
    for tool in array(tools) {
        let Some(name) = nonempty(&tool["name"]) else {
            continue;
        };
        if kind(tool) == "namespace" && tool["tools"].is_array() {
            for member in array(&tool["tools"]) {
                if let Some(member) = nonempty(&member["name"]) {
                    names.push(format!("{name}/{member}"));
                }
            }
        } else if let Some(namespace) = nonempty(&tool["namespace"]) {
            names.push(format!("{namespace}/{name}"));
        } else {
            names.push(name.to_owned());
        }
    }
    if names.is_empty() {
        "No tools found.".into()
    } else {
        format!("Discovered tools: {}", names.join(", "))
    }
}

fn replay(item: &Value, call_id: &str) -> Option<(Value, String)> {
    let mut reply = MISSING.to_owned();
    let mut namespace = nonempty(&item["namespace"]);
    let (name, args) = match kind(item) {
        "web_search_call" => {
            let action = &item["action"];
            let query = nonempty(&action["query"])
                .filter(|q| !q.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    let fallback = [action["url"].clone(), action["pattern"].clone()];
                    action["queries"]
                        .as_array()
                        .map_or(&fallback[..], Vec::as_slice)
                        .iter()
                        .filter_map(nonempty)
                        .filter(|q| !q.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join("; ")
                });
            if query.is_empty() {
                return None;
            }
            reply = "Web search ran.".into();
            for source in array(&action["sources"]) {
                if let Some(url) = source["url"].as_str() {
                    reply.push('\n');
                    reply.push_str(url);
                }
            }
            namespace = Some("mcp__hopwing");
            ("web_search", json!({"query":clip(query)}))
        }
        "tool_search_call" => {
            let mut args = item.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let encoded = spaced_json(&args);
            if !args.is_object() || encoded.chars().count() > HISTORY_LIMIT {
                args = json!({"details":clip(encoded)});
            }
            ("tool_search", args)
        }
        _ => (
            nonempty(&item["name"]).unwrap_or("custom_tool"),
            json!({"input":clip(text(&item["input"]))}),
        ),
    };
    let mut call = json!({"type":"function_call","name":name,"call_id":call_id,
                          "arguments":spaced_json(&args)});
    if let Some(ns) = namespace {
        call["namespace"] = json!(ns);
    }
    Some((call, reply))
}

#[derive(Default)]
struct Batch {
    pending: HashMap<String, (usize, String)>,
    server_searches: VecDeque<String>,
    deferred: Vec<Value>,
}

impl Batch {
    fn flush(&mut self, items: &mut Vec<Value>) {
        let mut missing: Vec<_> = self.pending.drain().collect();
        missing.sort_unstable_by_key(|(_, (index, _))| *index);
        for (call_id, (_, reply)) in missing {
            items.push(json!({"type":"function_call_output","call_id":call_id,"output":reply}));
        }
        items.append(&mut self.deferred);
        self.server_searches.clear();
    }

    fn output(&mut self, item: &Value, mut call_id: String, items: &mut Vec<Value>) {
        let search = kind(item) == "tool_search_output";
        let mut result = if search {
            if call_id.is_empty() {
                call_id = self.server_searches.pop_front().unwrap_or_default();
            }
            discovered(&item["tools"])
        } else {
            let images = array(&item["output"])
                .iter()
                .filter(|p| kind(p) == "input_image");
            let mut parts = vec![
                json!({"type":"input_text","text":format!("Image from tool call {call_id}.")}),
            ];
            parts.extend(images.cloned());
            if parts.len() > 1 {
                self.deferred
                    .push(json!({"type":"message","role":"user","content":parts}));
            }
            text(&item["output"])
        };
        if kind(item) != "function_call_output" {
            result = clip(result);
        }
        if self.pending.remove(&call_id).is_some() {
            items.push(json!({"type":"function_call_output","call_id":call_id,"output":result}));
        } else {
            let name = nonempty(&item["name"]).unwrap_or(if search {
                "tool_search"
            } else {
                "custom_tool"
            });
            self.deferred
                .push(json!({"type":"message","role":"assistant",
                                     "content":format!("Tool `{name}` output:\n{result}")}));
        }
        if self.pending.is_empty() {
            self.flush(items);
        }
    }
}

pub(super) fn convert(items: &mut Vec<Value>) {
    if !items.iter().any(|i| {
        matches!(
            kind(i),
            "custom_tool_call"
                | "custom_tool_call_output"
                | "tool_search_call"
                | "tool_search_output"
                | "additional_tools"
                | "web_search_call"
        )
    }) {
        return;
    }
    let mut used: HashSet<_> = items
        .iter()
        .filter_map(|i| nonempty(&i["call_id"]).map(str::to_owned))
        .collect();
    let mut batch = Batch::default();
    for (index, item) in std::mem::take(items).into_iter().enumerate() {
        let mut call_id = nonempty(&item["call_id"]).unwrap_or_default().to_owned();
        let ty = kind(&item);
        if matches!(
            ty,
            "function_call" | "custom_tool_call" | "tool_search_call" | "web_search_call"
        ) && items
            .last()
            .is_some_and(|last| kind(last) == "function_call_output")
        {
            batch.flush(items);
        }
        match ty {
            "additional_tools" => {}
            "custom_tool_call" | "tool_search_call" | "web_search_call" => {
                if call_id.is_empty() {
                    call_id = format!("call_hopwing_history_{index}");
                    while !used.insert(call_id.clone()) {
                        call_id.push('_');
                    }
                    if ty == "tool_search_call" {
                        batch.server_searches.push_back(call_id.clone());
                    }
                }
                if let Some((call, reply)) = replay(&item, &call_id) {
                    batch.pending.insert(call_id, (index, reply));
                    items.push(call);
                }
            }
            "function_call" => {
                batch.pending.insert(call_id, (index, MISSING.to_owned()));
                items.push(item);
            }
            "custom_tool_call_output" | "tool_search_output" | "function_call_output" => {
                batch.output(&item, call_id, items);
            }
            _ => {
                if ty != "reasoning" {
                    batch.flush(items);
                }
                items.push(item);
            }
        }
    }
    batch.flush(items);
}
