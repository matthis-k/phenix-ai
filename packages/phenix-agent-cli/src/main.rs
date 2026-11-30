//! Native launcher selects independent frontends and host composition.
use phenix_agent::{
    AgentEvent,
    conversation::{self, Conversation, TurnCodec},
    harness::{self, Composition, Environment},
    model::fake::{self, FakeArguments},
    tools::Tool,
};
use phenix_credentials::EnvironmentSecret;
use phenix_provider_json::Codecs;
use phenix_provider_openai::Limits;
use phenix_storage::{Address, Codec, Grant, Operation, Registry, Scope};
use std::{
    collections::BTreeMap,
    error::Error,
    fs::File,
    io::{self, BufRead, Write},
    path::Path,
    sync::Arc,
};

const USAGE: &str = "usage: phenix-agent fake <local|advanced> <database|:memory:>\n       phenix-agent openai local <database|:memory:> <model> <key-environment-variable>\n       phenix-agent acp-fake <local|advanced> [private-directory]\n       phenix-agent acp-openai local <private-directory> <model> <key-environment-variable>";

fn history(path: &str) -> Result<Conversation, Box<dyn Error + Send + Sync>> {
    let registry = Registry::new();
    if path == ":memory:" {
        registry.mount_memory("conversation")?;
    } else {
        registry.mount_sqlite("conversation", std::path::Path::new(path))?;
    }
    let address = Address::parse("store://conversation/turns")?;
    registry.register(&address, TurnCodec.schema())?;
    let session = registry.session([Grant::new(
        Scope::Dataset(address.clone()),
        [Operation::Read, Operation::Write],
    )]);
    Ok(Conversation::new(session, address, 128, 2 * 1024 * 1024))
}

fn fixture_tools() -> Environment {
    Environment::new().with_tool(Tool::new("repeat", |args: FakeArguments| {
        if !(0..=16).contains(&args.count) {
            return Err("invalid repeat count".into());
        }
        Ok(args.text.repeat(args.count as usize))
    }))
}

fn run_acp(profile: &str, root: Option<&Path>) -> Result<(), Box<dyn Error + Send + Sync>> {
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
                extensions: vec![conversation::extension(), phenix_frontend_acp::extension()],
                ..Default::default()
            },
        )?;
        Ok(phenix_frontend_acp::Session::new(host, conversation))
    })
}

fn openai_host(
    conversation: &Conversation,
    model: &str,
    key_variable: &str,
    composition: Composition,
) -> Result<phenix_kernel::host::KernelHost, Box<dyn Error + Send + Sync>> {
    let credentials = Arc::new(EnvironmentSecret::new(key_variable)?);
    harness::try_compose(
        |context| {
            phenix_provider_openai::provider(
                model.to_owned(),
                conversation.context(context.clone()),
                credentials,
                Codecs::new(),
                Limits::default(),
            )
            .map_err(|error| io::Error::other(error.to_string()).into())
        },
        Environment::new(),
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
fn run_acp_openai(
    root: &Path,
    model: &str,
    key_variable: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let _lock = lock_session_root(root)?;
    if model.trim().is_empty() {
        return Err(io::Error::other("model must not be empty").into());
    }
    EnvironmentSecret::new(key_variable)?;
    phenix_frontend_acp::serve(true, move |action, id, _| {
        let conversation = session_history(root, action, id)?;
        let host = openai_host(
            &conversation,
            model,
            key_variable,
            Composition {
                extensions: vec![conversation::extension(), phenix_frontend_acp::extension()],
                ..Default::default()
            },
        )?;
        Ok(phenix_frontend_acp::Session::new(host, conversation))
    })
}

#[cfg(not(unix))]
fn run_acp_openai(_: &Path, _: &str, _: &str) -> Result<(), Box<dyn Error + Send + Sync>> {
    Err(io::Error::other("private ACP session storage is not supported on this platform").into())
}

fn run(args: &[String]) -> Result<(), Box<dyn Error + Send + Sync>> {
    if let [frontend, profile] = args
        && frontend == "acp-fake"
    {
        return run_acp(profile, None);
    }
    if let [frontend, profile, root] = args
        && frontend == "acp-fake"
    {
        return run_acp(profile, Some(Path::new(root)));
    }
    if let [frontend, profile, root, model, key_variable] = args
        && frontend == "acp-openai"
        && profile == "local"
    {
        return run_acp_openai(Path::new(root), model, key_variable);
    }
    let (backend, profile, path) = match args {
        [backend, profile, path]
            if backend == "fake" && matches!(profile.as_str(), "local" | "advanced") =>
        {
            (backend, profile, path)
        }
        [backend, profile, path, model, _]
            if backend == "openai" && profile == "local" && !model.trim().is_empty() =>
        {
            (backend, profile, path)
        }
        _ => return Err(io::Error::other(USAGE).into()),
    };
    let conversation = history(path)?;
    let composition = Composition {
        extensions: vec![conversation::extension()],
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
        openai_host(&conversation, &args[3], &args[4], composition)?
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
        conversation.run_turn(&generation, prompt, 4096, |event| {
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

fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--help"] {
        println!("{USAGE}");
        return Ok(());
    }
    run(&args)
}

#[cfg(all(test, unix))]
mod tests {
    use super::{lock_session_root, session_history};
    use phenix_frontend_acp::SessionAction;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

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
