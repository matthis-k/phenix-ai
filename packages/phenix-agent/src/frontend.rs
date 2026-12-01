//! Native frontend with explicitly selected auxiliary captures. The session owns scheduling, correlation,
//! publication and recovery. A frontend owns admitted request lifetime and
//! may dispatch owned jobs outside the session lease.

use crate::{AgentEvent, EVENTS, PROMPT};
use phenix_graph::{
    CaptureHandle, IngressHandle, InputKey, OutputKey,
    connection::Packet,
    process::{ActivationJob, CompletedStep},
    runtime::{NetworkSession, RequestId, RequestStatus},
};
use phenix_kernel::{CallbackError, host::Generation};

mod limits;
use limits::TurnBudget;
pub use limits::{TurnLimitExceeded, TurnLimits};
pub mod worker;

/// A turn failure and the error encountered while retiring its request. The
/// original concrete causes and their code leases remain owned by this error.
#[derive(Debug)]
pub struct TurnFailure {
    pub primary: CallbackError,
    pub cleanup: CallbackError,
}
impl std::fmt::Display for TurnFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}; request cleanup failed: {}",
            self.primary, self.cleanup
        )
    }
}
impl std::error::Error for TurnFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.primary.as_ref())
    }
}
pub(crate) fn attach_cleanup(
    primary: CallbackError,
    cleanup: Result<(), CallbackError>,
) -> CallbackError {
    match cleanup {
        Ok(()) => primary,
        Err(cleanup) => Box::new(TurnFailure { primary, cleanup }),
    }
}

/// An immediate result of driving a turn. Waiting is not completion.
/// A reactor can subscribe to the session's wake listener before polling.
pub enum TurnPoll {
    Events(Vec<AgentEvent>),
    Observation { index: usize, packet: Packet },
    Job(ActivationJob),
    Waiting,
    Complete,
}

/// One admitted native request. Use one driver per generation; the graph's
/// own session rules still govern ownership of jobs and completions.
/// The driver cannot preempt running native code or undo external effects.
pub struct Turn<'a> {
    generation: &'a Generation,
    request: RequestId,
    capture: CaptureHandle,
    observations: Vec<CaptureHandle>,
    state: TurnState,
    budget: TurnBudget,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnState {
    Running,
    ModelCompleted,
    Retiring,
    Released,
}

impl<'a> Turn<'a> {
    pub fn begin(
        generation: &'a Generation,
        prompt: String,
        limits: TurnLimits,
    ) -> Result<Self, CallbackError> {
        let ingress = generation
            .compiled()
            .bind_ingress(PROMPT, InputKey::<String>::new(PROMPT))?;
        Self::begin_with(generation, &ingress, prompt, limits)
    }

    /// Admit through an independently selected frontend's typed ingress.
    /// The same model-event capture and request ownership rules apply.
    pub fn begin_with<T: Send + Sync + 'static>(
        generation: &'a Generation,
        ingress: &IngressHandle<T>,
        input: T,
        limits: TurnLimits,
    ) -> Result<Self, CallbackError> {
        let capture = generation
            .compiled()
            .bind_capture(EVENTS, OutputKey::<AgentEvent>::new(EVENTS))?;
        let request = generation.with_session(|session| session.begin_bound_request(None))??;
        let mut turn = Self {
            generation,
            request,
            capture,
            observations: Vec::new(),
            state: TurnState::Running,
            budget: TurnBudget::new(limits),
        };
        let result = generation.with_session(|session| -> Result<(), CallbackError> {
            session.inject_bound_request(request, ingress, input)?;
            session.close_request(request)?;
            Ok(())
        });
        let result = result
            .map_err(CallbackError::from)
            .and_then(|result| result);
        if let Err(error) = result {
            return Err(turn.cleanup_error(error));
        }
        Ok(turn)
    }

    /// Register a generation-bound auxiliary capture before driving work.
    /// The index is stable for this turn; capture validation remains in Graph.
    pub fn observe(&mut self, capture: CaptureHandle) {
        self.observations.push(capture);
    }

    /// Poll without running a process under the session lease. A returned
    /// job belongs to the caller until it is submitted, rejected or retired.
    /// Drain events before asking the scheduler for another owned step.
    pub fn poll(&mut self) -> Result<TurnPoll, CallbackError> {
        match self.state {
            TurnState::Retiring => {
                return Err(std::io::Error::other("turn retirement pending").into());
            }
            TurnState::Released => {
                return Err(std::io::Error::other("turn already released").into());
            }
            _ => {}
        }
        let poll = self
            .generation
            .with_session(|session| -> Result<_, CallbackError> {
                let ready = |session: &mut NetworkSession| {
                    ready_poll(session, self.request, &self.capture, &self.observations)
                };
                if let Some(poll) = ready(session)? {
                    return Ok(poll);
                }
                if let Some((_, job)) = session.next_job() {
                    return Ok(TurnPoll::Job(job));
                }
                // Scheduling can publish a pending emission or supervise a deadline
                // even when it returns no job. Drain and check settlement again.
                Ok(ready(session)?.unwrap_or(TurnPoll::Waiting))
            })??;
        self.account(&poll)
            .map_err(|error| self.cleanup_error(error))?;
        Ok(poll)
    }

    fn account(&mut self, poll: &TurnPoll) -> Result<(), CallbackError> {
        match poll {
            TurnPoll::Events(events) => {
                for event in events {
                    if self.state == TurnState::ModelCompleted {
                        return Err(std::io::Error::other("event after completion").into());
                    }
                    self.budget.event(event)?;
                    if event == &AgentEvent::Completed {
                        self.state = TurnState::ModelCompleted;
                    }
                }
            }
            TurnPoll::Job(_) => self.budget.job()?,
            TurnPoll::Complete => {
                let state = std::mem::replace(&mut self.state, TurnState::Released);
                if state != TurnState::ModelCompleted {
                    return Err(std::io::Error::other("request settled without completion").into());
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Return a worker completion through the canonical handoff. Preserve
    /// refused completions intact, including on session contention.
    pub fn complete_job(
        &self,
        completion: CompletedStep,
    ) -> Result<(), (CallbackError, Box<CompletedStep>)> {
        if self.state == TurnState::Retiring {
            return Err((
                std::io::Error::other("turn retirement pending").into(),
                Box::new(completion),
            ));
        }
        let mut completion = Some(completion);
        match self.generation.with_session(|session| {
            session.complete_job(completion.take().expect("owned completion"))
        }) {
            Ok(Ok(())) => Ok(()),
            Ok(Err((error, completion))) => Err((error.into(), completion)),
            Err(error) => Err((
                error.into(),
                Box::new(completion.expect("session refused before callback")),
            )),
        }
    }

    /// Explicitly invalidate outstanding tickets and release the request.
    /// The caller may still own a job; returning it later must be rejected.
    pub fn cancel(&mut self) -> Result<(), CallbackError> {
        if self.state == TurnState::Released {
            return Ok(());
        }
        self.state = TurnState::Retiring;
        self.generation
            .with_session(|session| -> Result<(), CallbackError> {
                if !matches!(
                    session.request_status(self.request)?,
                    RequestStatus::Cancelled
                        | RequestStatus::Failed
                        | RequestStatus::Settled { .. }
                ) {
                    session.cancel_request(self.request)?;
                }
                session.release_request(self.request)?;
                Ok(())
            })??;
        self.state = TurnState::Released;
        Ok(())
    }

    pub(crate) fn cleanup_error(&mut self, error: CallbackError) -> CallbackError {
        attach_cleanup(error, self.cancel())
    }
}

fn ready_poll(
    session: &mut NetworkSession,
    request: RequestId,
    capture: &CaptureHandle,
    observations: &[CaptureHandle],
) -> Result<Option<TurnPoll>, CallbackError> {
    if let Some(failure) = session.failure() {
        return Err(failure.clone().into());
    }
    if let Some(failure) = session.request_failure(request)? {
        return Err(failure.clone().into());
    }
    let mut events = Vec::new();
    while let Some(packet) = session.take_bound_request_output(request, capture)? {
        session.validate_bound_capture(request, capture, &packet)?;
        events.push(
            packet
                .value()
                .borrow::<AgentEvent>()
                .expect("typed capture")
                .clone(),
        );
    }
    if !events.is_empty() {
        return Ok(Some(TurnPoll::Events(events)));
    }
    for (index, capture) in observations.iter().enumerate() {
        if let Some(packet) = session.take_bound_request_output(request, capture)? {
            session.validate_bound_capture(request, capture, &packet)?;
            return Ok(Some(TurnPoll::Observation { index, packet }));
        }
    }
    match session.request_status(request)? {
        RequestStatus::Settled { .. } => {
            session.release_request(request)?;
            Ok(Some(TurnPoll::Complete))
        }
        RequestStatus::Cancelled => Err(std::io::Error::other("turn cancelled").into()),
        RequestStatus::Failed => Err(std::io::Error::other("turn failed").into()),
        _ => Ok(None),
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        // Explicit cancel reports contention/cleanup errors. Drop is only a
        // best effort fallback, including unwinding from frontend callbacks.
        let _ = self.cancel();
    }
}

/// Synchronous convenience that waits for external wakes between jobs. Uses
/// the same owned handoff as an external worker or reactor. Interactive hosts
/// drive Turn directly to service cancellation while waiting or executing.
pub fn run_turn(
    generation: &Generation,
    prompt: String,
    limits: TurnLimits,
    emit: impl FnMut(&AgentEvent),
) -> Result<(), CallbackError> {
    run_turn_observed(generation, prompt, limits, Vec::new(), emit, |_, _| Ok(()))
}

/// Drive the same lifecycle while delivering additional authorized captures.
/// Both callbacks run outside the session lease.
pub fn run_turn_observed(
    generation: &Generation,
    prompt: String,
    limits: TurnLimits,
    observations: Vec<CaptureHandle>,
    mut emit: impl FnMut(&AgentEvent),
    mut observe: impl FnMut(usize, Packet) -> Result<(), CallbackError>,
) -> Result<(), CallbackError> {
    let mut wake = generation.with_session(|session| session.wake_listener())?;
    let mut turn = Turn::begin(generation, prompt, limits)?;
    for capture in observations {
        turn.observe(capture);
    }
    let result = (|| -> Result<(), CallbackError> {
        loop {
            match turn.poll()? {
                TurnPoll::Events(events) => {
                    for event in events {
                        emit(&event);
                    }
                }
                TurnPoll::Observation { index, packet } => observe(index, packet)?,
                TurnPoll::Job(job) => {
                    turn.complete_job(job.run()).map_err(|(error, _)| error)?;
                }
                TurnPoll::Waiting => {
                    // Subscribe before polling so a wake racing with Waiting
                    // remains visible. Timeouts let Graph supervise deadlines.
                    wake.wait_timeout(std::time::Duration::from_millis(10));
                }
                TurnPoll::Complete => return Ok(()),
            }
        }
    })();
    result.map_err(|error| turn.cleanup_error(error))
}
