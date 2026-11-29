//! Explicitly configured OpenAI Chat Completions provider.
//! Uses the same ordinary Model contribution as mock providers. No provider
//! discovery or environment credential fallback.

use phenix_agent::{
    ModelInput,
    model::{
        Model, ModelBackend, ModelProfile, ModelStream,
        context::{ContextSource, ModelContext},
    },
};
use phenix_credentials::SecretSource;
use phenix_graph::Failure;
use phenix_provider_json::Codecs;
use serde_json::json;
use std::{sync::Arc, time::Duration};

mod stream;
mod tools;

#[cfg(test)]
mod roundtrip;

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

/// The host supplies an exact model and bound credential source. Construction
/// performs no credential reads or network I/O. Each request loads its own key.
pub fn provider(
    model: impl Into<String>,
    context: impl Into<ContextSource>,
    credentials: Arc<dyn SecretSource>,
    codecs: Codecs,
    limits: Limits,
) -> Result<Model, Failure> {
    let model = model.into();
    if model.trim().is_empty()
        || limits.request_bytes == 0
        || limits.response_bytes == 0
        || limits.completion_tokens == 0
        || limits.timeout.is_zero()
    {
        return Err(fail("invalid OpenAI model configuration"));
    }
    Ok(Model::new(
        "openai-model",
        ModelProfile::new("openai", model)
            .capability("text")
            .capability("streaming")
            .capability("tools")
            .capability("usage"),
        context,
        move || Backend {
            endpoint: ENDPOINT.into(),
            credentials: credentials.clone(),
            limits,
            codecs: codecs.clone(),
            turn: None,
        },
    ))
}

struct Backend {
    endpoint: String,
    credentials: Arc<dyn SecretSource>,
    limits: Limits,
    codecs: Codecs,
    turn: Option<tools::Turn>,
}

impl ModelBackend for Backend {
    fn respond(
        &mut self,
        input: ModelInput,
        profile: &ModelProfile,
        context: &ModelContext,
    ) -> Result<ModelStream, Failure> {
        match input {
            ModelInput::Prompt(prompt) => {
                self.turn = Some(tools::Turn::new(&prompt, context, &self.codecs)?);
            }
            ModelInput::ToolResult(result) => {
                self.turn
                    .as_mut()
                    .ok_or_else(|| fail("tool feedback without OpenAI turn"))?
                    .feedback(&result, &self.codecs)?;
            }
        }
        let turn = self.turn.as_ref().expect("active turn");
        let body = request(&profile.model, turn, self.limits)?;
        let key = self
            .credentials
            .load()
            .map_err(|error| fail(error.to_string()))?;
        if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(fail("invalid OpenAI credential"));
        }
        stream::start(
            self.endpoint.clone(),
            Arc::new(key),
            body,
            self.limits,
            turn.exchange.clone(),
        )
    }
}

fn request(model: &str, turn: &tools::Turn, limits: Limits) -> Result<Vec<u8>, Failure> {
    let mut body = json!({
        "model": model,
        "messages": turn.messages,
        "max_completion_tokens": limits.completion_tokens,
        "stream": true,
        "stream_options": {"include_usage": true},
        "n": 1,
    });
    let declarations = turn.exchange.declarations();
    if !declarations.is_empty() {
        body["tools"] = json!(declarations);
        body["parallel_tool_calls"] = json!(false);
    }
    let bytes =
        serde_json::to_vec(&body).map_err(|_| fail("OpenAI request serialization failed"))?;
    if bytes.len() > limits.request_bytes {
        return Err(fail("OpenAI request exceeds byte limit"));
    }
    Ok(bytes)
}

fn fail(message: impl Into<String>) -> Failure {
    Failure::application_message(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use phenix_agent::conversation::TurnRecord;
    use serde_json::Value;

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
        let turn = tools::Turn::new("second", &context, &Codecs::new()).unwrap();
        let bytes = request("example", &turn, Limits::default()).unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["model"], "example");
        assert_eq!(body["messages"][0]["content"], "first");
        assert_eq!(body["messages"][1]["content"], "answer");
        assert_eq!(body["messages"][2]["content"], "second");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert!(
            request(
                "example",
                &turn,
                Limits {
                    request_bytes: 1,
                    ..Default::default()
                },
            )
            .is_err()
        );
    }
}
