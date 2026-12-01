//! Durable effects across provider failure, cancellation, write failure and exit.
use phenix_agent::{
    AgentEvent, ModelInput, ToolCall, ToolOutcome,
    conversation::{Conversation, ConversationCodec, ConversationPoll},
    frontend::worker::JobWorker,
    harness::{self, Composition, Environment},
    mock::MockModel,
    model::{Model, ModelBackend, ModelOutput, ModelProfile, ModelStream, context::ModelContext},
    tools::Tool,
};
use phenix_graph::Failure;
use phenix_storage::{Address, Codec, Grant, Operation, Registry, Scope};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

fn conversation(registry: Registry) -> Conversation {
    let address = Address::parse("store://history/turns").unwrap();
    registry
        .register(&address, ConversationCodec.schema())
        .unwrap();
    let session = registry.session([Grant::new(
        Scope::Dataset(address.clone()),
        [Operation::Read, Operation::Write],
    )]);
    Conversation::new(session, address, 16, 128 * 1024)
}
fn provision(path: &Path) -> Conversation {
    let registry = Registry::new();
    registry.mount_sqlite("history", path).unwrap();
    conversation(registry)
}
fn directory(label: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "phenix-recovery-{label}-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir(&path).unwrap();
    path
}
fn environments(tool: Tool, environment: &str) -> (Environment, BTreeMap<String, Environment>) {
    let tools = Environment::new().with_tool(tool);
    if environment == "local" {
        (tools, BTreeMap::new())
    } else {
        (Environment::new(), [(environment.into(), tools)].into())
    }
}

#[derive(Clone)]
struct FailAfterTool {
    environment: String,
}
impl ModelBackend for FailAfterTool {
    fn respond(
        &mut self,
        input: ModelInput,
        _: &ModelProfile,
        _: &ModelContext,
        _: Option<phenix_graph::process::Cancellation>,
    ) -> Result<ModelStream, Failure> {
        match input {
            ModelInput::Prompt(_) => Ok(Box::new(
                [Ok(ModelOutput::Tool(ToolCall {
                    name: "effect".into(),
                    arguments: "change".into(),
                    environment: self.environment.clone(),
                }))]
                .into_iter(),
            )),
            ModelInput::ToolResult(_) => {
                Err(Failure::application_message("provider failed after tool"))
            }
        }
    }
}

#[test]
fn successful_effect_is_recorded_before_later_model_failure_in_both_profiles() {
    for environment in ["local", "remote"] {
        let root = directory(environment);
        let database = root.join("conversation.sqlite");
        let effect = root.join("effect.txt");
        let history = provision(&database);
        let destination = effect.clone();
        let (local, additional) = environments(
            Tool::new("effect", move |_: String| {
                std::fs::write(&destination, "changed").unwrap();
                Ok("changed".to_owned())
            }),
            environment,
        );
        let backend = FailAfterTool {
            environment: environment.into(),
        };
        let host = harness::compose(
            |context| {
                Model::new(
                    "model",
                    ModelProfile::new("test", "fail"),
                    context.clone(),
                    move || backend.clone(),
                )
            },
            local,
            additional,
            Composition {
                extensions: vec![history.extension()],
                ..Default::default()
            },
        )
        .unwrap();
        let generation = host.active().unwrap();
        assert!(
            history
                .run_turn(&generation, "change".into(), Default::default(), |_| {})
                .is_err()
        );
        assert!(history.load().unwrap().is_empty());
        assert!(
            history
                .begin(&generation, "must not retry".into(), Default::default())
                .is_err()
        );
        drop(generation);
        drop(host);
        drop(history);

        let history = provision(&database);
        assert_eq!(std::fs::read_to_string(&effect).unwrap(), "changed");
        let recovery = history.recoveries().unwrap().remove(0);
        assert_eq!(recovery.attempt.tools.len(), 1);
        assert!(matches!(
            recovery.attempt.tools[0].outcome,
            Some(ToolOutcome::Succeeded { .. })
        ));
        assert!(history.require_recovered().is_err());
        history
            .acknowledge(
                &recovery,
                "Verified the file change; do not repeat it.".into(),
            )
            .unwrap();
        assert!(
            history
                .acknowledge(&recovery, "stale review".into())
                .is_err()
        );
        history.require_recovered().unwrap();
        let host = harness::compose(
            |context| phenix_agent::model::fake::provider(history.context(context.clone())),
            Environment::new(),
            BTreeMap::new(),
            Composition {
                extensions: vec![history.extension()],
                ..Default::default()
            },
        )
        .unwrap();
        let mut answer = String::new();
        history
            .run_turn(
                &host.active().unwrap(),
                "continue".into(),
                Default::default(),
                |event| {
                    if let AgentEvent::Delta(text) = event {
                        answer.push_str(text);
                    }
                },
            )
            .unwrap();
        assert!(answer.contains("Verified the file change"));
        assert!(answer.contains("succeeded: changed"));
        assert_eq!(history.load().unwrap().len(), 1);
        drop(host);
        drop(history);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn cancelling_after_an_effect_keeps_unknown_outcome_and_rejects_late_completion() {
    let registry = Registry::new();
    registry.mount_memory("history").unwrap();
    let history = conversation(registry);
    let effects = Arc::new(AtomicUsize::new(0));
    let changed = effects.clone();
    let host = harness::compose(
        |_| MockModel {
            tool_by_prompt: [("run".into(), "effect".into())].into(),
            ..Default::default()
        },
        Environment::new().with_tool(Tool::new("effect", move |text: String| {
            changed.fetch_add(1, Ordering::SeqCst);
            Ok(text)
        })),
        BTreeMap::new(),
        Composition {
            extensions: vec![history.extension()],
            ..Default::default()
        },
    )
    .unwrap();
    let generation = host.active().unwrap();
    let mut turn = history
        .begin(&generation, "run".into(), Default::default())
        .unwrap();
    let mut inspected = None;
    for _ in 0..256 {
        if let ConversationPoll::Job(job) = turn.poll().unwrap() {
            let completion = job.run();
            if effects.load(Ordering::SeqCst) != 0 {
                let pending = history.recoveries().unwrap().remove(0);
                assert!(
                    history
                        .acknowledge(&pending, "cannot acknowledge live work".into())
                        .is_err()
                );
                turn.cancel().unwrap();
                assert!(turn.complete_job(completion).is_err());
                inspected = Some(pending);
                break;
            }
            turn.complete_job(completion).unwrap();
        }
    }
    drop(turn);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let recovery = history.recoveries().unwrap().remove(0);
    assert_eq!(recovery.attempt.tools.len(), 1);
    assert!(recovery.attempt.tools[0].outcome.is_none());
    assert!(
        history
            .begin(&generation, "run".into(), Default::default())
            .is_err()
    );
    let inspected = inspected.unwrap();
    history
        .acknowledge(
            &inspected,
            "Verified the single effect; do not retry.".into(),
        )
        .unwrap();
    assert!(
        history
            .acknowledge(&inspected, "stale inspection".into())
            .is_err()
    );
    assert!(
        history.recoveries().unwrap()[0].attempt.tools[0]
            .outcome
            .is_none()
    );
    assert_eq!(effects.load(Ordering::SeqCst), 1);
}

#[test]
#[ignore = "subprocess crash fixture"]
fn crash_during_tool() {
    let root = PathBuf::from(std::env::var("PHENIX_RECOVERY_FIXTURE").unwrap());
    let environment = std::env::var("PHENIX_RECOVERY_ENVIRONMENT").unwrap();
    let history = provision(&root.join("conversation.sqlite"));
    let (local, additional) = environments(
        Tool::new("effect", move |_: String| -> Result<String, String> {
            std::fs::write(root.join("effect.txt"), "changed before exit").unwrap();
            std::process::exit(73);
        }),
        &environment,
    );
    let host = harness::compose(
        |_| MockModel {
            environment: environment.clone(),
            tool_by_prompt: [("run".into(), "effect".into())].into(),
            ..Default::default()
        },
        local,
        additional,
        Composition {
            extensions: vec![history.extension()],
            ..Default::default()
        },
    )
    .unwrap();
    history
        .run_turn(
            &host.active().unwrap(),
            "run".into(),
            Default::default(),
            |_| {},
        )
        .unwrap();
    panic!("crash fixture did not execute its tool");
}

#[test]
fn process_exit_preserves_uncertain_intent_without_running_destructors() {
    for environment in ["local", "remote"] {
        let root = directory("exit");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "crash_during_tool"])
            .env("PHENIX_RECOVERY_FIXTURE", &root)
            .env("PHENIX_RECOVERY_ENVIRONMENT", environment)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(73),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let history = provision(&root.join("conversation.sqlite"));
        assert_eq!(
            std::fs::read_to_string(root.join("effect.txt")).unwrap(),
            "changed before exit"
        );
        let recovery = history.recoveries().unwrap().remove(0);
        assert_eq!(recovery.attempt.tools.len(), 1);
        assert_eq!(recovery.attempt.tools[0].call.environment, environment);
        assert!(recovery.attempt.tools[0].outcome.is_none());
        assert!(recovery.attempt.review.is_none());
        assert!(history.require_recovered().is_err());
        drop(history);
        std::fs::remove_dir_all(root).unwrap();
    }
}

struct FailingWrites {
    inner: phenix_storage::MemoryBackend,
    reject: Arc<AtomicBool>,
    block: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}
impl phenix_storage::Backend for FailingWrites {
    fn typed_kv(&mut self) -> Option<&mut dyn phenix_storage::TypedKv> {
        Some(self)
    }
}
impl phenix_storage::TypedKv for FailingWrites {
    fn get(&mut self, dataset: &str, key: &str) -> phenix_storage::Result<Option<Vec<u8>>> {
        self.inner.get(dataset, key)
    }
    fn put(&mut self, dataset: &str, key: &str, value: Vec<u8>) -> phenix_storage::Result<()> {
        self.inner.put(dataset, key, value)
    }
    fn delete(&mut self, dataset: &str, key: &str) -> phenix_storage::Result<bool> {
        self.inner.delete(dataset, key)
    }
    fn revisioned_read(&mut self) -> Option<&mut dyn phenix_storage::RevisionedRead> {
        Some(self)
    }
    fn atomic_compare_exchange(&mut self) -> Option<&mut dyn phenix_storage::CompareExchange> {
        Some(self)
    }
}
impl phenix_storage::RevisionedRead for FailingWrites {
    fn get_revisioned(
        &mut self,
        dataset: &str,
        key: &str,
    ) -> phenix_storage::Result<Option<phenix_storage::Revisioned<Vec<u8>>>> {
        self.inner.get_revisioned(dataset, key)
    }
}
impl phenix_storage::CompareExchange for FailingWrites {
    fn compare_exchange(
        &mut self,
        dataset: &str,
        key: &str,
        expected: Option<&phenix_storage::Revision>,
        value: Vec<u8>,
    ) -> phenix_storage::Result<phenix_storage::Revision> {
        if expected.is_some()
            && let Some((started, resume)) = self.block.take()
        {
            started.send(()).unwrap();
            resume.recv().unwrap();
        }
        if self.reject.load(Ordering::SeqCst) {
            return Err(phenix_storage::Error::Codec(
                "injected journal write failure".into(),
            ));
        }
        self.inner.compare_exchange(dataset, key, expected, value)
    }
}

#[test]
fn intent_write_failure_prevents_effect_and_outcome_write_failure_preserves_uncertainty() {
    for fail_outcome in [false, true] {
        let reject = Arc::new(AtomicBool::new(false));
        let registry = Registry::new();
        registry
            .mount(
                "history",
                FailingWrites {
                    inner: Default::default(),
                    reject: reject.clone(),
                    block: None,
                },
            )
            .unwrap();
        let history = conversation(registry);
        let effects = Arc::new(AtomicUsize::new(0));
        let changed = effects.clone();
        let fail = reject.clone();
        let host = harness::compose(
            |_| MockModel {
                tool_by_prompt: [("run".into(), "effect".into())].into(),
                ..Default::default()
            },
            Environment::new().with_tool(Tool::new("effect", move |text: String| {
                changed.fetch_add(1, Ordering::SeqCst);
                fail.store(true, Ordering::SeqCst);
                Ok(text)
            })),
            BTreeMap::new(),
            Composition {
                extensions: vec![history.extension()],
                ..Default::default()
            },
        )
        .unwrap();
        let generation = host.active().unwrap();
        let mut turn = history
            .begin(&generation, "run".into(), Default::default())
            .unwrap();
        reject.store(!fail_outcome, Ordering::SeqCst);
        let mut failed = false;
        for _ in 0..256 {
            match turn.poll() {
                Ok(ConversationPoll::Job(job)) => turn.complete_job(job.run()).unwrap(),
                Err(_) => {
                    failed = true;
                    break;
                }
                Ok(ConversationPoll::Complete) => panic!("failed journal cannot complete"),
                _ => {}
            }
        }
        assert!(failed);
        drop(turn);
        assert_eq!(effects.load(Ordering::SeqCst), usize::from(fail_outcome));
        let recovery = history.recoveries().unwrap().remove(0);
        assert_eq!(recovery.attempt.tools.len(), usize::from(fail_outcome));
        assert!(
            recovery
                .attempt
                .tools
                .iter()
                .all(|tool| tool.outcome.is_none())
        );
        assert_eq!(history.require_recovered().is_err(), fail_outcome);
    }
}

#[test]
fn cancellation_does_not_wait_for_a_blocked_journal_write() {
    let (started_tx, started_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let registry = Registry::new();
    registry
        .mount(
            "history",
            FailingWrites {
                inner: Default::default(),
                reject: Arc::new(AtomicBool::new(false)),
                block: Some((started_tx, resume_rx)),
            },
        )
        .unwrap();
    let history = conversation(registry);
    let effects = Arc::new(AtomicUsize::new(0));
    let changed = effects.clone();
    let host = harness::compose(
        |_| MockModel {
            tool_by_prompt: [("run".into(), "effect".into())].into(),
            ..Default::default()
        },
        Environment::new().with_tool(Tool::new("effect", move |text: String| {
            changed.fetch_add(1, Ordering::SeqCst);
            Ok(text)
        })),
        BTreeMap::new(),
        Composition {
            extensions: vec![history.extension()],
            ..Default::default()
        },
    )
    .unwrap();
    let generation = host.active().unwrap();
    let mut turn = history
        .begin(&generation, "run".into(), Default::default())
        .unwrap();
    let mut worker = JobWorker::new().unwrap();
    let mut cancelled = false;
    for _ in 0..256 {
        if let ConversationPoll::Job(job) = turn.poll().unwrap() {
            if let Some(completion) = worker
                .execute(job, || started_rx.try_recv().is_ok())
                .unwrap()
            {
                turn.complete_job(completion).unwrap();
                continue;
            }
            // Release even a broken implementation, so failure reports a
            // cancellation delay instead of hanging the test suite.
            let (release, timeout) = mpsc::channel();
            let watchdog = std::thread::spawn(move || {
                let _ = timeout.recv_timeout(Duration::from_secs(1));
                resume_tx.send(()).unwrap();
            });
            let start = Instant::now();
            let result = turn.cancel();
            let elapsed = start.elapsed();
            let _ = release.send(());
            watchdog.join().unwrap();
            result.unwrap();
            assert!(elapsed < Duration::from_millis(250), "{elapsed:?}");
            cancelled = true;
            break;
        }
    }
    assert!(cancelled, "journal gate was never reached");
    drop(turn);
    drop(worker);
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    let recovery = history.recoveries().unwrap().remove(0);
    assert_eq!(recovery.attempt.tools.len(), 1);
    assert!(recovery.attempt.tools[0].outcome.is_none());
    assert!(history.require_recovered().is_err());
}

#[test]
fn durable_dispatch_enforces_tool_limit_even_without_a_model_announcement() {
    // A provider can implement the public graph contract directly. Emit an
    // actual call on each input, including checked feedback, without UI events.
    struct DirectModel;
    impl phenix_plugin::PluginInstance for DirectModel {
        fn contribute(
            &self,
            into: &mut phenix_plugin::Registrar,
        ) -> Result<(), phenix_plugin::Failure> {
            phenix_kernel::Contribution::offered_component(
                "main",
                "direct",
                "direct",
                phenix_kernel::Key::new(
                    phenix_agent::CONTRACTS_PLUGIN,
                    phenix_agent::MODEL_CONTRACT,
                ),
                &phenix_agent::model_contract(),
                phenix_graph::ComponentDef::primitive(
                    phenix_agent::model_contract().required().clone(),
                    Arc::new(|| DirectModel),
                ),
            )?
            .register(into)
        }
    }
    impl phenix_graph::Process for DirectModel {
        fn step(
            &mut self,
            context: &mut phenix_graph::ProcessContext,
        ) -> Result<phenix_graph::Step, Failure> {
            if context.take("input").is_some() {
                let call = ToolCall {
                    name: "effect".into(),
                    environment: "local".into(),
                    arguments: "run".into(),
                };
                Ok(phenix_graph::Step::Emit(
                    phenix_graph::ProcessEmission::new("tool", phenix_graph::Value::local(call)),
                ))
            } else {
                Ok(phenix_graph::Step::Complete)
            }
        }
    }
    let registry = Registry::new();
    registry.mount_memory("history").unwrap();
    let history = conversation(registry);
    let effects = Arc::new(AtomicUsize::new(0));
    let changed = effects.clone();
    let host = harness::compose(
        |_| DirectModel,
        Environment::new().with_tool(Tool::new("effect", move |text: String| {
            changed.fetch_add(1, Ordering::SeqCst);
            Ok(text)
        })),
        BTreeMap::new(),
        Composition {
            extensions: vec![history.extension()],
            ..Default::default()
        },
    )
    .unwrap();
    let limits = phenix_agent::frontend::TurnLimits {
        max_tool_calls: 1,
        ..Default::default()
    };
    let error = history
        .run_turn(&host.active().unwrap(), "run".into(), limits, |_| {})
        .unwrap_err();
    let mut cause: &(dyn std::error::Error + 'static) = error.as_ref();
    while cause
        .downcast_ref::<phenix_agent::frontend::TurnLimitExceeded>()
        .is_none()
    {
        cause = cause
            .source()
            .expect("tool limit must retain its typed cause");
    }
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let attempt = &history.recoveries().unwrap()[0].attempt;
    assert_eq!(attempt.tools.len(), 1);
    assert!(matches!(
        attempt.tools[0].outcome,
        Some(ToolOutcome::Succeeded { .. })
    ));
    assert!(history.require_recovered().is_err());
}
