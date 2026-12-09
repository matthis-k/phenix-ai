use std::{
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn executable_runs_both_profiles_over_stdio() {
    for profile in ["local", "advanced"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_phenix-agent"))
            .args([
                "run",
                "--frontend",
                "terminal",
                "--profile",
                profile,
                "--provider",
                "fake",
                "--database",
                ":memory:",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"ab\ncd\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"fake: abab\nfake: cdcd\n");
    }
}

#[test]
fn invalid_profile_fails_before_opening_storage() {
    let output = Command::new(env!("CARGO_BIN_EXE_phenix-agent"))
        .args([
            "run",
            "--frontend",
            "terminal",
            "--profile",
            "advanced",
            "--provider",
            "openai",
            "--database",
            ":memory:",
            "--model",
            "model",
            "--connection",
            "api",
            "--protocol",
            "chat-completions",
            "--credential",
            "env:KEY",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn launcher_turn_limits_reach_the_native_session() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_phenix-agent"))
        .args([
            "run",
            "--frontend",
            "terminal",
            "--profile",
            "local",
            "--provider",
            "fake",
            "--database",
            ":memory:",
            "--max-tool-calls=0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"ab\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("turn tool call limit exceeded"));
    assert!(!output.stdout.ends_with(b"\n"));
}

#[test]
fn default_launcher_accepts_more_than_128_durable_turns() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_phenix-agent"))
        .args([
            "run",
            "--frontend",
            "terminal",
            "--profile",
            "local",
            "--provider",
            "fake",
            "--database",
            ":memory:",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all("a\n".repeat(129).as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "fake: aa\n".repeat(129)
    );
}

#[test]
fn rejects_missing_remote_selection_before_creating_database() {
    let path = std::env::temp_dir().join(format!(
        "phenix-invalid-selection-{}.sqlite",
        std::process::id()
    ));
    assert!(!path.exists());
    let output = Command::new(env!("CARGO_BIN_EXE_phenix-agent"))
        .args([
            "run",
            "--frontend",
            "terminal",
            "--profile",
            "local",
            "--provider",
            "openai",
            "--database",
            path.to_str().unwrap(),
            "--connection",
            "api",
            "--protocol",
            "not-a-protocol",
            "--model",
            "model",
            "--credential",
            "env:PHENIX_TEST_KEY",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!path.exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown connection protocol"));
}

#[test]
fn generated_help_and_provider_inventory_are_available() {
    let binary = env!("CARGO_BIN_EXE_phenix-agent");
    let help = Command::new(binary)
        .args(["run", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    for option in [
        "--frontend",
        "--provider",
        "--connection",
        "--protocol",
        "--credential",
    ] {
        assert!(help.contains(option), "{option}");
    }
    let list = Command::new(binary)
        .args(["provider", "list"])
        .output()
        .unwrap();
    assert!(list.status.success());
    let ids: Vec<String> = serde_json::from_slice(&list.stdout).unwrap();
    assert!(ids.iter().any(|id| id == "ovhcloud-anonymous"));
}
