use std::{
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn executable_runs_both_profiles_over_stdio() {
    for profile in ["local", "advanced"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_phenix-agent"))
            .args(["fake", profile, ":memory:"])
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
        .args(["openai", "advanced", ":memory:", "model", "KEY"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn launcher_turn_limits_reach_the_native_session() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_phenix-agent"))
        .args(["--max-tool-calls=0", "fake", "local", ":memory:"])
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
        .args(["fake", "local", ":memory:"])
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
