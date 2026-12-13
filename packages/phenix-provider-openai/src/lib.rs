//! OpenAI API keys and ChatGPT accounts have separate catalogs and protocols.
//! Uses the same ordinary Model contribution as mock providers. Model catalog
//! observations require explicit provider and credential selection; no fallback.

use phenix_agent::{
    ModelInput,
    model::{Model, ModelBackend, ModelProfile, ModelStream, context::ModelContext},
};
use phenix_graph::Failure;
use phenix_provider::{Authorization, Limits, ModelBuild, ModelDiscovery, ModelProtocol};
use phenix_provider_json::Codecs;
use serde_json::json;
use std::sync::Arc;

mod catalog;
pub mod chatgpt;
mod responses;
mod stream;
mod tools;

pub use catalog::OpenAiCatalog;

#[cfg(test)]
mod roundtrip;

/// Chat Completions protocol adapter; provider identity and request
/// authorization are supplied by the selected provider declaration.
#[derive(Clone, Copy)]
pub struct ChatCompletions {
    route: &'static str,
    catalog: Option<&'static str>,
    send_parallel_tool_calls: bool,
}

impl Default for ChatCompletions {
    fn default() -> Self {
        Self::with_routes("chat/completions", Some("models"))
    }
}

impl ChatCompletions {
    pub fn with_routes(route: &'static str, catalog: Option<&'static str>) -> Self {
        Self {
            route,
            catalog,
            send_parallel_tool_calls: true,
        }
    }

    /// Some compatible endpoints reject even `parallel_tool_calls: false`.
    /// Omit the field for those declarations. The decoder still enforces a
    /// single sequential call, regardless of provider defaults.
    pub fn without_parallel_tool_calls_parameter(mut self) -> Self {
        self.send_parallel_tool_calls = false;
        self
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
        model(build, self.route, Wire::Chat(*self))
    }
}

struct Responses;

impl ModelProtocol for Responses {
    fn id(&self) -> &str {
        "responses"
    }

    fn default_discovery(&self) -> Option<Arc<dyn ModelDiscovery>> {
        Some(Arc::new(catalog::AccountCatalog::Plan))
    }

    fn model(&self, build: ModelBuild) -> Result<Model, Failure> {
        if build.limits.completion_tokens.is_some() {
            return Err(fail("ChatGPT cannot enforce a completion token limit"));
        }
        model(build, "responses", Wire::Responses)
    }
}

/// Each connection has exactly one model protocol. A ChatGPT session can
/// never fall back to API-key billing or Chat Completions.
pub fn definition() -> Result<phenix_provider::ProviderDefinition, Failure> {
    use phenix_provider::{
        ApiKey, ConnectionDefinition, Endpoint, ProtocolDefinition, ProviderDefinition,
    };
    let endpoint = Endpoint::new("https://api.openai.com/v1")?;
    let api = ConnectionDefinition::new(
        "api",
        endpoint.clone(),
        ApiKey::bearer(),
        vec![ProtocolDefinition::new(ChatCompletions::default())?],
    )?
    .with_verifier(catalog::AccountCatalog::Api);
    let plan = ConnectionDefinition::new(
        chatgpt::CONNECTION,
        endpoint,
        ApiKey::bearer(),
        vec![ProtocolDefinition::new(Responses)?],
    )?
    .with_verifier(catalog::AccountCatalog::Plan);
    ProviderDefinition::new("openai", vec![api, plan])
}

#[derive(Clone, Copy)]
enum Wire {
    Chat(ChatCompletions),
    Responses,
}

fn model(build: ModelBuild, route: &str, protocol: Wire) -> Result<Model, Failure> {
    let ModelBuild {
        provider,
        model,
        authority,
        context,
        codecs,
        limits,
    } = build;
    let target = authority.target(route)?;
    if model.trim().is_empty()
        || limits.request_bytes == Some(0)
        || limits.response_bytes == Some(0)
        || limits.completion_tokens == Some(0)
        || limits.timeout.is_some_and(|timeout| timeout.is_zero())
    {
        return Err(fail("invalid OpenAI model configuration"));
    }
    Ok(Model::new(
        format!("{provider}-model"),
        // Adapter capabilities do not prove capabilities of the selected
        // remote model. Advertise only capabilities backed by model evidence.
        ModelProfile::new(provider, model),
        context,
        move || Backend {
            protocol,
            endpoint: target.url().into(),
            authorize: {
                let target = target.clone();
                Arc::new(move || target.authorize())
            },
            limits,
            codecs: codecs.clone(),
            turn: None,
        },
    ))
}

type Authorize = Arc<dyn Fn() -> Result<Authorization, Failure> + Send + Sync>;

struct Backend {
    protocol: Wire,
    endpoint: String,
    authorize: Authorize,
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
        let body = match self.protocol {
            Wire::Chat(chat) => chat.request(&profile.model, turn, self.limits)?,
            Wire::Responses => responses::request(&profile.model, turn, self.limits)?,
        };
        let headers = (self.authorize)()?.into_headers();
        stream::start(
            self.endpoint.clone(),
            headers,
            body,
            self.limits,
            turn.exchange.clone(),
            cancellation,
            self.protocol,
        )
    }
}

impl ChatCompletions {
    fn request(&self, model: &str, turn: &tools::Turn, limits: Limits) -> Result<Vec<u8>, Failure> {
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
            if self.send_parallel_tool_calls {
                body["parallel_tool_calls"] = json!(false);
            }
        }
        let bytes =
            serde_json::to_vec(&body).map_err(|_| fail("OpenAI request serialization failed"))?;
        if limits.request_bytes.is_some_and(|max| bytes.len() > max) {
            return Err(fail("OpenAI request exceeds byte limit"));
        }
        Ok(bytes)
    }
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
        let protocol = ChatCompletions::default();
        let bytes = protocol
            .request("example", &turn, Limits::default())
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body.get("max_completion_tokens").is_none());
        let capped = protocol
            .request(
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
            protocol
                .request(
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
