//! A bounded owned-job executor for interactive frontends. Cancellation
//! retires the graph request on its owner thread, not inside this worker.
//! A running callback cannot be forcibly interrupted by Rust.
use phenix_graph::process::{ActivationJob, CompletedStep};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{RecvTimeoutError, SyncSender, TrySendError, sync_channel},
    },
    thread,
    time::Duration,
};

const CHECK_INTERVAL: Duration = Duration::from_millis(10);

struct Work {
    job: ActivationJob,
    completion: SyncSender<CompletedStep>,
    abandoned: Arc<AtomicBool>,
}

/// One executing job and at most one queued job. Retired work stays on the
/// worker until it returns and its leased state can be safely destroyed.
/// Dropping the executor closes admission without blocking on native code.
pub struct JobWorker {
    sender: SyncSender<Work>,
}

impl JobWorker {
    pub fn new() -> io::Result<Self> {
        let (sender, receiver) = sync_channel::<Work>(1);
        thread::Builder::new()
            .name("phenix-owned-jobs".into())
            .spawn(move || {
                while let Ok(work) = receiver.recv() {
                    if work.abandoned.load(Ordering::Acquire) {
                        continue;
                    }
                    let completion = work.job.run();
                    // A rendezvous channel has no buffered stale completion
                    // whose destructor could block the frontend on cancellation.
                    let _ = work.completion.send(completion);
                }
            })?;
        Ok(Self { sender })
    }

    /// None means cancellation was observed before accepting a completion.
    /// The owner must retire the associated request before admitting another.
    /// Cancelled queued work is skipped; already running work may finish.
    pub fn execute(
        &mut self,
        job: ActivationJob,
        mut cancelled: impl FnMut() -> bool,
    ) -> io::Result<Option<CompletedStep>> {
        let (completion, result) = sync_channel(0);
        let abandoned = Arc::new(AtomicBool::new(false));
        let mut work = Work {
            job,
            completion,
            abandoned: abandoned.clone(),
        };
        loop {
            if cancelled() {
                return Ok(None);
            }
            match self.sender.try_send(work) {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) => {
                    work = returned;
                    thread::sleep(CHECK_INTERVAL);
                }
                Err(TrySendError::Disconnected(_)) => {
                    return Err(io::Error::other("owned job worker unavailable"));
                }
            }
        }
        loop {
            if cancelled() {
                abandoned.store(true, Ordering::Release);
                return Ok(None);
            }
            match result.recv_timeout(CHECK_INTERVAL) {
                Ok(completion) => return Ok(Some(completion)),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("owned job worker disconnected"));
                }
            }
        }
    }
}
