//! Explicitly configured OpenAI Chat Completions provider.
//! Uses the same ordinary Model contribution as mock providers. Model catalog
//! observations require explicit provider and credential selection; no fallback.

use phenix_agent::{
    ModelInput,
    model::{Model, ModelBackend, ModelProfile, ModelStream, context::ModelContext},
};
use phenix_credentials::SecretSource;
use phenix_graph::Failure;
use phenix_provider::{Limits, ModelBuild, ModelDiscovery, ModelProtocol, RequestAuthentication};
use phenix_provider_json::Codecs;
use serde_json::json;
use std::sync::Arc;

mod catalog;
mod stream;
mod tools;

pub use catalog::OpenAiCatalog;

#[cfg(test)]
mod roundtrip;

/// Chat Completions protocol adapter; provider identity and request
/// authorization are supplied by the selected provider declaration.
pub struct ChatCompletions {
    route: &'static str,
    catalog: Option<&'static str>,
}

impl Default for ChatCompletions {
    fn default() -> Self {
        Self::with_routes("chat/completions", Some("models"))
    }
}

impl ChatCompletions {
    pub fn with_routes(route: &'static str, catalog: Option<&'static str>) -> Self {
        Self { route, catalog }
    }
}

impl ModelProtocol for ChatCompletions {
    fn id(&self) -> &str {
        "chat-completions"
    }

    fn default_discovery(&self) -> Option<Arc<dyn ModelDiscovery>> {
        self.catalog
            .map(|route| Arc::new(OpenAiCatalog::new(route)) as Arc<dyn ModelDiscovery>)
    }

    fn model(&self, build: ModelBuild) -> Result<Model, Failure> {
        let ModelBuild {
            provider,
            model,
            endpoint,
            auth,
            credential,
            context,
            codecs,
            limits,
        } = build;
        let endpoint = endpoint.route(self.route)?;
        if model.trim().is_empty()
            || limits.request_bytes == Some(0)
            || limits.response_bytes == Some(0)
            || limits.completion_tokens == Some(0)
            || limits.timeout.is_some_and(|timeout| timeout.is_zero())
        {
            return Err(fail("invalid Chat Completions model configuration"));
        }
        Ok(Model::new(
            format!("{provider}-model"),
            ModelProfile::new(provider, model)
                .capability("text")
                .capability("streaming")
                .capability("tools")
                .capability("usage"),
            context,
            move || Backend {
                endpoint: endpoint.clone(),
                auth: auth.clone(),
                credentials: credential.clone(),
                limits,
                codecs: codecs.clone(),
                turn: None,
            },
        ))
    }
}

struct Backend {
    endpoint: String,
    auth: Arc<dyn RequestAuthentication>,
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
        let headers = self
            .auth
            .authorize(&self.endpoint, self.credentials.as_ref())?;
        stream::start(
            self.endpoint.clone(),
            headers,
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
