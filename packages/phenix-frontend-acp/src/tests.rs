use super::*;

#[test]
fn separate_acp_sessions_execute_and_cancel_while_one_native_job_is_blocked() {
    use serde_json::{Value as Json, json};
    use std::{io, sync::Mutex};

    let (mut client, incoming) = futures::channel::mpsc::channel(16);
    let (outgoing, messages) = channel();
    let (started, running) = channel();
    let (release, gate) = channel::<()>();
    let gate = Arc::new(Mutex::new(gate));
    let server = std::thread::spawn(move || {
        transport::serve_on(
            true,
            |_| Ok("workspace".into()),
            move |_, _, _| {
                let started = started.clone();
                let gate = gate.clone();
                let history = memory_history();
                let host = harness::compose(
                    |_| MockModel {
                        tool_by_prompt: [("wait".into(), "wait".into())].into(),
                        ..Default::default()
                    },
                    Environment::new().with_tool(Tool::new("wait", move |_: String| {
                        started.send(()).map_err(|e| e.to_string())?;
                        gate.lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(15))
                            .map_err(|e| e.to_string())?;
                        Ok("released".to_owned())
                    })),
                    BTreeMap::new(),
                    Composition {
                        extensions: vec![history.extension(), extension()],
                        ..Default::default()
                    },
                )?;
                Ok(Session::new(host, history, TurnLimits::default()))
            },
            None,
            move |_| {
                let sink = futures::sink::unfold(outgoing, |sender, line: String| async move {
                    sender.send(line).map_err(io::Error::other)?;
                    Ok::<_, io::Error>(sender)
                });
                acp::Lines::new(sink, incoming)
            },
        )
    });
    let mut send = |id: Option<u64>, method: &str, params: Json| {
        let mut frame = json!({"jsonrpc":"2.0", "method":method, "params":params});
        if let Some(id) = id {
            frame["id"] = json!(id);
        }
        client.try_send(Ok(frame.to_string())).unwrap();
    };
    let reply = |id| loop {
        let line = messages.recv_timeout(Duration::from_secs(5)).unwrap();
        let msg: Json = serde_json::from_str(&line).unwrap();
        if msg.get("id").is_some() {
            assert_eq!(msg["id"], json!(id));
            break msg;
        }
        assert_eq!(msg["method"], "session/update");
    };
    send(Some(1), "initialize", json!({"protocolVersion":1}));
    assert_eq!(reply(1)["result"]["protocolVersion"], 1);
    let mut open = |id| {
        send(Some(id), "session/new", json!({"cwd":"/","mcpServers":[]}));
        reply(id)["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let a = open(2);
    let b = open(3);
    let prompt = |session: &str, text: &str| json!({"sessionId":session,"prompt":[{"type":"text","text":text}]});
    send(Some(4), "session/prompt", prompt(&a, "wait"));
    running.recv_timeout(Duration::from_secs(5)).unwrap();
    send(Some(5), "session/prompt", prompt(&a, "duplicate"));
    assert!(reply(5)["error"].is_object());
    send(
        Some(6),
        "session/load",
        json!({"sessionId":a,"cwd":"/","mcpServers":[]}),
    );
    assert!(reply(6)["error"].is_object());
    send(None, "session/cancel", json!({"sessionId":b}));
    send(Some(7), "session/prompt", prompt(&b, "fast"));
    assert_eq!(reply(7)["result"]["stopReason"], "end_turn");
    send(None, "session/cancel", json!({"sessionId":a}));
    assert_eq!(reply(4)["result"]["stopReason"], "cancelled");
    release.send(()).unwrap();
    drop(client);
    server.join().unwrap().unwrap();
}
use phenix_agent::{
    ToolInvocation,
    conversation::ConversationCodec,
    harness::{self, Composition, Environment},
    mock::MockModel,
    tool_contract,
    tools::{Tool, ToolDescriptor},
};
use phenix_graph::{
    ComponentDef, ContractValue, Process, ProcessContext, ProcessEmission, Step,
    ValidatedResourceSet, Value,
};
use phenix_storage::{Address, Codec, Grant, Operation, Registry, Scope};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Sender, channel},
    },
    time::{Duration, Instant},
};

struct DeferredTool {
    started: Sender<()>,
    pending: Option<ToolInvocation>,
    emitted: bool,
}

impl Process for DeferredTool {
    fn step(&mut self, context: &mut ProcessContext) -> Result<Step, phenix_graph::Failure> {
        if self.emitted {
            self.emitted = false;
            return Ok(Step::Complete);
        }
        if let Some(invocation) = self.pending.take() {
            self.emitted = true;
            return Ok(Step::Emit(ProcessEmission::new(
                "output",
                Value::local(invocation.complete(ToolOutcome::Succeeded {
                    output: "resumed".into(),
                })),
            )));
        }
        let input = context.take("input").expect("tool invocation");
        self.pending = Some(input.borrow::<ToolInvocation>().unwrap().clone());
        self.started.send(()).unwrap();
        Ok(Step::WaitWake)
    }
}

fn memory_history() -> Conversation {
    let registry = Registry::new();
    registry.mount_memory("history").unwrap();
    let address = Address::parse("store://history/turns").unwrap();
    registry
        .register(&address, ConversationCodec.schema())
        .unwrap();
    Conversation::new(
        registry.session([Grant::new(
            Scope::Dataset(address.clone()),
            [Operation::Read, Operation::Write],
        )]),
        address,
        None,
        None,
    )
}

#[test]
fn replay_validates_late_records_before_exposing_any_history() {
    use phenix_agent::conversation::TurnAttempt;
    let registry = Registry::new();
    registry.mount_memory("journal").unwrap();
    let address = Address::parse("store://journal/turns").unwrap();
    registry
        .register(&address, ConversationCodec.schema())
        .unwrap();
    let store = registry.session([Grant::new(
        Scope::Dataset(address.clone()),
        [Operation::Read, Operation::Write],
    )]);
    let record = TurnAttempt {
        prompt: "recorded".into(),
        assistant: "answer".into(),
        tools: Vec::new(),
        complete: true,
        review: None,
    };
    store
        .put(&address, "0", &record, &ConversationCodec)
        .unwrap();
    let reviewed = TurnAttempt {
        complete: false,
        review: Some("reviewed".into()),
        ..record.clone()
    };
    store
        .put(&address, "1", &reviewed, &ConversationCodec)
        .unwrap();
    let mut session = session(channel().0);
    session.history = Conversation::new(store.clone(), address.clone(), None, None);
    let history = session.history.read_history().unwrap();
    assert_eq!(history.turns.len(), 1);
    assert_eq!(history.recoveries.len(), 1);
    assert_eq!(history.recoveries[0].index, 1);

    let invalid = TurnAttempt {
        complete: true,
        ..reviewed
    };
    store
        .put(&address, "2", &invalid, &ConversationCodec)
        .unwrap();
    let mut notices = Vec::new();
    assert!(
        session
            .replay("test", |notice| {
                notices.push(notice);
                Ok(())
            })
            .is_err()
    );
    assert!(notices.is_empty());
}

fn session(started: Sender<()>) -> Session {
    let history = memory_history();
    let tool = Tool::from_component(
        ToolDescriptor {
            name: "deferred".into(),
            description: String::new(),
            arguments: String::schema(),
            result: String::schema(),
        },
        ComponentDef::primitive(
            tool_contract().required().clone(),
            Arc::new(move || DeferredTool {
                started: started.clone(),
                pending: None,
                emitted: false,
            }),
        ),
    );
    let host = harness::compose(
        |_| MockModel {
            tool_by_prompt: [("wait".into(), "deferred".into())].into(),
            ..Default::default()
        },
        Environment::new()
            .place_tool("deferred", "deferred")
            .with_plugin(
                "external",
                tool,
                BTreeMap::from([("deferred".into(), ValidatedResourceSet::default())]),
            ),
        BTreeMap::new(),
        Composition {
            extensions: vec![history.extension(), extension()],
            ..Default::default()
        },
    )
    .unwrap();
    Session::new(host, history, Default::default())
}

fn prompt() -> PromptRequest {
    PromptRequest::new("test", vec![ContentBlock::Text(TextContent::new("wait"))])
}

#[test]
fn external_tool_wake_completes_and_persists_acp_turn() {
    let (started, waiting) = channel();
    let mut session = session(started);
    let generation = session.host.active().unwrap();
    let wake = generation
        .with_session(|s| s.wake_handle("deferred").unwrap())
        .unwrap();
    let notifier = std::thread::spawn(move || {
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        wake.wake()
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut notices = Vec::new();
    let response = session.prompt(
        prompt(),
        &mut JobWorker::new().unwrap(),
        || Instant::now() >= deadline,
        |_, _| false,
        |notice| {
            notices.push(notice);
            Ok(())
        },
    );
    assert!(notifier.join().unwrap());
    assert_eq!(response.unwrap().stop_reason, StopReason::EndTurn);
    assert_eq!(
        session.history.load().unwrap()[0].assistant,
        "mock: resumed"
    );
    assert!(
        notices
            .iter()
            .any(|notice| matches!(notice.update, SessionUpdate::ToolCallUpdate(_)))
    );
}

#[test]
fn native_conversation_waits_for_the_same_external_tool() {
    let (started, waiting) = channel();
    let session = session(started);
    let generation = session.host.active().unwrap();
    let wake = generation
        .with_session(|s| s.wake_handle("deferred").unwrap())
        .unwrap();
    let notifier = std::thread::spawn(move || {
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        wake.wake()
    });
    let response = session
        .history
        .run_turn(&generation, "wait".into(), Default::default(), |_| {});
    assert!(notifier.join().unwrap());
    response.unwrap();
    assert_eq!(
        session.history.load().unwrap()[0].assistant,
        "mock: resumed"
    );
}

#[test]
fn waiting_turn_cancels_rejects_stale_wake_and_restarts_after_recovery_review() {
    let (started, waiting) = channel();
    let mut session = session(started);
    let generation = session.host.active().unwrap();
    let stale_wake = generation
        .with_session(|s| s.wake_handle("deferred").unwrap())
        .unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let signal = cancelled.clone();
    let cancellation = std::thread::spawn(move || {
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        signal.store(true, Ordering::Release);
        waiting
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut worker = JobWorker::new().unwrap();
    let response = session.prompt(
        prompt(),
        &mut worker,
        || cancelled.load(Ordering::Acquire) || Instant::now() >= deadline,
        |_, _| false,
        |_| Ok(()),
    );
    let waiting = cancellation.join().unwrap();
    assert_eq!(response.unwrap().stop_reason, StopReason::Cancelled);
    assert!(session.history.load().unwrap().is_empty());
    assert!(!stale_wake.wake());
    assert!(
        session
            .prompt(prompt(), &mut worker, || false, |_, _| false, |_| Ok(()))
            .is_err()
    );
    let recovery = session.history.recoveries().unwrap().remove(0);
    assert!(recovery.attempt.tools[0].outcome.is_none());
    let mut replay = Vec::new();
    session
        .replay("test", |notice| {
            replay.push(serde_json::to_value(notice).unwrap());
            Ok(())
        })
        .unwrap();
    assert_eq!(replay.len(), 1);
    let update = &replay[0]["update"];
    assert_eq!(update["messageId"], format!("recovery:{}", recovery.index));
    assert_eq!(update["_meta"][RECOVERY], true);
    assert!(
        update["content"]["text"]
            .as_str()
            .unwrap()
            .contains("UNKNOWN")
    );
    let mut session = session.with_read_only_approval(ToolApproval::new("project", "fixture"));
    let mut asked = false;
    assert!(
        session
            .prompt(
                prompt(),
                &mut worker,
                || false,
                |id, title| {
                    assert_eq!(id, format!("review-{}", recovery.index));
                    assert!(title.contains("deferred") && title.contains("unknown"));
                    asked = true;
                    false
                },
                |_| Ok(())
            )
            .is_err()
    );
    assert!(asked && session.history.require_recovered().is_err());
    let wake = generation
        .with_session(|s| s.wake_handle("deferred").unwrap())
        .unwrap();
    let notifier = std::thread::spawn(move || {
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        wake.wake()
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    let response = session.prompt(
        prompt(),
        &mut worker,
        || Instant::now() >= deadline,
        |id, _| id.starts_with("review-"),
        |_| Ok(()),
    );
    assert!(notifier.join().unwrap());
    assert_eq!(response.unwrap().stop_reason, StopReason::EndTurn);
    assert_eq!(session.history.load().unwrap().len(), 1);
}

#[derive(Clone)]
struct Fragmented {
    chunk: String,
    count: usize,
}
impl phenix_agent::model::ModelBackend for Fragmented {
    fn respond(
        &mut self,
        _: phenix_agent::ModelInput,
        _: &phenix_agent::model::ModelProfile,
        _: Option<phenix_graph::process::Cancellation>,
    ) -> Result<phenix_agent::model::ModelStream, phenix_graph::Failure> {
        use phenix_agent::model::ModelOutput;
        let chunk = self.chunk.clone();
        Ok(Box::new(
            (0..self.count)
                .map(move |_| Ok(ModelOutput::Delta(chunk.clone())))
                .chain(std::iter::once(Ok(ModelOutput::Complete))),
        ))
    }
}

fn streaming(
    model: impl phenix_agent::model::ModelBackend + Clone + Sync,
    observe: bool,
    limits: TurnLimits,
) -> Session {
    use phenix_agent::{
        diagnostics::Diagnostics,
        model::{Model, ModelProfile},
    };
    let history = memory_history();
    let mut extensions = vec![history.extension(), extension()];
    if observe {
        let logger = Diagnostics::new("log", |_| {});
        let policy = logger.clone();
        extensions.push(Extension::new("log", logger, move |options, model| {
            policy.configure(options, "log", model.offer.clone(), &model.path);
            Ok(())
        }));
    }
    let host = harness::compose(
        |_| {
            Model::new(
                "stream",
                ModelProfile::new("fixture", "stream"),
                move || model.clone(),
            )
        },
        Environment::new(),
        BTreeMap::new(),
        Composition {
            extensions,
            ..Default::default()
        },
    )
    .unwrap();
    Session::new(host, history, limits)
}

#[test]
fn same_output_settles_across_chunking_observers_and_both_frontends() {
    // At over 4,096 deltas this exceeded the old job ceiling even without an observer.
    let output = "x".repeat(6000);
    let limits = TurnLimits {
        max_output_bytes: Some(output.len()),
        ..Default::default()
    };
    for observe in [false, true] {
        for (size, count) in [(output.as_str(), 1), ("x", 6000)] {
            let mut session = streaming(
                Fragmented {
                    chunk: size.into(),
                    count,
                },
                observe,
                limits,
            );
            let mut native_text = String::new();
            session
                .history
                .run_turn(
                    &session.host.active().unwrap(),
                    "native".into(),
                    limits,
                    |e| {
                        if let AgentEvent::Delta(text) = e {
                            native_text.push_str(text);
                        }
                    },
                )
                .unwrap();
            assert_eq!(native_text, output);
            let mut acp_text = String::new();
            let response = session
                .prompt(
                    prompt(),
                    &mut JobWorker::new().unwrap(),
                    || false,
                    |_, _| false,
                    |notice| {
                        if let SessionUpdate::AgentMessageChunk(chunk) = notice.update
                            && let ContentBlock::Text(text) = chunk.content
                        {
                            acp_text.push_str(&text.text);
                        }
                        Ok(())
                    },
                )
                .unwrap();
            assert_eq!(response.stop_reason, StopReason::EndTurn);
            assert_eq!(acp_text, output);
            let records = session.history.load().unwrap();
            assert_eq!(records.len(), 2);
            assert!(records.iter().all(|record| record.assistant == output));
        }
    }
}

#[test]
fn byte_and_stalled_work_limits_remain_effective_with_observers() {
    for (model, limit, cause) in [
        (
            Fragmented {
                chunk: "é".into(),
                count: 2,
            },
            TurnLimits {
                max_output_bytes: Some(3),
                ..Default::default()
            },
            TurnLimitExceeded::OutputBytes,
        ),
        (
            Fragmented {
                chunk: "".into(),
                count: 500,
            },
            TurnLimits {
                max_jobs_without_progress: Some(24),
                ..Default::default()
            },
            TurnLimitExceeded::JobsWithoutProgress,
        ),
    ] {
        let mut session = streaming(model, true, limit);
        let failure = session
            .history
            .run_turn(
                &session.host.active().unwrap(),
                "native".into(),
                limit,
                |_| {},
            )
            .unwrap_err();
        assert_eq!(failure.downcast_ref::<TurnLimitExceeded>(), Some(&cause));
        let failure = session
            .prompt(
                prompt(),
                &mut JobWorker::new().unwrap(),
                || false,
                |_, _| false,
                |_| Ok(()),
            )
            .unwrap_err();
        assert!(format!("{failure:?}").contains(&cause.to_string()));
        assert!(session.history.load().unwrap().is_empty());
    }
}

#[derive(Clone)]
struct FailingModel(phenix_graph::Failure);
impl phenix_agent::model::ModelBackend for FailingModel {
    fn respond(
        &mut self,
        _: phenix_agent::ModelInput,
        _: &phenix_agent::model::ModelProfile,
        _: Option<phenix_graph::process::Cancellation>,
    ) -> Result<phenix_agent::model::ModelStream, phenix_graph::Failure> {
        Err(self.0.clone())
    }
}

#[test]
fn acp_reports_typed_graph_limits_and_redacts_other_provider_errors() {
    for (failure, expected) in [
        (
            phenix_graph::Failure::external("private context", TurnLimitExceeded::ToolCalls),
            "turn tool call limit exceeded",
        ),
        (
            phenix_graph::Failure::external(
                "private context",
                std::io::Error::other("private provider detail"),
            ),
            "agent turn failed",
        ),
    ] {
        let mut session = streaming(FailingModel(failure), false, TurnLimits::default());
        let error = session
            .prompt(
                prompt(),
                &mut JobWorker::new().unwrap(),
                || false,
                |_, _| false,
                |_| Ok(()),
            )
            .unwrap_err();
        assert_eq!(
            error.data.as_ref().and_then(|data| data.as_str()),
            Some(expected)
        );
    }
}

#[test]
fn acp_shows_a_model_problem_to_the_user() {
    let shown = |problem: ModelProblem| {
        let mut session = streaming(FailingModel(problem.into()), false, TurnLimits::default());
        let error = session
            .prompt(
                prompt(),
                &mut JobWorker::new().unwrap(),
                || false,
                |_, _| false,
                |_| Ok(()),
            )
            .unwrap_err();
        error.data.unwrap()
    };
    let mut expected = serde_json::json!({
        "format": "phenix.basic.error.v1", "code": "ModelFailed", "message": "sign in first",
    });
    assert_eq!(shown(ModelProblem::new("sign in first")), expected);
    expected["message"] = "limit".into();
    expected["usage_limit"] = true.into();
    assert_eq!(shown(ModelProblem::usage_limit("limit")), expected);
}

#[test]
fn default_acp_turn_persists_large_output_and_survives_long_quiet_streams() {
    for chunk in [
        Fragmented {
            chunk: "x".repeat(2 * 1024 * 1024 + 1),
            count: 1,
        },
        Fragmented {
            chunk: String::new(),
            count: 4_100,
        },
    ] {
        let expected = chunk.chunk.len() * chunk.count;
        let mut session = streaming(chunk, false, TurnLimits::default());
        let answer = session
            .prompt(
                prompt(),
                &mut JobWorker::new().unwrap(),
                || false,
                |_, _| false,
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(answer.stop_reason, StopReason::EndTurn);
        assert_eq!(session.history.load().unwrap()[0].assistant.len(), expected);
    }
}
