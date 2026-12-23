//! Claude through the user's own installed, unmodified Claude Code.
//!
//! Each model response runs `claude -p` once. Claude Code signs in, stores its
//! credentials and contacts Anthropic itself; this crate never reads, stores or
//! forwards them. Sign in with `claude` in a terminal first. Anthropic does not
//! permit third-party applications to offer that sign-in themselves:
//! <https://code.claude.com/docs/en/legal-and-compliance>
//!
//! Phenix keeps the conversation. Claude Code gets no tools, no project
//! settings and no session storage, so every run receives the whole history as
//! text. Selected Phenix tools are not offered to the model yet.
use phenix_agent::{
    ModelInput,
    model::{Model, ModelBackend, ModelProfile, ModelStream, context::ModelContext},
};
use phenix_graph::{Failure, process::Cancellation};
use phenix_provider::{
    Anonymous, ConnectionDefinition, Endpoint, Limits, ModelBuild, ModelProtocol,
    ProtocolDefinition, ProviderDefinition,
};
use phenix_provider_json::Codecs;
use std::path::PathBuf;

mod prompt;
mod stream;

pub const PROVIDER: &str = "claude-code";
pub const CONNECTION: &str = "local";

/// Runs `claude` from `PATH`. The connection is anonymous because Phenix
/// supplies no credential, not because Claude Code runs without an account.
pub fn definition() -> Result<ProviderDefinition, Failure> {
    ProviderDefinition::new(
        PROVIDER,
        vec![ConnectionDefinition::new(
            CONNECTION,
            // Required by the declaration. Only Claude Code contacts Anthropic.
            Endpoint::new("https://api.anthropic.com")?,
            Anonymous,
            vec![ProtocolDefinition::new(ClaudeCode::new("claude"))?],
        )?],
    )
}

/// Model protocol that starts one Claude Code process per response.
pub struct ClaudeCode {
    executable: PathBuf,
}

impl ClaudeCode {
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
        }
    }
}

impl ModelProtocol for ClaudeCode {
    fn id(&self) -> &str {
        "claude-code"
    }

    fn model(&self, build: ModelBuild) -> Result<Model, Failure> {
        let ModelBuild {
            provider,
            model,
            context,
            codecs,
            limits,
            ..
        } = build;
        // The ID becomes a process argument and must not read as an option.
        if !model.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._:/@[]".contains(&b))
        {
            return Err(fail("invalid Claude Code model ID"));
        }
        if limits.completion_tokens.is_some() {
            return Err(fail("Claude Code cannot enforce a completion token limit"));
        }
        let executable = self.executable.clone();
        Ok(Model::new(
            format!("{provider}-model"),
            ModelProfile::new(provider, model),
            context,
            move || Backend {
                executable: executable.clone(),
                codecs: codecs.clone(),
                limits,
            },
        ))
    }
}

struct Backend {
    executable: PathBuf,
    codecs: Codecs,
    limits: Limits,
}

impl ModelBackend for Backend {
    fn respond(
        &mut self,
        input: ModelInput,
        profile: &ModelProfile,
        context: &ModelContext,
        cancellation: Option<Cancellation>,
    ) -> Result<ModelStream, Failure> {
        let ModelInput::Prompt(text) = input else {
            return Err(fail("Claude Code was offered no tools"));
        };
        let prompt = prompt::render(&text, context, &self.codecs)?;
        if self
            .limits
            .request_bytes
            .is_some_and(|max| prompt.len() > max)
        {
            return Err(fail("Claude Code request exceeds byte limit"));
        }
        stream::start(
            &self.executable,
            &profile.model,
            prompt,
            self.limits,
            cancellation,
        )
    }
}

fn fail(message: impl Into<String>) -> Failure {
    Failure::application_message(message)
}
