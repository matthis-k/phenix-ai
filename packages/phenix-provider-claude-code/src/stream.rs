//! Claude Code's newline-delimited JSON output.
//! <https://code.claude.com/docs/en/headless#stream-responses>
use crate::fail;
use phenix_agent::model::{
    ModelOutput, ModelProblem,
    status::{ProviderStatus, Usage},
};
use phenix_graph::Failure;
use serde_json::Value;

pub(crate) type Item = Result<ModelOutput, Failure>;

pub(crate) const NOT_INSTALLED: ModelProblem = ModelProblem::new(
    "Claude Code is not installed, or `claude` is not on the PATH that started Phenix.",
);
pub(crate) const SIGNED_OUT: ModelProblem = ModelProblem::new(
    "Claude Code is not signed in. Run `claude` in a terminal, sign in, then send again.",
);
pub(crate) const LIMITED: ModelProblem = ModelProblem::new(
    "Claude Code reached a usage or rate limit. Run `claude` and enter /usage to see when it resets.",
);
pub(crate) const NO_MODEL: ModelProblem =
    ModelProblem::new("Your Claude account cannot use this model. Choose another model.");
pub(crate) const FAILED: ModelProblem =
    ModelProblem::new("Claude Code could not answer. Run `claude` in a terminal to see why.");
pub(crate) const NO_TOOLS: ModelProblem = ModelProblem::new(
    "Claude Code did not load the Phenix tools. Check whether your organization restricts MCP servers.",
);

#[derive(Default)]
pub(crate) struct Decoder {
    /// Fail unless Claude Code connects to this MCP server.
    server: Option<&'static str>,
    /// Every event of the current message was read, so its tool calls may run
    /// without overtaking its text.
    pub message_ended: bool,
    pub used_tools: bool,
    message: String,
    text: String,
    problem: Option<ModelProblem>,
}

impl Decoder {
    pub(crate) fn new(server: Option<&'static str>) -> Self {
        Self {
            server,
            ..Default::default()
        }
    }

    pub(crate) fn line(&mut self, line: &[u8]) -> Result<Vec<Item>, Failure> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(vec![]);
        }
        let event: Value = serde_json::from_slice(line)
            .map_err(|error| Failure::external("invalid Claude Code output", error))?;
        match event["type"].as_str() {
            Some("stream_event") => {
                let event = &event["event"];
                let delta = &event["delta"];
                match event["type"].as_str() {
                    Some("message_start") => self.start(&event["message"]),
                    Some("message_stop") => self.message_ended = true,
                    _ => {}
                }
                if event["type"] != "content_block_delta" || delta["type"] != "text_delta" {
                    return Ok(vec![]);
                }
                let text = delta["text"]
                    .as_str()
                    .ok_or_else(|| fail("invalid Claude Code text"))?;
                self.text.push_str(text);
                Ok(vec![Ok(ModelOutput::Delta(text.into()))])
            }
            Some("result") => self.result(&event),
            Some("system") if event["subtype"] == "init" => {
                let connected = |name| {
                    event["mcp_servers"].as_array().is_some_and(|servers| {
                        servers
                            .iter()
                            .any(|server| server["name"] == name && server["status"] == "connected")
                    })
                };
                match self.server {
                    Some(name) if !connected(name) => Err(NO_TOOLS.into()),
                    _ => Ok(vec![]),
                }
            }
            Some("assistant") => {
                // A complete copy of streamed text, or an API error category.
                self.problem = event["error"].as_str().map(|category| match category {
                    "authentication_failed" | "oauth_org_not_allowed" => SIGNED_OUT,
                    "rate_limit" | "billing_error" => LIMITED,
                    "model_not_found" => NO_MODEL,
                    _ => FAILED,
                });
                let message = &event["message"];
                if message["id"].as_str() != Some(&self.message) {
                    // A fallback request that was not streamed.
                    self.start(message);
                    self.message_ended = true;
                }
                Ok(vec![])
            }
            // Session metadata and retries.
            Some(_) => Ok(vec![]),
            None => Err(fail("invalid Claude Code output")),
        }
    }

    fn start(&mut self, message: &Value) {
        self.message = message["id"].as_str().unwrap_or_default().into();
        self.message_ended = false;
        self.text.clear();
    }

    /// The final text repeats the last message only.
    fn result(&self, event: &Value) -> Result<Vec<Item>, Failure> {
        let text = event["result"].as_str().unwrap_or_default();
        // API failures keep the subtype "success", so check both fields.
        if event["is_error"] != false || event["subtype"] != "success" {
            return Err(self.problem.clone().unwrap_or(FAILED).into());
        }
        let mut items = Vec::new();
        if self.text.is_empty() {
            // A fallback to a non-streaming request reports only the final text.
            if !text.is_empty() {
                items.push(Ok(ModelOutput::Delta(text.into())));
            } else if !self.used_tools {
                return Err(fail("Claude Code returned no text"));
            }
        } else if !self.text.ends_with(text) {
            return Err(fail("Claude Code result differs from its stream"));
        }
        let usage = &event["usage"];
        let count = |key: &str| usage[key].as_u64();
        let cached = count("cache_read_input_tokens");
        // Anthropic counts cached input separately; Phenix includes it.
        let input = count("input_tokens").map(|tokens| {
            tokens + cached.unwrap_or(0) + count("cache_creation_input_tokens").unwrap_or(0)
        });
        items.push(Ok(ModelOutput::Status(ProviderStatus {
            usage: usage.is_object().then(|| Usage {
                input_tokens: input,
                output_tokens: count("output_tokens"),
                cached_input_tokens: cached,
                reasoning_tokens: usage["output_tokens_details"]["thinking_tokens"].as_u64(),
            }),
            ..Default::default()
        })));
        items.push(Ok(ModelOutput::Complete));
        Ok(items)
    }
}
