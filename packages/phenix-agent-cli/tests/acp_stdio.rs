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
        Self::with_args(&["acp-fake", profile])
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
            assert!(
                !updates
                    .iter()
                    .any(|update| update["sessionUpdate"] == "user_message_chunk")
            );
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
    let args = ["acp-fake", "local", root.to_str().unwrap()];
    let initialize = |client: &mut Client, echo: bool| {
        let (init, _) = client.request(
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {
                "_meta": {"io.github.matthis-k.phenix-ai/liveUserMessage": echo}
            }}),
        );
        let caps = &init["result"]["agentCapabilities"];
        assert_eq!(caps["loadSession"], true);
        assert_eq!(
            caps["_meta"]["io.github.matthis-k.phenix-ai/liveUserMessage"].as_bool(),
            echo.then_some(true)
        );
    };
    let mut first = Client::with_args(&args);
    initialize(&mut first, true);
    let (new, _) = first.request(2, "session/new", json!({"cwd": "/", "mcpServers": []}));
    let session = new["result"]["sessionId"].as_str().unwrap().to_owned();
    let (invalid, phantom) = first.request(
        9,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": ""}]}),
    );
    assert!(invalid.get("error").is_some());
    assert!(phantom.is_empty());
    let (answer, live) = first.request(
        3,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "ab"}]}),
    );
    assert_eq!(answer["result"]["stopReason"], "end_turn");
    assert_eq!(live[0]["update"]["sessionUpdate"], "user_message_chunk");
    assert_eq!(live[0]["update"]["content"]["text"], "ab");
    assert_eq!(
        live.iter()
            .filter(|n| n["update"]["sessionUpdate"] == "user_message_chunk")
            .count(),
        1
    );
    drop(first);

    let mut second = Client::with_args(&args);
    initialize(&mut second, false);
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
    let user_messages: Vec<_> = notices
        .iter()
        .filter(|notice| notice["update"]["sessionUpdate"] == "user_message_chunk")
        .map(|notice| notice["update"]["content"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(user_messages, ["ab"]);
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
    let mut client = Client::with_args(&["acp-read-fixture", &grant]);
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
    let mut client = Client::with_args(&["--max-tool-calls=0", "acp-fake", "local"]);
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

#[cfg(unix)]
#[test]
fn workspace_identity_is_checked_before_live_or_restarted_replay() {
    use std::{fs, os::unix::fs::DirBuilderExt};
    let root = std::env::temp_dir().join(format!("phenix-bound-acp-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let original = root.join("original");
    let other = root.join("other");
    let moved = root.join("moved");
    fs::create_dir(&original).unwrap();
    fs::create_dir(&other).unwrap();
    let start = |profile| {
        let mut client = Client::with_args(&["acp-fake", profile, root.to_str().unwrap()]);
        let (response, _) = client.request(
            1,
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
        );
        assert!(response["result"].is_object());
        client
    };
    let mut client = start("local");
    let (new, _) = client.request(2, "session/new", json!({"cwd":original,"mcpServers":[]}));
    let id = new["result"]["sessionId"].as_str().unwrap();
    let (done, _) = client.request(
        3,
        "session/prompt",
        json!({"sessionId":id,"prompt":[{"type":"text","text":"private history"}]}),
    );
    assert_eq!(done["result"]["stopReason"], "end_turn");
    let load = |client: &mut Client, cwd: &std::path::Path, permitted| {
        let (res, notices) = client.request(
            4,
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        );
        if permitted {
            assert!(res["result"].is_object(), "{res}");
            assert!(
                notices
                    .iter()
                    .any(|entry| entry["update"]["content"]["text"] == "private history")
            );
        } else {
            assert!(res["error"].is_object(), "{res}");
            assert!(notices.is_empty());
        }
    };
    load(&mut client, &other, false);
    fs::rename(&original, &moved).unwrap();
    load(&mut client, &moved, true);
    drop(client);
    load(&mut start("advanced"), &moved, false);
    let mut restarted = start("local");
    load(&mut restarted, &other, false);
    load(&mut restarted, &moved, true);
    drop(restarted);
    fs::remove_dir_all(root).unwrap();
}
