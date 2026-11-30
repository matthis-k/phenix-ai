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
    io::{self, BufRead, Write},
    sync::Arc,
};

const USAGE: &str = "usage: phenix-agent fake <local|advanced> <database|:memory:>\n       phenix-agent openai local <database|:memory:> <model> <key-environment-variable>\n       phenix-agent acp-fake <local|advanced>";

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

fn run_acp(profile: &str) -> Result<(), Box<dyn Error + Send + Sync>> {
    let advanced = match profile {
        "local" => false,
        "advanced" => true,
        _ => return Err(io::Error::other(USAGE).into()),
    };
    phenix_frontend_acp::serve(move |_| {
        let conversation = history(":memory:")?;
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

fn run(args: &[String]) -> Result<(), Box<dyn Error + Send + Sync>> {
    if let [frontend, profile] = args
        && frontend == "acp-fake"
    {
        return run_acp(profile);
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
        let model = &args[3];
        let credentials = Arc::new(EnvironmentSecret::new(&args[4])?);
        harness::try_compose(
            |context| {
                phenix_provider_openai::provider(
                    model.clone(),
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
