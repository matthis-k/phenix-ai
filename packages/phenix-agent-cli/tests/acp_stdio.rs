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
        let mut child = Command::new(env!("CARGO_BIN_EXE_phenix-agent"))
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
            if message["id"] == id {
                return (message, notifications);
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
    drop(first);

    let mut second = Client::with_args(&args);
    initialize(&mut second);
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
fn managed_anonymous_sessions_require_an_exact_grant_on_create_and_every_load() {
    use std::os::unix::fs::DirBuilderExt;
    const SELECTION: &str = "io.github.matthis-k.phenix-ai/modelSelection";
    let root = std::env::temp_dir().join(format!("phenix-managed-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let cwd = std::env::current_dir().unwrap();
    let start = |model: &str| {
        let grant = format!("ovhcloud-anonymous/api/chat-completions/{model}");
        let mut client = Client::with_args(&[
            "run",
            "--frontend",
            "acp",
            "--profile",
            "managed",
            "--session-root",
            root.to_str().unwrap(),
            "--grant-anonymous-model",
            &grant,
        ]);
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
        let offers = meta["io.github.matthis-k.phenix-ai/anonymousModels"]
            .as_array()
            .unwrap();
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0]["anonymous"], true);
        assert_eq!(offers[0]["model_id"], model);
        (client, offers[0].clone())
    };
    let (mut client, choice) = start("one/model");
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
    override_model["_meta"] = new(&choice)["_meta"].clone();
    for invalid in [different, override_model] {
        let (reply, events) = client.request(5, "session/load", invalid);
        assert!(reply.get("error").is_some() && events.is_empty(), "{reply}");
    }
    let (warm, _) = client.request(6, "session/load", load.clone());
    assert!(warm.get("result").is_some(), "{warm}");
    drop(client);
    let (mut wrong, _) = start("other");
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
    let (mut restarted, _) = start("one/model");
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
    let (mut paged, _) = start("one/model");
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
