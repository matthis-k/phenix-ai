//! One supervised `claude -p` process, which lasts for one turn.
use crate::{
    Paused, fail, pause, prompt,
    stream::{Decoder, Item, NOT_INSTALLED},
    tools::{self, Server, ToolRequest},
};
use phenix_agent::{ToolCall, ToolResult, model::ModelOutput};
use phenix_graph::{Failure, process::Cancellation};
use phenix_provider::Limits;
use phenix_provider_json::{Binding, Codecs};
use rmcp::model::{CallToolResult, ContentBlock};
use std::{
    collections::VecDeque,
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, sync_channel},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

pub(crate) const ARGUMENTS: &[&str] = &[
    "-p",
    "--output-format=stream-json",
    "--verbose",
    "--include-partial-messages",
    "--no-session-persistence",
    // None of its own tools, and nothing from the project or user configuration
    // that could run code: hooks, plugins, MCP servers, skills and CLAUDE.md.
    // `--safe-mode` would also remove the server that carries Phenix tools.
    "--tools=",
    "--restricted",
    "--strict-mcp-config",
    "--disable-slash-commands",
];

pub(crate) struct Session {
    child: Child,
    threads: Vec<JoinHandle<()>>,
    lines: Option<Receiver<Result<Vec<u8>, Failure>>>,
    decoder: Decoder,
    bindings: Vec<Binding>,
    server: Option<Server>,
    pending: Option<(ToolCall, oneshot::Sender<CallToolResult>)>,
    limits: Limits,
    sent: usize,
}

impl Session {
    pub(crate) fn start(
        executable: &Path,
        model: &str,
        prompt: String,
        bindings: Vec<Binding>,
        limits: Limits,
    ) -> Result<Self, Failure> {
        let mut command = Command::new(executable);
        command
            .args(ARGUMENTS)
            .arg(format!(
                "--system-prompt={}",
                prompt::system(!bindings.is_empty())
            ))
            .arg(format!("--model={model}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let server = if bindings.is_empty() {
            None
        } else {
            let server = Server::start(&bindings)?;
            server.configure(&mut command);
            Some(server)
        };
        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(NOT_INSTALLED.into());
            }
            Err(error) => return Err(Failure::external("Claude Code could not start", error)),
        };
        // Owns the child from here on, so every early return stops and reaps it.
        let mut session = Self {
            child,
            threads: Vec::new(),
            lines: None,
            decoder: Decoder::new(server.is_some().then_some(tools::SERVER)),
            bindings,
            server,
            pending: None,
            limits,
            sent: 0,
        };
        session.count_request(prompt.len())?;
        let mut stdin = session.child.stdin.take().expect("piped stdin");
        let stdout = session.child.stdout.take().expect("piped stdout");
        let (sender, lines) = sync_channel(8);
        session.lines = Some(lines);
        // Separate threads, so a full pipe in one direction cannot block the other.
        // A write error means that Claude Code exited; its output says why.
        session.spawn(move || drop(stdin.write_all(prompt.as_bytes())))?;
        let longest = limits.response_bytes.unwrap_or(usize::MAX);
        session.spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                let limit = u64::try_from(longest).unwrap_or(u64::MAX);
                let item = match reader
                    .by_ref()
                    .take(limit.saturating_add(1))
                    .read_until(b'\n', &mut line)
                {
                    Ok(0) => return,
                    Ok(read) if read > longest => Err(too_long()),
                    Ok(_) => Ok(line),
                    Err(error) => Err(Failure::external("Claude Code output failed", error)),
                };
                let stop = item.is_err();
                if sender.send(item).is_err() || stop {
                    return;
                }
            }
        })?;
        Ok(session)
    }

    fn spawn(&mut self, work: impl FnOnce() + Send + 'static) -> Result<(), Failure> {
        let thread = thread::Builder::new()
            .name("claude-code".into())
            .spawn(work)
            .map_err(|error| Failure::external("Claude Code worker could not start", error))?;
        self.threads.push(thread);
        Ok(())
    }

    /// Everything Phenix sent in this turn is part of each later request.
    fn count_request(&mut self, bytes: usize) -> Result<(), Failure> {
        self.sent += bytes;
        if self.limits.request_bytes.is_some_and(|max| self.sent > max) {
            return Err(fail("Claude Code request exceeds byte limit"));
        }
        Ok(())
    }

    /// Correct the model about an unusable call; pass on a usable one.
    fn accept(&mut self, request: ToolRequest) -> Option<ToolCall> {
        let call = self
            .bindings
            .iter()
            .enumerate()
            .find(|(index, _)| tools::name(*index) == request.name)
            .ok_or_else(|| fail("unknown tool"))
            .and_then(|(_, binding)| binding.call(&request.arguments));
        match call {
            Ok(call) => {
                self.decoder.used_tools = true;
                self.pending = Some((call.clone(), request.reply));
                Some(call)
            }
            Err(error) => {
                let text = ContentBlock::text(error.to_string());
                let _ = request.reply.send(CallToolResult::error(vec![text]));
                None
            }
        }
    }

    pub(crate) fn feedback(&mut self, result: &ToolResult, codecs: &Codecs) -> Result<(), Failure> {
        let (call, reply) = self
            .pending
            .take()
            .ok_or_else(|| fail("unsolicited Claude Code tool feedback"))?;
        if result.invocation().call() != &call {
            return Err(fail("Claude Code tool feedback mismatch"));
        }
        let outcome = result.outcome();
        let text = codecs.outcome(&call, outcome)?.to_string();
        self.count_request(text.len())?;
        let content = vec![ContentBlock::text(text)];
        // If Claude Code gave up on the call, its output says why.
        let _ = reply.send(if outcome.failure().is_some() {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        });
        Ok(())
    }

    /// Read until the turn ends or needs a tool. The time and response limits
    /// start again here, so waiting for approval does not consume them.
    pub(crate) fn respond(self, paused: Paused, activation: Option<Cancellation>) -> Response {
        Response {
            activation,
            deadline: self.limits.timeout.map(|timeout| Instant::now() + timeout),
            remaining: self.limits.response_bytes.unwrap_or(usize::MAX),
            session: Some(self),
            paused,
            ready: VecDeque::from([Ok(ModelOutput::Info)]),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.server.take();
        // Disconnect before joining: a reader blocked on a full channel must wake.
        self.lines.take();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn too_long() -> Failure {
    fail("Claude Code response exceeds byte limit")
}

pub(crate) struct Response {
    /// Absent once the response has ended.
    session: Option<Session>,
    paused: Paused,
    activation: Option<Cancellation>,
    deadline: Option<Instant>,
    remaining: usize,
    ready: VecDeque<Item>,
}

impl Response {
    fn read(&mut self) -> Result<Vec<Item>, Failure> {
        let session = self.session.as_mut().expect("active response");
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
            if session.decoder.message_ended
                && let Some(request) = session.server.as_ref().and_then(Server::poll)
                && let Some(call) = session.accept(request)
            {
                return Ok(vec![Ok(ModelOutput::Tool(call))]);
            }
            let lines = session.lines.as_ref().expect("live receiver");
            match lines.recv_timeout(Duration::from_millis(20)) {
                Ok(line) => {
                    let line = line?;
                    self.remaining = self
                        .remaining
                        .checked_sub(line.len())
                        .ok_or_else(too_long)?;
                    return session.decoder.line(&line);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(fail("Claude Code ended without a result"));
                }
            }
        }
    }
}

impl Iterator for Response {
    type Item = Item;

    fn next(&mut self) -> Option<Item> {
        while self.session.is_some() && self.ready.is_empty() {
            match self.read() {
                Ok(items) => self.ready.extend(items),
                Err(error) => self.ready.push_back(Err(error)),
            }
        }
        let item = self.ready.pop_front()?;
        match item {
            Ok(ModelOutput::Tool(_)) => drop(pause(&self.paused, self.session.take())),
            Ok(ModelOutput::Complete) | Err(_) => {
                self.session = None;
                self.ready.clear();
            }
            _ => {}
        }
        Some(item)
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use crate::stream::{NO_TOOLS, SIGNED_OUT};
    use phenix_agent::{ToolInvocation, ToolOutcome, model::ModelProblem, tools::ToolDescriptor};
    use phenix_graph::ContractValue;
    use std::{collections::BTreeMap, fs, path::PathBuf};

    /// A stand-in for `claude` that runs the given shell script.
    pub(crate) struct Fake(pub PathBuf);

    impl Fake {
        pub(crate) fn new(name: &str, script: &str) -> Self {
            let directory = std::env::temp_dir()
                .join(format!("phenix-claude-code-{}-{name}", std::process::id()));
            fs::create_dir_all(&directory).unwrap();
            let path = directory.join("claude");
            // A separate process writes the file. If this one did, a process that
            // another test starts meanwhile could briefly inherit the open file,
            // and Linux refuses to run a file that is open for writing.
            let written = Command::new("sh")
                .args(["-c", r#"printf '%s\n' "$1" > "$0" && chmod 700 "$0""#])
                .arg(&path)
                .arg(format!("#!/bin/sh\n{script}"))
                .status()
                .unwrap();
            assert!(written.success());
            Self(directory)
        }

        fn run(&self, prompt: &str, limits: Limits) -> Vec<Item> {
            Session::start(
                &self.0.join("claude"),
                "sonnet",
                prompt.into(),
                vec![],
                limits,
            )
            .unwrap()
            .respond(Paused::default(), None)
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
            "--restricted",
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
        let started = Session::start(
            Path::new("/nonexistent/claude"),
            "sonnet",
            String::new(),
            vec![],
            Limits::default(),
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

    /// Reports a connected server and one tool request, then waits for `go`.
    const CALLS: &str = r#"cd "$(dirname "$0")"
cat >/dev/null
printf '%s\n' "$@" > arguments
printf '%s' "$PHENIX_CLAUDE_CODE_MCP_TOKEN" > token
echo '{"type":"system","subtype":"init","mcp_servers":[{"name":"phenix","status":"connected"}]}'
echo '{"type":"stream_event","event":{"type":"message_start","message":{"id":"1"}}}'
echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Looking."}}}'
touch started
sleep 0.2
echo '{"type":"stream_event","event":{"type":"message_stop"}}'
while [ ! -e go ]; do sleep 0.02; done
echo '{"type":"stream_event","event":{"type":"message_start","message":{"id":"2"}}}'
echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Done"}}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"Done"}'"#;

    impl Fake {
        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.0.join(name)).unwrap()
        }

        fn call(&self, token: &str, arguments: serde_json::Value) -> String {
            let arguments_line = self.read("arguments");
            let config: serde_json::Value = arguments_line
                .lines()
                .find_map(|line| line.strip_prefix("--mcp-config="))
                .map(|config| serde_json::from_str(config).unwrap())
                .unwrap();
            assert!(!arguments_line.contains(&self.read("token")));
            let url = config["mcpServers"]["phenix"]["url"].as_str().unwrap();
            let address = url
                .strip_prefix("http://")
                .unwrap()
                .trim_end_matches('/')
                .to_owned();
            let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "tool_0", "arguments": arguments}})
            .to_string();
            let mut stream = std::net::TcpStream::connect(&address).unwrap();
            write!(
                stream,
                "POST / HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\n\
                 Accept: application/json, text/event-stream\r\nContent-Type: application/json\r\n\
                 Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            response
        }
    }

    fn offered() -> (Codecs, Vec<Binding>) {
        let mut codecs = Codecs::new();
        codecs.register(phenix_provider_json::text()).unwrap();
        let descriptor = ToolDescriptor {
            name: "read".into(),
            description: "Read".into(),
            arguments: String::schema(),
            result: String::schema(),
        };
        let catalog = BTreeMap::from([(
            "project".into(),
            BTreeMap::from([("read".into(), descriptor)]),
        )]);
        let bindings = codecs.bind(&catalog).unwrap();
        (codecs, bindings)
    }

    fn wait_for(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.exists() {
            assert!(Instant::now() < deadline, "{} is missing", path.display());
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_tool_call_waits_for_phenix_and_continues_in_the_same_process() {
        let fake = Fake::new("tools", CALLS);
        let (codecs, bindings) = offered();
        let session = Session::start(
            &fake.0.join("claude"),
            "sonnet",
            "x".into(),
            bindings,
            Limits::default(),
        )
        .unwrap();
        let paused = Paused::default();
        thread::scope(|scope| {
            let client = scope.spawn(|| {
                wait_for(&fake.0.join("started"));
                assert_eq!(fake.call("guess", serde_json::json!({"value": "a"})), "");
                // The model may correct itself; the turn goes on.
                let malformed = fake.call(&fake.read("token"), serde_json::json!({"path": "a"}));
                assert!(malformed.contains("only `value`"), "{malformed}");
                fake.call(&fake.read("token"), serde_json::json!({"value": "a.txt"}))
            });
            let items: Vec<_> = session.respond(paused.clone(), None).collect();
            // The text arrives before the request that follows it.
            assert_eq!(text(&items), "Looking.");
            let Some(Ok(ModelOutput::Tool(call))) = items.last() else {
                panic!("expected a tool request");
            };
            assert_eq!((&*call.environment, &*call.name), ("project", "read"));
            assert_eq!(call.arguments.as_text(), Some("a.txt"));
            assert!(!client.is_finished(), "the call must wait for Phenix");

            let mut session = pause(&paused, None).unwrap();
            let denied = ToolInvocation::new(call.clone()).complete(ToolOutcome::Failed {
                output: None,
                reason: "declined".into(),
            });
            session.feedback(&denied, &codecs).unwrap();
            assert!(session.feedback(&denied, &codecs).is_err());
            let response = client.join().unwrap();
            assert!(response.contains("declined") && response.contains(r#""isError":true"#));
            fs::write(fake.0.join("go"), "").unwrap();
            let items: Vec<_> = session.respond(paused.clone(), None).collect();
            assert_eq!(text(&items), "Done");
            assert!(matches!(items.last(), Some(Ok(ModelOutput::Complete))));
        });
    }

    #[test]
    fn a_turn_without_its_offered_tools_fails() {
        let fake = Fake::new(
            "no-tools",
            r#"cat >/dev/null
echo '{"type":"system","subtype":"init","mcp_servers":[{"name":"phenix","status":"failed"}]}'
exec sleep 30"#,
        );
        let (_, bindings) = offered();
        let session = Session::start(
            &fake.0.join("claude"),
            "sonnet",
            "x".into(),
            bindings,
            Limits::default(),
        )
        .unwrap();
        let Some(Err(error)) = session.respond(Paused::default(), None).last() else {
            panic!("expected a failure");
        };
        assert_eq!(ModelProblem::from_error(&error), Some(&NO_TOOLS));
    }
}
