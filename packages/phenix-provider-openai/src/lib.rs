//! Explicitly configured OpenAI Chat Completions provider.
//! Uses the same ordinary Model contribution as mock providers. Model catalog
//! observations require explicit provider and credential selection; no fallback.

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

mod catalog;
mod stream;
mod tools;

pub use catalog::{ModelCatalog, discover_models};

#[cfg(test)]
mod roundtrip;

const ENDPOINT: &str = "https://api.openai.com/v1/chat/completions";

/// Host-selected Chat Completions endpoint with its own provider identity.
/// Static plugin declarations, not URLs supplied by models or ACP clients.
#[derive(Clone, Copy, Debug)]
pub struct ChatEndpoint {
    provider: &'static str,
    endpoint: &'static str,
    catalog: Option<&'static str>,
}

impl ChatEndpoint {
    pub const OPENAI: Self = Self {
        provider: "openai",
        endpoint: ENDPOINT,
        catalog: Some("https://api.openai.com/v1/models"),
    };
    pub const OPENROUTER: Self = Self {
        provider: "openrouter",
        endpoint: "https://openrouter.ai/api/v1/chat/completions",
        catalog: Some("https://openrouter.ai/api/v1/models"),
    };

    pub const OPENCODE_ZEN: Self = Self {
        provider: "opencode-zen",
        endpoint: "https://opencode.ai/inference/openai/v1/chat/completions",
        catalog: Some("https://opencode.ai/inference/v1/models"),
    };
    pub const OPENCODE_GO: Self = Self {
        provider: "opencode-go",
        endpoint: "https://opencode.ai/inference/go/openai/v1/chat/completions",
        catalog: Some("https://opencode.ai/inference/go/v1/models"),
    };

    pub fn provider_id(self) -> &'static str {
        self.provider
    }

    /// Define a trusted plugin's own HTTPS endpoint. The host must separately
    /// select its credentials; the adapter never redirects or discovers URLs.
    pub fn new(provider: &'static str, endpoint: &'static str) -> Result<Self, Failure> {
        if provider.is_empty()
            || !provider
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || !endpoint.starts_with("https://")
            || endpoint[8..].is_empty()
            || endpoint
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
            || endpoint.contains(['@', '#', '?'])
        {
            return Err(fail("invalid trusted Chat Completions endpoint"));
        }
        Ok(Self {
            provider,
            endpoint,
            catalog: None,
        })
    }
}

/// Optional host policy for a provider exchange. Unset fields omit the host ceiling.
#[derive(Clone, Copy, Debug, Default)]
pub struct Limits {
    pub request_bytes: Option<usize>,
    pub response_bytes: Option<usize>,
    pub completion_tokens: Option<u32>,
    pub timeout: Option<Duration>,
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
    chat_provider(
        ChatEndpoint::OPENAI,
        model,
        context,
        credentials,
        codecs,
        limits,
    )
}

/// Reuse the protocol adapter without identifying every provider as OpenAI.
/// Only models compatible with this sequential text/tool SSE dialect qualify.
pub fn chat_provider(
    endpoint: ChatEndpoint,
    model: impl Into<String>,
    context: impl Into<ContextSource>,
    credentials: Arc<dyn SecretSource>,
    codecs: Codecs,
    limits: Limits,
) -> Result<Model, Failure> {
    let model = model.into();
    if model.trim().is_empty()
        || limits.request_bytes == Some(0)
        || limits.response_bytes == Some(0)
        || limits.completion_tokens == Some(0)
        || limits.timeout.is_some_and(|timeout| timeout.is_zero())
    {
        return Err(fail("invalid OpenAI model configuration"));
    }
    Ok(Model::new(
        format!("{}-model", endpoint.provider),
        ModelProfile::new(endpoint.provider, model)
            .capability("text")
            .capability("streaming")
            .capability("tools")
            .capability("usage"),
        context,
        move || Backend {
            endpoint: endpoint.endpoint.into(),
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
        cancellation: Option<phenix_graph::process::Cancellation>,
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
            cancellation,
        )
    }
}

fn request(model: &str, turn: &tools::Turn, limits: Limits) -> Result<Vec<u8>, Failure> {
    let mut body = json!({
        "model": model,
        "messages": turn.messages,
        "stream": true,
        "stream_options": {"include_usage": true},
        "n": 1,
    });
    if let Some(tokens) = limits.completion_tokens {
        body["max_completion_tokens"] = json!(tokens);
    }
    let declarations = turn.exchange.declarations();
    if !declarations.is_empty() {
        body["tools"] = json!(declarations);
        body["parallel_tool_calls"] = json!(false);
    }
    let bytes =
        serde_json::to_vec(&body).map_err(|_| fail("OpenAI request serialization failed"))?;
    if limits.request_bytes.is_some_and(|max| bytes.len() > max) {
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
    fn endpoint_declarations_are_distinct_and_https_only() {
        assert_eq!(ChatEndpoint::OPENAI.provider_id(), "openai");
        assert_eq!(ChatEndpoint::OPENROUTER.provider_id(), "openrouter");
        assert_eq!(ChatEndpoint::OPENCODE_ZEN.provider_id(), "opencode-zen");
        assert_eq!(ChatEndpoint::OPENCODE_GO.provider_id(), "opencode-go");
        assert_ne!(
            ChatEndpoint::OPENCODE_GO.endpoint,
            ChatEndpoint::OPENCODE_ZEN.endpoint
        );
        assert_ne!(
            ChatEndpoint::OPENCODE_GO.catalog,
            ChatEndpoint::OPENCODE_ZEN.catalog
        );
        assert_ne!(
            ChatEndpoint::OPENAI.endpoint,
            ChatEndpoint::OPENROUTER.endpoint
        );
        assert!(ChatEndpoint::new("custom", "https://example.org/v1/chat/completions").is_ok());
        for invalid in [
            "http://example.org",
            "https://",
            "https://user@example.org",
            "https://example.org?key=secret",
        ] {
            assert!(ChatEndpoint::new("custom", invalid).is_err());
        }
    }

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
        assert!(body.get("max_completion_tokens").is_none());
        let capped = request(
            "example",
            &turn,
            Limits {
                completion_tokens: Some(17),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&capped).unwrap()["max_completion_tokens"],
            17
        );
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
                    request_bytes: Some(1),
                    ..Default::default()
                },
            )
            .is_err()
        );
    }
}
