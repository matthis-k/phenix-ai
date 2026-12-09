//! Native launcher selects independent frontends and host composition.
use phenix_agent::{
    AgentEvent,
    conversation::{Conversation, ConversationCodec},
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
mod credentials;
mod options;
mod providers;
mod recovery;
use phenix_graph::{ResourceGrant, ValidatedResourceSet};
use phenix_provider::{
    AccountId, AccountIdentity, CredentialVerification, Limits, ProviderFactory, ProviderInstance,
};
use phenix_provider_json::Codecs;
use phenix_storage::{Address, Codec, Grant, Operation, Registry, Scope};
use std::{
    collections::BTreeMap,
    error::Error,
    fs::File,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
};

const USAGE: &str = "usage: phenix-agent fake <local|advanced> <database|:memory:>\n       phenix-agent <provider> local <database|:memory:> <model> <credential-source> [workspace=/absolute/root|workspace-write=/absolute/root] [alias=/absolute/file ...]\n       phenix-agent acp-fake <local|advanced> [private-directory]\n       phenix-agent acp-<provider> local <private-directory> <model> <credential-source> [workspace=/absolute/root|workspace-write=/absolute/root] [alias=/absolute/file ...]\n       phenix-agent acp-read-fixture <alias=/absolute/file ...>\n       phenix-agent providers\n       phenix-agent models <provider> <credential-source>\n       phenix-agent verify <provider> <credential-source>\n       phenix-agent credential <save|clear> <file:/absolute/slot|keyring:slot>\n       phenix-agent recovery list <database>\n       phenix-agent recovery acknowledge <database> <attempt> <revision> <review-note>";

fn history(path: &str) -> Result<Conversation, Box<dyn Error + Send + Sync>> {
    let registry = Registry::new();
    if path == ":memory:" {
        registry.mount_memory("conversation")?;
    } else {
        registry.mount_sqlite("conversation", std::path::Path::new(path))?;
    }
    let address = Address::parse("store://conversation/turns")?;
    registry.register(&address, ConversationCodec.schema())?;
    let session = registry.session([Grant::new(
        Scope::Dataset(address.clone()),
        [Operation::Read, Operation::Write],
    )]);
    Ok(Conversation::new(session, address, None, None))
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
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let advanced = match profile {
        "local" => false,
        "advanced" => true,
        _ => return Err(io::Error::other(USAGE).into()),
    };
    let _lock = root.map(lock_session_root).transpose()?;
    phenix_frontend_acp::serve(root.is_some(), move |action, id, _| {
        let conversation = match root {
            Some(root) => session_history(root, action, id)?,
            None => history(":memory:")?,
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
    })
}

/// Launcher-owned file grants. The model only receives alias names and the
/// read-only capability; neither the model nor ACP may open a path.
struct LocalFiles {
    files: BTreeMap<String, PathBuf>,
    workspace: Option<File>,
    writable: bool,
    commands: BTreeMap<String, Vec<String>>,
}

impl LocalFiles {
    fn parse(specs: &[String]) -> io::Result<Self> {
        let mut files = BTreeMap::new();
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
                if !std::fs::symlink_metadata(path)?.is_dir() {
                    return Err(io::Error::other("workspace root must be a real directory"));
                }
                let root = File::open(path)?;
                if !root.metadata()?.is_dir() {
                    return Err(io::Error::other("workspace root changed type"));
                }
                workspace = Some(root);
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
            files.insert(alias.to_owned(), PathBuf::from(path));
        }
        if !commands.is_empty() && workspace.is_none() {
            return Err(io::Error::other(
                "command grants require an explicit workspace",
            ));
        }
        Ok(Self {
            files,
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
        if self.files.is_empty() {
            return Ok(environment);
        }
        let mut opened = BTreeMap::new();
        for (alias, path) in &self.files {
            // The launcher configuration is trusted, but accidental special
            // files (devices, pipes and sockets) are not useful read grants.
            if !std::fs::metadata(path)?.is_file() {
                return Err(io::Error::other("file grant must target a regular file").into());
            }
            let file = File::open(path)?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::other("file grant changed type").into());
            }
            opened.insert(alias.clone(), file);
        }
        let resources = ValidatedResourceSet::try_new(vec![ResourceGrant::new(
            FILES,
            ReadableFiles::new(opened, 128 * 1024),
        )])?;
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
    phenix_frontend_acp::serve(false, move |_, _, _| {
        let conversation = history(":memory:")?;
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
    })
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
    model: &str,
    files: &LocalFiles,
    composition: Composition,
    provider_limits: Limits,
) -> Result<phenix_kernel::host::KernelHost, Box<dyn Error + Send + Sync>> {
    let owner = instance.plugin_id().to_owned();
    let environment = files.environment()?;
    let codecs = files.codecs()?;
    let models = harness::Models::new().try_with_provider(owner.clone(), |context| {
        instance
            .model(
                providers::plugins(),
                "chat-completions",
                model,
                conversation.context(context.clone()),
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
        environment,
        BTreeMap::new(),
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

#[cfg(unix)]
fn session_history(
    root: &Path,
    action: phenix_frontend_acp::SessionAction,
    id: &str,
) -> Result<Conversation, Box<dyn Error + Send + Sync>> {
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
    history(
        database
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF8 session path"))?,
    )
}

#[cfg(not(unix))]
fn session_history(
    _: &Path,
    _: phenix_frontend_acp::SessionAction,
    _: &str,
) -> Result<Conversation, Box<dyn Error + Send + Sync>> {
    Err(io::Error::other("private session storage requires Unix").into())
}

#[cfg(unix)]
fn run_acp_chat(
    endpoint: ProviderFactory,
    root: &Path,
    model: &str,
    credential_source: &str,
    files: LocalFiles,
    options: &options::RunOptions,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let _lock = lock_session_root(root)?;
    if model.trim().is_empty() {
        return Err(io::Error::other("model must not be empty").into());
    }
    let instance = authorize_provider(&endpoint, credential_source)?;
    phenix_frontend_acp::serve(true, move |action, id, _| {
        let conversation = session_history(root, action, id)?;
        let host = chat_host(
            &instance,
            &conversation,
            model,
            &files,
            Composition {
                extensions: vec![conversation.extension(), phenix_frontend_acp::extension()],
                ..Default::default()
            },
            options.provider,
        )?;
        Ok(phenix_frontend_acp::Session::new(
            host,
            conversation,
            options.turn,
        ))
    })
}

#[cfg(not(unix))]
fn run_acp_chat(
    _: ProviderFactory,
    _: &Path,
    _: &str,
    _: &str,
    _: LocalFiles,
    _: &options::RunOptions,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    Err(io::Error::other("private ACP session storage is not supported on this platform").into())
}

fn run(args: &[String]) -> Result<(), Box<dyn Error + Send + Sync>> {
    if let [command, rest @ ..] = args
        && command == "recovery"
    {
        return recovery::run(rest);
    }
    if let [command, action, slot] = args
        && command == "credential"
    {
        return credentials::manage(action, slot);
    }
    let (options, args) = options::parse(args)?;
    if args == ["providers"] {
        println!("{}", serde_json::to_string(&providers::ids())?);
        return Ok(());
    }
    if let [command, provider, source] = args
        && command == "verify"
    {
        let factory = providers::select(provider).ok_or_else(|| io::Error::other(USAGE))?;
        let instance = authorize_provider(&factory, source)?;
        match instance.verify_credentials(providers::plugins(), options.provider, || false)? {
            CredentialVerification::Accepted => println!("accepted"),
            CredentialVerification::Rejected => {
                return Err(io::Error::other("provider rejected credential").into());
            }
            CredentialVerification::Unsupported => {
                return Err(
                    io::Error::other("provider has no credential verification method").into(),
                );
            }
        }
        return Ok(());
    }
    if let [command, provider, source] = args
        && command == "models"
    {
        let endpoint = providers::select(provider).ok_or_else(|| io::Error::other(USAGE))?;
        let bound = authorize_provider(&endpoint, source)?;
        let catalog = bound
            .discover(
                providers::plugins(),
                "chat-completions",
                options.provider,
                || false,
            )
            .map_err(|error| io::Error::other(error.to_string()))?;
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
        return Ok(());
    }
    let limits = options.turn;
    if let [frontend, profile] = args
        && frontend == "acp-fake"
    {
        return run_acp(profile, None, limits);
    }
    if let [frontend, profile, root] = args
        && frontend == "acp-fake"
    {
        return run_acp(profile, Some(Path::new(root)), limits);
    }
    if let [frontend, rest @ ..] = args
        && frontend == "acp-read-fixture"
    {
        return run_acp_read_fixture(LocalFiles::parse(rest)?, limits);
    }
    if let [
        frontend,
        profile,
        root,
        model,
        credential_source,
        grants @ ..,
    ] = args
        && let Some(endpoint) = frontend.strip_prefix("acp-").and_then(providers::select)
        && profile == "local"
    {
        return run_acp_chat(
            endpoint,
            Path::new(root),
            model,
            credential_source,
            LocalFiles::parse(grants)?,
            &options,
        );
    }
    let (backend, profile, path) = match args {
        [backend, profile, path]
            if backend == "fake" && matches!(profile.as_str(), "local" | "advanced") =>
        {
            (backend, profile, path)
        }
        [backend, profile, path, model, _, ..]
            if providers::select(backend).is_some()
                && profile == "local"
                && !model.trim().is_empty() =>
        {
            (backend, profile, path)
        }
        _ => return Err(io::Error::other(USAGE).into()),
    };
    let conversation = history(path)?;
    let composition = Composition {
        extensions: vec![conversation.extension()],
        ..Default::default()
    };
    let host = if backend == "fake" {
        let advanced = profile == "advanced";
        let additional = if advanced {
            BTreeMap::from([("reference".into(), fixture_tools())])
        } else {
            BTreeMap::new()
        };
        harness::compose(
            |context| {
                fake::tool_roundtrip(
                    conversation.context(context.clone()),
                    if advanced { "reference" } else { "local" },
                )
            },
            fixture_tools(),
            additional,
            composition,
        )?
    } else {
        let factory = providers::select(backend).ok_or_else(|| io::Error::other(USAGE))?;
        let instance = authorize_provider(&factory, &args[4])?;
        chat_host(
            &instance,
            &conversation,
            &args[3],
            &LocalFiles::parse(&args[5..])?,
            composition,
            options.provider,
        )?
    };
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
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--help"] {
        println!("{USAGE}\n\n{}", options::HELP);
        return std::process::ExitCode::SUCCESS;
    }
    match run(&args) {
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
    use super::{lock_session_root, session_history};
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
