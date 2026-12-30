//! One bounded frame at a time. Polling the downstream body drives upstream reads.
use crate::{
    bridge::{self, Wire},
    usage::Usage,
};
use anyhow::{Result, bail, ensure};
use axum::body::Body;
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt, pin_mut};
use serde_json::{Value, json};
use std::{collections::HashMap, convert::Infallible};
use tokio::sync::OwnedSemaphorePermit;

const MAX_FRAME: usize = 8 * 1024 * 1024;
const MAX_AGGREGATE: usize = 32 * 1024 * 1024;
const DONE: Bytes = Bytes::from_static(b"data: [DONE]\n\n");

fn frames<S>(chunks: S) -> impl Stream<Item = Result<Bytes>>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>>,
{
    async_stream::try_stream! {
        pin_mut!(chunks);
        let mut buf = BytesMut::new();
        let mut start = 0;
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk?;
            for part in chunk.chunks(65536) {
                buf.extend_from_slice(part);
                while start < buf.len() {
                    start += 1;
                    let prefix = &buf[..start];
                    if start > MAX_FRAME {
                        Err(anyhow::anyhow!("SSE frame too large"))?;
                    }
                    if prefix.ends_with(b"\n\n") || prefix.ends_with(b"\r\r")
                        || prefix.ends_with(b"\r\n\r\n")
                    {
                        yield buf.split_to(start).freeze();
                        start = 0;
                    }
                }
            }
        }
        if !buf.is_empty() {
            Err(anyhow::anyhow!("Incomplete SSE frame"))?;
        }
    }
}

enum Event {
    Comment,
    Done,
    Json(Value),
}

fn parse(frame: &[u8], wire: Wire) -> Result<Event> {
    let mut name = None;
    let mut data: std::borrow::Cow<'_, [u8]> = std::borrow::Cow::Borrowed(&[]);
    for line in frame.split(|c| *c == b'\r' || *c == b'\n') {
        if let Some(v) = line.strip_prefix(b"event:") {
            name = Some(std::str::from_utf8(v.strip_prefix(b" ").unwrap_or(v))?);
        }
        if let Some(v) = line.strip_prefix(b"data:") {
            let v = v.strip_prefix(b" ").unwrap_or(v);
            if data.is_empty() {
                data = std::borrow::Cow::Borrowed(v);
            } else {
                let joined = data.to_mut();
                joined.push(b'\n');
                joined.extend_from_slice(v);
            }
        }
    }
    if data.is_empty() {
        return Ok(Event::Comment);
    }
    if data.as_ref() == b"[DONE]" {
        return Ok(Event::Done);
    }
    let mut value: Value = serde_json::from_slice(&data)?;
    ensure!(value.is_object(), "Invalid upstream SSE payload");
    if wire != Wire::Chat
        && let Some(name) = name
    {
        if value["type"].is_null() && wire == Wire::Responses {
            value["type"] = json!(name);
        } else {
            ensure!(value["type"] == name, "Mismatched event type");
        }
    }
    Ok(Event::Json(value))
}

fn replace_data(frame: &[u8], value: &Value) -> Bytes {
    let mut out = Vec::with_capacity(frame.len());
    let mut replaced = false;
    let mut s = frame;
    while !s.is_empty() {
        let end = s
            .iter()
            .position(|b| *b == b'\r' || *b == b'\n')
            .unwrap_or(s.len());
        let eol = if s[end..].starts_with(b"\r\n") {
            2
        } else {
            usize::from(end < s.len())
        };
        if s.starts_with(b"data:") || &s[..end] == b"data" {
            if !replaced {
                out.extend_from_slice(b"data: ");
                serde_json::to_writer(&mut out, value).expect("JSON value");
                out.extend_from_slice(&s[end..end + eol]);
                replaced = true;
            }
        } else {
            out.extend_from_slice(&s[..end + eol]);
        }
        s = &s[end + eol..];
    }
    out.into()
}

#[derive(Default)]
struct Ids {
    first: HashMap<u64, String>,
    bytes: usize,
}

impl Ids {
    fn fix(&mut self, index: u64, value: &mut Value, key: &str) -> Result<bool> {
        let Some(id) = value
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Ok(false);
        };
        if let Some(first) = self.first.get(&index) {
            if first != id {
                value[key] = json!(first);
                return Ok(true);
            }
        } else {
            self.bytes += id.len();
            ensure!(
                self.bytes <= MAX_FRAME && self.first.len() < 65536,
                "Too many output IDs"
            );
            self.first.insert(index, id.to_owned());
        }
        Ok(false)
    }
    fn normalize(&mut self, v: &mut Value) -> Result<bool> {
        if !v["type"]
            .as_str()
            .is_some_and(|s| s.starts_with("response."))
        {
            return Ok(false);
        }
        if v["type"] == "response.created" {
            *self = Self::default();
        }
        let mut changed = false;
        if let Some(index) = v["output_index"].as_u64() {
            if let Some(item) = v.get_mut("item") {
                changed |= self.fix(index, item, "id")?;
            }
            changed |= self.fix(index, v, "item_id")?;
        }
        if let Some(items) = v
            .pointer_mut("/response/output")
            .and_then(Value::as_array_mut)
        {
            for (i, item) in items.iter_mut().enumerate() {
                changed |= self.fix(i as u64, item, "id")?;
            }
        }
        Ok(changed)
    }
}

fn encoded(wire: Wire, value: Value) -> Bytes {
    let mut buf = Vec::new();
    if matches!(wire, Wire::Messages | Wire::Responses) {
        let kind = value["type"].as_str().unwrap_or("error");
        buf.extend_from_slice(b"event: ");
        buf.extend_from_slice(kind.as_bytes());
        buf.push(b'\n');
    }
    buf.extend_from_slice(b"data: ");
    serde_json::to_writer(&mut buf, &value).expect("JSON value");
    buf.extend_from_slice(b"\n\n");
    buf.into()
}

fn failure(wire: Wire) -> Value {
    match wire {
        Wire::Chat => json!({"error":{"message":"upstream stream error","type":"upstream_error"}}),
        Wire::Messages => {
            json!({"type":"error","error":{"type":"api_error","message":"upstream stream error"}})
        }
        Wire::Responses => {
            json!({"type":"error","code":"server_error","message":"upstream stream error","param":null,"sequence_number":0})
        }
        Wire::Gemini => {
            json!({"error":{"code":502,"message":"Upstream chat stream ended before completion","status":"INTERNAL"}})
        }
    }
}

fn terminal(wire: Wire, v: &Value) -> bool {
    match wire {
        Wire::Chat => {
            v["choices"]
                .as_array()
                .is_some_and(|a| a.iter().any(|c| !c["finish_reason"].is_null()))
                || !v["error"].is_null()
        }
        Wire::Messages => matches!(v["type"].as_str(), Some("message_stop" | "error")),
        Wire::Responses => matches!(
            v["type"].as_str(),
            Some("response.completed" | "response.incomplete" | "response.failed" | "error")
        ),
        Wire::Gemini => false,
    }
}

pub async fn aggregate(upstream: reqwest::Response, usage: &mut Usage) -> Result<Value> {
    let mut acc = bridge::Aggregate::default();
    let mut size = 0;
    let mut done = false;
    let input = frames(upstream.bytes_stream());
    pin_mut!(input);
    while let Some(raw) = input.next().await {
        let raw = raw?;
        size += raw.len();
        ensure!(size <= MAX_AGGREGATE, "Buffered stream too large");
        match parse(&raw, Wire::Chat)? {
            Event::Comment => {}
            Event::Done => {
                ensure!(!done, "Duplicate stream terminator");
                done = true;
            }
            Event::Json(value) => {
                ensure!(!done, "Data after stream terminator");
                usage.observe(Wire::Chat, &value);
                acc.push(value)?;
            }
        }
    }
    acc.finish()
}

pub struct Output {
    pub from: Wire,
    pub to: Wire,
    pub model: String,
    pub alias_target: Option<&'static str>,
    pub thinking: bool,
    pub usage: Usage,
    pub permit: Option<OwnedSemaphorePermit>,
}

impl Output {
    fn events(
        &mut self,
        upstream: reqwest::Response,
        bridge: &mut Option<bridge::Stream>,
    ) -> impl Stream<Item = Result<Bytes>> {
        async_stream::try_stream! {
            if let Some(b) = bridge.as_mut() {
                for v in b.start()? {
                    yield encoded(self.to, v);
                }
            }
            let mut ids = Ids::default();
            let mut completed = false;
            let mut done = None;
            let input = frames(upstream.bytes_stream());
            pin_mut!(input);
            while let Some(raw) = input.next().await {
                let raw = raw?;
                match parse(&raw, self.from)? {
                    Event::Comment => {
                        yield if bridge.is_none() { raw } else { Bytes::from_static(b": keepalive\n\n") };
                    }
                    Event::Done => {
                        if done.is_some() {
                            Err(anyhow::anyhow!("Duplicate stream terminator"))?;
                        }
                        done = Some(raw);
                        if self.from != Wire::Chat {
                            break;
                        }
                        completed = true;
                    }
                    Event::Json(mut value) => {
                        if done.is_some() {
                            Err(anyhow::anyhow!("Data after stream terminator"))?;
                        }
                        self.usage.observe(self.from, &value);
                        if let Some(b) = bridge.as_mut() {
                            for v in b.push(value)? {
                                yield encoded(self.to, v);
                            }
                            continue;
                        }
                        if value["type"] == "response.created" {
                            completed = false;
                        }
                        completed |= terminal(self.from, &value);
                        let changed = if self.from == Wire::Responses {
                            ids.normalize(&mut value)?
                        } else if self.from == Wire::Chat
                            && self.alias_target.is_some_and(|target| value["model"] == target) {
                            value["model"] = json!(self.model);
                            true
                        } else {
                            false
                        };
                        if completed {
                            self.usage.save().await;
                        }
                        yield if changed { replace_data(&raw, &value) } else { raw };
                    }
                }
            }
            self.usage.save().await;
            if let Some(b) = bridge.as_mut() {
                for v in b.finish()? {
                    yield encoded(self.to, v);
                }
                if matches!(self.to, Wire::Chat | Wire::Responses) {
                    yield DONE;
                }
            } else {
                if !completed {
                    Err(anyhow::anyhow!("Missing upstream terminal event"))?;
                }
                if let Some(frame) = done {
                    yield frame;
                } else if self.to == Wire::Chat {
                    yield DONE;
                }
            }
        }
    }
    pub fn body(mut self, upstream: reqwest::Response) -> Body {
        let wire = self.to;
        let permit = self.permit.take();
        Body::from_stream(async_stream::stream! {
            let _permit = permit;
            let mut bridge = (self.from != wire)
                .then(|| bridge::Stream::new(self.from, wire, &self.model, self.thinking));
            let mut interrupted = false;
            {
                let stream = self.events(upstream, &mut bridge);
                pin_mut!(stream);
                while let Some(frame) = stream.next().await {
                    match frame {
                        Ok(bytes) => yield Ok::<_, Infallible>(bytes),
                        Err(_) => {
                            interrupted = true;
                            break;
                        }
                    }
                }
            }
            if interrupted {
                tracing::warn!(?wire, "Upstream stream interrupted");
                self.usage.save().await;
                let events = bridge.as_mut().and_then(bridge::Stream::fail)
                    .unwrap_or_else(|| vec![failure(wire)]);
                for event in events {
                    yield Ok(encoded(wire, event));
                }
                if matches!(wire, Wire::Chat | Wire::Responses) {
                    yield Ok(DONE);
                }
            }
        })
    }
}

pub async fn read(mut response: reqwest::Response, limit: usize) -> Result<Bytes> {
    let mut data = BytesMut::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit - data.len() {
            bail!("Upstream body too large")
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data.freeze())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{TryStreamExt, stream};

    #[tokio::test]
    async fn fragmented_mixed_newlines_and_multiline_data() {
        let input=b": ok\r\n\r\nevent: response.completed\nid: 1\ndata: {\"type\":\ndata: \"response.completed\"}\n\ndata: [DONE]\r\r";
        let chunks = stream::iter(input.iter().map(|b| Ok(Bytes::copy_from_slice(&[*b]))));
        let result = frames(chunks).try_collect::<Vec<_>>().await.unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(result.concat(), input);
        assert!(matches!(
            parse(&result[0], Wire::Responses),
            Ok(Event::Comment)
        ));
        assert!(matches!(
            parse(&result[1], Wire::Responses),
            Ok(Event::Json(_))
        ));
        assert!(matches!(
            parse(&result[2], Wire::Responses),
            Ok(Event::Done)
        ));
        assert!(parse(b"event: message_stop\ndata: {}\n\n", Wire::Messages).is_err());
        assert!(
            parse(
                b"event: error\ndata: {\"type\":\"response.completed\"}\n\n",
                Wire::Responses
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn oversized_and_partial_frames_fail_closed() {
        for chunk in [
            Bytes::from_static(b"data: {}"),
            Bytes::from(vec![b'x'; MAX_FRAME + 1]),
        ] {
            let result = frames(stream::iter([Ok(chunk)]))
                .try_collect::<Vec<_>>()
                .await;
            assert!(result.is_err());
        }
    }

    #[test]
    fn repeated_item_ids_keep_metadata_and_call_id() {
        let mut ids = Ids::default();
        let mut added =
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"first"}});
        assert!(!ids.normalize(&mut added).unwrap());
        let mut snapshot = json!({"type":"response.completed","response":{"output":[{"id":"other","call_id":"call"}]}});
        assert!(ids.normalize(&mut snapshot).unwrap());
        assert_eq!(
            snapshot["response"]["output"][0],
            json!({"id":"first","call_id":"call"})
        );
        let b = replace_data(b"id: 7\r\ndata: {\r\ndata: }\r\n\r\n", &snapshot);
        assert!(b.starts_with(b"id: 7\r\ndata: ") && b.ends_with(b"}\r\n\r\n"));
    }
}
