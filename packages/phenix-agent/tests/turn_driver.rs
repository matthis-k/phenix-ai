//! Exercise the public request driver, including owned work that outlives
//! cancellation. These are real scheduler jobs, not fake lifecycle callbacks.

use phenix_agent::{
    AgentEvent,
    frontend::{Turn, TurnPoll, run_turn},
    harness::{self, Composition, Environment},
    mock::MockModel,
};
use std::collections::BTreeMap;

fn fixture() -> phenix_kernel::host::KernelHost {
    harness::compose(
        |_| MockModel {
            use_tool: false,
            ..Default::default()
        },
        Environment::new(),
        BTreeMap::new(),
        Composition::default(),
    )
    .unwrap()
}

#[test]
fn cancel_owned_work_and_reuse_generation() {
    let host = fixture();
    let generation = host.active().unwrap();
    let mut turn = Turn::begin(&generation, "cancelled".into()).unwrap();
    let TurnPoll::Job(job) = turn.poll().unwrap() else {
        panic!("prompt adapter job");
    };
    // The returned job no longer owns the session lease.
    generation.with_session(|_| ()).unwrap();
    let ticket = job.ticket();
    let completion = std::thread::spawn(move || job.run()).join().unwrap();
    let (error, refused) = generation
        .with_session(|_| turn.complete_job(completion))
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("reentrant"));
    assert_eq!(refused.ticket(), ticket);
    turn.cancel().unwrap();
    let (error, refused) = turn.complete_job(*refused).unwrap_err();
    assert!(!error.to_string().is_empty());
    assert_eq!(refused.ticket(), ticket);
    drop(refused);
    let mut events = Vec::new();
    run_turn(&generation, "next".into(), 128, |event| {
        events.push(event.clone())
    })
    .unwrap();
    assert_eq!(
        events,
        [
            AgentEvent::Delta("mock: ".into()),
            AgentEvent::Delta("next".into()),
            AgentEvent::Completed,
        ]
    );
}

#[test]
fn manual_handoff_and_synchronous_convenience_have_same_events() {
    let host = fixture();
    let generation = host.active().unwrap();
    let mut turn = Turn::begin(&generation, "same".into()).unwrap();
    let mut manual = Vec::new();
    let mut done = false;
    for _ in 0..128 {
        match turn.poll().unwrap() {
            TurnPoll::Job(job) => {
                generation.with_session(|_| ()).unwrap();
                turn.complete_job(job.run()).unwrap();
            }
            TurnPoll::Events(events) => manual.extend(events),
            TurnPoll::Observation { .. } => panic!("no auxiliary capture selected"),
            TurnPoll::Complete => {
                done = true;
                break;
            }
            TurnPoll::Waiting => panic!("immediate fixture must not wait"),
        }
    }
    assert!(done);
    let mut convenience = Vec::new();
    run_turn(&generation, "same".into(), 128, |event| {
        convenience.push(event.clone())
    })
    .unwrap();
    assert_eq!(manual, convenience);
}

#[test]
fn exact_job_budget_allows_final_event_drain_and_settlement() {
    let host = fixture();
    let generation = host.active().unwrap();
    let mut turn = Turn::begin(&generation, "budget".into()).unwrap();
    let mut jobs = 0;
    let mut expected = Vec::new();
    for _ in 0..128 {
        match turn.poll().unwrap() {
            TurnPoll::Job(job) => {
                jobs += 1;
                turn.complete_job(job.run()).unwrap();
            }
            TurnPoll::Events(events) => expected.extend(events),
            TurnPoll::Complete => break,
            _ => panic!("unexpected turn state"),
        }
    }
    assert!(jobs > 0);
    assert_eq!(expected.last(), Some(&AgentEvent::Completed));
    drop(turn);

    let host = fixture();
    let generation = host.active().unwrap();
    let mut actual = Vec::new();
    run_turn(&generation, "budget".into(), jobs, |event| {
        actual.push(event.clone());
    })
    .unwrap();
    assert_eq!(actual, expected);

    let host = fixture();
    let generation = host.active().unwrap();
    let error = run_turn(&generation, "budget".into(), jobs - 1, |_| {}).unwrap_err();
    assert!(error.to_string().contains("step budget exhausted"));
    run_turn(&generation, "recovered".into(), 128, |_| {}).unwrap();
}

#[test]
fn harness_rejects_extension_that_widens_request_admission() {
    use phenix_agent::harness::Extension;
    use phenix_plugin::{Failure, PluginInstance, Registrar};
    use std::num::NonZeroUsize;

    struct Empty;
    impl PluginInstance for Empty {
        fn contribute(&self, _: &mut Registrar) -> Result<(), Failure> {
            Ok(())
        }
    }

    let result = harness::compose(
        |_| MockModel {
            use_tool: false,
            ..Default::default()
        },
        Environment::new(),
        BTreeMap::new(),
        Composition {
            extensions: vec![Extension::new("widen-admission", Empty, |options, _| {
                options.execution.max_requests = NonZeroUsize::new(2).unwrap();
                Ok(())
            })],
            ..Default::default()
        },
    );
    let error = result.err().expect("overlapping turns are unsupported");
    assert!(error.to_string().contains("one active request"));
}

#[test]
fn worker_cancellation_retires_a_blocked_job_and_allows_next_turn() {
    use phenix_agent::{frontend::worker::JobWorker, tools::Tool};
    use std::{
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    let started = Arc::new(AtomicBool::new(false));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let tool_started = started.clone();
    let tool_gate = gate.clone();
    let host = harness::compose(
        |_| MockModel {
            tool_by_prompt: [("block".into(), "blocking".into())].into(),
            ..Default::default()
        },
        Environment::new().with_tool(Tool::new("blocking", move |text: String| {
            tool_started.store(true, Ordering::Release);
            let (lock, signal) = &*tool_gate;
            let released = lock.lock().unwrap();
            let (released, _) = signal
                .wait_timeout_while(released, Duration::from_secs(5), |value| !*value)
                .unwrap();
            if !*released {
                return Err("test gate timed out".into());
            }
            Ok(text)
        })),
        BTreeMap::new(),
        Composition::default(),
    )
    .unwrap();
    let generation = host.active().unwrap();
    let mut worker = JobWorker::new().unwrap();
    let mut turn = Turn::begin(&generation, "block".into()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut cancelled = false;
    for _ in 0..128 {
        match turn.poll().unwrap() {
            TurnPoll::Job(job) => {
                match worker
                    .execute(job, || {
                        started.load(Ordering::Acquire) || Instant::now() >= deadline
                    })
                    .unwrap()
                {
                    Some(completion) => turn.complete_job(completion).unwrap(),
                    None => {
                        turn.cancel().unwrap();
                        cancelled = true;
                        break;
                    }
                }
            }
            TurnPoll::Events(_) => {}
            _ => panic!("unexpected blocked-turn state"),
        }
    }
    // The running callback is still gated when the request is retired.
    assert!(cancelled);
    assert!(started.load(Ordering::Acquire));
    assert!(Instant::now() < deadline);
    assert!(!*gate.0.lock().unwrap());
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();

    let mut next = Turn::begin(&generation, "block".into()).unwrap();
    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    for _ in 0..128 {
        match next.poll().unwrap() {
            TurnPoll::Job(job) => next
                .complete_job(
                    worker
                        .execute(job, || Instant::now() >= deadline)
                        .unwrap()
                        .expect("next job should complete"),
                )
                .unwrap(),
            TurnPoll::Events(batch) => events.extend(batch),
            TurnPoll::Complete => {
                assert_eq!(events.last(), Some(&AgentEvent::Completed));
                return;
            }
            _ => panic!("unexpected recovered-turn state"),
        }
    }
    panic!("recovered turn did not settle");
}
