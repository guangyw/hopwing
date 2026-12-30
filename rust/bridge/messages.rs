use super::*;
use stream::ChatState;

const SIGNATURE: &str = "hopwing-copilot-unsigned";

fn image_uri(source: &Value) -> Option<String> {
    let data = source["data"].as_str()?;
    let mime = source["media_type"].as_str().unwrap_or("image/png");
    Some(format!("data:{mime};base64,{data}"))
}

fn tool_result(value: &Value) -> String {
    if !value.is_array() {
        return text(value);
    }
    array(value)
        .iter()
        .filter_map(|block| match kind(block) {
            "text" => block["text"].as_str().map(str::to_owned),
            "image" => image_uri(&block["source"]),
            _ => block.as_str().map(str::to_owned),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn document(block: &Value) -> Result<String> {
    let source = &block["source"];
    ensure!(
        kind(source) == "text",
        "only text document sources are supported by the Chat bridge"
    );
    let data = source["data"]
        .as_str()
        .context("text document sources require string data")?;
    let mut sections = vec![];
    for key in ["title", "context"] {
        if let Some(value) = nonempty(&block[key]) {
            sections.push(format!("Document {key}: {value}"));
        }
    }
    sections.push(data.into());
    Ok(sections.join("\n\n"))
}

fn user(value: &Value, messages: &mut Vec<Value>) -> Result<()> {
    if value.is_string() {
        messages.push(json!({"role":"user","content":value}));
        return Ok(());
    }
    let mut parts = vec![];
    for block in array(value) {
        match kind(block) {
            "tool_result" => messages.push(json!({"role":"tool",
                "tool_call_id":block["tool_use_id"].as_str().unwrap_or_default(),
                "content":tool_result(&block["content"])})),
            "text" if block["text"].is_string() => {
                parts.push(json!({"type":"text","text":block["text"]}))
            }
            "document" => parts.push(json!({"type":"text","text":document(block)?})),
            "image" => {
                let source = &block["source"];
                let url = match kind(source) {
                    "base64" => image_uri(source),
                    "url" => source["url"].as_str().map(str::to_owned),
                    _ => None,
                };
                if let Some(url) = url {
                    parts.push(json!({"type":"image_url","image_url":{"url":url}}));
                }
            }
            _ => {}
        }
    }
    if !parts.is_empty() {
        messages.push(json!({"role":"user","content":content(parts)}));
    }
    Ok(())
}

fn assistant(value: &Value) -> Value {
    let mut answer = value.as_str().unwrap_or_default().to_owned();
    let mut calls = vec![];
    for block in array(value) {
        match kind(block) {
            "text" => answer.push_str(block["text"].as_str().unwrap_or_default()),
            "tool_use" if block["name"].is_string() && block["id"].is_string() => {
                let args = block
                    .get("input")
                    .map_or_else(|| "{}".into(), Value::to_string);
                calls.push(json!({"id":block["id"],"type":"function",
                                  "function":{"name":block["name"],"arguments":args}}));
            }
            // Thinking history and signatures are not replayable on Chat.
            _ => {}
        }
    }
    let mut result = json!({"role":"assistant","content":null});
    if !answer.is_empty() {
        result["content"] = json!(answer);
    }
    if !calls.is_empty() {
        result["tool_calls"] = Value::Array(calls);
    }
    result
}

pub(super) fn to_chat(body: &Value) -> Result<Value> {
    let mut messages = vec![];
    let system = &body["system"];
    let system = system.as_str().map(str::to_owned).unwrap_or_else(|| {
        array(system)
            .iter()
            .filter(|b| kind(b) == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    });
    if !system.is_empty() {
        messages.push(json!({"role":"system","content":system}));
    }
    for message in array(&body["messages"]) {
        match message["role"].as_str() {
            Some("assistant") => messages.push(assistant(&message["content"])),
            Some("user") => user(&message["content"], &mut messages)?,
            _ => {}
        }
    }
    let mut result = json!({"model":body["model"],"messages":messages});
    copy(
        body,
        &mut result,
        &["max_tokens", "temperature", "top_p", "stream", "thinking"],
    );
    if let Some(stop) = body.get("stop_sequences") {
        result["stop"] = stop.clone();
    }
    if body["stream"] == true {
        result["stream_options"] = json!({"include_usage":true});
    }
    let mut tools = vec![];
    for tool in array(&body["tools"]) {
        if !tool["name"].is_string() || !tool["input_schema"].is_object() {
            continue;
        }
        let mut f = json!({"name":tool["name"],"parameters":tool["input_schema"]});
        if tool["description"].is_string() {
            f["description"] = tool["description"].clone();
        }
        if tool["strict"].is_boolean() {
            f["strict"] = tool["strict"].clone();
        }
        tools.push(json!({"type":"function","function":f}));
    }
    if !tools.is_empty() {
        result["tools"] = Value::Array(tools);
    }
    let choice = &body["tool_choice"];
    let mapped = match kind(choice) {
        "auto" | "none" => choice["type"].clone(),
        "any" => json!("required"),
        "tool" if choice["name"].is_string() => {
            json!({"type":"function","function":{"name":choice["name"]}})
        }
        _ if !choice.is_object() => choice.clone(),
        _ => Value::Null,
    };
    if !mapped.is_null() {
        result["tool_choice"] = mapped;
    }
    if choice["disable_parallel_tool_use"] == true {
        result["parallel_tool_calls"] = json!(false);
    }
    let format = &body["output_config"]["format"];
    if !format.is_null() {
        ensure!(
            kind(format) == "json_schema",
            "unsupported Anthropic output_config.format"
        );
        ensure!(
            format["schema"].is_object(),
            "Anthropic json_schema format requires a schema"
        );
        let name = nonempty(&format["name"]).unwrap_or("anthropic_output");
        result["response_format"] = json!({"type":"json_schema",
            "json_schema":{"name":name,"strict":true,"schema":format["schema"]}});
    }
    Ok(result)
}

fn stop_reason(finish: &str) -> &'static str {
    match finish {
        "length" => "max_tokens",
        "tool_calls" | "function_call" => "tool_use",
        "content_filter" | "error" => "refusal",
        _ => "end_turn",
    }
}

fn usage(value: &Value) -> Value {
    let (input, output, cached) = tokens(value);
    json!({"input_tokens":input.saturating_sub(cached),"cache_creation_input_tokens":0,
           "cache_read_input_tokens":cached,"output_tokens":output})
}

pub(super) fn response(data: &Value, model: &str) -> Result<Value> {
    let choice = &data["choices"][0];
    let finish = choice["finish_reason"].as_str().unwrap_or("stop");
    let message = &choice["message"];
    let mut blocks = vec![];
    if let Some(thinking) = reasoning(message) {
        blocks.push(json!({"type":"thinking","thinking":thinking,"signature":SIGNATURE}));
    }
    let mut answer = text(&message["content"]);
    if answer.is_empty() {
        answer = text(&message["refusal"]);
    }
    if !answer.is_empty() {
        blocks.push(json!({"type":"text","text":answer}));
    }
    for call in array(&message["tool_calls"]) {
        let f = &call["function"];
        let Some(name) = f["name"].as_str() else {
            continue;
        };
        let input = object_args(&arguments(f))?;
        blocks.push(
            json!({"type":"tool_use","id":id_or(&call["id"],"toolu"),"name":name,"input":input}),
        );
    }
    if !blocks
        .iter()
        .any(|b| matches!(kind(b), "text" | "tool_use"))
    {
        blocks.push(json!({"type":"text","text":notice(finish)}));
    }
    Ok(
        json!({"id":id_or(&data["id"], "msg"),"type":"message","role":"assistant","model":model,
              "content":blocks,"stop_reason":stop_reason(finish),"stop_sequence":null,"usage":usage(&data["usage"])}),
    )
}

#[derive(Default)]
pub(super) struct Writer {
    pub thinking: bool,
    started: bool,
    next: usize,
    thinking_block: Option<usize>,
    text_block: Option<usize>,
}

impl Writer {
    pub fn new(thinking: bool) -> Self {
        Self {
            thinking,
            ..Self::default()
        }
    }

    fn start_block(&mut self, block: Value, out: &mut Vec<Value>) -> usize {
        let index = self.next;
        self.next += 1;
        out.push(json!({"type":"content_block_start","index":index,"content_block":block}));
        index
    }

    fn close_thinking(&mut self, out: &mut Vec<Value>) {
        if let Some(index) = self.thinking_block.take() {
            out.push(json!({"type":"content_block_delta","index":index,
                            "delta":{"type":"signature_delta","signature":SIGNATURE}}));
            out.push(json!({"type":"content_block_stop","index":index}));
        }
    }

    pub fn fail(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        self.close_thinking(&mut out);
        if let Some(index) = self.text_block.take() {
            out.push(json!({"type":"content_block_stop","index":index}));
        }
        out.push(
            json!({"type":"error","error":{"type":"api_error","message":"upstream stream error"}}),
        );
        out
    }

    fn text_delta(&mut self, text: &str, out: &mut Vec<Value>) {
        self.close_thinking(out);
        let index = self
            .text_block
            .unwrap_or_else(|| self.start_block(json!({"type":"text","text":""}), out));
        self.text_block = Some(index);
        out.push(json!({"type":"content_block_delta","index":index,
                        "delta":{"type":"text_delta","text":text}}));
    }

    pub fn push(&mut self, model: &str, delta: &Value, state: &ChatState, out: &mut Vec<Value>) {
        if !self.started {
            self.started = true;
            out.push(
                json!({"type":"message_start","message":{"id":id("msg"),"type":"message",
                "role":"assistant","model":model,"content":[],"stop_reason":null,
                "stop_sequence":null,"usage":usage(&Value::Null)}}),
            );
        }
        if self.thinking
            && self.text_block.is_none()
            && state.tools.is_empty()
            && let Some(thinking) = reasoning(delta)
        {
            let index = self.thinking_block.unwrap_or_else(|| {
                self.start_block(json!({"type":"thinking","thinking":"","signature":""}), out)
            });
            self.thinking_block = Some(index);
            out.push(json!({"type":"content_block_delta","index":index,
                            "delta":{"type":"thinking_delta","thinking":thinking}}));
        }
        for key in ["content", "refusal"] {
            if let Some(text) = nonempty(&delta[key]) {
                self.text_delta(text, out);
            }
        }
        if delta["tool_calls"].is_array() {
            self.close_thinking(out);
        }
    }

    pub fn finish(&mut self, state: &ChatState, out: &mut Vec<Value>) -> Result<()> {
        self.close_thinking(out);
        if self.text_block.is_none() && state.tools.is_empty() {
            self.text_delta(notice(&state.finish), out);
        }
        if let Some(index) = self.text_block.take() {
            out.push(json!({"type":"content_block_stop","index":index}));
        }
        for tool in state.tools.values() {
            tool.validate(&state.finish)?;
            let index = self.start_block(
                json!({"type":"tool_use","id":tool.id,"name":tool.name,"input":{}}),
                out,
            );
            let mut start = 0;
            for &end in &tool.ends {
                out.push(json!({"type":"content_block_delta","index":index,
                    "delta":{"type":"input_json_delta","partial_json":&tool.args[start..end]}}));
                start = end;
            }
            out.push(json!({"type":"content_block_stop","index":index}));
        }
        out.push(
            json!({"type":"message_delta","delta":{"stop_reason":stop_reason(&state.finish),
            "stop_sequence":null},"usage":usage(&state.usage)}),
        );
        out.push(json!({"type":"message_stop"}));
        Ok(())
    }
}
