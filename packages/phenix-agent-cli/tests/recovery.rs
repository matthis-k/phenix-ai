use phenix_agent::{
    ToolCall, ToolOutcome, ToolValue,
    conversation::{Conversation, ConversationCodec, ToolAttempt, TurnAttempt},
};
use phenix_storage::{Address, Codec, Grant, Operation, Registry, Scope};
use std::process::Command;

#[test]
fn recovery_cli_inspects_and_conditionally_acknowledges_without_replaying() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "phenix-cli-recovery-{}-{nonce}.sqlite",
        std::process::id()
    ));
    let registry = Registry::new();
    registry.mount_sqlite("history", &path).unwrap();
    let address = Address::parse("store://history/turns").unwrap();
    registry
        .register(&address, ConversationCodec.schema())
        .unwrap();
    let session = registry.session([Grant::new(
        Scope::Dataset(address.clone()),
        [Operation::Read, Operation::Write],
    )]);
    session
        .compare_exchange(
            &address,
            "0",
            None,
            &TurnAttempt {
                prompt: "edit file".into(),
                assistant: String::new(),
                complete: false,
                review: None,
                tools: vec![
                    ToolAttempt {
                        position: 0,
                        call: ToolCall {
                            name: "count".into(),
                            environment: "local".into(),
                            arguments: "file.txt".into(),
                        },
                        outcome: Some(ToolOutcome::Succeeded {
                            output: ToolValue::new(&7_i64),
                        }),
                    },
                    ToolAttempt {
                        position: 0,
                        call: ToolCall {
                            name: "edit".into(),
                            environment: "local".into(),
                            arguments: "file.txt".into(),
                        },
                        outcome: None,
                    },
                ],
            },
            &ConversationCodec,
        )
        .unwrap();
    let history = Conversation::new(session, address, Some(128), Some(2 * 1024 * 1024));
    let database = path.to_str().unwrap();
    let binary = env!("CARGO_BIN_EXE_phenix-agent");
    let listed = Command::new(binary)
        .args(["recovery", "list", "--database", database])
        .output()
        .unwrap();
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let text = String::from_utf8(listed.stdout).unwrap();
    assert!(text.contains("UNKNOWN"));
    assert!(text.contains("file.txt"));
    assert!(text.contains("output-schema="));
    assert!(text.contains("native-bytes=0700000000000000"));
    let revision = text
        .lines()
        .next()
        .unwrap()
        .split("revision=")
        .nth(1)
        .unwrap();
    let stale = Command::new(binary)
        .args([
            "recovery",
            "acknowledge",
            "--database",
            database,
            "--attempt",
            "0",
            "--revision",
            "00",
            "--note",
            "reviewed",
        ])
        .output()
        .unwrap();
    assert!(!stale.status.success());
    assert!(history.require_recovered().is_err());
    let reviewed = Command::new(binary)
        .args([
            "recovery",
            "acknowledge",
            "--database",
            database,
            "--attempt",
            "0",
            "--revision",
            revision,
            "--note",
            "Inspected the file; retain the change.",
        ])
        .output()
        .unwrap();
    assert!(
        reviewed.status.success(),
        "{}",
        String::from_utf8_lossy(&reviewed.stderr)
    );
    history.require_recovered().unwrap();
    assert!(history.load().unwrap().is_empty());
    let recovery = history.recoveries().unwrap().remove(0);
    assert!(recovery.attempt.tools[1].outcome.is_none());
    assert_eq!(
        recovery.attempt.review.as_deref(),
        Some("Inspected the file; retain the change.")
    );
    drop(history);
    drop(registry);
    std::fs::remove_file(path).unwrap();
}
