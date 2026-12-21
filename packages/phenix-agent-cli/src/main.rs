//! Native launcher selects independent frontends and host composition.
use clap::Parser;
use phenix_agent::{
    AgentEvent,
    conversation::Conversation,
    frontend::TurnLimits,
    harness::{self, Composition, Environment},
    local::{FILES, READ_TEXT, ReadableFiles, read_text},
    mock::MockModel,
    model::{
        fake::{self, FakeArguments},
        selection::ModelSelection,
    },
    tools::Tool,
};
mod advanced;
mod binding;
use advanced::ChatTools;
mod credentials;
mod management;
mod options;
mod providers;
mod recovery;
mod sessions;
use phenix_graph::{ResourceGrant, ValidatedResourceSet};
use phenix_provider::{
    AccountId, AccountIdentity, CredentialVerification, Limits, ProviderFactory, ProviderInstance,
};
use phenix_provider_json::Codecs;
use sessions::{Binding, history, open as open_history};
use std::{
    collections::BTreeMap,
    error::Error,
    fs::File,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
};

fn fake_model(profile: &str) -> binding::Model {
    binding::Model {
        provider_id: "fake".into(),
        connection_id: String::new(),
        protocol_id: String::new(),
        model_id: profile.into(),
    }
}

fn fixture_tools() -> Environment {
    Environment::new().with_tool(Tool::new("repeat", |args: FakeArguments| {
        if !(0..=16).contains(&args.count) {
            return Err("invalid repeat count".into());
        }
        Ok(args.text.repeat(args.count as usize))
    }))
}

fn run_acp(
    profile: &str,
    root: Option<&Path>,
    limits: TurnLimits,
    identity: &options::SessionIdentityArgs,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let advanced = match profile {
        "local" => false,
        "advanced" => true,
        _ => return Err(io::Error::other("unknown fake composition profile").into()),
    };
    let _lock = root.map(lock_session_root).transpose()?;
    let files = LocalFiles::default();
    phenix_frontend_acp::serve(
        root.is_some(),
        |cwd| Ok(files.workspace_key(Some(cwd), identity.workspace_id.as_deref())?),
        |action, id, workspace| {
            let conversation = match root {
                Some(root) => {
                    let binding = Binding::new(id, workspace.into(), fake_model(profile), &files);
                    session_history(root, action, id, &binding, identity.adopt_unbound_session)?
                }
                None => open_history(":memory:")?.1,
            };
            let additional = if advanced {
                BTreeMap::from([("reference".into(), fixture_tools())])
            } else {
                BTreeMap::new()
            };
            let host = harness::compose(
                |context| {
                    fake::tool_roundtrip(
                        conversation.context(context.clone()),
                        if advanced { "reference" } else { "local" },
                    )
                },
                fixture_tools(),
                additional,
                Composition {
                    extensions: vec![conversation.extension(), phenix_frontend_acp::extension()],
                    ..Default::default()
                },
            )?;
            Ok(phenix_frontend_acp::Session::new(
                host,
                conversation,
                limits,
            ))
        },
    )
}

/// Launcher-owned file grants. The model only receives alias names and the
/// read-only capability; neither the model nor ACP may open a path.
#[derive(Default)]
struct LocalFiles {
    files: BTreeMap<String, String>,
    file_grant: Option<ResourceGrant>,
    workspace: Option<File>,
    writable: bool,
    commands: BTreeMap<String, Vec<String>>,
}

/// Validate the same opened object that the tool will use. An explicit file
/// alias may follow a symlink; a workspace root may not.
fn open_grant(path: &Path, directory: bool) -> io::Result<File> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK;
        if directory {
            flags |= OFlags::DIRECTORY | OFlags::NOFOLLOW;
        }
        File::from(open(path, flags, Mode::empty())?)
    };
    #[cfg(not(unix))]
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if directory && !metadata.is_dir() {
        return Err(io::Error::other("workspace root must be a directory"));
    }
    if !directory && !metadata.is_file() {
        return Err(io::Error::other("file grant must target a regular file"));
    }
    Ok(file)
}

impl LocalFiles {
    fn parse(specs: &[String]) -> io::Result<Self> {
        let mut files = BTreeMap::new();
        let mut opened = BTreeMap::new();
        let mut workspace = None;
        let mut writable = false;
        let mut commands = BTreeMap::new();
        for spec in specs {
            let (alias, path) = spec
                .split_once('=')
                .ok_or_else(|| io::Error::other("expected file alias or workspace grant"))?;
            if let Some(name) = alias.strip_prefix("command:") {
                let argv: Vec<String> = serde_json::from_str(path).map_err(io::Error::other)?;
                if commands.insert(name.to_owned(), argv).is_some() {
                    return Err(io::Error::other("duplicate command alias"));
                }
                continue;
            }
            if matches!(alias, "workspace" | "workspace-write") {
                if !Path::new(path).is_absolute() || workspace.is_some() {
                    return Err(io::Error::other("invalid or duplicate workspace root"));
                }
                workspace = Some(open_grant(Path::new(path), true)?);
                writable = alias == "workspace-write";
                continue;
            }
            if alias.is_empty()
                || alias.len() > 64
                || !alias
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                || !Path::new(path).is_absolute()
                || files.contains_key(alias)
                || files.len() >= 32
            {
                return Err(io::Error::other("invalid or duplicate file grant"));
            }
            let path = Path::new(path);
            let file = open_grant(path, false)?;
            let identity = sessions::file_key(&file, path)?;
            files.insert(alias.to_owned(), identity);
            opened.insert(alias.to_owned(), file);
        }
        if !commands.is_empty() && workspace.is_none() {
            return Err(io::Error::other(
                "command grants require an explicit workspace",
            ));
        }
        Ok(Self {
            files,
            file_grant: (!opened.is_empty())
                .then(|| ResourceGrant::new(FILES, ReadableFiles::new(opened, 128 * 1024))),
            workspace,
            writable,
            commands,
        })
    }

    fn environment(&self) -> Result<Environment, Box<dyn Error + Send + Sync>> {
        let mut environment = Environment::new();
        if let Some(root) = &self.workspace {
            environment = workspace_environment(environment, root, self.writable)?;
            if !self.commands.is_empty() {
                environment = command_environment(environment, root, &self.commands)?;
            }
        }
        let Some(grant) = &self.file_grant else {
            return Ok(environment);
        };
        let resources = ValidatedResourceSet::try_new(vec![grant.clone()])?;
        let names = self.files.keys().cloned().collect::<Vec<_>>().join(", ");
        let tool = read_text().description(format!(
            "Read UTF-8 text from a granted alias. Available aliases: {names}"
        ));
        Ok(environment.with_plugin(
            "phenix-tools.env.local.files",
            tool,
            BTreeMap::from([(READ_TEXT.into(), resources)]),
        ))
    }

    fn codecs(&self) -> Result<Codecs, Box<dyn Error + Send + Sync>> {
        let mut codecs = Codecs::new();
        if !self.files.is_empty() || self.workspace.is_some() {
            codecs.register(phenix_provider_json::text())?;
        }
        #[cfg(target_os = "linux")]
        if self.writable {
            codecs.register(workspace_edit_codec())?;
            codecs.register(workspace_create_codec())?;
        }
        Ok(codecs)
    }
}

#[cfg(target_os = "linux")]
fn workspace_environment(
    environment: Environment,
    root: &File,
    writable: bool,
) -> Result<Environment, Box<dyn Error + Send + Sync>> {
    use phenix_agent::local::workspace::{LIST, READ, ReadWorkspace, WORKSPACE, Workspace};
    let workspace = Workspace::new(root.try_clone()?).map_err(io::Error::other)?;
    let resources = ValidatedResourceSet::try_new(vec![ResourceGrant::new(WORKSPACE, workspace)])?;
    let environment = environment.with_plugin(
        "phenix-tools.env.local.workspace",
        ReadWorkspace,
        BTreeMap::from([(READ.into(), resources.clone()), (LIST.into(), resources)]),
    );
    if !writable {
        return Ok(environment);
    }
    use phenix_agent::local::workspace::edit::{
        CREATE, EDIT, EditableWorkspace, WRITABLE, create_tool, edit_tool,
    };
    let editable = EditableWorkspace::new(root.try_clone()?).map_err(io::Error::other)?;
    let resources = ValidatedResourceSet::try_new(vec![ResourceGrant::new(WRITABLE, editable)])?;
    Ok(environment
        .with_plugin(
            "phenix-tools.env.local.workspace-edit",
            edit_tool(),
            BTreeMap::from([(EDIT.into(), resources.clone())]),
        )
        .with_plugin(
            "phenix-tools.env.local.workspace-create",
            create_tool(),
            BTreeMap::from([(CREATE.into(), resources)]),
        ))
}

#[cfg(not(target_os = "linux"))]
fn workspace_environment(
    _: Environment,
    _: &File,
    _: bool,
) -> Result<Environment, Box<dyn Error + Send + Sync>> {
    Err(io::Error::other("workspace grants require Linux openat2").into())
}

#[cfg(target_os = "linux")]
fn workspace_edit_codec() -> phenix_provider_json::Codec {
    use phenix_agent::local::workspace::edit::Edit;
    use serde_json::{Value, json};
    phenix_provider_json::Codec::new::<Edit>(
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "old": {"type": "string"},
                "new": {"type": "string"}
            },
            "required": ["path", "old", "new"],
            "additionalProperties": false
        }),
        |value: Value| {
            let field = |name: &str| {
                value[name].as_str().map(str::to_owned).ok_or_else(|| {
                    phenix_graph::Failure::application_message("invalid workspace edit arguments")
                })
            };
            if value.as_object().is_none_or(|object| object.len() != 3) {
                return Err(phenix_graph::Failure::application_message(
                    "invalid workspace edit arguments",
                ));
            }
            Ok(Edit {
                path: field("path")?,
                old: field("old")?,
                new: field("new")?,
            })
        },
        |edit| Ok(json!({"path": edit.path, "old": edit.old, "new": edit.new})),
    )
}

#[cfg(target_os = "linux")]
fn command_environment(
    environment: Environment,
    root: &File,
    aliases: &BTreeMap<String, Vec<String>>,
) -> Result<Environment, Box<dyn Error + Send + Sync>> {
    use phenix_agent::local::command::{COMMANDS, Commands, RUN, run_tool};
    let commands = Commands::new(
        root.try_clone()?,
        aliases.clone(),
        std::time::Duration::from_secs(60),
    )
    .map_err(io::Error::other)?;
    let names = aliases.keys().cloned().collect::<Vec<_>>().join(", ");
    let resources = ValidatedResourceSet::try_new(vec![ResourceGrant::new(COMMANDS, commands)])?;
    Ok(environment.with_plugin(
        "phenix-tools.env.local.commands",
        run_tool().description(format!("Run an approved fixed command. Aliases: {names}")),
        BTreeMap::from([(RUN.into(), resources)]),
    ))
}

#[cfg(not(target_os = "linux"))]
fn command_environment(
    _: Environment,
    _: &File,
    _: &BTreeMap<String, Vec<String>>,
) -> Result<Environment, Box<dyn Error + Send + Sync>> {
    Err(io::Error::other("command grants require Linux").into())
}

#[cfg(target_os = "linux")]
fn workspace_create_codec() -> phenix_provider_json::Codec {
    use phenix_agent::local::workspace::edit::Create;
    use serde_json::json;
    phenix_provider_json::Codec::new::<Create>(
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "text": {"type": "string"}
            },
            "required": ["path", "text"],
            "additionalProperties": false
        }),
        |value| {
            let failure = || phenix_graph::Failure::application_message("invalid create arguments");
            if value.as_object().is_none_or(|object| object.len() != 2) {
                return Err(failure());
            }
            Ok(Create {
                path: value["path"].as_str().ok_or_else(failure)?.to_owned(),
                text: value["text"].as_str().ok_or_else(failure)?.to_owned(),
            })
        },
        |args| Ok(json!({"path": args.path, "text": args.text})),
    )
}

fn run_acp_read_fixture(
    files: LocalFiles,
    limits: TurnLimits,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    phenix_frontend_acp::serve(
        false,
        |cwd| Ok(files.workspace_key(Some(cwd), None)?),
        |_, _, _| {
            let conversation = open_history(":memory:")?.1;
            let local = files.environment()?;
            let host = harness::compose(
                |context| MockModel {
                    tool_by_prompt: files
                        .files
                        .keys()
                        .map(|alias| (alias.clone(), READ_TEXT.into()))
                        .chain(std::iter::once(("missing".into(), READ_TEXT.into())))
                        .collect(),
                    available_tools: context.tools["local"].clone(),
                    ..Default::default()
                },
                local,
                BTreeMap::new(),
                Composition {
                    extensions: vec![conversation.extension(), phenix_frontend_acp::extension()],
                    ..Default::default()
                },
            )?;
            Ok(phenix_frontend_acp::Session::new(
                host,
                conversation,
                limits,
            ))
        },
    )
}

fn authorize_provider(
    factory: &ProviderFactory,
    source: &str,
) -> Result<ProviderInstance, Box<dyn Error + Send + Sync>> {
    let account = AccountIdentity {
        id: AccountId::generate(),
        label: None,
    };
    if source == "anonymous" {
        Ok(factory.authorize_anonymous(providers::plugins(), account)?)
    } else {
        Ok(factory.authorize(providers::plugins(), account, credentials::source(source)?)?)
    }
}

fn chat_host(
    instance: &ProviderInstance,
    conversation: &Conversation,
    protocol: &str,
    model: &str,
    tools: ChatTools,
    composition: Composition,
    provider_limits: Limits,
) -> Result<phenix_kernel::host::KernelHost, Box<dyn Error + Send + Sync>> {
    let owner = instance.plugin_id().to_owned();
    let ChatTools {
        local,
        additional,
        codecs,
        context_turns,
    } = tools;
    let models = harness::Models::new().try_with_provider(owner.clone(), |context| {
        instance
            .model(
                providers::plugins(),
                protocol,
                model,
                advanced::context(conversation.context(context.clone()), context_turns),
                codecs,
                provider_limits,
            )
            .map_err(Into::into)
    });
    harness::compose_selected(
        models,
        ModelSelection {
            offer: Some(phenix_kernel::Key::new(owner, "model")),
            ..Default::default()
        },
        local,
        additional,
        composition,
    )
}

/// Exclusive launcher ownership prevents two ACP processes executing tools
/// against the same history. The OS releases the lock on process exit.
#[cfg(unix)]
fn lock_session_root(root: &Path) -> io::Result<File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let metadata = std::fs::symlink_metadata(root)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("session root must be a private directory"));
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(root.join(".owner"))?;
    file.try_lock().map_err(io::Error::other)?;
    Ok(file)
}

#[cfg(not(unix))]
fn lock_session_root(_: &Path) -> io::Result<File> {
    Err(io::Error::other("private session storage requires Unix"))
}

fn session_history(
    root: &Path,
    action: phenix_frontend_acp::SessionAction,
    id: &str,
    binding: &Binding,
    adopt: bool,
) -> Result<Conversation, Box<dyn Error + Send + Sync>> {
    history(&session_database(root, action, id)?, binding, adopt)
}

#[cfg(unix)]
fn session_database(
    root: &Path,
    action: phenix_frontend_acp::SessionAction,
    id: &str,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    use phenix_frontend_acp::SessionAction;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !id.starts_with("s-")
        || id.len() <= 2
        || id.len() > 96
        || !id[2..].bytes().all(|b| b.is_ascii_digit() || b == b'-')
    {
        return Err(io::Error::other("invalid session identity").into());
    }
    let directory = root.join(id);
    if action == SessionAction::Create {
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
    }
    let metadata = std::fs::symlink_metadata(&directory)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("session directory is not private").into());
    }
    let database = directory.join("conversation.sqlite");
    if action == SessionAction::Load {
        let metadata = std::fs::symlink_metadata(&database)?;
        if !metadata.is_file() {
            return Err(io::Error::other("invalid session database").into());
        }
    }
    database
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::other("non-UTF8 session path").into())
}

#[cfg(not(unix))]
fn session_database(
    _: &Path,
    _: phenix_frontend_acp::SessionAction,
    _: &str,
) -> Result<String, Box<dyn Error + Send + Sync>> {
    Err(io::Error::other("private session storage requires Unix").into())
}

fn run_acp_chat(
    instance: ProviderInstance,
    root: &Path,
    model: binding::Model,
    files: LocalFiles,
    limits: TurnLimits,
    provider_limits: Limits,
    identity: &options::SessionIdentityArgs,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let _lock = lock_session_root(root)?;
    phenix_frontend_acp::serve(
        true,
        |cwd| Ok(files.workspace_key(Some(cwd), identity.workspace_id.as_deref())?),
        |action, id, workspace| {
            let binding = Binding::new(id, workspace.into(), model.clone(), &files);
            let conversation =
                session_history(root, action, id, &binding, identity.adopt_unbound_session)?;
            let host = chat_host(
                &instance,
                &conversation,
                &model.protocol_id,
                &model.model_id,
                ChatTools::basic(&files)?,
                Composition {
                    extensions: vec![conversation.extension(), phenix_frontend_acp::extension()],
                    ..Default::default()
                },
                provider_limits,
            )?;
            Ok(
                phenix_frontend_acp::Session::new(host, conversation, limits)
                    .with_unavailability_check(upstream_unavailable),
            )
        },
    )
}

fn select_provider(
    provider: &str,
    connection: &str,
) -> Result<ProviderFactory, Box<dyn Error + Send + Sync>> {
    if provider == "openai" && connection == phenix_provider_openai::chatgpt::CONNECTION {
        return Err(
            io::Error::other("ChatGPT requires browser sign-in through managed ACP").into(),
        );
    }
    providers::select(provider, connection)
        .ok_or_else(|| io::Error::other("unknown provider or connection").into())
}

fn require_protocol(factory: &ProviderFactory, protocol: &str) -> io::Result<()> {
    if factory.protocol_ids().any(|id| id == protocol) {
        Ok(())
    } else {
        Err(io::Error::other("unknown connection protocol"))
    }
}

fn run(cli: options::Cli) -> Result<(), Box<dyn Error + Send + Sync>> {
    use options::{Command, CredentialCommand, ProviderCommand};
    match cli.command {
        Command::Run(args) => run_agent(*args),
        Command::Recovery { command } => recovery::run(command),
        Command::Credential { command } => match command {
            CredentialCommand::Save { source } => credentials::manage("save", &source),
            CredentialCommand::Clear { source } => credentials::manage("clear", &source),
        },
        Command::Provider { command } => match command {
            ProviderCommand::List { details } => {
                if details {
                    println!("{}", providers::descriptions()?);
                } else {
                    println!("{}", serde_json::to_string(&providers::ids())?);
                }
                Ok(())
            }
            ProviderCommand::Authenticate { selection, limits } => {
                let limits = limits.limits()?;
                let factory = select_provider(&selection.provider, &selection.connection)?;
                let result = credentials::enroll_at(
                    providers::plugins(),
                    &factory,
                    AccountIdentity {
                        id: AccountId::generate(),
                        label: None,
                    },
                    &selection.credential,
                    limits,
                )?;
                match result {
                    CredentialVerification::Accepted => {
                        println!("accepted");
                        Ok(())
                    }
                    CredentialVerification::Rejected => {
                        Err(io::Error::other("provider rejected credential; slot unchanged").into())
                    }
                    CredentialVerification::Unsupported => Err(io::Error::other(
                        "provider does not support verified key enrollment; slot unchanged",
                    )
                    .into()),
                }
            }
            ProviderCommand::Verify { selection, limits } => {
                let limits = limits.limits()?;
                let factory = select_provider(&selection.provider, &selection.connection)?;
                let instance = authorize_provider(&factory, &selection.credential)?;
                match instance.verify_credentials(providers::plugins(), limits, || false)? {
                    CredentialVerification::Accepted => {
                        println!("accepted");
                        Ok(())
                    }
                    CredentialVerification::Rejected => {
                        Err(io::Error::other("provider rejected credential").into())
                    }
                    CredentialVerification::Unsupported => Err(io::Error::other(
                        "provider has no credential verification method",
                    )
                    .into()),
                }
            }
            ProviderCommand::Models {
                selection,
                protocol,
                limits,
            } => {
                let limits = limits.limits()?;
                let factory = select_provider(&selection.provider, &selection.connection)?;
                require_protocol(&factory, &protocol)?;
                let instance = authorize_provider(&factory, &selection.credential)?;
                let catalog =
                    instance.discover(providers::plugins(), &protocol, limits, || false)?;
                println!(
                    "{}",
                    serde_json::json!({
                        "plugin": catalog.plugin,
                        "revision": catalog.revision,
                        "provider": catalog.provider,
                        "connection": catalog.connection,
                        "protocol": catalog.protocol,
                        "models": catalog.models,
                    })
                );
                Ok(())
            }
        },
    }
}

fn run_agent(args: options::RunArgs) -> Result<(), Box<dyn Error + Send + Sync>> {
    let limits = TurnLimits::from(&args.turn);
    let provider_limits = args.provider_limits.limits()?;
    let grants = args.grants.specs()?;
    let identity = &args.identity;
    if (identity.workspace_id.is_some() || identity.adopt_unbound_session)
        && (args.ephemeral || args.database.as_deref() == Some(":memory:"))
    {
        return Err(io::Error::other("session identity options require durable storage").into());
    }
    let advanced = args.profile == "advanced" && args.provider.is_none();
    if args.profile == "managed" || advanced {
        if identity.workspace_id.is_some() || identity.adopt_unbound_session {
            return Err(io::Error::other(
                "managed ACP requires its own project and account binding",
            )
            .into());
        }
        let project = if advanced {
            if args.session_root.is_none() {
                return Err(io::Error::other("Advanced requires a private session root").into());
            }
            Some(advanced::project(&grants)?)
        } else {
            None
        };
        if args.frontend != "acp"
            || args.provider.is_some()
            || args.connection.is_some()
            || args.protocol.is_some()
            || args.model.is_some()
            || args.credential.is_some()
            || args.database.is_some()
            || args.ephemeral
            || (!advanced && !grants.is_empty())
        {
            return Err(io::Error::other(
                "managed ACP accepts account grants, not a preselected model or local tool grants",
            )
            .into());
        }
        let backend = args.credential_store.as_deref();
        let mut accounts = args.grant_account;
        // A rotating browser registration requires one stable, locked owner.
        if accounts
            .iter()
            .any(|grant| grant.starts_with("openai/chatgpt/"))
        {
            return Err(io::Error::other(
                "use --grant-provider openai/chatgpt with a private session root",
            )
            .into());
        }
        let root = args.session_root.as_deref().map(PathBuf::from);
        let _lock = root.as_deref().map(lock_session_root).transpose()?;
        if !args.grant_provider.is_empty() {
            if backend != Some("keyring") {
                return Err(io::Error::other("managed accounts require keyring").into());
            }
            let root = root.as_deref().ok_or_else(|| {
                io::Error::other("provider provisioning requires a private session root")
            })?;
            accounts.extend(management::provision_accounts(root, &args.grant_provider)?);
        }
        let mut management = management::Host::new(
            backend,
            &accounts,
            &args.grant_anonymous_model,
            provider_limits,
        )?;
        if let Some(root) = root {
            management.enable_sessions(root, limits, project);
        }
        return phenix_frontend_acp::serve_with_management(
            management.can_resume(),
            &mut management,
        );
    }
    if args.credential_store.is_some()
        || !args.grant_account.is_empty()
        || !args.grant_provider.is_empty()
        || !args.grant_anonymous_model.is_empty()
    {
        return Err(io::Error::other("account grants require managed ACP").into());
    }
    let provider = args
        .provider
        .as_deref()
        .ok_or_else(|| io::Error::other("run requires --provider"))?;
    let terminal = match args.frontend.as_str() {
        "terminal" if args.database.is_some() && args.session_root.is_none() && !args.ephemeral => {
            true
        }
        "acp" if args.database.is_none() && (args.session_root.is_some() || args.ephemeral) => {
            false
        }
        _ => {
            return Err(io::Error::other(
                "terminal requires --database; ACP requires --session-root or --ephemeral",
            )
            .into());
        }
    };

    if provider == "fake" {
        if args.connection.is_some()
            || args.protocol.is_some()
            || args.model.is_some()
            || args.credential.is_some()
            || !args.provider_limits.is_empty()
        {
            return Err(
                io::Error::other("fake provider does not accept remote provider options").into(),
            );
        }
        if args.profile == "advanced" && !terminal && args.ephemeral && !grants.is_empty() {
            return advanced::fixture(advanced::project(&grants)?, limits);
        }
        if args.profile == "read-fixture" && !terminal && args.ephemeral {
            return run_acp_read_fixture(LocalFiles::parse(&grants)?, limits);
        }
        if !matches!(args.profile.as_str(), "local" | "advanced") || !grants.is_empty() {
            return Err(io::Error::other("invalid fake composition or grant").into());
        }
        if !terminal {
            return run_acp(
                &args.profile,
                args.session_root.as_deref().map(Path::new),
                limits,
                identity,
            );
        }
        let conversation =
            terminal_history(&args, fake_model(&args.profile), &LocalFiles::default())?;
        let advanced = args.profile == "advanced";
        let additional = if advanced {
            BTreeMap::from([("reference".into(), fixture_tools())])
        } else {
            BTreeMap::new()
        };
        let host = harness::compose(
            |context| {
                fake::tool_roundtrip(
                    conversation.context(context.clone()),
                    if advanced { "reference" } else { "local" },
                )
            },
            fixture_tools(),
            additional,
            Composition {
                extensions: vec![conversation.extension()],
                ..Default::default()
            },
        )?;
        return run_terminal(conversation, host, limits);
    }

    if args.profile != "local" || args.ephemeral {
        return Err(io::Error::other(
            "remote provider requires local composition and explicit storage",
        )
        .into());
    }
    let connection = args
        .connection
        .as_deref()
        .ok_or_else(|| io::Error::other("remote provider requires --connection"))?;
    let model = args
        .model
        .as_deref()
        .filter(|model| !model.trim().is_empty())
        .ok_or_else(|| io::Error::other("remote provider requires --model"))?;
    let protocol = args
        .protocol
        .as_deref()
        .ok_or_else(|| io::Error::other("remote provider requires --protocol"))?;
    let credential = args
        .credential
        .as_deref()
        .ok_or_else(|| io::Error::other("remote provider requires --credential"))?;
    let factory = select_provider(provider, connection)?;
    require_protocol(&factory, protocol)?;
    let instance = authorize_provider(&factory, credential)?;
    let files = LocalFiles::parse(&grants)?;
    let model = binding::Model {
        provider_id: provider.into(),
        connection_id: connection.into(),
        protocol_id: protocol.into(),
        model_id: model.into(),
    };
    if !terminal {
        return run_acp_chat(
            instance,
            Path::new(
                args.session_root
                    .as_deref()
                    .expect("validated session root"),
            ),
            model,
            files,
            limits,
            provider_limits,
            identity,
        );
    }

    let conversation = terminal_history(&args, model.clone(), &files)?;
    let host = chat_host(
        &instance,
        &conversation,
        &model.protocol_id,
        &model.model_id,
        ChatTools::basic(&files)?,
        Composition {
            extensions: vec![conversation.extension()],
            ..Default::default()
        },
        provider_limits,
    )?;
    run_terminal(conversation, host, limits)
}

fn terminal_history(
    args: &options::RunArgs,
    model: binding::Model,
    files: &LocalFiles,
) -> Result<Conversation, Box<dyn Error + Send + Sync>> {
    let path = args.database.as_deref().expect("validated database");
    if path == ":memory:" {
        return Ok(open_history(path)?.1);
    }
    let workspace = files.workspace_key(None, args.identity.workspace_id.as_deref())?;
    let binding = Binding::new("native", workspace, model, files);
    history(path, &binding, args.identity.adopt_unbound_session)
}

fn run_terminal(
    conversation: Conversation,
    host: phenix_kernel::host::KernelHost,
    limits: TurnLimits,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let generation = host
        .active()
        .ok_or_else(|| io::Error::other("no published agent generation"))?;
    let input = io::stdin().lock();
    let mut output = io::stdout().lock();
    for line in input.lines() {
        let prompt = line?;
        if prompt.is_empty() {
            continue;
        }
        let mut write_result = Ok(());
        conversation.run_turn(&generation, prompt, limits, |event| {
            if let AgentEvent::Delta(text) = event
                && write_result.is_ok()
            {
                write_result = output
                    .write_all(text.as_bytes())
                    .and_then(|()| output.flush());
            }
        })?;
        write_result?;
        // A newline denotes a successfully settled and committed turn.
        writeln!(output)?;
        output.flush()?;
    }
    Ok(())
}

/// Preserve structured upstream evidence through the graph and frontend.
/// Cleanup failures always win over an inconclusive remote observation.
fn upstream_unavailable(mut error: &(dyn Error + 'static)) -> bool {
    loop {
        if error.is::<phenix_agent::frontend::TurnFailure>()
            || error
                .downcast_ref::<phenix_graph::Failure>()
                .is_some_and(|failure| !failure.cleanup().is_empty())
        {
            return false;
        }
        if let Some(transport) =
            error.downcast_ref::<phenix_provider_sse::Error<phenix_graph::Failure>>()
        {
            return transport.upstream_unavailable();
        }
        match error.source() {
            Some(source) => error = source,
            None => return false,
        }
    }
}

fn main() -> std::process::ExitCode {
    match run(options::Cli::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            if upstream_unavailable(error.as_ref()) {
                std::process::ExitCode::from(75)
            } else {
                std::process::ExitCode::FAILURE
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{Binding, LocalFiles, fake_model, lock_session_root, session_history};
    use phenix_frontend_acp::SessionAction;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    #[test]
    fn live_failure_classification_uses_typed_cause_not_error_text() {
        use phenix_graph::Failure;
        use phenix_provider_sse::Error;
        let unavailable = Failure::external("remote failed", Error::<Failure>::Status(503));
        assert!(super::upstream_unavailable(&unavailable));
        assert!(!super::upstream_unavailable(&Failure::application_message(
            "HTTP status 503"
        )));
        let malformed = Failure::external("remote failed", Error::<Failure>::ContentType);
        assert!(!super::upstream_unavailable(&malformed));
        let cleanup = unavailable.with_cleanup(Failure::application_message("cleanup failed"));
        assert!(!super::upstream_unavailable(&cleanup));
    }

    #[test]
    fn acp_session_storage_refuses_shared_roots_and_isolates_sessions() {
        let root =
            std::env::temp_dir().join(format!("phenix-acp-private-test-{}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let lock = lock_session_root(&root).unwrap();
        assert!(lock_session_root(&root).is_err());
        let session_history = |root: &std::path::Path, action, id: &str| {
            let binding = Binding::new(
                id,
                "project:one".into(),
                fake_model("local"),
                &LocalFiles::default(),
            );
            session_history(root, action, id, &binding, false)
        };
        assert!(session_history(&root, SessionAction::Load, "s-1").is_err());
        assert!(session_history(&root, SessionAction::Create, "../escape").is_err());
        session_history(&root, SessionAction::Create, "s-1").unwrap();
        session_history(&root, SessionAction::Create, "s-2").unwrap();
        assert!(session_history(&root, SessionAction::Create, "s-1").is_err());
        assert!(session_history(&root, SessionAction::Load, "s-1").is_ok());
        drop(lock);
        assert!(lock_session_root(&root).is_ok());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(lock_session_root(&root).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod workspace_tests {
    use super::*;
    use phenix_agent::{
        ToolValue,
        frontend::run_turn,
        local::workspace::{
            READ,
            edit::{EDIT, Edit},
        },
    };

    #[test]
    fn granted_root_identity_and_write_authority_survive_session_composition() {
        let root =
            std::env::temp_dir().join(format!("phenix-cli-workspace-{}", std::process::id()));
        let moved = root.with_extension("moved");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("source"), "original").unwrap();
        let read = LocalFiles::parse(&[format!("workspace={}", root.display())]).unwrap();
        let write = LocalFiles::parse(&[format!("workspace-write={}", root.display())]).unwrap();
        let link = root.join("alias");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert!(LocalFiles::parse(&[format!("workspace={}", link.display())]).is_err());
        assert_eq!(
            read.workspace_key(Some(&link), None).unwrap(),
            read.workspace_key(Some(&root), None).unwrap()
        );
        assert!(
            read.workspace_key(Some(&root.join("source")), None)
                .is_err()
        );
        assert!(LocalFiles::parse(&[format!("note={}/source", link.display())]).is_ok());
        std::fs::rename(&root, &moved).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("source"), "ungranted").unwrap();

        for (grants, writable) in [(&read, false), (&write, true)] {
            let host = harness::compose(
                |context| {
                    let tools = &context.tools["local"];
                    assert_eq!(tools.contains_key(EDIT), writable);
                    assert_eq!(tools.contains_key("workspace-create"), writable);
                    assert!(tools.contains_key(READ));
                    grants.codecs().unwrap().bind(&context.tools).unwrap();
                    MockModel {
                        tool_by_prompt: [
                            ("read".into(), READ.into()),
                            ("edit".into(), EDIT.into()),
                        ]
                        .into(),
                        arguments_by_prompt: [
                            ("read".into(), "source".into()),
                            (
                                "edit".into(),
                                ToolValue::new(&Edit {
                                    path: "source".into(),
                                    old: "original".into(),
                                    new: "edited".into(),
                                }),
                            ),
                        ]
                        .into(),
                        ..Default::default()
                    }
                },
                grants.environment().unwrap(),
                BTreeMap::new(),
                Composition::default(),
            )
            .unwrap();
            let generation = host.active().unwrap();
            let run = |prompt: &str| {
                let mut events = Vec::new();
                run_turn(&generation, prompt.into(), Default::default(), |event| {
                    events.push(event.clone())
                })
                .unwrap();
                events
            };
            assert!(run("read").contains(&AgentEvent::Delta("original".into())));
            let events = run("edit");
            if writable {
                assert!(events.contains(&AgentEvent::Delta("Replaced one exact match".into())));
                assert!(run("read").contains(&AgentEvent::Delta("edited".into())));
            } else {
                assert!(
                    events.contains(&AgentEvent::Delta("tool failed: tool unavailable: ".into()))
                );
            }
        }
        assert_eq!(
            std::fs::read_to_string(root.join("source")).unwrap(),
            "ungranted"
        );
        assert_eq!(
            std::fs::read_to_string(moved.join("source")).unwrap(),
            "edited"
        );
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(moved).unwrap();
    }

    #[test]
    fn edit_codec_round_trips_native_arguments_and_rejects_extra_fields() {
        use serde_json::json;
        let codec = workspace_edit_codec();
        let value = json!({"path": "source", "old": "α", "new": "β"});
        let native = codec.decode(value.clone()).unwrap();
        assert_eq!(codec.encode(&native).unwrap(), value);
        assert!(
            codec
                .decode(json!({"path": "source", "old": "α", "new": 1}))
                .is_err()
        );
        assert!(
            codec
                .decode(json!({"path": "source", "old": "α", "new": "β", "extra": true}))
                .is_err()
        );
    }
}
