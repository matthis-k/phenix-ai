//! Bounded HTTP/SSE adaptation; graph scheduling and tool dispatch stay outside.
use crate::{
    Limits, fail,
    tools::{Exchange, WireCall},
};
use curl::easy::{Easy2, Handler, List, WriteError};
use phenix_agent::model::{
    ModelOutput, ModelStream,
    status::{ProviderStatus, Usage},
};
use phenix_graph::{Failure, process::Cancellation};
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

pub(crate) fn start(
    endpoint: String,
    key: Arc<Zeroizing<String>>,
    body: Vec<u8>,
    limits: Limits,
    exchange: Arc<Exchange>,
    activation: Option<Cancellation>,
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
                &key,
                &body,
                limits,
                sender.clone(),
                worker_cancelled,
                worker_activation,
            );
            match result {
                Ok(completed) => {
                    let terminal = match completed.call {
                        Some(call) => exchange.accept(call, completed.text).map(ModelOutput::Tool),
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
    remaining: usize,
    stopped: bool,
    call: Option<WireCall>,
    text: String,
    done: bool,
    usage: Option<Usage>,
}

impl Decoder {
    fn new(limit: usize) -> Self {
        Self {
            parser: sse_parse::SseParser::new().max_buffer(limit),
            utf8_tail: Vec::new(),
            remaining: limit,
            stopped: false,
            call: None,
            text: String::new(),
            done: false,
            usage: None,
        }
    }

    fn feed(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(String) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| fail("OpenAI response exceeds byte limit"))?;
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

    fn finish(&mut self) -> Result<Completed, Failure> {
        self.parser.finish();
        if !self.utf8_tail.is_empty() || !self.done || self.parser.next_event().is_some() {
            return Err(fail("incomplete OpenAI event stream"));
        }
        Ok(Completed {
            status: ProviderStatus {
                usage: self.usage.take(),
                ..Default::default()
            },
            call: self.call.take(),
            text: std::mem::take(&mut self.text),
        })
    }
}

struct Completed {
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

struct Transfer {
    decoder: Decoder,
    sender: SyncSender<Item>,
    cancelled: Arc<AtomicBool>,
    activation: Option<Cancellation>,
    failure: Option<Failure>,
    status: u32,
    sse: bool,
}

impl Transfer {
    fn stopped(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
            || self
                .activation
                .as_ref()
                .is_some_and(Cancellation::is_cancelled)
    }
}

impl Handler for Transfer {
    fn header(&mut self, bytes: &[u8]) -> bool {
        let line = String::from_utf8_lossy(bytes);
        if line.starts_with("HTTP/") {
            self.status = line
                .split_whitespace()
                .nth(1)
                .and_then(|status| status.parse().ok())
                .unwrap_or(0);
            self.sse = false;
        } else if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-type")
        {
            self.sse = value
                .split(';')
                .next()
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream"));
        }
        true
    }

    fn write(&mut self, bytes: &[u8]) -> Result<usize, WriteError> {
        if self.stopped() {
            return Ok(0);
        }
        if !(200..300).contains(&self.status) {
            return Ok(0);
        }
        if !self.sse {
            self.failure = Some(fail("OpenAI response is not an event stream"));
            return Ok(0);
        }
        let sender = &self.sender;
        match self.decoder.feed(bytes, |text| {
            sender
                .send(Ok(ModelOutput::Delta(text)))
                .map_err(|_| fail("OpenAI stream consumer disconnected"))
        }) {
            Ok(()) => Ok(bytes.len()),
            Err(error) => {
                self.failure = Some(error);
                Ok(0)
            }
        }
    }

    fn progress(&mut self, _: f64, _: f64, _: f64, _: f64) -> bool {
        !self.stopped()
    }
}

fn run(
    endpoint: &str,
    key: &str,
    body: &[u8],
    limits: Limits,
    sender: SyncSender<Item>,
    cancelled: Arc<AtomicBool>,
    activation: Option<Cancellation>,
) -> Result<Completed, Failure> {
    let mut handle = Easy2::new(Transfer {
        decoder: Decoder::new(limits.response_bytes),
        sender,
        cancelled,
        activation,
        failure: None,
        status: 0,
        sse: false,
    });
    let configured = (|| -> Result<(), curl::Error> {
        handle.url(endpoint)?;
        handle.post(true)?;
        handle.post_fields_copy(body)?;
        handle.follow_location(false)?;
        handle.proxy("")?;
        handle.signal(false)?;
        handle.ssl_verify_peer(true)?;
        handle.ssl_verify_host(true)?;
        handle.connect_timeout(limits.timeout)?;
        handle.timeout(limits.timeout)?;
        handle.progress(true)?;
        let mut headers = List::new();
        headers.append("Content-Type: application/json")?;
        headers.append("Accept: text/event-stream")?;
        headers.append("Expect:")?;
        let authorization = Zeroizing::new(format!("Authorization: Bearer {key}"));
        headers.append(&authorization)?;
        handle.http_headers(headers)?;
        Ok(())
    })();
    configured.map_err(|_| fail("OpenAI transport configuration failed"))?;
    let result = handle.perform();
    if let Some(error) = handle.get_mut().failure.take() {
        return Err(error);
    }
    let status = handle.get_ref().status;
    if status >= 300 {
        return Err(fail(format!("OpenAI HTTP status {status}")));
    }
    result.map_err(|_| fail("OpenAI HTTP transfer failed"))?;
    if !(200..300).contains(&status) || !handle.get_ref().sse {
        return Err(fail("OpenAI response is not a successful event stream"));
    }
    handle.get_mut().decoder.finish()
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
            Arc::new(Zeroizing::new("fixture-key".into())),
            b"{}".to_vec(),
            Limits {
                timeout: Duration::from_secs(5),
                ..Default::default()
            },
            Arc::new(Exchange::default()),
            None,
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
}
