//! Candidate SDK acceptance. Only fixtures describe wire frames; the SDK
//! handles requests, streaming, tool parsing and feedback for each protocol.
#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use genai::{
        Client, ModelIden, ServiceTarget,
        adapter::AdapterKind,
        chat::{ChatOptions, ChatRequest, ChatStreamEvent, StreamEnd, Tool, ToolResponse},
        resolver::{AuthData, Endpoint},
    };
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        thread,
        time::{Duration, Instant},
    };

    const KEY: &str = "explicit-fixture-key";
    const TEXT: &str = "héllo";

    fn client() -> Client {
        Client::builder()
            .with_reqwest(
                reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(15))
                    .build()
                    .unwrap(),
            )
            .build()
            .unwrap()
    }

    fn target(listener: &TcpListener, kind: AdapterKind) -> ServiceTarget {
        ServiceTarget {
            endpoint: Endpoint::from_owned(format!(
                "http://{}/v1/",
                listener.local_addr().unwrap()
            )),
            auth: AuthData::from_single(KEY),
            model: ModelIden::new(kind, "fixture-model"),
        }
    }

    fn listener() -> TcpListener {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    }

    fn accept(listener: &TcpListener) -> TcpStream {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(false).unwrap();
                    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    socket.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                    return socket;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "fixture request not received");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("fixture accept: {error}"),
            }
        }
    }

    fn request(socket: &mut TcpStream, kind: AdapterKind) -> Value {
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let path = match kind {
            AdapterKind::Anthropic => "/v1/messages",
            AdapterKind::OpenAIResp => "/v1/responses",
            _ => "/v1/chat/completions",
        };
        assert!(line.starts_with(&format!("POST {path} ")), "{line}");
        let mut length = None;
        let mut authorized = false;
        let mut version = false;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
                if kind == AdapterKind::Anthropic {
                    if name.eq_ignore_ascii_case("x-api-key") {
                        authorized = value.trim() == KEY;
                    }
                    if name.eq_ignore_ascii_case("anthropic-version") {
                        version = !value.trim().is_empty();
                    }
                } else if name.eq_ignore_ascii_case("authorization") {
                    authorized = value.trim() == format!("Bearer {KEY}");
                }
            }
        }
        assert!(authorized);
        assert!(kind != AdapterKind::Anthropic || version);
        let length = length.unwrap();
        assert!(length < 128 * 1024);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["model"], "fixture-model");
        assert_eq!(body["stream"], true);
        body
    }

    fn event(kind: &str, data: Value) -> String {
        format!("event: {kind}\ndata: {data}\n\n")
    }

    fn openai(delta: Value, finish: Value) -> String {
        format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl_fixture", "object": "chat.completion.chunk",
                "created": 1, "model": "fixture-model",
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
            })
        )
    }

    // Responses distinguishes the output item ID from the tool correlation ID.
    // Both must survive SDK conversion; a result is paired by call_id.
    fn responses_frames(tool: bool, status: &str) -> String {
        let part = json!({"type": "output_text", "text": TEXT, "annotations": [], "logprobs": []});
        let message = json!({
            "id": "msg_fixture", "type": "message", "role": "assistant",
            "status": "completed", "content": [part.clone()]
        });
        let call = json!({
            "id": "fc_fixture", "type": "function_call", "call_id": "call_fixture",
            "name": "lookup", "arguments": "{\"value\":\"query\"}", "status": "completed"
        });
        let mut output = vec![message.clone()];
        if tool {
            output.push(call.clone());
        }
        let response = |status: &str, output: Value, usage: Value| json!({
            "id": "resp_fixture", "object": "response", "model": "fixture-model",
            "created_at": 1, "status": status, "output": output, "usage": usage,
            "error": null, "incomplete_details": if status == "incomplete" {
                json!({"reason": "max_output_tokens"})
            } else { Value::Null }
        });
        let mut sequence = 0;
        let mut out = String::new();
        let mut emit = |kind: &str, mut value: Value| {
            value["type"] = json!(kind);
            value["sequence_number"] = json!(sequence);
            sequence += 1;
            out += &event(kind, value);
        };
        emit("response.created", json!({"response": response("in_progress", json!([]), Value::Null)}));
        emit("response.output_item.added", json!({
            "output_index": 0, "item": {"id": "msg_fixture", "type": "message",
                "role": "assistant", "status": "in_progress", "content": []}
        }));
        emit("response.content_part.added", json!({
            "item_id": "msg_fixture", "output_index": 0, "content_index": 0,
            "part": {"type": "output_text", "text": "", "annotations": [], "logprobs": []}
        }));
        emit("response.output_text.delta", json!({
            "item_id": "msg_fixture", "output_index": 0, "content_index": 0,
            "delta": TEXT, "logprobs": []
        }));
        emit("response.output_text.done", json!({
            "item_id": "msg_fixture", "output_index": 0, "content_index": 0,
            "text": TEXT, "logprobs": []
        }));
        emit("response.content_part.done", json!({
            "item_id": "msg_fixture", "output_index": 0, "content_index": 0, "part": part
        }));
        emit("response.output_item.done", json!({"output_index": 0, "item": message}));
        if tool {
            emit("response.output_item.added", json!({
                "output_index": 1, "item": {"id": "fc_fixture", "type": "function_call",
                    "call_id": "call_fixture", "name": "lookup", "arguments": "", "status": "in_progress"}
            }));
            for delta in ["{\"value\":", "\"query\"}"] {
                emit("response.function_call_arguments.delta", json!({
                    "item_id": "fc_fixture", "output_index": 1, "delta": delta
                }));
            }
            emit("response.function_call_arguments.done", json!({
                "item_id": "fc_fixture", "output_index": 1, "name": "lookup",
                "arguments": "{\"value\":\"query\"}"
            }));
            emit("response.output_item.done", json!({"output_index": 1, "item": call}));
        }
        emit(
            if status == "completed" { "response.completed" } else { "response.incomplete" },
            json!({"response": response(status, json!(output), json!({
                "input_tokens": 12, "output_tokens": 3, "total_tokens": 15,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens_details": {"reasoning_tokens": 0}
            }))}),
        );
        out
    }

    fn frames(kind: AdapterKind, tool: bool) -> String {
        if kind == AdapterKind::OpenAIResp {
            return responses_frames(tool, "completed");
        }
        if kind == AdapterKind::Anthropic {
            let mut out = event("message_start", json!({
                "type": "message_start",
                "message": {"id": "msg_fixture", "type": "message", "role": "assistant",
                    "model": "fixture-model", "content": [], "stop_reason": null,
                    "stop_sequence": null, "usage": {"input_tokens": 12, "output_tokens": 1}}
            }));
            out += &event("content_block_start", json!({
                "type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}
            }));
            out += &event("content_block_delta", json!({
                "type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": TEXT}
            }));
            out += &event("content_block_stop", json!({"type": "content_block_stop", "index": 0}));
            if tool {
                out += &event("content_block_start", json!({
                    "type": "content_block_start", "index": 1,
                    "content_block": {"type": "tool_use", "id": "call_fixture", "name": "lookup", "input": {}}
                }));
                for partial in ["{\"value\":", "\"query\"}"] {
                    out += &event("content_block_delta", json!({
                        "type": "content_block_delta", "index": 1,
                        "delta": {"type": "input_json_delta", "partial_json": partial}
                    }));
                }
                out += &event("content_block_stop", json!({"type": "content_block_stop", "index": 1}));
            }
            out += &event("message_delta", json!({
                "type": "message_delta",
                "delta": {"stop_reason": if tool {"tool_use"} else {"end_turn"}, "stop_sequence": null},
                "usage": {"output_tokens": 3}
            }));
            out += &event("message_stop", json!({"type": "message_stop"}));
            out
        } else {
            let mut out = openai(json!({"role": "assistant", "content": TEXT}), Value::Null);
            if tool {
                out += &openai(json!({"tool_calls": [{
                    "index": 0, "id": "call_fixture", "type": "function",
                    "function": {"name": "lookup", "arguments": "{\"value\":"}
                }]}), Value::Null);
                out += &openai(json!({"tool_calls": [{
                    "index": 0, "function": {"arguments": "\"query\"}"}
                }]}), Value::Null);
            }
            out += &openai(json!({}), json!(if tool {"tool_calls"} else {"stop"}));
            out += &format!("data: {}\n\n", json!({
                "id": "chatcmpl_fixture", "object": "chat.completion.chunk",
                "created": 1, "model": "fixture-model", "choices": [],
                "usage": {"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15}
            }));
            out += "data: [DONE]\n\n";
            out
        }
    }

    fn reply(socket: &mut TcpStream, body: &str) {
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }

    // This is application acceptance policy, not a provider parser. A
    // synthetic End event or EOF alone cannot authorize a tool or commit.
    fn accepted(kind: AdapterKind, end: &StreamEnd) -> bool {
        let calls = end.captured_tool_calls().map_or(0, |calls| calls.len());
        match end.captured_stop_reason.as_ref().map(|reason| reason.raw()) {
            Some("stop" | "end_turn" | "stop_sequence") => calls == 0,
            Some("tool_calls" | "tool_use") => calls == 1,
            Some("completed") if kind == AdapterKind::OpenAIResp => calls <= 1,
            _ => false,
        }
    }

    async fn collect(
        client: &Client,
        target: ServiceTarget,
        request: ChatRequest,
        kind: AdapterKind,
    ) -> StreamEnd {
        let options = ChatOptions::default()
            .with_max_tokens(64)
            .with_capture_content(true)
            .with_capture_tool_calls(true)
            .with_capture_usage(true);
        let mut stream = client
            .exec_chat_stream(target, request, Some(&options))
            .await
            .unwrap()
            .stream;
        let mut text = String::new();
        let mut terminal = None;
        while let Some(item) = stream.next().await {
            match item.unwrap() {
                ChatStreamEvent::Chunk(chunk) => {
                    assert!(terminal.is_none());
                    text.push_str(&chunk.content);
                }
                ChatStreamEvent::End(end) => {
                    assert!(terminal.replace(end).is_none());
                }
                _ => {}
            }
        }
        assert_eq!(text, TEXT);
        let end = terminal.expect("SDK must expose a terminal event");
        assert!(accepted(kind, &end), "unacceptable terminal stop: {:?}", end.captured_stop_reason);
        assert!(end.captured_usage.is_some());
        end
    }

    #[tokio::test]
    async fn sdk_handles_three_protocols_with_typed_native_arguments_and_feedback() {
        for kind in [AdapterKind::OpenAI, AdapterKind::Anthropic, AdapterKind::OpenAIResp] {
            let listener = listener();
            let target = target(&listener, kind);
            let fixture = thread::spawn(move || {
                let mut socket = accept(&listener);
                let body = request(&mut socket, kind);
                assert!(body["tools"].is_array());
                reply(&mut socket, &frames(kind, true));
                drop(socket);

                let mut socket = accept(&listener);
                let body = request(&mut socket, kind);
                let messages = if kind == AdapterKind::OpenAIResp {
                    &body["input"]
                } else {
                    &body["messages"]
                };
                if kind == AdapterKind::OpenAIResp {
                    let items = messages.as_array().expect("Responses input items");
                    assert!(items.iter().any(|item| item["type"] == "function_call"
                        && item["call_id"] == "call_fixture"));
                    assert!(items.iter().any(|item| item["type"] == "function_call_output"
                        && item["call_id"] == "call_fixture"
                        && item["output"] == "native result"));
                } else if kind == AdapterKind::Anthropic {
                    assert!(messages.to_string().contains("tool_use"));
                    assert!(messages.to_string().contains("tool_result"));
                } else {
                    assert!(messages.to_string().contains("tool_call_id"));
                }
                assert!(messages.to_string().contains("call_fixture"));
                assert!(messages.to_string().contains("native result"));
                reply(&mut socket, &frames(kind, false));
            });
            let client = client();
            let request = ChatRequest::from_user("lookup")
                .with_tools([Tool::new("lookup").with_schema(json!({
                    "type": "object",
                    "properties": {"value": {"type": "string"}},
                    "required": ["value"],
                    "additionalProperties": false
                }))]);
            let end = collect(&client, target.clone(), request.clone(), kind).await;
            let calls = end.captured_tool_calls().unwrap();
            assert_eq!(calls.len(), 1);
            let call = calls[0];
            assert_eq!(call.call_id, "call_fixture");
            assert_eq!(call.fn_name, "lookup");
            let codec = phenix_provider_json::text();
            let native = codec.decode(call.fn_arguments["value"].clone()).unwrap();
            assert_eq!(native.as_text(), Some("query"));
            assert_eq!(codec.encode(&native).unwrap(), json!("query"));
            let feedback = ToolResponse::from_tool_call(call, "native result");
            let request = request.append_tool_use_from_stream_end(&end, feedback);
            let end = collect(&client, target, request, kind).await;
            assert!(end.captured_tool_calls().is_none_or(|calls| calls.is_empty()));
            fixture.join().unwrap();
        }
    }

    #[tokio::test]
    async fn dropping_stalled_stream_disconnects_before_normal_deadline() {
        let listener = listener();
        let target = target(&listener, AdapterKind::OpenAI);
        let fixture = thread::spawn(move || {
            let mut socket = accept(&listener);
            request(&mut socket, AdapterKind::OpenAI);
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n{}",
                openai(json!({"role": "assistant", "content": TEXT}), Value::Null)
            ).unwrap();
            let mut byte = [0_u8; 1];
            assert_eq!(socket.read(&mut byte).unwrap(), 0, "stream did not disconnect");
        });
        let client = client();
        let mut stream = client.exec_chat_stream(
            target,
            ChatRequest::from_user("stall"),
            None,
        ).await.unwrap().stream;
        loop {
            if matches!(stream.next().await.unwrap().unwrap(), ChatStreamEvent::Chunk(_)) {
                break;
            }
        }
        assert!(tokio::time::timeout(Duration::from_millis(100), stream.next()).await.is_err());
        drop(stream);
        drop(client);
        // Await without blocking the runtime driving the HTTP connection.
        tokio::task::spawn_blocking(move || fixture.join().unwrap()).await.unwrap();
    }

    #[tokio::test]
    async fn no_redirect_or_implicit_fallback() {
        let listener = listener();
        let target = target(&listener, AdapterKind::OpenAI);
        let fixture = thread::spawn(move || {
            let mut socket = accept(&listener);
            request(&mut socket, AdapterKind::OpenAI);
            write!(
                socket,
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{}/v1/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                listener.local_addr().unwrap()
            ).unwrap();
            drop(socket);
            thread::sleep(Duration::from_millis(300));
            assert!(matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
        });
        let client = client();
        let result = client.exec_chat_stream(target, ChatRequest::from_user("no redirect"), None).await;
        if let Ok(mut response) = result {
            while let Some(item) = response.stream.next().await {
                match item {
                    Err(_) => break,
                    Ok(ChatStreamEvent::End(end)) => {
                        assert!(!accepted(AdapterKind::OpenAI, &end), "redirect accepted as completed turn");
                    }
                    Ok(ChatStreamEvent::Chunk(_)) => panic!("redirect produced model text"),
                    _ => {}
                }
            }
        }
        tokio::task::spawn_blocking(move || fixture.join().unwrap()).await.unwrap();
    }

    #[tokio::test]
    async fn incomplete_or_limited_streams_cannot_authorize_completion() {
        for (kind, body) in [
            (AdapterKind::OpenAI, openai(json!({"content": TEXT}), Value::Null)),
            (
                AdapterKind::OpenAI,
                format!("{}data: [DONE]\n\n", openai(json!({"content": TEXT}), json!("length"))),
            ),
            (
                AdapterKind::Anthropic,
                event("message_start", json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_fixture", "type": "message", "role": "assistant",
                        "model": "fixture-model", "content": [], "stop_reason": null,
                        "stop_sequence": null, "usage": {"input_tokens": 12, "output_tokens": 1}
                    }
                })),
            ),
            (AdapterKind::OpenAI, String::new()),
            (AdapterKind::OpenAIResp, responses_frames(false, "incomplete")),
        ] {
            let listener = listener();
            let target = target(&listener, kind);
            let fixture = thread::spawn(move || {
                let mut socket = accept(&listener);
                request(&mut socket, kind);
                reply(&mut socket, &body);
            });
            let client = client();
            let options = ChatOptions::default()
                .with_capture_content(true)
                .with_capture_tool_calls(true)
                .with_capture_usage(true);
            if let Ok(mut response) = client
                .exec_chat_stream(target, ChatRequest::from_user("incomplete"), Some(&options))
                .await
            {
                while let Some(item) = response.stream.next().await {
                    match item {
                        Err(_) => break,
                        Ok(ChatStreamEvent::End(end)) => {
                            assert!(!accepted(kind, &end), "incomplete or limited stream accepted");
                        }
                        _ => {}
                    }
                }
            }
            fixture.join().unwrap();
        }
    }
}
