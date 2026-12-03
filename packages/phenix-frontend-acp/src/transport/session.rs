//! One admission slot, turn driver and owned-job worker per ACP session.
use super::{Peer, Session, internal, invalid};
use agent_client_protocol::{
    self as acp, Responder,
    schema::v1::{LoadSessionResponse, PromptRequest, PromptResponse},
};
use phenix_agent::frontend::worker::JobWorker;
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    thread::{self, JoinHandle},
};

type Pending = Arc<Mutex<Option<Arc<AtomicBool>>>>;

struct Admission {
    pending: Pending,
    cancelled: Arc<AtomicBool>,
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
}

enum Work {
    Prompt(PromptRequest, Responder<PromptResponse>, Peer, Admission),
    Replay(String, Responder<LoadSessionResponse>, Peer),
}

#[derive(Clone)]
pub(super) struct SessionDriver {
    pub workspace: String,
    pending: Pending,
    sender: SyncSender<Work>,
}

impl SessionDriver {
    pub fn start(
        mut session: Session,
        workspace: String,
        closed: Arc<AtomicBool>,
    ) -> io::Result<(Self, JoinHandle<()>)> {
        let (sender, receiver) = sync_channel(1);
        let mut worker = JobWorker::new()?;
        let thread = thread::Builder::new()
            .name("phenix-acp-session".into())
            .spawn(move || {
                while let Ok(work) = receiver.recv() {
                    match work {
                        Work::Prompt(request, reply, peer, admission) => {
                            let result = session.prompt(
                                request,
                                &mut worker,
                                || {
                                    closed.load(Ordering::Acquire)
                                        || admission.cancelled.load(Ordering::Acquire)
                                },
                                |update| peer.send_notification(update),
                            );
                            drop(admission);
                            let _ = reply.respond_with_result(result);
                        }
                        Work::Replay(id, reply, peer) => {
                            let result = session
                                .replay(&id, |update| peer.send_notification(update))
                                .map(|()| LoadSessionResponse::new());
                            let _ = reply.respond_with_result(result);
                        }
                    }
                }
            })?;
        Ok((
            Self {
                workspace,
                pending: Default::default(),
                sender,
            },
            thread,
        ))
    }

    pub fn prompt(
        &self,
        request: PromptRequest,
        reply: Responder<PromptResponse>,
        peer: Peer,
    ) -> acp::Result<()> {
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let mut slot = self
                .pending
                .lock()
                .map_err(|_| internal("admission unavailable"))?;
            if slot.is_some() {
                return reply
                    .respond_with_error(invalid("another prompt is active in this session"));
            }
            *slot = Some(cancelled.clone());
        }
        let admission = Admission {
            pending: self.pending.clone(),
            cancelled,
        };
        self.send(Work::Prompt(request, reply, peer, admission))
    }

    pub fn cancel(&self) -> acp::Result<()> {
        let slot = self
            .pending
            .lock()
            .map_err(|_| internal("admission unavailable"))?;
        if let Some(flag) = slot.as_ref() {
            flag.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub fn replay(
        &self,
        id: String,
        reply: Responder<LoadSessionResponse>,
        peer: Peer,
    ) -> acp::Result<()> {
        if self
            .pending
            .lock()
            .map_err(|_| internal("admission unavailable"))?
            .is_some()
        {
            return reply.respond_with_error(invalid("this session has an active prompt"));
        }
        self.send(Work::Replay(id, reply, peer))
    }

    fn send(&self, work: Work) -> acp::Result<()> {
        if let Err(TrySendError::Full(work) | TrySendError::Disconnected(work)) =
            self.sender.try_send(work)
        {
            let failure = internal("session worker unavailable or busy");
            match work {
                Work::Prompt(_, reply, _, admission) => {
                    drop(admission);
                    return reply.respond_with_error(failure);
                }
                Work::Replay(_, reply, _) => return reply.respond_with_error(failure),
            }
        }
        Ok(())
    }
}
