use super::*;
use openai::{envelope, message_item, output_part};
use std::collections::{BTreeMap, HashMap};
use stream::{Budget, ChatState, Tool, calls};

/// Output indices include messages and reasoning. Chat indices count only function calls.
pub(super) struct Decoder {
    id: String,
    created: u64,
    by_id: HashMap<String, usize>,
    by_output: HashMap<u64, usize>,
    received_args: Vec<bool>,
    budget: Budget,
    terminal: bool,
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            id: id("chatcmpl"),
            created: timestamp(),
            by_id: HashMap::new(),
            by_output: HashMap::new(),
            received_args: vec![],
            budget: Budget::default(),
            terminal: false,
        }
    }

    pub fn decode(&mut self, event: &Value, model: &str) -> Result<Option<Value>> {
        ensure!(!self.terminal, "upstream data after a terminal event");
        let response = &event["response"];
        let mut finish = None;
        let mut usage = None;
        let delta = match kind(event) {
            "response.created" => {
                if let Some(id) = nonempty(&response["id"]) {
                    self.id = id.into();
                }
                if let Some(created) = response["created_at"].as_u64() {
                    self.created = created;
                }
                json!({"role":"assistant"})
            }
            "response.output_text.delta" if event["delta"].is_string() => {
                json!({"content":event["delta"]})
            }
            "response.refusal.delta" if event["delta"].is_string() => {
                json!({"refusal":event["delta"]})
            }
            "response.output_item.added" if kind(&event["item"]) == "function_call" => {
                let item = &event["item"];
                let index = self.received_args.len();
                ensure!(
                    index < stream::MAX_CALLS,
                    "upstream emitted too many tool calls"
                );
                self.received_args.push(false);
                let item_id = nonempty(&item["id"])
                    .or_else(|| nonempty(&item["call_id"]))
                    .map(str::to_owned)
                    .unwrap_or_else(|| id("call"));
                self.budget.charge(item_id.len())?;
                if let Some(output) = event["output_index"].as_u64() {
                    self.by_output.insert(output, index);
                }
                let call_id = nonempty(&item["call_id"]).unwrap_or(&item_id);
                let delta = json!({"tool_calls":[{"index":index,"id":call_id,"type":"function",
                    "function":{"name":item["name"].as_str().unwrap_or("tool"),"arguments":""}}]});
                self.by_id.insert(item_id, index);
                delta
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let output = event["output_index"].as_u64();
                let index = output
                    .and_then(|i| self.by_output.get(&i))
                    .or_else(|| event["item_id"].as_str().and_then(|id| self.by_id.get(id)))
                    .copied()
                    .or_else(|| output.and_then(|i| i.try_into().ok()));
                let index = index.context("unmatched function arguments")?;
                let done = kind(event) == "response.function_call_arguments.done";
                if done && self.received_args.get(index) != Some(&false) {
                    return Ok(None);
                }
                let Some(args) = nonempty(&event[if done { "arguments" } else { "delta" }]) else {
                    return Ok(None);
                };
                if let Some(seen) = self.received_args.get_mut(index) {
                    *seen = true;
                }
                json!({"tool_calls":[{"index":index,"function":{"arguments":args}}]})
            }
            "response.completed" | "response.incomplete" => {
                let value = if response.is_object() {
                    response
                } else {
                    event
                };
                let incomplete =
                    kind(event) == "response.incomplete" || value["status"] == "incomplete";
                finish = Some(openai::finish_reason(
                    incomplete,
                    !self.received_args.is_empty(),
                    value,
                ));
                usage = Some(openai::chat_usage(&value["usage"]));
                self.terminal = true;
                json!({})
            }
            _ => return Ok(None),
        };
        let mut chunk = json!({"id":self.id,"object":"chat.completion.chunk","created":self.created,
            "model":model,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        if let Some(usage) = usage {
            chunk["usage"] = usage;
        }
        Ok(Some(chunk))
    }
}

struct Part {
    refusal: bool,
    text: String,
}

struct Message {
    id: String,
    index: usize,
    parts: Vec<Part>,
}

impl Message {
    fn push(&mut self, refusal: bool, s: &str, out: &mut Vec<Value>) {
        let part = self
            .parts
            .iter()
            .position(|p| p.refusal == refusal)
            .unwrap_or_else(|| {
                let i = self.parts.len();
                self.parts.push(Part {
                    refusal,
                    text: String::new(),
                });
                out.push(
                    json!({"type":"response.content_part.added","item_id":self.id,
                "output_index":self.index,"content_index":i,"part":output_part(refusal,"")}),
                );
                i
            });
        self.parts[part].text.push_str(s);
        let mut delta = json!({"item_id":self.id,"output_index":self.index,
                               "content_index":part,"delta":s});
        if refusal {
            delta["type"] = json!("response.refusal.delta");
        } else {
            delta["type"] = json!("response.output_text.delta");
            delta["logprobs"] = json!([]);
        }
        out.push(delta);
    }

    fn finish(&self, status: &str, out: &mut Vec<Value>) -> Value {
        let mut content = vec![];
        for (i, part) in self.parts.iter().enumerate() {
            let mut done = json!({"item_id":self.id,"output_index":self.index,"content_index":i});
            if part.refusal {
                done["type"] = json!("response.refusal.done");
                done["refusal"] = json!(part.text);
            } else {
                done["type"] = json!("response.output_text.done");
                done["text"] = json!(part.text);
                done["logprobs"] = json!([]);
            }
            out.push(done);
            let part = output_part(part.refusal, &part.text);
            out.push(
                json!({"type":"response.content_part.done","item_id":self.id,
                "output_index":self.index,"content_index":i,"part":part}),
            );
            content.push(part);
        }
        let item = message_item(&self.id, status, content);
        out.push(json!({"type":"response.output_item.done","output_index":self.index,"item":item}));
        item
    }
}

struct Function {
    id: String,
    index: usize,
    started: bool,
    sent: usize,
}

impl Function {
    fn item(&self, tool: &Tool, status: &str) -> Value {
        json!({"id":self.id,"type":"function_call","status":status,
               "call_id":tool.id,"name":tool.name,
               "arguments":if status == "in_progress" {""} else {&tool.args}})
    }

    fn emit(&mut self, tool: &Tool, out: &mut Vec<Value>) {
        if !self.started {
            self.started = true;
            out.push(
                json!({"type":"response.output_item.added","output_index":self.index,
                            "item":self.item(tool,"in_progress")}),
            );
            for &end in &tool.ends {
                self.arguments(&tool.args[..end], out);
            }
        }
        self.arguments(&tool.args, out);
    }

    fn arguments(&mut self, args: &str, out: &mut Vec<Value>) {
        if self.sent < args.len() {
            out.push(
                json!({"type":"response.function_call_arguments.delta","item_id":self.id,
                            "output_index":self.index,"delta":&args[self.sent..]}),
            );
            self.sent = args.len();
        }
    }
}

#[derive(Default)]
pub(super) struct Writer {
    id: String,
    created: u64,
    sequence: u64,
    message: Option<Message>,
    functions: BTreeMap<u64, Function>,
}

impl Writer {
    pub fn fail(&self, model: &str) -> Value {
        let mut response = envelope(&self.id, self.created, model, None, vec![], &Value::Null);
        response["status"] = json!("failed");
        response["error"] = json!({"code":"server_error","message":"upstream stream error"});
        json!({"type":"response.failed","sequence_number":self.sequence,"response":response})
    }

    fn number(&mut self, events: &mut [Value]) {
        for event in events {
            event["sequence_number"] = json!(self.sequence);
            self.sequence += 1;
        }
    }

    fn text(&mut self, refusal: bool, value: &str, out: &mut Vec<Value>) {
        let message = self.message.get_or_insert_with(|| {
            let index = self.functions.len();
            let id = id("msg");
            out.push(
                json!({"type":"response.output_item.added","output_index":index,
                            "item":message_item(&id,"in_progress",vec![])}),
            );
            Message {
                id,
                index,
                parts: vec![],
            }
        });
        message.push(refusal, value, out);
    }

    pub fn push(
        &mut self,
        model: &str,
        delta: &Value,
        state: &mut ChatState,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        if self.sequence == 0 {
            self.id = id("resp");
            self.created = timestamp();
            let response = envelope(&self.id, self.created, model, None, vec![], &Value::Null);
            for ty in ["response.created", "response.in_progress"] {
                out.push(json!({"type":ty,"response":response}));
            }
        }
        for (key, refusal) in [("content", false), ("refusal", true)] {
            if let Some(s) = nonempty(&delta[key]) {
                state.budget.charge(s.len())?;
                self.text(refusal, s, out);
            }
        }
        for (i, fragment) in calls(delta) {
            let waiting = self.functions.get(&i).is_none_or(|f| !f.started);
            let tool = state.add_call(i, fragment, waiting)?;
            let index = self.functions.len() + usize::from(self.message.is_some());
            let function = self.functions.entry(i).or_insert_with(|| Function {
                id: id("fc"),
                index,
                started: false,
                sent: 0,
            });
            if tool.ready() {
                function.emit(tool, out);
            }
        }
        self.number(out);
        Ok(())
    }

    pub fn finish(&mut self, model: &str, state: &ChatState, out: &mut Vec<Value>) -> Result<()> {
        let finish = &state.finish;
        let status = openai::status(finish);
        if self.message.is_none() && self.functions.is_empty() {
            self.text(finish == "content_filter", notice(finish), out);
        }
        let mut output =
            vec![Value::Null; self.functions.len() + usize::from(self.message.is_some())];
        if let Some(message) = &self.message {
            output[message.index] = message.finish(status, out);
        }
        for (i, function) in &mut self.functions {
            let tool = &state.tools[i];
            let item = function.item(tool, status);
            if truncated(finish) {
                // Preserve partial calls in the snapshot but don't advertise them as executable.
                function.emit(tool, out);
            } else {
                tool.validate(finish)?;
                out.push(
                    json!({"type":"response.function_call_arguments.done","item_id":function.id,
                    "output_index":function.index,"arguments":tool.args,"name":tool.name}),
                );
                out.push(json!({"type":"response.output_item.done","output_index":function.index,"item":item}));
            }
            output[function.index] = item;
        }
        let response = envelope(
            &self.id,
            self.created,
            model,
            Some(finish),
            output,
            &state.usage,
        );
        out.push(json!({"type":format!("response.{status}"),"response":response}));
        self.number(out);
        Ok(())
    }
}
