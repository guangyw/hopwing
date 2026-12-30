use super::*;
use std::collections::{HashMap, VecDeque};
use stream::ChatState;

fn tools(body: &Value) -> Result<Vec<Value>> {
    let mut tools = vec![];
    if let Some(tools) = body.get("tools") {
        ensure!(tools.is_array(), "invalid Gemini tools");
    }
    for tool in array(&body["tools"]) {
        let fields = tool.as_object().context("invalid Gemini tool")?;
        let unsupported: Vec<_> = fields
            .keys()
            .map(String::as_str)
            .filter(|key| *key != "functionDeclarations")
            .collect();
        ensure!(
            unsupported.is_empty(),
            "Unsupported Gemini tool: {}",
            unsupported.join(", ")
        );
        for declaration in tool["functionDeclarations"]
            .as_array()
            .context("invalid functionDeclarations")?
        {
            let name = declaration["name"]
                .as_str()
                .context("missing function name")?;
            let parameters = declaration
                .get("parametersJsonSchema")
                .or_else(|| declaration.get("parameters"))
                .cloned()
                .unwrap_or_else(|| json!({"type":"object"}));
            tools.push(json!({"type":"function","function":{"name":name,
                "description":declaration["description"].as_str().unwrap_or_default(),"parameters":parameters}}));
        }
    }
    Ok(tools)
}

pub(super) fn to_chat(body: &Value) -> Result<Value> {
    let tools = tools(body)?;
    let mut messages = vec![];
    let system = array(&body["systemInstruction"]["parts"]);
    if !system.is_empty() {
        let lines = system
            .iter()
            .map(|p| p["text"].as_str().context("invalid system instruction"))
            .collect::<Result<Vec<_>>>()?;
        messages.push(json!({"role":"system","content":lines.join("\n")}));
    }
    let mut pending: HashMap<&str, VecDeque<String>> = HashMap::new();
    ensure!(!array(&body["contents"]).is_empty(), "missing contents");
    for turn in array(&body["contents"]) {
        let role = turn
            .get("role")
            .map_or(Some("user"), Value::as_str)
            .context("invalid role")?;
        ensure!(
            matches!(role, "user" | "model" | "function") && !array(&turn["parts"]).is_empty(),
            "invalid content"
        );
        let mut parts = vec![];
        let mut calls = vec![];
        let mut signature = None;
        for part in array(&turn["parts"]) {
            signature = nonempty(&part["thoughtSignature"]).or(signature);
            if part["thought"] == true {
                continue;
            }
            if let Some(s) = part["text"].as_str() {
                parts.push(json!({"type":"text","text":s}));
            } else if part.get("fileData").is_some() {
                bail!("remote files are unsupported");
            } else if let Some(image) = part.get("inlineData").filter(|_| role == "user") {
                let mime = image["mimeType"].as_str().context("missing image type")?;
                ensure!(
                    mime.starts_with("image/"),
                    "only inline images are supported"
                );
                let data = image["data"].as_str().context("missing image data")?;
                parts.push(json!({"type":"image_url","image_url":{"url":format!("data:{mime};base64,{data}")}}));
            } else if let Some(call) = part.get("functionCall").filter(|_| role == "model") {
                let name = call["name"].as_str().context("missing function name")?;
                let call_id = nonempty(&call["id"])
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("call_{}_{}", messages.len(), calls.len()));
                let args = call
                    .get("args")
                    .map_or_else(|| "{}".to_owned(), spaced_json);
                calls.push(json!({"id":call_id,"type":"function","function":{"name":name,"arguments":args}}));
                pending.entry(name).or_default().push_back(call_id);
            } else if let Some(response) = part.get("functionResponse").filter(|_| role != "model")
            {
                let name = response["name"].as_str().context("missing function name")?;
                let ids = pending
                    .get_mut(name)
                    .context("unmatched function response")?;
                let call_id = if let Some(requested) = nonempty(&response["id"]) {
                    ids.iter()
                        .position(|id| id == requested)
                        .and_then(|i| ids.remove(i))
                } else {
                    ids.pop_front()
                }
                .context("unmatched function response")?;
                let result = response
                    .get("response")
                    .context("missing function response")?;
                messages.push(
                    json!({"role":"tool","tool_call_id":call_id,"content":spaced_json(result)}),
                );
            } else {
                bail!("unsupported part");
            }
        }
        if role == "model" {
            let mut message = json!({"role":"assistant","content":text(&Value::Array(parts))});
            if !calls.is_empty() {
                message["tool_calls"] = Value::Array(calls);
            }
            if let Some(s) = signature {
                message["reasoning_opaque"] = json!(s);
            }
            messages.push(message);
        } else if !parts.is_empty() {
            messages.push(json!({"role":"user","content":parts}));
        }
    }
    ensure!(
        messages.iter().any(|m| m["role"] == "user"),
        "missing user content"
    );
    let mut result = json!({"model":body["model"],"messages":messages});
    if !tools.is_empty() {
        result["tools"] = Value::Array(tools);
    }
    let config = &body["generationConfig"];
    for (src, dst) in [
        ("temperature", "temperature"),
        ("maxOutputTokens", "max_tokens"),
        ("topP", "top_p"),
    ] {
        if let Some(value) = config.get(src) {
            result[dst] = value.clone();
        }
    }
    if let Some(level) = config["thinkingConfig"]["thinkingLevel"].as_str() {
        let effort = level.to_ascii_lowercase();
        if matches!(effort.as_str(), "low" | "medium" | "high" | "xhigh") {
            result["reasoning_effort"] = json!(effort);
        }
    }
    Ok(result)
}

fn candidate(parts: Vec<Value>, finish: Option<&str>, usage: &Value) -> Value {
    let mut result = json!({"candidates":[{"index":0,"content":{"role":"model","parts":parts}}]});
    if let Some(finish) = finish {
        result["candidates"][0]["finishReason"] = json!(match finish {
            "stop" | "tool_calls" => "STOP",
            "length" => "MAX_TOKENS",
            "content_filter" => "SAFETY",
            _ => "OTHER",
        });
    }
    if usage.as_object().is_some_and(|u| !u.is_empty()) {
        let (input, output, _) = tokens(usage);
        let total = usage["total_tokens"]
            .as_u64()
            .unwrap_or_else(|| input.saturating_add(output));
        result["usageMetadata"] =
            json!({"promptTokenCount":input,"candidatesTokenCount":output,"totalTokenCount":total});
    }
    result
}

fn tool_part(name: &str, args: &str, call_id: &str) -> Result<Value> {
    ensure!(!name.is_empty(), "incomplete function call");
    let mut part = json!({"functionCall":{"name":name,"args":object_args(args)?}});
    if !call_id.is_empty() {
        part["functionCall"]["id"] = json!(call_id);
    }
    Ok(part)
}

pub(super) fn response(data: &Value) -> Result<Value> {
    let choice = &data["choices"][0];
    let finish = nonempty(&choice["finish_reason"]).context("missing finish reason")?;
    let message = &choice["message"];
    ensure!(message.is_object(), "missing upstream message");
    let mut parts = vec![];
    if let Some(s) = nonempty(&message["content"]) {
        parts.push(json!({"text":s}));
    }
    for call in array(&message["tool_calls"]) {
        let f = &call["function"];
        parts.push(tool_part(
            f["name"].as_str().unwrap_or_default(),
            f["arguments"]
                .as_str()
                .context("incomplete function call")?,
            call["id"].as_str().unwrap_or_default(),
        )?);
    }
    if let (Some(part), Some(signature)) =
        (parts.last_mut(), nonempty(&message["reasoning_opaque"]))
    {
        part["thoughtSignature"] = json!(signature);
    }
    Ok(candidate(parts, Some(finish), &data["usage"]))
}

pub(super) fn push(delta: &Value, out: &mut Vec<Value>) {
    if let Some(s) = reasoning(delta) {
        out.push(candidate(
            vec![json!({"text":s,"thought":true})],
            None,
            &Value::Null,
        ));
    }
    if let Some(s) = nonempty(&delta["content"]) {
        out.push(candidate(vec![json!({"text":s})], None, &Value::Null));
    }
}

pub(super) fn finish(state: &ChatState) -> Result<Value> {
    let mut parts = vec![];
    for tool in state.tools.values() {
        parts.push(tool_part(&tool.name, &tool.args, &tool.id)?);
    }
    if !state.opaque.is_empty() {
        if parts.is_empty() {
            parts.push(json!({"text":""}));
        }
        parts[0]["thoughtSignature"] = json!(state.opaque);
    }
    Ok(candidate(parts, Some(&state.finish), &state.usage))
}
