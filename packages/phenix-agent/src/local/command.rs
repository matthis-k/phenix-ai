//! Host-defined fixed command aliases, not a shell or a sandbox. Commands
//! run with the host user's OS authority but without inherited secrets.
use crate::tools::Tool;
use rustix::{
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    process::{Pid, Signal, kill_process_group},
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub const RUN: &str = "run-command";
pub const COMMANDS: &str = "approved-commands";
const MAX_OUTPUT: usize = 64 * 1024;

pub struct Commands {
    root: File,
    aliases: BTreeMap<String, Vec<String>>,
    timeout: Duration,
}

impl Commands {
    pub fn new(
        root: File,
        aliases: BTreeMap<String, Vec<String>>,
        timeout: Duration,
    ) -> Result<Self, String> {
        if !root.metadata().map_err(|e| e.to_string())?.is_dir()
            || aliases.is_empty()
            || aliases.len() > 32
            || timeout.is_zero()
            || timeout > Duration::from_secs(120)
        {
            return Err("invalid command capability".into());
        }
        for (alias, argv) in &aliases {
            if alias.is_empty()
                || alias.len() > 64
                || !alias
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                || argv.is_empty()
                || argv.len() > 64
                || !Path::new(&argv[0]).is_absolute()
                || argv
                    .iter()
                    .any(|arg| arg.len() > 4096 || arg.contains('\0'))
            {
                return Err("invalid command alias or argv".into());
            }
        }
        Ok(Self {
            root,
            aliases,
            timeout,
        })
    }

    pub fn run(&self, alias: &str) -> Result<String, String> {
        self.run_cancellable(alias, || false)
    }

    pub fn run_cancellable(
        &self,
        alias: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<String, String> {
        if cancelled() {
            return Err("command cancelled".into());
        }
        let argv = self.aliases.get(alias).ok_or("command alias not granted")?;
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .current_dir(format!("/proc/self/fd/{}", self.root.as_raw_fd()))
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        // PATH is useful for trusted build commands spawning children. No
        // other environment variables, including API keys, are inherited.
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        let mut child = command.spawn().map_err(|e| e.to_string())?;
        let result = self.collect(&mut child, cancelled);
        if result.is_err() && matches!(child.try_wait(), Ok(None)) {
            // Only signal while the direct child is still unreaped. Its
            // process group ID cannot have been recycled in that interval.
            if let Some(pid) = Pid::from_raw(child.id() as i32) {
                let _ = kill_process_group(pid, Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    fn collect(
        &self,
        child: &mut Child,
        cancelled: impl Fn() -> bool,
    ) -> Result<String, String> {
        let mut stdout = child.stdout.take().ok_or("missing stdout")?;
        let mut stderr = child.stderr.take().ok_or("missing stderr")?;
        for fd in [stdout.as_fd(), stderr.as_fd()] {
            let flags = fcntl_getfl(fd).map_err(|e| e.to_string())?;
            fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(|e| e.to_string())?;
        }
        let deadline = Instant::now() + self.timeout;
        let mut out = Vec::new();
        let mut err = Vec::new();
        loop {
            if cancelled() {
                return Err("command cancelled".into());
            }
            drain(&mut stdout, &mut out)?;
            drain(&mut stderr, &mut err)?;
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                // The direct child has exited; do not wait indefinitely for
                // a descendant holding a pipe or signal a reaped PID.
                drain(&mut stdout, &mut out)?;
                drain(&mut stderr, &mut err)?;
                return Ok(format!(
                    "exit: {}\nstdout:\n{}\nstderr:\n{}",
                    status,
                    String::from_utf8_lossy(&out),
                    String::from_utf8_lossy(&err)
                ));
            }
            if Instant::now() >= deadline {
                return Err("command timed out".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

use std::os::fd::AsFd;

fn drain(reader: &mut impl Read, output: &mut Vec<u8>) -> Result<(), String> {
    let mut buffer = [0_u8; 4096];
    // Bound work per cycle even when a process floods the pipe.
    for _ in 0..16 {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                if output.len() + count > MAX_OUTPUT {
                    return Err("command output limit exceeded".into());
                }
                output.extend_from_slice(&buffer[..count]);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

pub fn run_tool() -> Tool {
    Tool::with_resource_context(
        RUN,
        COMMANDS,
        |commands: &Commands, context, alias: String| {
            commands.run_cancellable(&alias, || context.is_cancelled())
        },
    )
    .description("Run a host-approved fixed command alias without model-supplied arguments")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "subprocess fixture only"]
    fn slow_fixture() {
        std::thread::sleep(Duration::from_secs(5));
    }

    #[test]
    fn command_grant_runs_only_approved_aliases_and_times_out() {
        let exe = std::env::current_exe()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let root = File::open(std::env::current_dir().unwrap()).unwrap();
        let commands = Commands::new(
            root,
            BTreeMap::from([
                ("list".into(), vec![exe.clone(), "--list".into()]),
                (
                    "slow".into(),
                    vec![
                        exe,
                        "--ignored".into(),
                        "--exact".into(),
                        "local::command::tests::slow_fixture".into(),
                    ],
                ),
            ]),
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(commands.run("list").unwrap().contains("slow_fixture"));
        assert!(commands.run("missing").is_err());
        assert_eq!(commands.run("slow").unwrap_err(), "command timed out");
        let began = Instant::now();
        assert_eq!(
            commands
                .run_cancellable("slow", || began.elapsed() >= Duration::from_millis(100))
                .unwrap_err(),
            "command cancelled"
        );
    }
}
