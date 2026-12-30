use super::*;
use Wire::*;

fn run(from: Wire, to: Wire, chunks: &[Value]) -> Result<Vec<Value>> {
    let mut stream = Stream::new(from, to, "alias", true);
    let mut out = vec![];
    for chunk in chunks {
        out.extend(stream.push(chunk.clone())?);
    }
    out.extend(stream.finish()?);
    Ok(out)
}

#[test]
fn chat_roundtrip_controls_tools_and_refusal() -> Result<()> {
    let body = json!({"model":"upstream","messages":[
        {"role":"system","content":"One"},{"role":"developer","content":"Two"},
        {"role":"user","content":[{"type":"text","text":"check"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]},
        {"role":"assistant","content":[{"type":"refusal","refusal":"No"}],"refusal":"No",
         "tool_calls":[{"id":"a","function":{"name":"read","arguments":{"x":1}}}]},
        {"role":"tool","tool_call_id":"a","content":"ok"}],
        "max_completion_tokens":17,"thinking":{"type":"adaptive","display":"summarized"},
        "response_format":{"type":"json_schema","json_schema":{"name":"data","schema":{"type":"object"},"strict":true}},
        "verbosity":"low","parallel_tool_calls":false,
        "tools":[{"type":"function","function":{"name":"read","parameters":{},"strict":true}}],
        "tool_choice":{"type":"function","function":{"name":"read"}}});
    let converted = request(Chat, Responses, body.clone())?;
    assert_eq!(converted["instructions"], "One\n\nTwo");
    assert_eq!(converted["input"][0]["content"][1]["type"], "input_image");
    assert_eq!(
        converted["input"][1]["content"],
        json!([{"type":"refusal","refusal":"No"}])
    );
    assert_eq!(converted["input"][2]["arguments"], "{\"x\":1}");
    assert_eq!(converted["max_output_tokens"], 17);
    assert_eq!(
        converted["reasoning"],
        json!({"effort":"high","summary":"auto"})
    );
    let chat = request(Responses, Chat, converted)?;
    assert_eq!(chat["messages"][2]["refusal"], "No");
    assert!(chat["messages"][2]["content"].is_null());
    assert_eq!(chat["messages"][2]["tool_calls"][0]["id"], "a");
    assert_eq!(chat["messages"][3]["tool_call_id"], "a");
    for key in [
        "response_format",
        "tool_choice",
        "tools",
        "verbosity",
        "parallel_tool_calls",
    ] {
        assert_eq!(chat[key], body[key]);
    }
    assert!(
        request(
            Chat,
            Responses,
            json!({"max_tokens":2,"max_completion_tokens":3})
        )
        .is_err()
    );
    assert!(request(Responses, Chat, json!({"previous_response_id":"r"})).is_err());
    Ok(())
}

#[test]
fn custom_history_keeps_batch_order_and_images() -> Result<()> {
    let body = request(
        Responses,
        Chat,
        json!({"input":[
        {"type":"custom_tool_call","name":"edit","input":"é".repeat(4001)},
        {"type":"custom_tool_call","name":"read","call_id":"call_hopwing_history_0"},
        {"type":"function_call","name":"run","call_id":"b","arguments":"{}"},
        {"type":"custom_tool_call_output","call_id":"call_hopwing_history_0",
         "output":[{"type":"input_image","image_url":"data:image/png;base64,AA=="}]},
        {"type":"function_call_output","call_id":"b","output":"done"}]}),
    )?;
    let messages = &body["messages"];
    let calls = &messages[0]["tool_calls"];
    assert_ne!(calls[0]["id"], calls[1]["id"]);
    assert!(
        calls[0]["function"]["arguments"]
            .as_str()
            .unwrap()
            .contains("1 more characters omitted")
    );
    assert_eq!(messages[1]["tool_call_id"], calls[1]["id"]);
    assert_eq!(messages[2]["content"], "done");
    assert_eq!(messages[3]["tool_call_id"], calls[0]["id"]);
    assert_eq!(
        messages[4]["content"][1]["image_url"]["url"],
        "data:image/png;base64,AA=="
    );
    Ok(())
}

#[test]
fn replay_search_history_with_namespaces_and_orphans() -> Result<()> {
    let body = request(
        Responses,
        Chat,
        json!({"input":[
            {"type":"additional_tools"},{"type":"tool_search_call","arguments":{"query":"files"}},
            {"type":"tool_search_output","tools":[{"name":"a"},{"type":"namespace","name":"n","tools":[{"name":"b"}]}]},
            {"type":"tool_search_output","tools":[]},
            {"type":"web_search_call","action":{"queries":["one","two"],"sources":[{"url":"https://example.test/"}]}}
        ]}),
    )?;
    let m = &body["messages"];
    assert_eq!(m[0]["tool_calls"][0]["id"], m[1]["tool_call_id"]);
    assert_eq!(m[1]["content"], "Discovered tools: a, n/b");
    assert_eq!(
        m[2]["content"],
        "Tool `tool_search` output:\nNo tools found."
    );
    assert_eq!(
        m[2]["tool_calls"][0]["function"]["arguments"],
        r#"{"query": "one; two"}"#
    );
    assert_eq!(m[3]["content"], "Web search ran.\nhttps://example.test/");
    Ok(())
}

#[test]
fn messages_pivot_orders_tool_results_and_drops_private_history() -> Result<()> {
    let body = json!({"model":"m","system":[{"type":"text","text":"system"}],
        "messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"private"},
            {"type":"tool_use","name":"read","id":"call","input":{"p":"a"}}]},
            {"role":"user","content":[{"type":"document","title":"Policy","source":{"type":"text","data":"abc"}},
                {"type":"tool_result","tool_use_id":"call","content":[{"type":"text","text":"ok"}]},
                {"type":"image","source":{"type":"base64","data":"AA=="}}]}],
        "tools":[{"name":"read","input_schema":{"type":"object"},"strict":true},{"type":"web_search"}],
        "tool_choice":{"type":"any","disable_parallel_tool_use":true},
        "output_config":{"format":{"type":"json_schema","schema":{}}},"stream":true});
    let chat = request(Messages, Chat, body.clone())?;
    assert!(!chat.to_string().contains("private"));
    assert_eq!(chat["messages"][2]["role"], "tool");
    assert_eq!(
        chat["messages"][3]["content"][0]["text"],
        "Document title: Policy\n\nabc"
    );
    assert_eq!(chat["tools"].as_array().unwrap().len(), 1);
    assert_eq!(chat["stream_options"]["include_usage"], true);
    let responses = request(Messages, Responses, body.clone())?;
    assert_eq!(
        responses["input"][2]["content"][1]["image_url"],
        "data:image/png;base64,AA=="
    );
    assert_eq!(responses["tool_choice"], "required");
    assert_eq!(responses["parallel_tool_calls"], false);
    assert_eq!(responses["text"]["format"]["name"], "anthropic_output");
    let mut invalid = body;
    invalid["messages"][1]["content"][0]["source"]["type"] = json!("base64");
    assert!(request(Messages, Chat, invalid).is_err());
    Ok(())
}

#[test]
fn gemini_pairs_explicit_and_fifo_ids_and_replays_signature() -> Result<()> {
    let mut body = json!({"model":"m","contents":[
        {"parts":[{"thought":true,"text":"hidden"},{"text":"hi"},{"inlineData":{"mimeType":"image/png","data":"YQ=="}}]},
        {"role":"model","parts":[{"functionCall":{"name":"f","id":"a"}},
            {"functionCall":{"name":"f","id":"b"},"thoughtSignature":"sig"}]},
        {"parts":[{"functionResponse":{"name":"f","id":"b","response":{"ok":true}}},
                  {"functionResponse":{"name":"f","response":{}}}]}],
        "generationConfig":{"maxOutputTokens":12,"thinkingConfig":{"thinkingLevel":"HIGH"}},
        "tools":[{"functionDeclarations":[{"name":"f"}]}]});
    let chat = request(Gemini, Chat, body.clone())?;
    assert_eq!(chat["reasoning_effort"], "high");
    assert_eq!(chat["max_tokens"], 12);
    assert_eq!(
        chat["messages"][0]["content"][1]["image_url"]["url"],
        "data:image/png;base64,YQ=="
    );
    assert_eq!(chat["messages"][1]["reasoning_opaque"], "sig");
    assert_eq!(chat["messages"][2]["content"], r#"{"ok": true}"#);
    assert_eq!(chat["messages"][2]["tool_call_id"], "b");
    assert_eq!(chat["messages"][3]["tool_call_id"], "a");
    body["contents"][2]["parts"][1]["functionResponse"]["id"] = json!("b");
    assert!(request(Gemini, Chat, body.clone()).is_err());
    body["tools"] = json!([{"googleSearch":{}}]);
    assert_eq!(
        request(Gemini, Chat, body).unwrap_err().to_string(),
        "Unsupported Gemini tool: googleSearch"
    );
    Ok(())
}

fn tool_chunks() -> Vec<Value> {
    vec![
        json!({"id":"chat-id","model":"upstream","created":7,"choices":[{"delta":{"reasoning_text":"plan",
            "reasoning_opaque":"sig","tool_calls":[{"index":2,"id":"ca","function":{"arguments":"{\"x\":"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":2,"id":"ll","function":{"name":"read","arguments":"42}"}}]},
               "finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":4}}}),
    ]
}

#[test]
fn aggregate_reassembles_fragmented_tools_and_uses_late_usage() -> Result<()> {
    let mut aggregate = Aggregate::default();
    for chunk in tool_chunks() {
        aggregate.push(chunk)?;
    }
    let chat = aggregate.finish()?;
    assert_eq!(chat["id"], "chat-id");
    assert_eq!(chat["choices"][0]["message"]["reasoning_content"], "plan");
    let gemini = response(Chat, Gemini, chat.clone(), "alias")?;
    assert_eq!(
        gemini["candidates"][0]["content"]["parts"][0],
        json!({"functionCall":{"id":"call","name":"read","args":{"x":42}},"thoughtSignature":"sig"})
    );
    assert_eq!(gemini["usageMetadata"]["totalTokenCount"], 12);
    let messages = response(Chat, Messages, chat, "alias")?;
    assert_eq!(messages["content"][1]["input"]["x"], 42);
    assert_eq!(messages["stop_reason"], "tool_use");
    assert_eq!(messages["usage"]["input_tokens"], 6);
    Ok(())
}

#[test]
fn streamed_tools_wait_for_metadata_and_preserve_ids_on_snapshots() -> Result<()> {
    let mut chunks = tool_chunks();
    chunks.insert(
        1,
        json!({"choices":[{"delta":{"content":"hi","refusal":"no"}}]}),
    );
    let out = run(Chat, Responses, &chunks)?;
    for (i, event) in out.iter().enumerate() {
        assert_eq!(event["sequence_number"], i);
    }
    let end = &out.last().unwrap()["response"];
    assert_eq!(end["id"], out[0]["response"]["id"]);
    assert_eq!(end["output"][0]["call_id"], "call");
    let added = out
        .iter()
        .find(|v| kind(v) == "response.output_item.added" && v["item"]["type"] == "function_call")
        .unwrap();
    assert_eq!(added["item"]["arguments"], "");
    assert_eq!(end["output"][1]["content"][1]["refusal"], "no");
    assert_eq!(end["usage"]["total_tokens"], 12);
    let deltas: Vec<_> = out
        .iter()
        .filter(|v| kind(v) == "response.function_call_arguments.delta")
        .collect();
    assert_eq!(deltas[0]["item_id"], end["output"][0]["id"]);
    assert_eq!(deltas[0]["delta"], "{\"x\":");
    assert_eq!(deltas[1]["delta"], "42}");
    let chat = run(Responses, Chat, &out)?;
    assert_eq!(
        chat.last().unwrap()["choices"][0]["finish_reason"],
        "tool_calls"
    );
    assert_eq!(
        chat.last().unwrap()["usage"]["prompt_tokens_details"]["cached_tokens"],
        4
    );
    let messages = run(Responses, Messages, &out)?;
    assert_eq!(kind(messages.last().unwrap()), "message_stop");
    Ok(())
}

#[test]
fn messages_and_gemini_stream_thoughts_then_complete_tools() -> Result<()> {
    let messages = run(Chat, Messages, &tool_chunks())?;
    assert_eq!(messages[0]["message"]["usage"]["input_tokens"], 0);
    assert_eq!(messages[2]["delta"]["thinking"], "plan");
    assert_eq!(messages[3]["delta"]["type"], "signature_delta");
    let args: Vec<_> = messages
        .iter()
        .filter_map(|e| e["delta"]["partial_json"].as_str())
        .collect();
    assert_eq!(args, vec!["{\"x\":", "42}"]);
    assert_eq!(
        messages[messages.len() - 2]["usage"]["cache_read_input_tokens"],
        4
    );
    let gemini = run(Chat, Gemini, &tool_chunks())?;
    assert_eq!(gemini.len(), 2);
    assert_eq!(
        gemini[0]["candidates"][0]["content"]["parts"][0]["thought"],
        true
    );
    assert_eq!(
        gemini[1]["candidates"][0]["content"]["parts"][0]["thoughtSignature"],
        "sig"
    );
    assert_eq!(gemini[1]["usageMetadata"]["totalTokenCount"], 12);
    Ok(())
}

#[test]
fn sparse_tool_indices_do_not_allocate_unbounded_stream_state() -> Result<()> {
    let mut aggregate = Aggregate::default();
    let chunk =
        |i| json!({"choices":[{"delta":{"tool_calls":[{"index":i,"function":{"arguments":""}}]}}]});
    for i in 0..stream::MAX_CALLS {
        aggregate.push(chunk(u64::MAX - i as u64))?;
    }
    assert!(aggregate.push(chunk(0)).is_err());
    Ok(())
}

#[test]
fn invalid_completed_tools_and_missing_terminals_fail_but_length_is_incomplete() -> Result<()> {
    let partial = json!({"choices":[{"delta":{"tool_calls":[{"id":"id","function":{"name":"read","arguments":"{\"x\":"}}]}}]});
    for to in [Responses, Messages, Gemini] {
        assert!(run(Chat, to, std::slice::from_ref(&partial)).is_err());
        assert!(
            run(
                Chat,
                to,
                &[
                    partial.clone(),
                    json!({"choices":[{"finish_reason":"tool_calls"}]})
                ]
            )
            .is_err()
        );
    }
    let events = run(
        Chat,
        Responses,
        &[partial, json!({"choices":[{"finish_reason":"length"}]})],
    )?;
    assert_eq!(kind(events.last().unwrap()), "response.incomplete");
    assert!(!events.iter().any(|v| kind(v).ends_with(".done")));
    let incomplete = &events.last().unwrap()["response"];
    assert_eq!(incomplete["output"][0]["status"], "incomplete");
    assert_eq!(
        response(Responses, Chat, incomplete.clone(), "alias")?["choices"][0]["finish_reason"],
        "length"
    );
    assert!(Aggregate::default().finish().is_err());
    assert!(run(Responses, Chat, &[json!({"type":"response.created"})]).is_err());
    let err = run(
        Responses,
        Chat,
        &[json!({"type":"response.failed","response":{"error":{"message":"capacity"}}})],
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "capacity");
    Ok(())
}

#[test]
fn buffered_refusals_and_invalid_json() -> Result<()> {
    let chat = json!({"choices":[{"message":{"refusal":"No"},"finish_reason":"content_filter"}]});
    let response_body = response(Chat, Responses, chat, "alias")?;
    assert_eq!(
        response_body["incomplete_details"]["reason"],
        "content_filter"
    );
    let chat = response(Responses, Chat, response_body, "alias")?;
    assert_eq!(chat["choices"][0]["message"]["refusal"], "No");
    assert!(chat["choices"][0]["message"]["content"].is_null());
    for args in ["1", "[]", "{\"x\":NaN}", "{\"x\":"] {
        let chat = json!({"choices":[{"message":{"tool_calls":[{"id":"id","function":{"name":"f","arguments":args}}]},
            "finish_reason":"tool_calls"}]});
        for to in [Responses, Messages, Gemini] {
            assert!(response(Chat, to, chat.clone(), "m").is_err());
        }
    }
    Ok(())
}
