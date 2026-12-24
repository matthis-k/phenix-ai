//! Bounded HTTP/SSE adaptation; graph scheduling and tool dispatch stay outside.
use crate::{
    Limits, fail, problem,
    tools::{Exchange, WireCall},
};
use phenix_agent::model::{
    ModelOutput, ModelStream,
    status::{ProviderStatus, Usage},
};
use phenix_graph::{Failure, process::Cancellation};
use phenix_provider_sse::{Error as TransportError, Request, post};
use serde_json::Value;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use zeroize::Zeroizing;

type Item = Result<ModelOutput, Failure>;

pub(super) fn start(
    endpoint: String,
    headers: Vec<Zeroizing<String>>,
    body: Vec<u8>,
    limits: Limits,
    exchange: Arc<Exchange>,
    activation: Option<Cancellation>,
    protocol: super::Wire,
) -> Result<ModelStream, Failure> {
    let (sender, receiver) = sync_channel(8);
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = cancelled.clone();
    let worker_activation = activation.clone();
    let worker = thread::Builder::new()
        .name("openai-sse".into())
        .spawn(move || {
            if sender.send(Ok(ModelOutput::Info)).is_err() {
                return;
            }
            let result = run(
                &endpoint,
                &headers,
                &body,
                (limits, protocol),
                sender.clone(),
                worker_cancelled,
                worker_activation,
            );
            match result {
                Ok(completed) => {
                    let terminal = match completed.call {
                        Some(call) => exchange
                            .accept_with_reasoning(call, completed.text, completed.reasoning)
                            .map(ModelOutput::Tool),
                        None => Ok(ModelOutput::Complete),
                    };
                    if sender
                        .send(Ok(ModelOutput::Status(completed.status)))
                        .is_ok()
                    {
                        let _ = sender.send(terminal);
                    }
                }
                Err(error) => {
                    let _ = sender.send(Err(error));
                }
            }
        })
        .map_err(|_| fail("OpenAI stream worker could not start"))?;
    Ok(Box::new(Stream {
        receiver: Some(receiver),
        cancelled,
        activation,
        worker: Some(worker),
        terminal: false,
    }))
}

struct Stream {
    receiver: Option<Receiver<Item>>,
    cancelled: Arc<AtomicBool>,
    activation: Option<Cancellation>,
    worker: Option<JoinHandle<()>>,
    terminal: bool,
}

impl Iterator for Stream {
    type Item = Item;

    fn next(&mut self) -> Option<Item> {
        if self.terminal {
            return None;
        }
        let item = loop {
            if self
                .activation
                .as_ref()
                .is_some_and(Cancellation::is_cancelled)
            {
                self.cancelled.store(true, Ordering::Release);
                break Err(fail("model activation cancelled"));
            }
            match self
                .receiver
                .as_ref()
                .expect("live receiver")
                .recv_timeout(Duration::from_millis(20))
            {
                Ok(item) => break item,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    break Err(fail("OpenAI stream worker ended without completion"));
                }
            }
        };
        self.terminal = matches!(
            &item,
            Ok(ModelOutput::Complete | ModelOutput::Tool(_)) | Err(_)
        );
        Some(item)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        // Disconnect before joining: a worker blocked on backpressure must wake.
        self.receiver.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Decoder {
    parser: sse_parse::SseParser,
    utf8_tail: Vec<u8>,
    stopped: bool,
    call: Option<WireCall>,
    text: String,
    done: bool,
    usage: Option<Usage>,
    responses: bool,
    reasoning: Vec<Value>,
    items: Vec<Value>,
}

impl Decoder {
    fn new(limit: usize) -> Self {
        Self {
            parser: sse_parse::SseParser::new().max_buffer(limit),
            utf8_tail: Vec::new(),
            stopped: false,
            call: None,
            text: String::new(),
            done: false,
            usage: None,
            responses: false,
            reasoning: vec![],
            items: vec![],
        }
    }

    fn feed(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(String) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let mut candidate = std::mem::take(&mut self.utf8_tail);
        candidate.extend_from_slice(bytes);
        if let Err(error) = std::str::from_utf8(&candidate) {
            if error.error_len().is_some() {
                return Err(fail("invalid OpenAI stream UTF-8"));
            }
            self.utf8_tail
                .extend_from_slice(&candidate[error.valid_up_to()..]);
        }
        self.parser.feed(bytes);
        if self.parser.overflows() != 0 {
            return Err(fail("OpenAI SSE frame exceeds byte limit"));
        }
        while let Some(event) = self.parser.next_event() {
            if let Some(text) = self.frame(&event.data)? {
                self.text.push_str(&text);
                emit(text)?;
            }
        }
        Ok(())
    }

    fn frame(&mut self, data: &str) -> Result<Option<String>, Failure> {
        if self.responses {
            // The completed response is authoritative. Nothing can follow it.
            return if self.done || data == "[DONE]" {
                Ok(None)
            } else {
                self.response_frame(data)
            };
        }
        if self.done {
            return Err(fail("OpenAI data after terminal marker"));
        }
        if data == "[DONE]" {
            if !self.stopped {
                return Err(fail("OpenAI stream ended without stop"));
            }
            self.done = true;
            return Ok(None);
        }
        let value: Value =
            serde_json::from_str(data).map_err(|_| fail("invalid OpenAI SSE JSON"))?;
        if value.get("error").is_some() {
            return Err(fail("OpenAI stream reported an error"));
        }
        let choices = value["choices"]
            .as_array()
            .ok_or_else(|| fail("missing OpenAI choices"))?;
        if choices.is_empty() {
            let usage = &value["usage"];
            if !self.stopped || self.usage.is_some() || !usage.is_object() {
                return Err(fail("unexpected OpenAI usage frame"));
            }
            self.usage = Some(Usage {
                input_tokens: usage["prompt_tokens"].as_u64(),
                output_tokens: usage["completion_tokens"].as_u64(),
                cached_input_tokens: usage["prompt_tokens_details"]["cached_tokens"].as_u64(),
                reasoning_tokens: usage["completion_tokens_details"]["reasoning_tokens"].as_u64(),
            });
            return Ok(None);
        }
        if self.stopped || choices.len() != 1 || choices[0]["index"].as_u64() != Some(0) {
            return Err(fail("invalid OpenAI choice ordering"));
        }
        let choice = &choices[0];
        let delta = &choice["delta"];
        if !delta.is_object()
            || delta
                .get("role")
                .is_some_and(|role| role.as_str() != Some("assistant"))
            || ["function_call", "refusal", "audio"]
                .iter()
                .any(|key| !delta[*key].is_null())
        {
            return Err(fail("unsupported OpenAI stream delta"));
        }
        let text = match &delta["content"] {
            Value::Null => None,
            Value::String(text) if text.is_empty() => None,
            Value::String(text) => Some(text.clone()),
            _ => return Err(fail("invalid OpenAI text delta")),
        };
        if let Some(calls) = delta.get("tool_calls").filter(|value| !value.is_null()) {
            let calls = calls
                .as_array()
                .filter(|calls| calls.len() == 1)
                .ok_or_else(|| fail("expected one sequential OpenAI tool call"))?;
            let call = &calls[0];
            if call["index"].as_u64() != Some(0)
                || call
                    .get("type")
                    .is_some_and(|value| value.as_str() != Some("function"))
                || !call["function"].is_object()
            {
                return Err(fail("invalid OpenAI tool call fragment"));
            }
            let pending = self.call.get_or_insert_with(WireCall::default);
            append_fragment(&mut pending.id, &call["id"])?;
            append_fragment(&mut pending.name, &call["function"]["name"])?;
            append_fragment(&mut pending.arguments, &call["function"]["arguments"])?;
        }
        match &choice["finish_reason"] {
            Value::Null => {}
            Value::String(reason) if reason == "stop" && self.call.is_none() => {
                self.stopped = true;
            }
            Value::String(reason) if reason == "tool_calls" && self.call.is_some() => {
                self.stopped = true;
            }
            _ => return Err(fail("unsupported or incomplete OpenAI response")),
        }
        Ok(text)
    }

    fn response_frame(&mut self, data: &str) -> Result<Option<String>, Failure> {
        use super::responses::{Event, event};
        match event(data, &self.text, &self.items)? {
            Event::Ignore => Ok(None),
            Event::Delta(text) => Ok(Some(text)),
            Event::Item(item) => {
                self.items.push(item);
                Ok(None)
            }
            Event::Complete {
                call,
                reasoning,
                usage,
            } => {
                self.call = call;
                self.reasoning = reasoning;
                self.usage = usage;
                self.done = true;
                Ok(None)
            }
        }
    }

    fn finish(&mut self) -> Result<Completed, Failure> {
        self.parser.finish();
        if !self.utf8_tail.is_empty() || !self.done || self.parser.next_event().is_some() {
            return Err(match self.responses {
                true => problem::unreadable("no completed response").into(),
                false => fail("incomplete OpenAI event stream"),
            });
        }
        Ok(Completed {
            status: ProviderStatus {
                usage: self.usage.take(),
                ..Default::default()
            },
            call: self.call.take(),
            reasoning: std::mem::take(&mut self.reasoning),
            text: std::mem::take(&mut self.text),
        })
    }
}

struct Completed {
    reasoning: Vec<Value>,
    status: ProviderStatus,
    call: Option<WireCall>,
    text: String,
}

fn append_fragment(target: &mut String, fragment: &Value) -> Result<(), Failure> {
    match fragment {
        Value::Null => Ok(()),
        Value::String(text) => {
            target.push_str(text);
            Ok(())
        }
        _ => Err(fail("invalid OpenAI tool call fragment")),
    }
}

fn run(
    endpoint: &str,
    authorization: &[Zeroizing<String>],
    body: &[u8],
    (limits, protocol): (Limits, super::Wire),
    sender: SyncSender<Item>,
    cancelled: Arc<AtomicBool>,
    activation: Option<Cancellation>,
) -> Result<Completed, Failure> {
    let mut decoder = Decoder::new(1024 * 1024);
    decoder.responses = matches!(protocol, super::Wire::Responses);
    let headers: Vec<_> = authorization.iter().map(|value| value.as_str()).collect();
    let mut refusal = Vec::new();
    let sent = post(
        Request {
            endpoint,
            body,
            headers: &headers,
            timeout: limits.timeout,
            response_bytes: limits.response_bytes,
        },
        &mut refusal,
        || {
            cancelled.load(Ordering::Acquire)
                || activation.as_ref().is_some_and(Cancellation::is_cancelled)
        },
        |bytes| {
            decoder.feed(bytes, |text| {
                sender
                    .send(Ok(ModelOutput::Delta(text)))
                    .map_err(|_| fail("OpenAI stream consumer disconnected"))
            })
        },
    );
    sent.map_err(|error| match error {
        TransportError::Consumer(failure) => failure,
        TransportError::Status(status) => {
            match problem::refused(status, &refusal, decoder.responses) {
                Some(problem) => problem.into(),
                None => Failure::external(format!("OpenAI {error}"), error),
            }
        }
        TransportError::Transfer if decoder.responses => problem::BROKEN.into(),
        TransportError::ContentType(received) => {
            problem::unreadable(received.as_deref().unwrap_or("no content type")).into()
        }
        other => Failure::external(format!("OpenAI {other}"), other),
    })?;
    decoder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hé\"},\"finish_reason\":null}]}\n\n";
    const LAST: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":3}}\n\ndata: [DONE]\n\n";

    #[test]
    fn arbitrary_chunks_preserve_utf8_and_report_usage() {
        let mut decoder = Decoder::new(4096);
        let mut text = String::new();
        for byte in format!("{FIRST}{LAST}").as_bytes() {
            decoder
                .feed(&[*byte], |delta| {
                    text.push_str(&delta);
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(text, "hé");
        let usage = decoder.finish().unwrap().status.usage.unwrap();
        assert_eq!(usage.input_tokens, Some(12));
        assert_eq!(usage.output_tokens, Some(3));
        assert_eq!(usage.cached_input_tokens, None);
    }

    #[test]
    fn sequential_decoder_accepts_split_arguments_and_rejects_parallel_calls() {
        let first = serde_json::json!({"index":0,"id":"call","type":"function","function":{"name":"tool_2"}});
        let frame = |calls: Value| {
            serde_json::json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":calls}}]}).to_string()
        };
        let mut decoder = Decoder::new(4096);
        decoder.frame(&frame(serde_json::json!([first]))).unwrap();
        for part in [r#"{"value":"sample"#, r#".txt"}"#] {
            decoder
                .frame(&frame(
                    serde_json::json!([{"index":0,"function":{"arguments":part}}]),
                ))
                .unwrap();
        }
        decoder.frame(r#"{"choices":[{"index":0,"finish_reason":"tool_calls","delta":{"role":"assistant"}}]}"#).unwrap();
        decoder.frame("[DONE]").unwrap();
        let call = decoder.finish().unwrap().call.unwrap();
        assert_eq!(call.name, "tool_2");
        assert_eq!(call.arguments, r#"{"value":"sample.txt"}"#);

        let second = serde_json::json!({"index":1,"id":"next","type":"function","function":{"name":"tool_1"}});
        assert!(
            Decoder::new(4096)
                .frame(&frame(serde_json::json!([first, second])))
                .is_err()
        );
        let mut decoder = Decoder::new(4096);
        decoder.frame(&frame(serde_json::json!([first]))).unwrap();
        assert!(decoder.frame(&frame(serde_json::json!([second]))).is_err());
    }

    #[test]
    fn rejects_truncation_overflow_and_unexpected_terminal() {
        let mut decoder = Decoder::new(4096);
        decoder.feed(FIRST.as_bytes(), |_| Ok(())).unwrap();
        assert!(decoder.finish().is_err());
        assert!(Decoder::new(2).feed(FIRST.as_bytes(), |_| Ok(())).is_err());
        assert!(
            Decoder::new(4096)
                .feed(b"data: [DONE]\n\n", |_| Ok(()))
                .is_err()
        );
    }

    #[test]
    fn http_delivers_delta_before_server_finishes_and_uses_explicit_key() {
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpListener,
            time::Duration,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (release, wait) = sync_channel(0);
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut length = None;
            let mut authorized = false;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                    if name.eq_ignore_ascii_case("authorization") {
                        authorized = value.trim() == "Bearer fixture-key";
                    }
                }
            }
            assert!(authorized);
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(body, b"{}");
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{FIRST}",
                FIRST.len() + LAST.len()
            )
            .unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            socket.write_all(LAST.as_bytes()).unwrap();
        });
        let mut stream = start(
            format!("http://{address}/v1/chat/completions"),
            vec![Zeroizing::new("Authorization: Bearer fixture-key".into())],
            b"{}".to_vec(),
            Limits {
                timeout: Some(Duration::from_secs(5)),
                ..Default::default()
            },
            Arc::new(Exchange::default()),
            None,
            crate::Wire::Chat(crate::ChatCompletions::default()),
        )
        .unwrap();
        assert!(matches!(stream.next(), Some(Ok(ModelOutput::Info))));
        assert!(matches!(stream.next(), Some(Ok(ModelOutput::Delta(text))) if text == "hé"));
        release.send(()).unwrap();
        assert!(matches!(stream.next(), Some(Ok(ModelOutput::Status(_)))));
        assert!(matches!(stream.next(), Some(Ok(ModelOutput::Complete))));
        assert!(stream.next().is_none());
        server.join().unwrap();
    }

    #[test]
    fn a_refused_request_is_explained_from_its_error_code() {
        use phenix_agent::model::ModelProblem;
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            while !request.ends_with(b"{}") {
                let read = socket.read(&mut chunk).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&chunk[..read]);
            }
            let body =
                r#"{"error":{"code":"unsupported_value","param":"input","message":"secret"}}"#;
            write!(
                socket,
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let error = run(
            &endpoint,
            &[],
            b"{}",
            (Limits::default(), crate::Wire::Responses),
            sync_channel(1).0,
            Default::default(),
            None,
        )
        .err()
        .unwrap();
        server.join().unwrap();
        assert_eq!(
            ModelProblem::from_error(&error).unwrap().message(),
            "The provider refused the request (HTTP 400, unsupported_value, input)."
        );
    }
}
