//! Explicitly configured OpenAI Chat Completions text provider.
//! Uses the same ordinary Model contribution as mock providers. No provider
//! discovery, environment credential fallback, streaming, or tool support yet.

use curl::easy::{Easy2, Handler, List, WriteError};
use phenix_agent::{
    ModelInput,
    model::{
        Model, ModelBackend, ModelOutput, ModelProfile, ModelStream,
        context::{ContextSource, ModelContext},
        status::{ProviderStatus, Usage},
    },
};
use phenix_graph::Failure;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use zeroize::Zeroizing;

const ENDPOINT: &str = "https://api.openai.com/v1/chat/completions";

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub request_bytes: usize,
    pub response_bytes: usize,
    pub completion_tokens: u32,
    pub timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            request_bytes: 1024 * 1024,
            response_bytes: 1024 * 1024,
            completion_tokens: 4096,
            timeout: Duration::from_secs(60),
        }
    }
}

/// The host supplies an exact model and credential. Construction performs
/// no network I/O, allowing ordinary candidate discovery without activation.
pub fn provider(
    model: impl Into<String>,
    context: impl Into<ContextSource>,
    key: Zeroizing<String>,
    limits: Limits,
) -> Result<Model, Failure> {
    let model = model.into();
    if model.trim().is_empty()
        || key.is_empty()
        || !key.bytes().all(|byte| byte.is_ascii_graphic())
        || limits.request_bytes == 0
        || limits.response_bytes == 0
        || limits.completion_tokens == 0
        || limits.timeout.is_zero()
    {
        return Err(fail("invalid OpenAI model configuration"));
    }
    let backend = Backend {
        key: Arc::new(key),
        limits,
    };
    Ok(Model::new(
        "openai-model",
        ModelProfile::new("openai", model)
            .capability("text")
            .capability("usage"),
        context,
        move || backend.clone(),
    ))
}

#[derive(Clone)]
struct Backend {
    key: Arc<Zeroizing<String>>,
    limits: Limits,
}

impl ModelBackend for Backend {
    fn respond(
        &mut self,
        input: ModelInput,
        profile: &ModelProfile,
        context: &ModelContext,
    ) -> Result<ModelStream, Failure> {
        let ModelInput::Prompt(prompt) = input else {
            return Err(fail("OpenAI text provider does not support tool feedback"));
        };
        let body = request(&profile.model, &prompt, context, self.limits)?;
        let response = post(ENDPOINT, &self.key, &body, self.limits)?;
        let (text, status) = decode(&response)?;
        Ok(Box::new(
            [
                ModelOutput::Info,
                ModelOutput::Delta(text),
                ModelOutput::Status(status),
                ModelOutput::Complete,
            ]
            .into_iter()
            .map(Ok),
        ))
    }
}

fn request(
    model: &str,
    prompt: &str,
    context: &ModelContext,
    limits: Limits,
) -> Result<Vec<u8>, Failure> {
    let mut messages = Vec::new();
    for skill in context.skills.values() {
        messages.push(json!({"role": "system", "content": skill.instructions}));
    }
    for turn in &context.history {
        if !turn.tools.is_empty() {
            return Err(fail("OpenAI text provider cannot replay tool history"));
        }
        messages.push(json!({"role": "user", "content": turn.prompt}));
        messages.push(json!({"role": "assistant", "content": turn.assistant}));
    }
    messages.push(json!({"role": "user", "content": prompt}));
    let bytes = serde_json::to_vec(&json!({
        "model": model,
        "messages": messages,
        "max_completion_tokens": limits.completion_tokens,
        "stream": false,
        "n": 1,
    }))
    .map_err(|_| fail("OpenAI request serialization failed"))?;
    if bytes.len() > limits.request_bytes {
        return Err(fail("OpenAI request exceeds byte limit"));
    }
    Ok(bytes)
}

struct Body {
    bytes: Vec<u8>,
    limit: usize,
    overflow: bool,
}

impl Handler for Body {
    fn write(&mut self, bytes: &[u8]) -> Result<usize, WriteError> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.overflow = true;
            return Ok(0);
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
}

// Only the fixed HTTPS endpoint is reachable from the public provider.
// The endpoint parameter allows a private loopback transport test.
fn post(
    endpoint: &str,
    key: &str,
    body: &[u8],
    limits: Limits,
) -> Result<Vec<u8>, Failure> {
    let mut handle = Easy2::new(Body {
        bytes: Vec::new(),
        limit: limits.response_bytes,
        overflow: false,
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
        let mut headers = List::new();
        headers.append("Content-Type: application/json")?;
        headers.append("Accept: application/json")?;
        headers.append("Expect:")?;
        let authorization = Zeroizing::new(format!("Authorization: Bearer {key}"));
        headers.append(&authorization)?;
        handle.http_headers(headers)?;
        Ok(())
    })();
    configured.map_err(|_| fail("OpenAI transport configuration failed"))?;
    let transfer = handle.perform();
    if handle.get_ref().overflow {
        return Err(fail("OpenAI response exceeds byte limit"));
    }
    transfer.map_err(|_| fail("OpenAI HTTP transfer failed"))?;
    let status = handle
        .response_code()
        .map_err(|_| fail("OpenAI response status unavailable"))?;
    if !(200..300).contains(&status) {
        return Err(fail(format!("OpenAI HTTP status {status}")));
    }
    Ok(std::mem::take(&mut handle.get_mut().bytes))
}

fn decode(bytes: &[u8]) -> Result<(String, ProviderStatus), Failure> {
    let response: Value =
        serde_json::from_slice(bytes).map_err(|_| fail("invalid OpenAI response JSON"))?;
    let choices = response["choices"]
        .as_array()
        .filter(|choices| choices.len() == 1)
        .ok_or_else(|| fail("expected one OpenAI choice"))?;
    let choice = &choices[0];
    let message = &choice["message"];
    if choice["index"].as_u64() != Some(0)
        || choice["finish_reason"].as_str() != Some("stop")
        || message["role"].as_str() != Some("assistant")
        || !message["tool_calls"].is_null()
        || !message["function_call"].is_null()
        || !message["refusal"].is_null()
    {
        return Err(fail("unsupported or incomplete OpenAI response"));
    }
    let text = message["content"]
        .as_str()
        .ok_or_else(|| fail("missing OpenAI text content"))?
        .to_owned();
    let usage = response["usage"].as_object().map(|_| Usage {
        input_tokens: response["usage"]["prompt_tokens"].as_u64(),
        output_tokens: response["usage"]["completion_tokens"].as_u64(),
        cached_input_tokens: response["usage"]["prompt_tokens_details"]["cached_tokens"]
            .as_u64(),
        reasoning_tokens: response["usage"]["completion_tokens_details"]["reasoning_tokens"]
            .as_u64(),
    });
    Ok((
        text,
        ProviderStatus {
            usage,
            ..Default::default()
        },
    ))
}

fn fail(message: impl Into<String>) -> Failure {
    Failure::application_message(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use phenix_agent::conversation::TurnRecord;

    const REPLY: &str = r#"{"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"hello"}}],"usage":{"prompt_tokens":12,"completion_tokens":3}}"#;

    #[test]
    fn request_replays_text_history_and_rejects_oversized_input() {
        let context = ModelContext {
            history: vec![TurnRecord {
                prompt: "first".into(),
                assistant: "answer".into(),
                tools: Vec::new(),
            }],
            ..Default::default()
        };
        let bytes = request("example", "second", &context, Limits::default()).unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["model"], "example");
        assert_eq!(body["messages"][0]["content"], "first");
        assert_eq!(body["messages"][1]["content"], "answer");
        assert_eq!(body["messages"][2]["content"], "second");
        assert_eq!(body["stream"], false);
        assert!(
            request(
                "example",
                "second",
                &context,
                Limits {
                    request_bytes: 1,
                    ..Default::default()
                },
            )
            .is_err()
        );
    }

    #[test]
    fn decode_text_and_report_only_observed_usage() {
        let (text, status) = decode(REPLY.as_bytes()).unwrap();
        assert_eq!(text, "hello");
        let usage = status.usage.unwrap();
        assert_eq!(usage.input_tokens, Some(12));
        assert_eq!(usage.output_tokens, Some(3));
        assert_eq!(usage.cached_input_tokens, None);
        assert_eq!(usage.reasoning_tokens, None);
        assert!(decode(REPLY.replace("stop", "length").as_bytes()).is_err());
        assert!(decode(b"not JSON").is_err());
    }

    #[test]
    fn actual_http_transfer_uses_explicit_key_and_rejects_redirects_and_overflow() {
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpListener,
            thread,
        };

        for (status, limit, expected) in [
            ("200 OK", 4096, None),
            ("302 Found", 4096, Some("HTTP status 302")),
            ("200 OK", 8, Some("response exceeds byte limit")),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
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
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nLocation: http://127.0.0.1:1/\r\nConnection: close\r\n\r\n{REPLY}",
                    REPLY.len()
                )
                .unwrap();
            });
            let result = post(
                &format!("http://{address}/v1/chat/completions"),
                "fixture-key",
                b"{}",
                Limits {
                    response_bytes: limit,
                    timeout: Duration::from_secs(5),
                    ..Default::default()
                },
            );
            server.join().unwrap();
            if let Some(expected) = expected {
                assert!(result.unwrap_err().to_string().contains(expected));
            } else {
                assert_eq!(decode(&result.unwrap()).unwrap().0, "hello");
            }
        }
    }
}
