use super::*;

fn controls(source: &Value, target: &mut Value, to: Wire) {
    copy(
        source,
        target,
        &["stream", "temperature", "top_p", "parallel_tool_calls"],
    );
    let mut tools = vec![];
    for tool in array(&source["tools"]) {
        if kind(tool) != "function" {
            continue;
        }
        let function = if to == Wire::Chat {
            tool
        } else {
            &tool["function"]
        };
        let Some(name) = function["name"].as_str() else {
            continue;
        };
        let mut converted = json!({"name":name,"parameters":{}});
        copy(
            function,
            &mut converted,
            &["parameters", "description", "strict"],
        );
        if to == Wire::Chat {
            tools.push(json!({"type":"function","function":converted}));
        } else {
            converted["type"] = json!("function");
            tools.push(converted);
        }
    }
    if !tools.is_empty() {
        target["tools"] = Value::Array(tools);
    }
    if let Some(choice) = source.get("tool_choice") {
        target["tool_choice"] = match (kind(choice), to) {
            ("function", Wire::Chat) if choice["name"].is_string() => {
                json!({"type":"function","function":{"name":choice["name"]}})
            }
            ("function", Wire::Responses) if choice["function"]["name"].is_string() => {
                json!({"type":"function","name":choice["function"]["name"]})
            }
            _ => choice.clone(),
        };
    }
}

fn parts(value: &Value, to: Wire) -> Vec<Value> {
    if let Some(s) = nonempty(value) {
        return vec![json!({"type":"input_text","text":s})];
    }
    let mut result = vec![];
    for part in array(value) {
        match kind(part) {
            ty @ ("text" | "input_text" | "output_text") => {
                if let Some(s) = part["text"].as_str().or_else(|| part[ty].as_str()) {
                    let ty = if to == Wire::Chat {
                        "text"
                    } else {
                        "input_text"
                    };
                    result.push(json!({"type":ty,"text":s}));
                }
            }
            "image_url" | "input_image" => {
                let image = &part["image_url"];
                let Some(url) = image
                    .as_str()
                    .or_else(|| image["url"].as_str())
                    .or_else(|| part["url"].as_str())
                else {
                    continue;
                };
                let detail = part["detail"].as_str().or_else(|| image["detail"].as_str());
                let mut image = if to == Wire::Chat {
                    json!({"url":url})
                } else {
                    json!({"type":"input_image","image_url":url})
                };
                if let Some(detail) = detail {
                    image["detail"] = json!(detail);
                }
                result.push(if to == Wire::Chat {
                    json!({"type":"image_url","image_url":image})
                } else {
                    image
                });
            }
            _ => {}
        }
    }
    result
}

fn refusals(value: &Value) -> impl Iterator<Item = &str> {
    array(value)
        .iter()
        .filter(|part| kind(part) == "refusal")
        .filter_map(|part| part["refusal"].as_str())
}

fn input_message(message: &Value, items: &mut Vec<Value>) -> Result<()> {
    let assistant = message["role"] == "assistant";
    let mut content = parts(&message["content"], Wire::Responses);
    let mut refusal = String::new();
    if assistant {
        let top = text(&message["refusal"]);
        let mut seen = std::collections::HashSet::new();
        for s in refusals(&message["content"]).chain([top.as_str()]) {
            if seen.insert(s) {
                refusal.push_str(s);
            }
        }
    }
    if !refusal.is_empty() {
        for part in &mut content {
            ensure!(
                kind(part) == "input_text",
                "assistant image history cannot be combined with a refusal"
            );
            *part = output_part(false, part["text"].as_str().unwrap_or_default());
        }
        content.push(output_part(true, &refusal));
        items.push(message_item(&id("msg"), "completed", content));
    } else if !content.is_empty() {
        items.push(json!({"type":"message","role":message["role"],"content":content}));
    }
    if assistant {
        for call in array(&message["tool_calls"]) {
            let function = &call["function"];
            if let Some(name) = function["name"].as_str() {
                items.push(
                    json!({"type":"function_call","call_id":id_or(&call["id"], "call"),
                                  "name":name,"arguments":arguments(function)}),
                );
            }
        }
    }
    Ok(())
}

pub(super) fn to_responses(body: &Value) -> Result<Value> {
    let mut items = vec![];
    let mut instructions = vec![];
    for message in array(&body["messages"]) {
        match message["role"].as_str().unwrap_or_default() {
            "system" | "developer" => {
                let s = text(&message["content"]);
                if !s.is_empty() {
                    instructions.push(s);
                }
            }
            "user" | "assistant" => input_message(message, &mut items)?,
            "tool" | "function" => {
                let call_id = message["tool_call_id"]
                    .as_str()
                    .or_else(|| message["name"].as_str())
                    .unwrap_or("unknown_call");
                items.push(json!({"type":"function_call_output","call_id":call_id,
                                  "output":text(&message["content"])}));
            }
            _ => {}
        }
    }
    let mut result = json!({"model":body["model"],"input":items});
    if !instructions.is_empty() {
        result["instructions"] = json!(instructions.join("\n\n"));
    }
    controls(body, &mut result, Wire::Responses);
    copy(body, &mut result, &["store"]);
    for key in ["max_tokens", "max_completion_tokens"] {
        if let Some(limit) = body.get(key) {
            ensure!(
                limit.as_u64().is_some_and(|n| n > 0),
                "{key} must be a positive integer"
            );
            ensure!(
                result["max_output_tokens"].is_null() || result["max_output_tokens"] == *limit,
                "max_tokens and max_completion_tokens must match when both are provided"
            );
            result["max_output_tokens"] = limit.clone();
        }
    }
    if body["reasoning"].is_object() {
        result["reasoning"] = body["reasoning"].clone();
    } else if let Some(effort) = body["reasoning_effort"].as_str() {
        result["reasoning"] = json!({"effort":effort});
    } else if matches!(kind(&body["thinking"]), "adaptive" | "enabled") {
        result["reasoning"] = json!({"effort":"high"});
        if kind(&body["thinking"]) == "adaptive" && body["thinking"]["display"] == "summarized" {
            result["reasoning"]["summary"] = json!("auto");
        }
    }
    let format = &body["response_format"];
    if kind(format) == "json_schema" {
        if format["json_schema"].is_object() {
            result["text"]["format"] = format["json_schema"].clone();
            result["text"]["format"]["type"] = json!("json_schema");
        }
    } else if format["type"].is_string() {
        result["text"]["format"] = format.clone();
    }
    if body["verbosity"].is_string() {
        result["text"]["verbosity"] = body["verbosity"].clone();
    }
    Ok(result)
}

fn chat_call(item: &Value) -> Value {
    let call_id = nonempty(&item["call_id"])
        .or_else(|| nonempty(&item["id"]))
        .map(str::to_owned)
        .unwrap_or_else(|| id("call"));
    json!({"type":"function","id":call_id,
           "function":{"name":item["name"].as_str().unwrap_or("tool"),"arguments":arguments(item)}})
}

fn chat_message(item: &Value) -> Value {
    let role = match item["role"].as_str().unwrap_or("user") {
        "developer" => "system",
        role => role,
    };
    let value = &item["content"];
    let content = if value.is_array() {
        content(parts(value, Wire::Chat))
    } else {
        json!(value.as_str().unwrap_or_default())
    };
    let mut message = json!({"role":role,"content":content});
    let refusal = refusals(value).collect::<String>();
    if role == "assistant" && !refusal.is_empty() {
        message["refusal"] = json!(refusal);
        if content == "" || content.as_array().is_some_and(Vec::is_empty) {
            message["content"] = Value::Null;
        }
    }
    message
}

pub(super) fn to_chat(mut body: Value) -> Result<Value> {
    for key in ["previous_response_id", "conversation"] {
        ensure!(
            body[key].is_null(),
            "{key} is not supported when bridging Responses to Chat Completions"
        );
    }
    let mut messages = vec![];
    if let Some(system) = nonempty(&body["instructions"]) {
        messages.push(json!({"role":"system","content":system}));
    }
    if let Some(input) = body["input"].as_str() {
        messages.push(json!({"role":"user","content":input}));
    } else if let Some(items) = body["input"].as_array_mut() {
        history::convert(items);
        for item in items {
            match kind(item) {
                "message" => messages.push(chat_message(item)),
                "" if matches!(
                    item["role"].as_str(),
                    Some("system" | "developer" | "assistant" | "user")
                ) =>
                {
                    messages.push(chat_message(item))
                }
                "function_call" => {
                    if !messages.last().is_some_and(|m| m["role"] == "assistant") {
                        messages.push(json!({"role":"assistant","content":null}));
                    }
                    let assistant = messages.last_mut().unwrap();
                    if let Some(calls) = assistant["tool_calls"].as_array_mut() {
                        calls.push(chat_call(item));
                    } else {
                        assistant["tool_calls"] = json!([chat_call(item)]);
                    }
                }
                "function_call_output" => {
                    let call_id = item["call_id"]
                        .as_str()
                        .or_else(|| item["id"].as_str())
                        .unwrap_or_default();
                    messages.push(json!({"role":"tool","tool_call_id":call_id,"content":text(&item["output"])}));
                }
                _ => {}
            }
        }
    }
    let mut result = json!({"model":body["model"],"messages":messages});
    controls(&body, &mut result, Wire::Chat);
    if let Some(limit) = body.get("max_output_tokens") {
        result["max_tokens"] = limit.clone();
    }
    if let Some(effort) = body["reasoning"]["effort"].as_str() {
        result["reasoning_effort"] = json!(effort);
    }
    let format = &body["text"]["format"];
    if kind(format) == "json_schema" {
        let mut schema = format.clone();
        if let Some(object) = schema.as_object_mut() {
            object.remove("type");
        }
        result["response_format"] = json!({"type":"json_schema","json_schema":schema});
    } else if format["type"].is_string() {
        result["response_format"] = format.clone();
    }
    if body["text"]["verbosity"].is_string() {
        result["verbosity"] = body["text"]["verbosity"].clone();
    }
    Ok(result)
}

pub(super) fn chat_usage(usage: &Value) -> Value {
    let (input, output, cached) = tokens(usage);
    json!({"prompt_tokens":input,"completion_tokens":output,"total_tokens":input.saturating_add(output),
           "prompt_tokens_details":{"cached_tokens":cached}})
}

pub(super) fn finish_reason(incomplete: bool, tools: bool, response: &Value) -> &'static str {
    if incomplete {
        if response["incomplete_details"]["reason"] == "content_filter" {
            "content_filter"
        } else {
            "length"
        }
    } else if tools {
        "tool_calls"
    } else {
        "stop"
    }
}

pub(super) fn chat_response(data: &Value, model: &str) -> Result<Value> {
    ensure!(
        !matches!(data["status"].as_str(), Some("in_progress" | "queued")),
        "upstream response incomplete"
    );
    let mut answer = String::new();
    let mut refusal = String::new();
    let mut calls = vec![];
    for item in array(&data["output"]) {
        match kind(item) {
            "message" if item["content"].is_array() => {
                for part in array(&item["content"]) {
                    if kind(part) == "refusal" {
                        refusal.push_str(part["refusal"].as_str().unwrap_or_default());
                    } else if let Some(value) = part
                        .as_str()
                        .or_else(|| part["text"].as_str())
                        .or_else(|| part["output_text"].as_str())
                        .or_else(|| part["input_text"].as_str())
                    {
                        answer.push_str(value);
                    }
                }
            }
            "message" => answer.push_str(&text(&item["content"])),
            "function_call" => calls.push(chat_call(item)),
            _ => {}
        }
    }
    let finish = finish_reason(data["status"] == "incomplete", !calls.is_empty(), data);
    let mut message = json!({"role":"assistant","content":null});
    if !answer.is_empty() {
        message["content"] = json!(answer);
    } else if calls.is_empty() && refusal.is_empty() {
        message["content"] = json!(EMPTY);
    }
    if !refusal.is_empty() {
        message["refusal"] = json!(refusal);
    }
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls);
    }
    Ok(
        json!({"id":id_or(&data["id"], "chatcmpl"),"object":"chat.completion","model":model,
              "created":data["created_at"].as_u64().unwrap_or_else(timestamp),
              "choices":[{"index":0,"message":message,"finish_reason":finish}],
              "usage":chat_usage(&data["usage"])}),
    )
}

pub(super) fn output_part(refusal: bool, s: &str) -> Value {
    if refusal {
        json!({"type":"refusal","refusal":s})
    } else {
        json!({"type":"output_text","text":s,"annotations":[],"logprobs":[]})
    }
}

pub(super) fn message_item(item_id: &str, status: &str, parts: Vec<Value>) -> Value {
    json!({"id":item_id,"type":"message","role":"assistant","status":status,"content":parts})
}

pub(super) fn status(finish: &str) -> &'static str {
    if truncated(finish) {
        "incomplete"
    } else {
        "completed"
    }
}

pub(super) fn envelope(
    response_id: &str,
    created: u64,
    model: &str,
    finish: Option<&str>,
    output: Vec<Value>,
    usage: &Value,
) -> Value {
    let (input, output_tokens, cached) = tokens(usage);
    let details = match finish {
        Some("content_filter") => json!({"reason":"content_filter"}),
        Some("length") => json!({"reason":"max_output_tokens"}),
        _ => Value::Null,
    };
    json!({"id":response_id,"object":"response","created_at":created,"model":model,"output":output,
           "status":finish.map_or("in_progress",status),"error":null,"incomplete_details":details,
           "parallel_tool_calls":true,"tool_choice":"auto","tools":[],
           "usage":{"input_tokens":input,"output_tokens":output_tokens,"total_tokens":input.saturating_add(output_tokens),
                    "input_tokens_details":{"cached_tokens":cached,"cache_write_tokens":0},
                    "output_tokens_details":{"reasoning_tokens":0}}})
}

pub(super) fn responses_response(data: &Value, model: &str) -> Result<Value> {
    let choice = &data["choices"][0];
    let message = &choice["message"];
    let finish = choice["finish_reason"].as_str().unwrap_or("stop");
    let status = status(finish);
    let mut output = vec![];
    let mut parts = vec![];
    for (key, refusal) in [("content", false), ("refusal", true)] {
        let s = text(&message[key]);
        if !s.is_empty() {
            parts.push(output_part(refusal, &s));
        }
    }
    if !parts.is_empty() {
        output.push(message_item(&id("msg"), status, parts));
    }
    for call in array(&message["tool_calls"]) {
        let f = &call["function"];
        let Some(name) = f["name"].as_str() else {
            continue;
        };
        let args = arguments(f);
        if !truncated(finish) {
            object_args(&args)?;
        }
        output.push(json!({"id":id("fc"),"type":"function_call","status":status,
                           "call_id":id_or(&call["id"],"call"),"name":name,"arguments":args}));
    }
    if output.is_empty() {
        output.push(message_item(
            &id("msg"),
            status,
            vec![output_part(false, notice(finish))],
        ));
    }
    Ok(envelope(
        &id_or(&data["id"], "resp"),
        data["created"].as_u64().unwrap_or_else(timestamp),
        model,
        Some(finish),
        output,
        &data["usage"],
    ))
}
