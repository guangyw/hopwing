use super::*;
use std::collections::BTreeMap;

// Count retained data across the whole stream, not just each SSE frame.
const MAX_RETAINED: usize = 16 * 1024 * 1024;
pub(super) const MAX_CALLS: usize = 1024;
const MAX_FRAGMENTS: usize = 65_536;

#[derive(Default)]
pub(super) struct Budget(usize);

impl Budget {
    pub fn charge(&mut self, bytes: usize) -> Result<()> {
        ensure!(
            bytes <= MAX_RETAINED - self.0,
            "upstream stream exceeded buffer limit"
        );
        self.0 += bytes;
        Ok(())
    }

    pub fn append(&mut self, target: &mut String, s: &str) -> Result<()> {
        self.charge(s.len())?;
        target.push_str(s);
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Tool {
    pub id: String,
    pub name: String,
    pub args: String,
    pub ends: Vec<usize>,
    ty: Option<String>,
}

impl Tool {
    pub fn ready(&self) -> bool {
        !self.id.is_empty() && !self.name.is_empty()
    }

    pub fn validate(&self, finish: &str) -> Result<()> {
        ensure!(self.ready(), "upstream emitted an incomplete tool call");
        if !truncated(finish) {
            object_args(&self.args)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct ChatState {
    pub finish: String,
    pub usage: Value,
    pub opaque: String,
    pub tools: BTreeMap<u64, Tool>,
    pub budget: Budget,
    fragments: usize,
}

pub(super) fn calls(delta: &Value) -> impl Iterator<Item = (u64, &Value)> {
    array(&delta["tool_calls"])
        .iter()
        .enumerate()
        .filter_map(|(i, fragment)| {
            if !fragment.is_object() {
                return None;
            }
            let index = fragment
                .get("index")
                .map_or(Some(i as u64), Value::as_u64)?;
            Some((index, fragment))
        })
}

impl ChatState {
    fn observe<'a>(&mut self, chunk: &'a Value) -> Result<&'a Value> {
        let choice = &chunk["choices"][0];
        if let Some(finish) = nonempty(&choice["finish_reason"]) {
            self.finish = finish.into();
        }
        if chunk["usage"].is_object() {
            self.usage = chunk["usage"].clone();
        }
        let delta = &choice["delta"];
        if let Some(opaque) = nonempty(&delta["reasoning_opaque"]) {
            ensure!(
                opaque.len() <= MAX_RETAINED,
                "upstream signature exceeded buffer limit"
            );
            self.opaque = opaque.into();
        }
        Ok(delta)
    }

    pub fn add_call(&mut self, index: u64, fragment: &Value, keep_ends: bool) -> Result<&Tool> {
        ensure!(
            self.tools.len() < MAX_CALLS || self.tools.contains_key(&index),
            "upstream emitted too many tool calls"
        );
        let tool = self.tools.entry(index).or_default();
        if let Some(ty) = fragment["type"].as_str() {
            self.budget.charge(ty.len())?;
            tool.ty = Some(ty.into());
        }
        let f = &fragment["function"];
        if let Some(s) = fragment["id"].as_str() {
            self.budget.append(&mut tool.id, s)?;
        }
        if let Some(s) = f["name"].as_str() {
            self.budget.append(&mut tool.name, s)?;
        }
        if let Some(s) = f["arguments"].as_str() {
            self.budget.append(&mut tool.args, s)?;
            if keep_ends && !s.is_empty() {
                ensure!(
                    self.fragments < MAX_FRAGMENTS,
                    "too many tool argument fragments"
                );
                self.fragments += 1;
                tool.ends.push(tool.args.len());
            }
        }
        Ok(tool)
    }

    fn terminal(&self) -> Result<()> {
        ensure!(
            !self.finish.is_empty(),
            "upstream stream ended before a terminal event"
        );
        Ok(())
    }
}

#[derive(Default)]
pub struct Aggregate {
    state: ChatState,
    id: Option<String>,
    model: String,
    created: u64,
    content: String,
    refusal: String,
    reasoning: String,
}

impl Aggregate {
    pub fn push(&mut self, chunk: Value) -> Result<()> {
        check_upstream(&chunk)?;
        if let Some(id) = chunk["id"].as_str() {
            self.id = Some(id.into());
        }
        if let Some(model) = chunk["model"].as_str() {
            self.model = model.into();
        }
        if let Some(created) = chunk["created"].as_u64() {
            self.created = created;
        }
        let delta = self.state.observe(&chunk)?;
        for (field, target) in [
            (nonempty(&delta["content"]), &mut self.content),
            (nonempty(&delta["refusal"]), &mut self.refusal),
            (reasoning(delta), &mut self.reasoning),
        ] {
            if let Some(s) = field {
                self.state.budget.append(target, s)?;
            }
        }
        for (i, fragment) in calls(delta) {
            self.state.add_call(i, fragment, false)?;
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Value> {
        self.state.terminal()?;
        let mut message = json!({"role":"assistant","content":null});
        for (key, value) in [
            ("content", self.content),
            ("refusal", self.refusal),
            ("reasoning_content", self.reasoning),
            ("reasoning_opaque", self.state.opaque),
        ] {
            if !value.is_empty() {
                message[key] = Value::String(value);
            }
        }
        let mut calls = vec![];
        for tool in self.state.tools.into_values() {
            tool.validate(&self.state.finish)?;
            calls.push(
                json!({"type":tool.ty.as_deref().unwrap_or("function"),"id":tool.id,
                              "function":{"name":tool.name,"arguments":tool.args}}),
            );
        }
        if !calls.is_empty() {
            message["tool_calls"] = Value::Array(calls);
        }
        let mut result = json!({"id":self.id.as_deref().unwrap_or("chatcmpl-hopwing"),
            "object":"chat.completion","created":self.created,"model":self.model,
            "choices":[{"index":0,"message":message,"finish_reason":self.state.finish}]});
        if self.state.usage.is_object() {
            result["usage"] = self.state.usage;
        }
        Ok(result)
    }
}

enum Writer {
    Chat,
    Responses(response_stream::Writer),
    Messages(messages::Writer),
    Gemini,
}

pub struct Stream {
    from: Wire,
    model: String,
    decoder: Option<response_stream::Decoder>,
    writer: Writer,
    state: ChatState,
    closed: bool,
}

impl Stream {
    pub fn start(&mut self) -> Result<Vec<Value>> {
        let mut events = Vec::new();
        match &mut self.writer {
            Writer::Responses(w) => {
                w.push(&self.model, &Value::Null, &mut self.state, &mut events)?
            }
            Writer::Messages(w) => w.push(&self.model, &Value::Null, &self.state, &mut events),
            _ => {}
        }
        Ok(events)
    }

    pub fn fail(&mut self) -> Option<Vec<Value>> {
        match &mut self.writer {
            Writer::Responses(w) => Some(vec![w.fail(&self.model)]),
            Writer::Messages(w) => Some(w.fail()),
            _ => None,
        }
    }

    pub fn new(from: Wire, to: Wire, model: &str, thinking: bool) -> Self {
        let writer = match to {
            Wire::Chat => Writer::Chat,
            Wire::Responses => Writer::Responses(response_stream::Writer::default()),
            Wire::Messages => Writer::Messages(messages::Writer::new(thinking)),
            Wire::Gemini => Writer::Gemini,
        };
        Self {
            from,
            model: model.into(),
            writer,
            state: ChatState::default(),
            closed: false,
            decoder: (from == Wire::Responses).then(response_stream::Decoder::new),
        }
    }

    pub fn push(&mut self, event: Value) -> Result<Vec<Value>> {
        ensure!(!self.closed, "upstream data after stream end");
        check_upstream(&event)?;
        let chunk = match (&mut self.decoder, self.from) {
            (Some(decoder), _) => {
                let Some(chunk) = decoder.decode(&event, &self.model)? else {
                    return Ok(vec![]);
                };
                chunk
            }
            (None, Wire::Chat) => event,
            _ => bail!("unsupported upstream stream dialect"),
        };
        let delta = self.state.observe(&chunk)?;
        let mut out = vec![];
        match &mut self.writer {
            Writer::Chat => return Ok(vec![chunk]),
            Writer::Responses(writer) => {
                writer.push(&self.model, delta, &mut self.state, &mut out)?;
                return Ok(out);
            }
            Writer::Messages(writer) => writer.push(&self.model, delta, &self.state, &mut out),
            Writer::Gemini => gemini::push(delta, &mut out),
        }
        for (i, fragment) in calls(delta) {
            self.state
                .add_call(i, fragment, matches!(self.writer, Writer::Messages(_)))?;
        }
        Ok(out)
    }

    pub fn finish(&mut self) -> Result<Vec<Value>> {
        if self.closed {
            return Ok(vec![]);
        }
        self.closed = true;
        self.state.terminal()?;
        let mut out = vec![];
        match &mut self.writer {
            Writer::Chat => {}
            Writer::Messages(writer) => writer.finish(&self.state, &mut out)?,
            Writer::Gemini => out.push(gemini::finish(&self.state)?),
            Writer::Responses(writer) => writer.finish(&self.model, &self.state, &mut out)?,
        }
        Ok(out)
    }
}
