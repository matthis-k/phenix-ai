use super::*;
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

fn session(started: Sender<()>) -> Session {
    let registry = Registry::new();
    registry.mount_memory("history").unwrap();
    let address = Address::parse("store://history/turns").unwrap();
    registry
        .register(&address, ConversationCodec.schema())
        .unwrap();
    let history = Conversation::new(
        registry.session([Grant::new(
            Scope::Dataset(address.clone()),
            [Operation::Read, Operation::Write],
        )]),
        address,
        8,
        128 * 1024,
    );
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
        Environment::new().with_plugin(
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
    Session::new(host, history)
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
        .run_turn(&generation, "wait".into(), 256, |_| {});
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
        |_| Ok(()),
    );
    let waiting = cancellation.join().unwrap();
    assert_eq!(response.unwrap().stop_reason, StopReason::Cancelled);
    assert!(session.history.load().unwrap().is_empty());
    assert!(!stale_wake.wake());
    assert!(
        session
            .prompt(prompt(), &mut worker, || false, |_| Ok(()))
            .is_err()
    );
    let recovery = session.history.recoveries().unwrap().remove(0);
    assert!(recovery.attempt.tools[0].outcome.is_none());
    let mut replay = Vec::new();
    session
        .replay("test", |notice| {
            replay.push(format!("{notice:?}"));
            Ok(())
        })
        .unwrap();
    assert!(replay.iter().any(|notice| notice.contains("UNKNOWN")));
    session
        .history
        .acknowledge(
            &recovery,
            "Fixture has no external effects; permit a new turn.".into(),
        )
        .unwrap();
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
        |_| Ok(()),
    );
    assert!(notifier.join().unwrap());
    assert_eq!(response.unwrap().stop_reason, StopReason::EndTurn);
    assert_eq!(session.history.load().unwrap().len(), 1);
}
