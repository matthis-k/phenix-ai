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
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"ab\ncd\n")
            .unwrap();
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
