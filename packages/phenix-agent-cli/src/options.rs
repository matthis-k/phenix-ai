//! Typed launcher grammar. The host resolves plugin identities and grants.
use clap::{Args, Parser, Subcommand};
use phenix_agent::frontend::TurnLimits;
use phenix_provider::Limits;
use std::{io, time::Duration};

#[derive(Parser)]
#[command(
    name = "phenix-agent",
    version,
    about = "Compose and run a Phenix AI agent"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Start a composed agent.
    Run(Box<RunArgs>),
    /// Inspect provider declarations and remote observations.
    Provider {
        #[command(subcommand)]
        command: ProviderCommand,
    },
    /// Manage explicitly selected secret slots.
    Credential {
        #[command(subcommand)]
        command: CredentialCommand,
    },
    /// Inspect or acknowledge interrupted durable attempts.
    Recovery {
        #[command(subcommand)]
        command: RecoveryCommand,
    },
}

#[derive(Args)]
pub struct RunArgs {
    /// Frontend identity (terminal or acp).
    #[arg(long)]
    pub frontend: String,
    /// Host composition profile (local, managed, advanced or read-fixture).
    #[arg(long)]
    pub profile: String,
    /// Provider identity; omit for managed or advanced ACP with model selection.
    #[arg(long)]
    pub provider: Option<String>,
    /// Host-granted account identity PROVIDER/CONNECTION/UUID[=LABEL].
    #[arg(long)]
    pub grant_account: Vec<String>,
    /// Provision a stable local account for this trusted PROVIDER/CONNECTION.
    #[arg(long)]
    pub grant_provider: Vec<String>,
    /// Allow one anonymous PROVIDER/CONNECTION/PROTOCOL/MODEL in managed ACP.
    #[arg(long, requires = "session_root")]
    pub grant_anonymous_model: Vec<String>,
    /// Where managed accounts keep secrets: auto, keyring or file.
    #[arg(long)]
    pub credential_store: Option<String>,
    /// Exact provider connection, required for remote providers.
    #[arg(long)]
    pub connection: Option<String>,
    /// Exact model protocol, required for remote providers.
    #[arg(long)]
    pub protocol: Option<String>,
    /// Exact remote model ID.
    #[arg(long)]
    pub model: Option<String>,
    /// Credential source, not a secret value.
    #[arg(long)]
    pub credential: Option<String>,
    /// Terminal database; :memory: selects ephemeral storage.
    #[arg(long, conflicts_with_all = ["session_root", "ephemeral"])]
    pub database: Option<String>,
    /// Private ACP session root.
    #[arg(long, conflicts_with = "ephemeral")]
    pub session_root: Option<String>,
    /// Ephemeral ACP fixture storage.
    #[arg(long)]
    pub ephemeral: bool,
    #[command(flatten)]
    pub identity: SessionIdentityArgs,
    #[command(flatten)]
    pub grants: Grants,
    #[command(flatten)]
    pub turn: TurnLimitArgs,
    #[command(flatten)]
    pub provider_limits: ProviderLimitArgs,
}

#[derive(Args, Default)]
pub struct SessionIdentityArgs {
    /// Stable host-selected workspace ID for a preselected durable session.
    #[arg(long, value_parser = workspace_id)]
    pub workspace_id: Option<String>,
    /// Bind an older populated journal after verifying its original configuration.
    #[arg(long)]
    pub adopt_unbound_session: bool,
}

fn workspace_id(value: &str) -> Result<String, &'static str> {
    if !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        Ok(value.into())
    } else {
        Err("expected 1 to 128 ASCII letters, digits, dots, hyphens or underscores")
    }
}

#[derive(Args)]
pub struct ProviderConnection {
    #[arg(long)]
    pub provider: String,
    #[arg(long)]
    pub connection: String,
    /// env:, file:, keyring: or explicitly anonymous.
    #[arg(long)]
    pub credential: String,
}

#[derive(Subcommand)]
pub enum ProviderCommand {
    /// List loaded provider identities.
    List {
        /// Include connection, protocol and verification support metadata.
        #[arg(long)]
        details: bool,
    },
    /// Verify a new key from stdin, then save to an explicit writable slot.
    Authenticate {
        #[command(flatten)]
        selection: ProviderConnection,
        #[command(flatten)]
        limits: ProviderLimitArgs,
    },
    /// Request a catalog observation for one protocol.
    Models {
        #[command(flatten)]
        selection: ProviderConnection,
        #[arg(long)]
        protocol: String,
        #[command(flatten)]
        limits: ProviderLimitArgs,
    },
    /// Verify a credential if the provider declares a verification method.
    Verify {
        #[command(flatten)]
        selection: ProviderConnection,
        #[command(flatten)]
        limits: ProviderLimitArgs,
    },
}

#[derive(Subcommand)]
pub enum CredentialCommand {
    /// Import exact secret bytes from stdin into a writable slot.
    Save {
        #[arg(long)]
        source: String,
    },
    /// Clear a writable secret slot.
    Clear {
        #[arg(long)]
        source: String,
    },
}

#[derive(Subcommand)]
pub enum RecoveryCommand {
    List {
        #[arg(long)]
        database: String,
    },
    Acknowledge {
        #[arg(long)]
        database: String,
        #[arg(long)]
        attempt: usize,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        note: String,
    },
}

#[derive(Args, Default)]
pub struct Grants {
    /// Grant a read-only workspace root.
    #[arg(long, conflicts_with = "workspace_write")]
    workspace: Option<String>,
    /// Grant a writable workspace root.
    #[arg(long)]
    workspace_write: Option<String>,
    /// Grant a file as ALIAS=/absolute/path (repeatable).
    #[arg(long, value_name = "ALIAS=PATH")]
    file: Vec<String>,
    /// Grant fixed executable arguments as ALIAS=JSON (repeatable).
    #[arg(long, value_name = "ALIAS=JSON")]
    command: Vec<String>,
}

impl Grants {
    pub fn specs(&self) -> io::Result<Vec<String>> {
        let mut specs = Vec::new();
        if let Some(path) = &self.workspace {
            specs.push(format!("workspace={path}"));
        }
        if let Some(path) = &self.workspace_write {
            specs.push(format!("workspace-write={path}"));
        }
        for file in &self.file {
            let (alias, _) = file
                .split_once('=')
                .ok_or_else(|| io::Error::other("expected file ALIAS=PATH"))?;
            // A file option must never become a write or command grant.
            if matches!(alias, "workspace" | "workspace-write") || alias.contains(':') {
                return Err(io::Error::other("reserved file alias"));
            }
            specs.push(file.clone());
        }
        for command in &self.command {
            specs.push(format!("command:{command}"));
        }
        Ok(specs)
    }
}

#[derive(Args, Default)]
pub struct TurnLimitArgs {
    #[arg(long)]
    max_output_bytes: Option<usize>,
    #[arg(long)]
    max_tool_calls: Option<usize>,
    #[arg(long)]
    max_jobs_without_progress: Option<usize>,
    #[arg(long)]
    max_jobs: Option<usize>,
}

impl From<&TurnLimitArgs> for TurnLimits {
    fn from(args: &TurnLimitArgs) -> Self {
        Self {
            max_output_bytes: args.max_output_bytes,
            max_tool_calls: args.max_tool_calls,
            max_jobs_without_progress: args.max_jobs_without_progress,
            max_jobs: args.max_jobs,
        }
    }
}

#[derive(Args, Default)]
pub struct ProviderLimitArgs {
    #[arg(long)]
    provider_max_tokens: Option<u32>,
    #[arg(long)]
    provider_request_bytes: Option<usize>,
    #[arg(long)]
    provider_response_bytes: Option<usize>,
    #[arg(long)]
    provider_timeout_seconds: Option<u64>,
}

impl ProviderLimitArgs {
    pub fn is_empty(&self) -> bool {
        self.provider_max_tokens.is_none()
            && self.provider_request_bytes.is_none()
            && self.provider_response_bytes.is_none()
            && self.provider_timeout_seconds.is_none()
    }

    pub fn limits(&self) -> io::Result<Limits> {
        if self.provider_max_tokens == Some(0)
            || self.provider_request_bytes == Some(0)
            || self.provider_response_bytes == Some(0)
            || self.provider_timeout_seconds == Some(0)
        {
            return Err(io::Error::other("provider limits must be positive"));
        }
        Ok(Limits {
            request_bytes: self.provider_request_bytes,
            response_bytes: self.provider_response_bytes,
            completion_tokens: self.provider_max_tokens,
            timeout: self.provider_timeout_seconds.map(Duration::from_secs),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn clap_contract_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn named_options_are_order_independent_and_limits_opt_in() {
        let cli = Cli::try_parse_from([
            "phenix-agent",
            "run",
            "--database",
            ":memory:",
            "--provider",
            "custom-provider",
            "--credential",
            "anonymous",
            "--frontend",
            "terminal",
            "--model",
            "any-model",
            "--profile",
            "local",
            "--connection",
            "custom-connection",
            "--protocol",
            "custom-protocol",
            "--max-tool-calls",
            "0",
        ])
        .unwrap();
        let Command::Run(args) = cli.command else {
            panic!("expected run");
        };
        assert_eq!(args.provider.as_deref(), Some("custom-provider"));
        assert_eq!(args.protocol.as_deref(), Some("custom-protocol"));
        let turn = TurnLimits::from(&args.turn);
        assert_eq!(turn.max_tool_calls, Some(0));
        assert_eq!(turn.max_jobs, None);
        assert!(args.provider_limits.is_empty());
    }

    #[test]
    fn old_positional_grammar_and_conflicting_grants_are_rejected() {
        assert!(Cli::try_parse_from(["phenix-agent", "fake", "local", ":memory:"]).is_err());
        assert!(
            Cli::try_parse_from([
                "phenix-agent",
                "run",
                "--frontend",
                "terminal",
                "--profile",
                "local",
                "--provider",
                "fake",
                "--database",
                ":memory:",
                "--workspace",
                "/a",
                "--workspace-write",
                "/b",
            ])
            .is_err()
        );
        let grants = Grants {
            file: vec!["workspace-write=/a".into()],
            ..Default::default()
        };
        assert!(grants.specs().is_err());
    }
}
