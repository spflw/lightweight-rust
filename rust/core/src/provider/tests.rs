use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

#[test]
fn named_models_ignore_upstream_labels_and_reject_unsafe_ids() {
    let response = json!({"data":[
        {"id":"safe", "name":"Bright\u{202e}\n Model"},
        {"id":"safe", "name":"Duplicate"},
        {"id":"contains-fixture-secret", "name":"Unsafe identifier"},
        {"id":"model-two", "display_name":"reflected fixture-secret"},
        {"id":"model-three", "display_name":"fixture-\u{200b}secret"},
        {"id":"bad\u{202e}-id", "name":"Unsafe directional marks"},
        {"id":"model-four", "display_name":"Anthropic-style label", "context_window":16384}
    ]});
    let models = model_list(&response, Some("fixture-secret")).unwrap();
    let ids: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["safe", "model-two", "model-three", "model-four"]);
    assert_eq!(models[3].context_window, Some(16384));
}

#[test]
fn named_models_reject_the_wrong_document_shape_and_cap_count() {
    assert!(model_list(&json!({"ok":true}), None).is_err());
    let rows: Vec<_> = (0..=MAX_DISCOVERED_MODELS)
        .map(|n| json!({"id":format!("model-{n}")}))
        .collect();
    assert!(model_list(&json!({"data":rows}), None).is_err());
}

fn packet(stream: &mut Stream, value: Value) -> Result<()> {
    stream.push("", &serde_json::to_vec(&value)?, None, &mut |_, _| {})?;
    Ok(())
}

#[test]
fn rejects_partial_or_invalid_json_replies_before_digest() {
    for (protocol, value) in [
        (
            CHAT,
            json!({"choices":[{"message":{"content":"partial"},"finish_reason":null}]}),
        ),
        (CHAT, json!({"choices":[]})),
        (
            RESPONSES,
            json!({"status":"in_progress","output":[{"type":"function_call"}]}),
        ),
        (RESPONSES, json!(["not", "a", "response"])),
        (
            ANTHROPIC,
            json!({"content":[{"type":"text","text":"partial"}]}),
        ),
    ] {
        assert!(
            validate_reply(protocol, &value)
                .unwrap_err()
                .is::<TransportError>()
        );
    }
    let empty = digest(RESPONSES, &json!({"status":"completed","output":[]})).unwrap();
    assert!(empty.text.is_empty() && empty.calls.is_empty() && !empty.incomplete && !empty.refused);
}

#[test]
fn refusal_keeps_usage_only_and_never_dispatches_calls() {
    for (protocol, mut value) in [
        (
            CHAT,
            json!({"choices":[{"finish_reason":"stop","message":{"content":"partial","refusal":"stop","tool_calls":[{"id":"a"}]}}]}),
        ),
        (
            CHAT,
            json!({"choices":[{"finish_reason":"content_filter","message":{"content":"partial"}}]}),
        ),
        (
            RESPONSES,
            json!({"status":"completed","output":[{"type":"function_call","call_id":"a"},{"type":"message","content":[{"type":"refusal"}]}]}),
        ),
        (
            RESPONSES,
            json!({"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[]}),
        ),
        (
            ANTHROPIC,
            json!({"content":[{"type":"tool_use","id":"a"}],"stop_reason":"refusal"}),
        ),
    ] {
        value["usage"] = json!({"input_tokens":42});
        let reply = digest(protocol, &value).unwrap();
        assert!(reply.refused && !reply.incomplete);
        assert!(reply.calls.is_empty() && reply.items.is_empty() && reply.text.is_empty());
        assert_eq!(reply.usage["input_tokens"], 42);
    }
    let mut stream = Stream::new(CHAT, false);
    packet(
        &mut stream,
        json!({"choices":[{"delta":{"refusal":"declined"},"finish_reason":"stop"}]}),
    )
    .unwrap();
    assert!(digest(CHAT, &stream.finish().unwrap()).unwrap().refused);
}

#[test]
fn incomplete_tool_calls_get_results_but_do_not_run() {
    for (protocol, value) in [
        (
            CHAT,
            json!({"choices":[{"finish_reason":"length","message":{"tool_calls":[{"id":"a","function":{"name":"read","arguments":"{}"}}]}}]}),
        ),
        (
            ANTHROPIC,
            json!({"stop_reason":"max_tokens","content":[{"type":"tool_use","id":"a","name":"read","input":{}}]}),
        ),
        (
            RESPONSES,
            json!({"status":"incomplete","output":[{"type":"function_call","call_id":"a","name":"read","arguments":"{}"}]}),
        ),
    ] {
        let reply = digest(protocol, &value).unwrap();
        assert!(!reply.refused && reply.incomplete && reply.calls.is_empty());
        assert_eq!(results(protocol, reply.items.last().unwrap()), vec!["a"]);
        assert!(reply.items.last().unwrap().to_string().contains("not run"));
    }
}

#[test]
fn stream_items_are_ordered_and_not_duplicated() {
    let a = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]});
    let b = json!({"type":"function_call","call_id":"b","name":"read","arguments":"{}"});
    for final_output in [json!([]), json!([a, b])] {
        let mut stream = Stream::new(RESPONSES, false);
        for (index, item) in [(1, &b), (0, &a), (1, &b)] {
            packet(
                &mut stream,
                json!({"type":"response.output_item.done","item":item,"output_index":index}),
            )
            .unwrap();
        }
        packet(&mut stream,json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":7},"output":final_output}})).unwrap();
        let reply = digest(RESPONSES, &stream.finish().unwrap()).unwrap();
        assert_eq!(reply.items, json!([a, b]).as_array().unwrap().clone());
        assert_eq!(reply.calls.len(), 1);
        assert_eq!(reply.text, "done");
        assert_eq!(reply.usage["input_tokens"], 7);
    }
}

#[test]
fn streamed_errors_classify_usage_limits_retryable_failures_and_rollbacks() {
    let failure = |error: Value| {
        packet(
            &mut Stream::new(RESPONSES, false),
            json!({"type":"response.failed","response":{"status":"failed","error":error}}),
        )
        .unwrap_err()
    };
    let transient =
        failure(json!({"code":"subscription_sharing_usage_unavailable","retry_after_ms":650000}));
    assert_eq!(
        transient.downcast_ref::<StreamFailure>().unwrap().retry,
        Some(Duration::from_secs(650))
    );
    assert!(failure(json!({"code":"subscription_sharing_usage_limit_exceeded"})).is::<PlanLimit>());
    assert!(!failure(json!({"code":"insufficient_quota"})).is::<StreamFailure>());
    assert!(
        failure(json!({"code":"context_length_exceeded"}))
            .downcast_ref::<HttpError>()
            .unwrap()
            .context_overflow
    );
    let rejected = failure(
        json!({"code":"validation_error","message":"No tool call found for function call output with call_id orphan."}),
    );
    assert!(rejected.downcast_ref::<HttpError>().unwrap().rejects_edit);
    assert!(!rejected.to_string().contains("orphan"));
}

#[test]
fn schema_rejections_are_distinct_from_unrelated_settings() {
    for (message, reject) in [
        (
            "messages[1].content: unknown variant unsupported_attachment",
            true,
        ),
        ("input.1: invalid type", true),
        ("tools[0]: missing field name", false),
        ("reasoning_effort: invalid value", false),
        ("messages[1].content: exceeds the service size limit", false),
        ("invalid image data", false),
    ] {
        assert_eq!(
            HttpError::from_body(422, &json!({"message":message}), None).rejects_edit,
            reject
        );
    }
    assert!(
        HttpError::from_body(
            400,
            &json!({"message":"Unknown parameter: stream_options"}),
            None
        )
        .rejects_stream_options
    );
}

#[test]
fn server_advice_is_not_clipped_to_a_minute() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
    for value in ["600", "Thu, 01 Jan 1970 00:26:40 GMT"] {
        assert_eq!(retry_after(value, now), Some(Duration::from_secs(600)));
    }
    assert_eq!(retry_after("0.5", now), Some(Duration::from_millis(500)));
    assert_eq!(
        retry_after("Thu, 01 Jan 1970 00:15:00 GMT", now),
        Some(Duration::ZERO)
    );
    for raw in ["nan", "inf", "invalid"] {
        assert_eq!(retry_after(raw, now), None);
    }
}

#[test]
fn chat_details_survive_streaming_and_wire_conversion() {
    let mut s = Stream::new(CHAT, false);
    for (fragment, name, args) in [("A", "ba", "{"), ("B", "sh", "}")] {
        packet(&mut s,json!({"choices":[{"delta":{"reasoning_details":[{"index":0,"type":"reasoning.text","text":fragment}],
            "tool_calls":[{"index":0,"id":"tool-123456789","function":{"name":name,"arguments":args},"extra_content":{"google":{"thought_signature":"sig"}}}]}}]})).unwrap();
    }
    packet(&mut s, json!({"choices":[{"finish_reason":"tool_calls"}]})).unwrap();
    packet(&mut s, json!({"choices":[],"usage":{"cost":0.0042}})).unwrap();
    let reply = digest(CHAT, &s.finish().unwrap()).unwrap();
    assert_eq!(reply.usage["cost"], 0.0042);
    assert_eq!(reply.calls[0].name, "bash");
    assert_eq!(reply.calls[0].args, Some(json!({})));
    let mut cfg = json!({"provider":CHAT,"api_base":"https://openrouter.ai/api/v1","model":"mistralai/devstral-2512","reasoning_effort":"high"});
    let items = [
        reply.items[0].clone(),
        tool_result(CHAT, "tool-123456789", "ok"),
        note(CHAT, "usage"),
    ];
    let req = request(&cfg, "plain", &items, &[], "s", false);
    let msg = &req["messages"][1];
    assert_eq!(msg["reasoning_details"][0]["text"], "AB");
    assert_eq!(
        msg["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
        "sig"
    );
    assert_eq!(
        msg["tool_calls"][0]["id"],
        req["messages"][2]["tool_call_id"]
    );
    assert_eq!(msg["tool_calls"][0]["id"].as_str().unwrap().len(), 9);
    assert_eq!(req["messages"][3]["role"], "assistant");
    assert_eq!(req["reasoning"]["effort"], "high");
    cfg["send_reasoning"] = json!("off");
    assert!(
        request(&cfg, "", &items, &[], "s", false)["messages"][1]["reasoning_details"].is_null()
    );
    assert_eq!(items[0]["tool_calls"][0]["id"], "tool-123456789");
}

#[test]
fn anthropic_effort_respects_selected_level_and_older_models() {
    let mut cfg = json!({"provider":ANTHROPIC,"model":"gw-claude-opus-5-5","reasoning_effort":"max",
        "parallel_tool_calls":false,"reasoning_summary":"auto"});
    let mut items = vec![
        json!({"role":"assistant","content":[{"type":"thinking","thinking":"cut"}]}),
        json!({"role":"system","content":"status"}),
        user(ANTHROPIC, "task", &[]),
    ];
    let req = request(&cfg, "", &items, &[json!({"name":"read"})], "s", false);
    assert_eq!(
        req["thinking"],
        json!({"type":"adaptive","display":"summarized"})
    );
    assert_eq!(req["output_config"]["effort"], "max");
    assert_eq!(req["tool_choice"]["disable_parallel_tool_use"], true);
    assert_eq!(req["messages"][0]["role"], "user");
    assert_eq!(req["messages"].as_array().unwrap().len(), 2);
    assert_eq!(items.remove(0)["content"][0]["type"], "thinking");
    cfg["reasoning_effort"] = json!("none");
    assert_eq!(
        request(&cfg, "", &[], &[], "s", false)["thinking"]["type"],
        "disabled"
    );
    cfg["model"] = json!("claude-haiku-4-5");
    let old = request(&cfg, "", &[], &[], "s", false);
    assert!(old["thinking"].is_null() && old["output_config"].is_null());
    assert_eq!(old["max_tokens"], 64000);
}

#[test]
fn hosted_and_direct_models_use_their_own_effort_field() {
    for (host, model, expected) in [
        (
            "openrouter.ai",
            "deepseek/deepseek-v4-pro",
            "/reasoning/effort",
        ),
        ("api.mistral.ai", "deepseek-v4-pro", "/reasoning_effort"),
        ("api.deepseek.com", "deepseek-v4-pro", "/reasoning_effort"),
        ("api.z.ai", "glm-5.3", "/reasoning_effort"),
        ("api.minimax.io", "minimax-m4", "/reasoning_effort"),
        ("api.moonshot.ai", "kimi-k3.1-pro", "/reasoning_effort"),
        ("api.groq.com", "gpt-oss-120b", "/reasoning_effort"),
        ("dashscope.aliyuncs.com", "qwen3.8-max", "/reasoning_effort"),
        ("gateway.invalid", "gpt-6-astra", "/reasoning_effort"),
    ] {
        let cfg = json!({"provider":CHAT,"api_base":format!("https://{host}/v1"),"model":model,"reasoning_effort":"max"});
        let req = request(&cfg, "", &[], &[], "s", false);
        assert_eq!(req.pointer(expected).unwrap(), "max", "{model}");
        if host == "api.mistral.ai" {
            assert!(req["thinking"].is_null());
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn gateway_reads_requested_sse_without_content_type_or_trailing_blank_line() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&socket);
        let mut len = 0;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = size.trim().parse::<usize>().unwrap();
            }
        }
        let mut payload = vec![0; len];
        reader.read_exact(&mut payload).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&payload).unwrap()["stream"],
            true
        );
        let item = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"from done"}]});
        let done = json!({"output_index":0,"item":item});
        let end = json!({"response":{"output":[],"status":"completed"}});
        let body = format!(
            "event: response.output_item.done\r\ndata: {done}\r\n\r\nevent: response.completed\ndata: {end}"
        );
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let cfg = json!({"provider":RESPONSES,"api_base":url,"model":"fixture","stream_idle_timeout_ms":5000});
    let gateway = Gateway::new(
        &cfg,
        crate::config::Credential {
            token: None,
            chatgpt: false,
        },
    )
    .unwrap();
    let body = request(&cfg, "", &[user(RESPONSES, "test", &[])], &[], "s", false);
    let response = gateway
        .call(&body, "s", &CancellationToken::new(), &mut |_, _| {})
        .await
        .unwrap();
    server.join().unwrap();
    assert_eq!(digest(RESPONSES, &response).unwrap().text, "from done");
}
