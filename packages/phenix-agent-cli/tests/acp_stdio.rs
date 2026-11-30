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
        let mut child = Command::new(env!("CARGO_BIN_EXE_phenix-agent"))
            .args(["acp-fake", profile])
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
        let (new, _) = client.request(
            2,
            "session/new",
            json!({"cwd": "/", "mcpServers": []}),
        );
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
            let output = updates
                .iter()
                .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
                .map(|update| update["content"]["text"].as_str().unwrap())
                .collect::<String>();
            assert_eq!(output, format!("fake: {text}{text}"));
        }
    }
}
