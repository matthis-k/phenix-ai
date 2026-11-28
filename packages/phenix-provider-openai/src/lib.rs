//! Explicitly configured OpenAI Chat Completions text provider.
//! Uses the same ordinary Model contribution as mock providers. No provider
//! discovery, environment credential fallback, or tool support yet.

use phenix_agent::{
    ModelInput,
    model::{
        Model, ModelBackend, ModelProfile, ModelStream,
        context::{ContextSource, ModelContext},
    },
};
use phenix_graph::Failure;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use zeroize::Zeroizing;

mod stream;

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
            .capability("streaming")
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
        stream::start(ENDPOINT.into(), self.key.clone(), body, self.limits)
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
        "stream": true,
        "stream_options": {"include_usage": true},
        "n": 1,
    }))
    .map_err(|_| fail("OpenAI request serialization failed"))?;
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
        let bytes = request("example", "second", &context, Limits::default()).unwrap();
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
}
