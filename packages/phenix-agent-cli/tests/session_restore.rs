use std::{fs, path::Path, process::Command};

fn launch(
    database: &Path,
    cwd: &Path,
    options: &[&str],
    backend: &str,
    model: &str,
    grants: &[&str],
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_phenix-agent"))
        .current_dir(cwd)
        .args(options)
        .args([
            backend,
            "local",
            database.to_str().unwrap(),
            model,
            "env:PHENIX_UNUSED_TEST_KEY",
        ])
        .args(grants)
        .output()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn native_restore_checks_model_provider_workspace_and_exact_tool_grants() {
    let root = std::env::temp_dir().join(format!("phenix-native-binding-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let db = root.join("conversation.db");
    let a = root.join("a");
    let b = root.join("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    let file = a.join("notes");
    fs::write(&file, "first").unwrap();
    let grant = format!("notes={}", file.display());
    let run = |cwd: &Path, key, backend, model, grants: &[&str]| {
        launch(&db, cwd, &[key], backend, model, grants)
    };
    for cwd in [&a, &b] {
        assert!(
            run(cwd, "--workspace-id=stable", "openai", "model-a", &[&grant])
                .status
                .success()
        );
    }
    for (key, backend, model, grants) in [
        (
            "--workspace-id=other",
            "openai",
            "model-a",
            vec![grant.as_str()],
        ),
        (
            "--workspace-id=stable",
            "openrouter",
            "model-a",
            vec![grant.as_str()],
        ),
        (
            "--workspace-id=stable",
            "openai",
            "model-b",
            vec![grant.as_str()],
        ),
        ("--workspace-id=stable", "openai", "model-a", vec![]),
    ] {
        let changed = run(&b, key, backend, model, &grants);
        assert!(
            String::from_utf8_lossy(&changed.stderr).contains("stored binding"),
            "{changed:?}"
        );
    }
    fs::rename(&file, a.join("old")).unwrap();
    fs::write(&file, "replacement").unwrap();
    assert!(
        !run(&a, "--workspace-id=stable", "openai", "model-a", &[&grant])
            .status
            .success()
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn populated_unbound_journal_requires_adoption_and_cannot_be_rebound() {
    use phenix_agent::conversation::{Conversation, ConversationCodec, TurnRecord};
    use phenix_storage::{Address, Codec, Grant, Operation, Registry, Scope};
    let root = std::env::temp_dir().join(format!("phenix-adopt-binding-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let database = root.join("old.sqlite");
    {
        let registry = Registry::new();
        registry.mount_sqlite("conversation", &database).unwrap();
        let turns = Address::parse("store://conversation/turns").unwrap();
        registry
            .register(&turns, ConversationCodec.schema())
            .unwrap();
        let session = registry.session([Grant::new(
            Scope::Dataset(turns.clone()),
            [Operation::Read, Operation::Write],
        )]);
        Conversation::new(session, turns, None, None)
            .append(
                0,
                &TurnRecord {
                    prompt: "original".into(),
                    assistant: "answer".into(),
                    tools: vec![],
                },
            )
            .unwrap();
    }
    let run = |options: &[&str], model| launch(&database, &root, options, "openai", model, &[]);
    assert!(!run(&[], "model-a").status.success());
    assert!(
        run(&["--adopt-unbound-session"], "model-a")
            .status
            .success()
    );
    assert!(run(&[], "model-a").status.success());
    assert!(
        !run(&["--adopt-unbound-session"], "model-b")
            .status
            .success()
    );
    fs::remove_dir_all(root).unwrap();
}
