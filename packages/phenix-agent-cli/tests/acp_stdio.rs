//! Independent stdio client fixture. The production server uses the ACP SDK.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::Duration,
};

struct Client {
    child: Child,
    incoming: Receiver<Value>,
}

impl Client {
    fn new(profile: &str) -> Self {
        Self::with_args(&[
            "run",
            "--frontend",
            "acp",
            "--profile",
            profile,
            "--provider",
            "fake",
            "--ephemeral",
        ])
    }

    fn with_args(args: &[&str]) -> Self {
        Self::in_dir(args, &std::env::current_dir().unwrap())
    }

    fn in_dir(args: &[&str], cwd: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_phenix-agent"))
            .current_dir(cwd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, incoming) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let value = serde_json::from_str(&line.unwrap()).unwrap();
                if sender.send(value).is_err() {
                    break;
                }
            }
        });
        Self { child, incoming }
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> (Value, Vec<Value>) {
        self.respond(id, method, params, |_| {
            panic!("unexpected permission request")
        })
    }

    fn respond(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        mut decide: impl FnMut(&Value) -> Value,
    ) -> (Value, Vec<Value>) {
        let input = self.child.stdin.as_mut().unwrap();
        writeln!(
            input,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .unwrap();
        input.flush().unwrap();
        let mut notifications = Vec::new();
        for _ in 0..64 {
            let message = self.incoming.recv_timeout(Duration::from_secs(10)).unwrap();
            if message["method"] == "session/request_permission" {
                let result = decide(&message["params"]);
                let response = if result.is_null() {
                    json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":message["params"]["sessionId"]}})
                } else {
                    json!({"jsonrpc":"2.0","id": message["id"], "result": result})
                };
                writeln!(input, "{response}").unwrap();
                input.flush().unwrap();
                continue;
            }
            if message["id"] == id {
                return (message, notifications);
            }
            if message["method"] == "$/cancel_request" {
                continue;
            }
            assert_eq!(message["method"], "session/update");
            notifications.push(message["params"].clone());
        }
        panic!("ACP response exceeded notification bound");
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn official_sdk_server_streams_correlated_tools_in_both_compositions() {
    for profile in ["local", "advanced"] {
        let mut client = Client::new(profile);
        let (init, _) = client.request(
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        );
        assert_eq!(init["result"]["protocolVersion"], 1);
        let (new, _) = client.request(2, "session/new", json!({"cwd": "/", "mcpServers": []}));
        let session = new["result"]["sessionId"].as_str().unwrap().to_owned();
        let mut previous = None;
        for (id, text) in [(3, "ab"), (4, "cd")] {
            let (response, notices) = client.request(
                id,
                "session/prompt",
                json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
            );
            assert_eq!(response["result"]["stopReason"], "end_turn");
            assert!(notices.iter().all(|notice| notice["sessionId"] == session));
            let updates: Vec<_> = notices.iter().map(|notice| &notice["update"]).collect();
            let started = updates
                .iter()
                .find(|update| update["sessionUpdate"] == "tool_call")
                .unwrap();
            let finished = updates
                .iter()
                .find(|update| update["sessionUpdate"] == "tool_call_update")
                .unwrap();
            assert_eq!(started["toolCallId"], finished["toolCallId"]);
            assert_eq!(finished["status"], "completed");
            assert_ne!(previous.as_ref(), Some(&started["toolCallId"]));
            previous = Some(started["toolCallId"].clone());
            assert!(
                updates
                    .iter()
                    .all(|update| update["sessionUpdate"] != "user_message_chunk")
            );
            let output = updates
                .iter()
                .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
                .map(|update| update["content"]["text"].as_str().unwrap())
                .collect::<String>();
            assert_eq!(output, format!("fake: {text}{text}"));
        }
    }
}

#[cfg(unix)]
#[test]
fn persistent_session_load_replays_after_process_restart() {
    use std::os::unix::fs::DirBuilderExt;
    let root = std::env::temp_dir().join(format!("phenix-acp-replay-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let args = [
        "run",
        "--frontend",
        "acp",
        "--profile",
        "local",
        "--provider",
        "fake",
        "--session-root",
        root.to_str().unwrap(),
    ];
    let initialize = |client: &mut Client| {
        let (init, _) = client.request(
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        );
        assert_eq!(init["result"]["agentCapabilities"]["loadSession"], true);
    };
    let mut first = Client::with_args(&args);
    initialize(&mut first);
    let (new, _) = first.request(2, "session/new", json!({"cwd": "/", "mcpServers": []}));
    let session = new["result"]["sessionId"].as_str().unwrap().to_owned();
    let (answer, _) = first.request(
        3,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "ab"}]}),
    );
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    let other = root.join("other");
    std::fs::create_dir(&other).unwrap();
    let mismatched = json!({"sessionId": session, "cwd": other, "mcpServers": []});
    let assert_refused = |client: &mut Client, params| {
        let (reply, updates) = client.request(10, "session/load", params);
        assert!(reply["error"].is_object(), "{reply}");
        assert!(updates.is_empty(), "{updates:?}");
    };
    assert_refused(&mut first, mismatched.clone());
    assert_refused(
        &mut first,
        json!({"sessionId": session, "cwd": "/", "mcpServers": [],
            "_meta": {"io.github.matthis-k.phenix-ai/modelSelection": {"modelId": "other"}}}),
    );
    drop(first);

    let mut changed_args = args;
    changed_args[4] = "advanced";
    let mut changed = Client::with_args(&changed_args);
    initialize(&mut changed);
    assert_refused(
        &mut changed,
        json!({"sessionId": session, "cwd": "/", "mcpServers": []}),
    );
    drop(changed);

    let mut second = Client::with_args(&args);
    initialize(&mut second);
    assert_refused(&mut second, mismatched);
    let (loaded, notices) = second.request(
        2,
        "session/load",
        json!({"sessionId": session, "cwd": "/", "mcpServers": []}),
    );
    assert!(loaded.get("result").is_some(), "{loaded}");
    let text = notices
        .iter()
        .filter(|notice| notice["update"]["sessionUpdate"] == "agent_message_chunk")
        .map(|notice| notice["update"]["content"]["text"].as_str().unwrap())
        .collect::<String>();
    assert_eq!(text, "fake: abab");
    assert!(
        notices
            .iter()
            .any(|notice| notice["update"]["sessionUpdate"] == "user_message_chunk")
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice["update"]["sessionUpdate"] == "tool_call_update")
    );
    let (next, _) = second.request(
        3,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "cd"}]}),
    );
    assert_eq!(next["result"]["stopReason"], "end_turn");
    drop(second);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn acp_adoption_is_explicit_and_never_rebinds_existing_history() {
    use phenix_agent::conversation::{Conversation, ConversationCodec, TurnRecord};
    use phenix_storage::{Address, Codec, Grant, Operation, Registry, Scope};
    use std::{fs, os::unix::fs::DirBuilderExt};

    let root = std::env::temp_dir().join(format!("phenix-acp-adopt-{}", std::process::id()));
    let directory = root.join("s-1");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&directory)
        .unwrap();
    {
        let registry = Registry::new();
        registry
            .mount_sqlite("conversation", directory.join("conversation.sqlite"))
            .unwrap();
        let turns = Address::parse("store://conversation/turns").unwrap();
        registry
            .register(&turns, ConversationCodec.schema())
            .unwrap();
        let access = registry.session([Grant::new(
            Scope::Dataset(turns.clone()),
            [Operation::Read, Operation::Write],
        )]);
        Conversation::new(access, turns, None, None)
            .append(
                0,
                &TurnRecord {
                    prompt: "old prompt".into(),
                    assistant: "old answer".into(),
                    tools: vec![],
                },
            )
            .unwrap();
    }
    let load = |profile, adopt| {
        let mut args = vec![
            "run",
            "--frontend",
            "acp",
            "--profile",
            profile,
            "--provider",
            "fake",
            "--session-root",
            root.to_str().unwrap(),
        ];
        if adopt {
            args.push("--adopt-unbound-session");
        }
        let mut client = Client::with_args(&args);
        client.request(1, "initialize", json!({"protocolVersion":1}));
        client.request(
            2,
            "session/load",
            json!({"sessionId":"s-1", "cwd":root, "mcpServers":[]}),
        )
    };
    for (profile, adopt, allowed) in [
        ("local", false, false),
        ("local", true, true),
        ("local", false, true),
        ("advanced", true, false),
    ] {
        let (reply, updates) = load(profile, adopt);
        if allowed {
            assert!(reply["result"].is_object(), "{reply}");
            assert!(
                updates
                    .iter()
                    .any(|update| update["update"]["content"]["text"] == "old answer")
            );
        } else {
            assert!(reply["error"].is_object(), "{reply}");
            assert!(updates.is_empty(), "{updates:?}");
        }
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn acp_read_fixture_uses_real_granted_file_and_denies_missing_alias() {
    let path = std::env::temp_dir().join(format!("phenix-acp-read-{}", std::process::id()));
    std::fs::write(&path, "actual file contents").unwrap();
    let grant = format!("notes={}", path.display());
    let mut client = Client::with_args(&[
        "run",
        "--frontend",
        "acp",
        "--profile",
        "read-fixture",
        "--provider",
        "fake",
        "--ephemeral",
        "--file",
        &grant,
    ]);
    let (init, _) = client.request(
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    );
    assert_eq!(init["result"]["protocolVersion"], 1);
    let (new, _) = client.request(2, "session/new", json!({"cwd": "/", "mcpServers": []}));
    let session = new["result"]["sessionId"].as_str().unwrap().to_owned();
    for (id, alias, status) in [(3, "notes", "completed"), (4, "missing", "failed")] {
        let (answer, notices) = client.request(
            id,
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": alias}]}),
        );
        assert_eq!(answer["result"]["stopReason"], "end_turn");
        let finished = notices
            .iter()
            .find(|notice| notice["update"]["sessionUpdate"] == "tool_call_update")
            .unwrap();
        assert_eq!(finished["update"]["status"], status);
        if alias == "notes" {
            assert!(finished.to_string().contains("actual file contents"));
        } else {
            assert!(finished.to_string().contains("file alias not granted"));
        }
    }
    drop(client);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn launcher_turn_limits_reach_ordinary_acp_sessions() {
    let mut client = Client::with_args(&[
        "run",
        "--frontend",
        "acp",
        "--profile",
        "local",
        "--provider",
        "fake",
        "--ephemeral",
        "--max-tool-calls=0",
    ]);
    let (init, _) = client.request(
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    );
    assert_eq!(init["result"]["protocolVersion"], 1);
    let (new, _) = client.request(2, "session/new", json!({"cwd": "/", "mcpServers": []}));
    let (response, notices) = client.request(
        3,
        "session/prompt",
        json!({
            "sessionId": new["result"]["sessionId"], "prompt": [{"type":"text", "text":"ab"}]
        }),
    );
    assert!(
        response["error"]
            .to_string()
            .contains("turn tool call limit exceeded"),
        "{response}"
    );
    assert!(
        notices
            .iter()
            .all(|notice| notice["update"]["sessionUpdate"] != "tool_call")
    );
}

// This is explicitly negotiated on initialize, not an unconditional live
// message or an editor-specific duplicated conversation state.
#[test]
fn live_user_projection_is_negotiated_and_emitted_once_before_model_output() {
    const CAPABILITY: &str = "io.github.matthis-k.phenix-ai/liveUserMessage";
    let mut client = Client::new("local");
    let (init, _) = client.request(
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {"_meta": {(CAPABILITY): true}}}),
    );
    assert_eq!(
        init["result"]["agentCapabilities"]["_meta"][CAPABILITY],
        true
    );
    let (new, _) = client.request(2, "session/new", json!({"cwd": "/", "mcpServers": []}));
    let session = new["result"]["sessionId"].as_str().unwrap();
    let (response, notices) = client.request(
        3,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "ab"}]}),
    );
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert_eq!(notices[0]["update"]["sessionUpdate"], "user_message_chunk");
    assert_eq!(notices[0]["update"]["content"]["text"], "ab");
    assert_eq!(
        notices
            .iter()
            .filter(|notice| notice["update"]["sessionUpdate"] == "user_message_chunk")
            .count(),
        1
    );
}

#[cfg(target_os = "linux")]
#[test]
fn managed_acp_starts_without_model_and_enforces_exact_account_grants() {
    const PROFILE: &str = "df1f6b8c-04d9-4c62-9d73-2cdafc3db6b2";
    let grant = format!("openrouter/api/{PROFILE}=Personal");
    let mut client = Client::with_args(&[
        "run",
        "--frontend",
        "acp",
        "--profile",
        "managed",
        "--credential-store",
        "keyring",
        "--grant-account",
        &grant,
    ]);
    let (before, _) = client.request(1, "_phenix/credentials/capabilities", json!({}));
    assert!(before.get("error").is_some());
    let (init, _) = client.request(
        2,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    );
    assert_eq!(init["result"]["protocolVersion"], 1);
    let (catalog, _) = client.request(3, "_phenix/providers/list", json!({"scope": "user"}));
    let providers = catalog["result"]["providers"].as_array().unwrap();
    let openrouter = providers.iter().find(|p| p["id"] == "openrouter").unwrap();
    assert_eq!(
        openrouter["connections"][0]["auth_methods"][0]["kind"],
        "ApiKey"
    );
    let (capabilities, _) = client.request(4, "_phenix/credentials/capabilities", json!({}));
    let accounts = capabilities["result"]["profiles"].as_array().unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0]["profile_id"], PROFILE);
    assert_eq!(accounts[0]["bind_environment"], false);
    let (denied, _) = client.request(
        5,
        "_phenix/credentials/import",
        json!({
            "provider_id": "openai",
            "connection_id": "api",
            "profile_id": PROFILE,
            "secret": "fixture-secret-never-log",
        }),
    );
    assert!(denied.get("error").is_some());
    assert!(!denied.to_string().contains("fixture-secret-never-log"));
    let (denied, _) = client.request(
        6,
        "_phenix/credentials/revoke",
        json!({
            "provider_id": "openrouter",
            "connection_id": "api",
            "profile_id": "different-account",
        }),
    );
    assert!(denied.get("error").is_some());
    let (denied, _) = client.request(
        7,
        "_phenix/providers/models",
        json!({
            "scope": "user",
            "provider_id": "openrouter",
            "connection_id": "api",
            "profile_id": "different-account",
            "limit": 16,
        }),
    );
    assert!(denied.get("error").is_some());
    let (session, _) = client.request(8, "session/new", json!({"cwd": "/", "mcpServers": []}));
    assert!(session.get("error").is_some());
}

#[test]
fn ordinary_acp_never_grants_account_management() {
    let mut client = Client::new("local");
    let (init, _) = client.request(
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    );
    assert_eq!(init["result"]["protocolVersion"], 1);
    let (denied, _) = client.request(2, "_phenix/credentials/capabilities", json!({}));
    assert_eq!(denied["error"]["code"], -32601);
}

#[cfg(unix)]
#[test]
fn a_managed_session_continues_with_another_granted_model() {
    use std::os::unix::fs::DirBuilderExt;
    const META: &str = "io.github.matthis-k.phenix-ai";
    let root = std::env::temp_dir().join(format!("phenix-switch-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let cwd = std::env::current_dir().unwrap();
    let start = |models: &[&str]| {
        let mut args: Vec<String> = [
            "run",
            "--frontend",
            "acp",
            "--profile",
            "managed",
            "--session-root",
            root.to_str().unwrap(),
        ]
        .map(Into::into)
        .into();
        for model in models {
            args.push("--grant-anonymous-model".into());
            args.push(format!("ovhcloud-anonymous/api/chat-completions/{model}"));
        }
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let mut client = Client::with_args(&args);
        let (init, _) = client.request(
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        );
        let meta = init["result"]["agentCapabilities"]["_meta"].clone();
        assert_eq!(meta[format!("{META}/modelSwitch")], true);
        assert_eq!(meta[format!("{META}/usageReports")], true);
        (client, meta[format!("{META}/anonymousModels")].clone())
    };
    let titles = |client: &mut Client| {
        let (listed, _) = client.request(9, "session/list", json!({"cwd": cwd}));
        let sessions = listed["result"]["sessions"].as_array().unwrap().clone();
        sessions
            .iter()
            .map(|session| session["title"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let (mut client, offers) = start(&["one", "two"]);
    let with = |mut request: Value, selection: &Value| {
        request["_meta"] = json!({(format!("{META}/modelSelection")): selection});
        request
    };
    let new = json!({"cwd": cwd, "mcpServers": []});
    let (created, _) = client.request(2, "session/new", with(new, &offers[0]));
    let id = created["result"]["sessionId"].as_str().expect("session");
    let load = json!({"sessionId": id, "cwd": cwd, "mcpServers": []});

    let mut forged = offers[1].clone();
    forged["model_id"] = json!("three");
    let (denied, _) = client.request(3, "session/load", with(load.clone(), &forged));
    assert!(denied.get("error").is_some(), "{denied}");
    assert!(titles(&mut client)[0].contains("/ one"));

    let (switched, _) = client.request(4, "session/load", with(load.clone(), &offers[1]));
    assert!(switched.get("result").is_some(), "{switched}");
    assert!(titles(&mut client)[0].contains("/ two"));

    // This provider did not opt in, so its usage is unknown rather than zero.
    let (usage, _) = client.request(5, "_phenix/session/usage", json!({"session_id": id}));
    let unknown = json!({"reported": false, "observed_at": null, "windows": []});
    assert_eq!(usage["result"], unknown, "{usage}");
    let (denied, _) = client.request(6, "_phenix/session/usage", json!({"session_id": "s-0"}));
    assert!(denied.get("error").is_some(), "{denied}");
    drop(client);

    // The new binding is durable, and the old one no longer opens the session.
    let (mut old, _) = start(&["one"]);
    assert!(titles(&mut old).is_empty());
    let (denied, _) = old.request(2, "session/load", load.clone());
    assert!(denied.get("error").is_some(), "{denied}");
    drop(old);
    let (mut current, _) = start(&["two"]);
    let (loaded, _) = current.request(2, "session/load", load);
    assert!(loaded.get("result").is_some(), "{loaded}");
    drop(current);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn managed_anonymous_sessions_require_an_exact_grant_on_create_and_every_load() {
    use std::os::unix::fs::DirBuilderExt;
    const SELECTION: &str = "io.github.matthis-k.phenix-ai/modelSelection";
    let root = std::env::temp_dir().join(format!("phenix-managed-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let cwd = std::env::current_dir().unwrap();
    let start = |model: &str, advanced: bool| {
        let grant = format!("ovhcloud-anonymous/api/chat-completions/{model}");
        let mut args = vec![
            "run",
            "--frontend",
            "acp",
            "--profile",
            if advanced { "advanced" } else { "managed" },
            "--session-root",
            root.to_str().unwrap(),
            "--grant-anonymous-model",
            &grant,
        ];
        if advanced {
            args.extend(["--workspace", cwd.to_str().unwrap()]);
        }
        let mut client = Client::with_args(&args);
        let (init, _) = client.request(
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        );
        let caps = &init["result"]["agentCapabilities"];
        assert_eq!(caps["loadSession"], true);
        assert!(caps["sessionCapabilities"]["list"].is_object());
        let meta = &caps["_meta"];
        assert_eq!(meta[SELECTION], true);
        let preset = &meta["io.github.matthis-k.phenix-ai/advanced"];
        assert_eq!(preset.is_object(), advanced);
        if advanced {
            assert_eq!(preset["approval"], "once");
        }
        let offers = meta["io.github.matthis-k.phenix-ai/anonymousModels"]
            .as_array()
            .unwrap();
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0]["anonymous"], true);
        assert_eq!(offers[0]["model_id"], model);
        (client, offers[0].clone())
    };
    let (mut client, choice) = start("one/model", false);
    let new = |selection: &Value| json!({"cwd": cwd, "mcpServers": [], "_meta": {(SELECTION): selection}});
    let (grants, _) = client.request(2, "_phenix/credentials/capabilities", json!({}));
    assert_eq!(grants["result"]["profiles"], json!([]));
    for field in [
        "provider_id",
        "model_id",
        "protocol_id",
        "connection_id",
        "profile_id",
        "anonymous",
    ] {
        let mut forged = choice.clone();
        forged[field] = json!("foreign");
        let (reply, _) = client.request(3, "session/new", new(&forged));
        assert!(reply.get("error").is_some(), "{field} {reply}");
    }
    let (created, _) = client.request(4, "session/new", new(&choice));
    let id = created["result"]["sessionId"].as_str().expect("session");
    let load = json!({"sessionId": id, "cwd": cwd, "mcpServers": []});
    let mut different = load.clone();
    different["cwd"] = json!(root);
    let mut override_model = load.clone();
    let mut foreign = choice.clone();
    foreign["model_id"] = json!("foreign");
    override_model["_meta"] = new(&foreign)["_meta"].clone();
    for invalid in [different, override_model] {
        let (reply, events) = client.request(5, "session/load", invalid);
        assert!(reply.get("error").is_some() && events.is_empty(), "{reply}");
    }
    let (warm, _) = client.request(6, "session/load", load.clone());
    assert!(warm.get("result").is_some(), "{warm}");
    drop(client);
    #[cfg(target_os = "linux")]
    {
        let (mut advanced, _) = start("one/model", true);
        let (listed, _) = advanced.request(2, "session/list", json!({"cwd": cwd}));
        assert_eq!(listed["result"]["sessions"], json!([]));
        assert!(
            advanced
                .request(3, "session/load", load.clone())
                .0
                .get("error")
                .is_some()
        );
        let (created, _) = advanced.request(4, "session/new", new(&choice));
        let advanced_id = created["result"]["sessionId"]
            .as_str()
            .expect("advanced session");
        let advanced_load = json!({"sessionId": advanced_id, "cwd": cwd, "mcpServers": []});
        drop(advanced);
        let (mut fresh, _) = start("one/model", true);
        assert!(
            fresh
                .request(2, "session/load", advanced_load.clone())
                .0
                .get("result")
                .is_some()
        );
        drop(fresh);
        let (mut basic, _) = start("one/model", false);
        assert!(
            basic
                .request(2, "session/load", advanced_load)
                .0
                .get("error")
                .is_some()
        );
    }
    let (mut wrong, _) = start("other", false);
    let (hidden, _) = wrong.request(7, "session/list", json!({"cwd": cwd}));
    assert_eq!(hidden["result"]["sessions"], json!([]));
    let (reply, events) = wrong.request(2, "session/load", load.clone());
    assert!(reply.get("error").is_some() && events.is_empty());
    drop(wrong);
    let mut ordinary = Client::with_args(&[
        "run",
        "--frontend",
        "acp",
        "--profile",
        "local",
        "--provider",
        "fake",
        "--session-root",
        root.to_str().unwrap(),
    ]);
    ordinary.request(
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    );
    let (reply, events) = ordinary.request(2, "session/load", load.clone());
    assert!(reply.get("error").is_some() && events.is_empty());
    let (old, _) = ordinary.request(3, "session/new", json!({"cwd": cwd, "mcpServers": []}));
    drop(ordinary);
    let (mut restarted, _) = start("one/model", false);
    let (listed, _) = restarted.request(7, "session/list", json!({"cwd": cwd}));
    let list = listed["result"]["sessions"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["sessionId"], id);
    assert!(list[0]["title"].as_str().unwrap().contains("one/model"));
    let (foreign, _) = restarted.request(8, "session/list", json!({"cwd": root}));
    assert_eq!(foreign["result"]["sessions"], json!([]));
    let (invalid, _) = restarted.request(9, "session/list", json!({"cursor": "../forged"}));
    assert!(invalid.get("error").is_some());
    let (loaded, _) = restarted.request(2, "session/load", load.clone());
    assert!(loaded.get("result").is_some(), "{loaded}");
    let mut unbound = load;
    unbound["sessionId"] = old["result"]["sessionId"].clone();
    let (reply, events) = restarted.request(3, "session/load", unbound);
    assert!(reply.get("error").is_some() && events.is_empty());
    // A new conversation can arrive between pages. The cursor must
    // retain the previous boundary and never duplicate an earlier entry.
    for index in 0..31 {
        let (created, _) = restarted.request(index + 10, "session/new", new(&choice));
        assert!(created.get("result").is_some());
    }
    drop(restarted);
    let (mut paged, _) = start("one/model", false);
    let (created, _) = paged.request(2, "session/new", new(&choice));
    assert!(created.get("result").is_some());
    let (first, _) = paged.request(3, "session/list", json!({}));
    assert_eq!(first["result"]["sessions"].as_array().unwrap().len(), 32);
    let cursor = first["result"]["nextCursor"].as_str().unwrap();
    let (created, _) = paged.request(4, "session/new", new(&choice));
    assert!(created.get("result").is_some());
    let (tail, _) = paged.request(5, "session/list", json!({"cursor": cursor}));
    assert_eq!(tail["result"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(tail["result"]["sessions"][0]["sessionId"], id);
    assert!(tail["result"].get("nextCursor").is_none());
    drop(paged);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
#[cfg(target_os = "linux")]
fn advanced_authorizes_one_project_call_at_a_time() {
    let dir = std::env::temp_dir().join(format!("phenix-project-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("sample.txt"), "unique-project-bytes").unwrap();
    std::os::unix::fs::symlink("sample.txt", dir.join("link.txt")).unwrap();
    let mut client = Client::in_dir(
        &[
            "run",
            "--frontend",
            "acp",
            "--profile",
            "advanced",
            "--provider",
            "fake",
            "--ephemeral",
            "--workspace",
            dir.to_str().unwrap(),
        ],
        &dir,
    );
    client.request(
        1,
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{}}),
    );
    let (new, _) = client.request(2, "session/new", json!({"cwd":dir,"mcpServers":[]}));
    let session = &new["result"]["sessionId"];
    for (id, text, answer, expected, failed) in [
        (3, "read", "deny", "denied", 1),
        (4, "read", "allow", "unique-project-bytes", 0),
        (5, "read", "forged", "denied", 1),
        (6, "list", "allow", "sample.txt", 0),
        (7, "link", "allow", "workspace open failed", 1),
        (8, "recall", "", "excerpt", 0),
        (9, "read", "cancel", "", 0),
    ] {
        let mut requested = None;
        let (response, events) = client.respond(
            id,
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":text}]}),
            |params| {
                assert!(requested.is_none());
                assert_eq!(params["sessionId"], *session);
                assert_eq!(params["options"][0]["kind"], "reject_once");
                assert_eq!(params["options"][1]["kind"], "allow_once");
                let title = params["toolCall"]["title"].as_str().unwrap();
                assert!(title.contains("offline fixture") && title.contains("workspace-"));
                requested = Some(params["toolCall"]["toolCallId"].clone());
                if answer == "cancel" {
                    return Value::Null;
                }
                json!({"outcome":{"outcome":"selected","optionId":answer}})
            },
        );
        let call = events
            .iter()
            .find(|e| e["update"]["sessionUpdate"] == "tool_call")
            .unwrap();
        if text == "recall" {
            assert!(requested.is_none())
        } else {
            assert_eq!(requested.as_ref(), Some(&call["update"]["toolCallId"]));
        }
        if answer == "cancel" {
            assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
            assert!(!format!("{events:?}").contains("unique-project-bytes"));
            continue;
        }
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
        let stats = &response["result"]["_meta"]["io.github.matthis-k.phenix-ai/turn"];
        assert_eq!(stats["toolCalls"], 1);
        assert_eq!(stats["failedTools"], failed, "{id} {events:?}");
        assert!(stats["lastInputTokens"].is_null());
        let output = events
            .iter()
            .filter(|e| e["update"]["sessionUpdate"] == "agent_message_chunk")
            .map(|e| e["update"]["content"]["text"].as_str().unwrap())
            .collect::<String>();
        assert!(output.contains(expected), "{id} {output}");
        if failed != 0 {
            assert!(!format!("{events:?}").contains("unique-project-bytes"))
        }
    }
    // Cancellation before dispatch creates no interrupted tool to review.
    let (response, _) = client.request(
        10,
        "session/prompt",
        json!({"sessionId":session,"prompt":[{"type":"text","text":"recall"}]}),
    );
    assert_eq!(response["result"]["stopReason"], "end_turn");
    drop(client);
    std::fs::remove_dir_all(dir).unwrap();
}
