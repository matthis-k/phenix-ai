//! Each open ACP session owns its admission slot, turn driver and native worker.
use super::{Peer, Session, internal, invalid};
use crate::approval;
use agent_client_protocol::{
    self as acp, Responder,
    schema::v1::{LoadSessionResponse, PromptRequest, PromptResponse},
};
use phenix_agent::frontend::worker::JobWorker;
use serde_json::Value;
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
    Replay {
        id: String,
        reply: Responder<LoadSessionResponse>,
        peer: Peer,
        replacement: Option<Box<Session>>,
        admission: Admission,
    },
}

#[derive(Clone)]
pub(super) struct SessionDriver {
    pub workspace: Option<String>,
    pending: Pending,
    sender: SyncSender<Work>,
    graph: Arc<Mutex<Value>>,
}

impl SessionDriver {
    pub fn start(
        session: Session,
        workspace: Option<String>,
        closed: Arc<AtomicBool>,
    ) -> io::Result<(Self, JoinHandle<()>)> {
        let (sender, receiver) = sync_channel(1);
        let mut worker = JobWorker::new()?;
        let mut session = Box::new(session);
        let graph = Arc::new(Mutex::new(session.graph()));
        let current = graph.clone();
        let thread = thread::Builder::new()
            .name("phenix-acp-session".into())
            .spawn(move || {
                while let Ok(work) = receiver.recv() {
                    match work {
                        Work::Prompt(request, reply, peer, admission) => {
                            let id = request.session_id.to_string();
                            let cancelled = || {
                                closed.load(Ordering::Acquire)
                                    || admission.cancelled.load(Ordering::Acquire)
                            };
                            let result = session.prompt(
                                request,
                                &mut worker,
                                cancelled,
                                |call, title| approval::ask(&peer, &id, call, title, cancelled),
                                |update| peer.send_notification(update),
                            );
                            drop(admission);
                            let _ = reply.respond_with_result(result);
                        }
                        Work::Replay {
                            id,
                            reply,
                            peer,
                            replacement,
                            admission,
                        } => {
                            let candidate = replacement.as_deref().unwrap_or(&session);
                            let result = candidate
                                .replay(&id, |update| peer.send_notification(update))
                                .map(|()| LoadSessionResponse::new());
                            // A managed reload must reauthorize before replay. Publish
                            // the new composition only if replay succeeded.
                            if result.is_ok()
                                && let Some(replacement) = replacement
                            {
                                session = replacement;
                                *current.lock().unwrap_or_else(|e| e.into_inner()) =
                                    session.graph();
                            }
                            drop(admission);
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
                graph,
            },
            thread,
        ))
    }

    /// Answered beside the driver thread, so a running turn does not delay it.
    pub fn graph(&self) -> acp::Result<Value> {
        Ok(self
            .graph
            .lock()
            .map_err(|_| internal("session graph unavailable"))?
            .clone())
    }

    fn admit(&self) -> acp::Result<Option<Admission>> {
        let mut slot = self
            .pending
            .lock()
            .map_err(|_| internal("admission unavailable"))?;
        if slot.is_some() {
            return Ok(None);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        *slot = Some(cancelled.clone());
        Ok(Some(Admission {
            pending: self.pending.clone(),
            cancelled,
        }))
    }

    pub fn prompt(
        &self,
        request: PromptRequest,
        reply: Responder<PromptResponse>,
        peer: Peer,
    ) -> acp::Result<()> {
        let Some(admission) = self.admit()? else {
            return reply.respond_with_error(invalid("this session is busy"));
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
        replacement: Option<Box<Session>>,
    ) -> acp::Result<()> {
        let Some(admission) = self.admit()? else {
            return reply.respond_with_error(invalid("this session is busy"));
        };
        self.send(Work::Replay {
            id,
            reply,
            peer,
            replacement,
            admission,
        })
    }

    fn send(&self, work: Work) -> acp::Result<()> {
        match self.sender.try_send(work) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(work) | TrySendError::Disconnected(work)) => {
                let failure = internal("session worker unavailable or busy");
                match work {
                    Work::Prompt(_, reply, _, admission) => {
                        drop(admission);
                        reply.respond_with_error(failure)
                    }
                    Work::Replay {
                        reply, admission, ..
                    } => {
                        drop(admission);
                        reply.respond_with_error(failure)
                    }
                }
            }
        }
    }
}
