#![cfg(unix)]

use std::{fs, process::Command};

#[test]
fn native_restore_checks_exact_provider_model_workspace_and_grants() {
    let root = std::env::temp_dir().join(format!("phenix-native-binding-{}", std::process::id()));
    let db = root.join("conversation.sqlite");
    let a = root.join("a");
    let b = root.join("b");
    fs::create_dir_all(&a).unwrap();
    fs::create_dir(&b).unwrap();
    let file = a.join("notes");
    fs::write(&file, "first").unwrap();
    let grant = format!("notes={}", file.display());
    let run = |cwd: &std::path::Path, key, provider, model, grants: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_phenix-agent"))
            .current_dir(cwd)
            .args([
                "run",
                "--frontend",
                "terminal",
                "--profile",
                "local",
                "--database",
                db.to_str().unwrap(),
                "--workspace-id",
                key,
                "--provider",
                provider,
                "--connection",
                "api",
                "--protocol",
                "chat-completions",
                "--model",
                model,
                "--credential",
                "env:PHENIX_UNUSED_TEST_KEY",
            ])
            .args(grants)
            .output()
            .unwrap()
    };
    for cwd in [&a, &b] {
        let result = run(cwd, "stable", "openai", "model-a", &["--file", &grant]);
        assert!(result.status.success(), "{result:?}");
    }
    let assert_mismatch = |result: std::process::Output| {
        assert!(!result.status.success(), "{result:?}");
        assert!(result.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("stored binding"),
            "{result:?}"
        );
    };
    for (workspace, provider, model, grants) in [
        ("other", "openai", "model-a", vec!["--file", grant.as_str()]),
        (
            "stable",
            "openrouter",
            "model-a",
            vec!["--file", grant.as_str()],
        ),
        (
            "stable",
            "openai",
            "model-b",
            vec!["--file", grant.as_str()],
        ),
        ("stable", "openai", "model-a", vec![]),
    ] {
        assert_mismatch(run(&b, workspace, provider, model, &grants));
    }
    fs::rename(&file, a.join("old")).unwrap();
    fs::write(&file, "replacement").unwrap();
    assert_mismatch(run(&a, "stable", "openai", "model-a", &["--file", &grant]));
    fs::remove_dir_all(root).unwrap();
}
