//! One supervised `claude -p` process and its newline-delimited JSON output.
//! <https://code.claude.com/docs/en/headless#stream-responses>
use crate::{fail, prompt::SYSTEM};
use phenix_agent::model::{
    ModelOutput, ModelProblem, ModelStream,
    status::{ProviderStatus, Usage},
};
use phenix_graph::{Failure, process::Cancellation};
use phenix_provider::Limits;
use serde_json::Value;
use std::{
    collections::VecDeque,
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, sync_channel},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const ARGUMENTS: &[&str] = &[
    "-p",
    "--output-format=stream-json",
    "--verbose",
    "--include-partial-messages",
    "--no-session-persistence",
    // No tools, and nothing from the project or user configuration that could
    // run code: hooks, plugins, MCP servers, skills and CLAUDE.md.
    "--tools=",
    "--safe-mode",
    "--strict-mcp-config",
    "--disable-slash-commands",
];

pub(crate) fn start(
    executable: &Path,
    model: &str,
    prompt: String,
    limits: Limits,
    activation: Option<Cancellation>,
) -> Result<ModelStream, Failure> {
    let child = Command::new(executable)
        .args(ARGUMENTS)
        .arg(format!("--system-prompt={SYSTEM}"))
        .arg(format!("--model={model}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let child = match child {
        Ok(child) => child,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(NOT_INSTALLED.into());
        }
        Err(error) => return Err(Failure::external("Claude Code could not start", error)),
    };
    // Owns the child from here on, so every early return stops and reaps it.
    let mut stream = Stream {
        child,
        threads: Vec::new(),
        lines: None,
        activation,
        deadline: limits.timeout.map(|timeout| Instant::now() + timeout),
        decoder: Decoder::default(),
        ready: VecDeque::from([Ok(ModelOutput::Info)]),
        finished: false,
    };
    let mut stdin = stream.child.stdin.take().expect("piped stdin");
    let stdout = stream.child.stdout.take().expect("piped stdout");
    let (sender, lines) = sync_channel(8);
    stream.lines = Some(lines);
    let budget = limits.response_bytes.unwrap_or(usize::MAX);
    // Separate threads, so a full pipe in one direction cannot block the other.
    // A write error means that Claude Code exited; its output says why.
    stream.spawn(move || drop(stdin.write_all(prompt.as_bytes())))?;
    stream.spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut remaining = budget;
        loop {
            let mut line = Vec::new();
            let limit = u64::try_from(remaining).unwrap_or(u64::MAX);
            let item = match reader
                .by_ref()
                .take(limit.saturating_add(1))
                .read_until(b'\n', &mut line)
            {
                Ok(0) => return,
                Ok(read) if read > remaining => {
                    Err(fail("Claude Code response exceeds byte limit"))
                }
                Ok(read) => {
                    remaining -= read;
                    Ok(line)
                }
                Err(error) => Err(Failure::external("Claude Code output failed", error)),
            };
            let stop = item.is_err();
            if sender.send(item).is_err() || stop {
                return;
            }
        }
    })?;
    Ok(Box::new(stream))
}

const NOT_INSTALLED: ModelProblem = ModelProblem(
    "Claude Code is not installed, or `claude` is not on the PATH that started Phenix.",
);
const SIGNED_OUT: ModelProblem = ModelProblem(
    "Claude Code is not signed in. Run `claude` in a terminal, sign in, then send again.",
);
const LIMITED: ModelProblem = ModelProblem(
    "Claude Code reached a usage or rate limit. Run `claude` and enter /usage to see when it resets.",
);
const NO_MODEL: ModelProblem =
    ModelProblem("Your Claude account cannot use this model. Start a new chat with another one.");
const FAILED: ModelProblem =
    ModelProblem("Claude Code could not answer. Run `claude` in a terminal to see why.");

type Item = Result<ModelOutput, Failure>;

struct Stream {
    child: Child,
    threads: Vec<JoinHandle<()>>,
    lines: Option<Receiver<Result<Vec<u8>, Failure>>>,
    activation: Option<Cancellation>,
    deadline: Option<Instant>,
    decoder: Decoder,
    ready: VecDeque<Item>,
    finished: bool,
}

impl Stream {
    fn spawn(&mut self, work: impl FnOnce() + Send + 'static) -> Result<(), Failure> {
        let thread = thread::Builder::new()
            .name("claude-code".into())
            .spawn(work)
            .map_err(|error| Failure::external("Claude Code worker could not start", error))?;
        self.threads.push(thread);
        Ok(())
    }

    fn receive(&self) -> Result<Vec<u8>, Failure> {
        loop {
            if self
                .activation
                .as_ref()
                .is_some_and(Cancellation::is_cancelled)
            {
                return Err(fail("model activation cancelled"));
            }
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Err(fail("Claude Code exceeded the provider timeout"));
            }
            let lines = self.lines.as_ref().expect("live receiver");
            match lines.recv_timeout(Duration::from_millis(20)) {
                Ok(line) => return line,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(fail("Claude Code ended without a result"));
                }
            }
        }
    }
}

impl Iterator for Stream {
    type Item = Item;

    fn next(&mut self) -> Option<Item> {
        while !self.finished && self.ready.is_empty() {
            match self.receive().and_then(|line| self.decoder.line(&line)) {
                Ok(items) => self.ready.extend(items),
                Err(error) => self.ready.push_back(Err(error)),
            }
        }
        let item = self.ready.pop_front()?;
        if matches!(item, Ok(ModelOutput::Complete) | Err(_)) {
            self.finished = true;
            self.ready.clear();
        }
        Some(item)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Disconnect before joining: a reader blocked on a full channel must wake.
        self.lines.take();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
struct Decoder {
    text: String,
    problem: Option<ModelProblem>,
}

impl Decoder {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Item>, Failure> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(vec![]);
        }
        let event: Value = serde_json::from_slice(line)
            .map_err(|error| Failure::external("invalid Claude Code output", error))?;
        match event["type"].as_str() {
            Some("stream_event") => {
                let delta = &event["event"]["delta"];
                if event["event"]["type"] != "content_block_delta" || delta["type"] != "text_delta"
                {
                    return Ok(vec![]);
                }
                let text = delta["text"]
                    .as_str()
                    .ok_or_else(|| fail("invalid Claude Code text"))?;
                self.text.push_str(text);
                Ok(vec![Ok(ModelOutput::Delta(text.into()))])
            }
            Some("result") => self.result(&event),
            Some("assistant") => {
                // A complete copy of streamed text, or an API error category.
                self.problem = event["error"].as_str().map(|category| match category {
                    "authentication_failed" | "oauth_org_not_allowed" => SIGNED_OUT,
                    "rate_limit" | "billing_error" => LIMITED,
                    "model_not_found" => NO_MODEL,
                    _ => FAILED,
                });
                Ok(vec![])
            }
            // Session metadata and retries.
            Some(_) => Ok(vec![]),
            None => Err(fail("invalid Claude Code output")),
        }
    }

    fn result(&self, event: &Value) -> Result<Vec<Item>, Failure> {
        let text = event["result"].as_str().unwrap_or_default();
        // API failures keep the subtype "success", so check both fields.
        if event["is_error"] != false || event["subtype"] != "success" {
            return Err(self.problem.unwrap_or(FAILED).into());
        }
        let mut items = Vec::new();
        if self.text.is_empty() {
            // A fallback to a non-streaming request reports only the final text.
            if text.is_empty() {
                return Err(fail("Claude Code returned no text"));
            }
            items.push(Ok(ModelOutput::Delta(text.into())));
        } else if !self.text.ends_with(text) {
            return Err(fail("Claude Code result differs from its stream"));
        }
        let usage = &event["usage"];
        let count = |key: &str| usage[key].as_u64();
        let cached = count("cache_read_input_tokens");
        // Anthropic counts cached input separately; Phenix includes it.
        let input = count("input_tokens").map(|tokens| {
            tokens + cached.unwrap_or(0) + count("cache_creation_input_tokens").unwrap_or(0)
        });
        items.push(Ok(ModelOutput::Status(ProviderStatus {
            usage: usage.is_object().then(|| Usage {
                input_tokens: input,
                output_tokens: count("output_tokens"),
                cached_input_tokens: cached,
                reasoning_tokens: usage["output_tokens_details"]["thinking_tokens"].as_u64(),
            }),
            ..Default::default()
        })));
        items.push(Ok(ModelOutput::Complete));
        Ok(items)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

    /// A stand-in for `claude` that runs the given shell script.
    struct Fake(PathBuf);

    impl Fake {
        fn new(name: &str, script: &str) -> Self {
            let directory = std::env::temp_dir()
                .join(format!("phenix-claude-code-{}-{name}", std::process::id()));
            fs::create_dir_all(&directory).unwrap();
            let path = directory.join("claude");
            fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            Self(directory)
        }

        fn run(&self, prompt: &str, limits: Limits) -> Vec<Item> {
            start(
                &self.0.join("claude"),
                "sonnet",
                prompt.into(),
                limits,
                None,
            )
            .unwrap()
            .collect()
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn text(items: &[Item]) -> String {
        items
            .iter()
            .filter_map(|item| match item {
                Ok(ModelOutput::Delta(text)) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    const HELLO: &str = r#"
echo '{"type":"system","subtype":"init","tools":[]}'
echo '{"type":"stream_event","event":{"type":"message_start"}}'
echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hidden"}}}'
echo '{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hel"}}}'
echo '{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"lo"}}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"Hello","usage":{"input_tokens":7,"cache_read_input_tokens":3,"output_tokens":9}}'
"#;

    #[test]
    fn streams_text_and_reports_usage() {
        let items =
            Fake::new("hello", &format!("cat >/dev/null\n{HELLO}")).run("x", Limits::default());
        assert_eq!(text(&items), "Hello");
        let [
            ..,
            Ok(ModelOutput::Status(status)),
            Ok(ModelOutput::Complete),
        ] = items.as_slice()
        else {
            panic!("expected usage and completion");
        };
        let usage = status.usage.as_ref().unwrap();
        assert_eq!(
            (usage.input_tokens, usage.output_tokens),
            (Some(10), Some(9))
        );
    }

    #[test]
    fn passes_the_prompt_on_stdin_and_turns_off_tools() {
        let fake = Fake::new(
            "arguments",
            &format!(
                "cd \"$(dirname \"$0\")\"\ncat > stdin\nprintf '%s\\n' \"$@\" > arguments\n{HELLO}"
            ),
        );
        // Larger than a pipe buffer in both directions.
        let prompt = "p".repeat(300 * 1024);
        fake.run(&prompt, Limits::default());
        assert_eq!(fs::read_to_string(fake.0.join("stdin")).unwrap(), prompt);
        let arguments = fs::read_to_string(fake.0.join("arguments")).unwrap();
        for expected in [
            "--tools=",
            "--safe-mode",
            "--strict-mcp-config",
            "--model=sonnet",
        ] {
            assert!(
                arguments.lines().any(|line| line == expected),
                "{arguments}"
            );
        }
    }

    #[test]
    fn errors_say_what_to_do_without_relaying_provider_text() {
        let items = Fake::new(
            "signed-out",
            r#"cat >/dev/null
echo '{"type":"assistant","message":{},"error":"authentication_failed"}'
echo '{"type":"result","subtype":"success","is_error":true,"result":"provider detail"}'
exit 1"#,
        )
        .run("x", Limits::default());
        assert_eq!(text(&items), "");
        let Some(Err(error)) = items.last() else {
            panic!("expected a failure");
        };
        assert_eq!(ModelProblem::from_error(error), Some(&SIGNED_OUT));
    }

    #[test]
    fn a_missing_executable_is_explained() {
        let started = start(
            Path::new("/nonexistent/claude"),
            "sonnet",
            String::new(),
            Limits::default(),
            None,
        );
        let error = started.err().unwrap();
        assert_eq!(ModelProblem::from_error(&error), Some(&NOT_INSTALLED));
    }

    #[test]
    fn incomplete_or_oversized_output_never_completes() {
        for (name, script, limits) in [
            ("early-exit", "exit 0", Limits::default()),
            ("garbage", "echo nonsense", Limits::default()),
            (
                "mismatch",
                r#"echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"a"}}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"b"}'"#,
                Limits::default(),
            ),
            (
                "oversized",
                HELLO,
                Limits {
                    response_bytes: Some(64),
                    ..Default::default()
                },
            ),
        ] {
            let items = Fake::new(name, script).run("x", limits);
            assert!(items.last().unwrap().is_err(), "{name}");
        }
    }

    #[test]
    fn a_silent_process_is_stopped_at_the_deadline() {
        let started = Instant::now();
        let items = Fake::new("silent", "exec sleep 30").run(
            "x",
            Limits {
                timeout: Some(Duration::from_millis(200)),
                ..Default::default()
            },
        );
        assert!(items.last().unwrap().is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
