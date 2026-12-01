//! Durable conversation attempts and completed turns over granted Storage.
//! Intent is committed before dispatch; checked feedback before model continuation.
//! Interrupted effects remain explicit and require review, never automatic retry.
use crate::{
    AgentEvent, CONTRACTS_PLUGIN, FEEDBACK_CONTRACT, LOOP_PLUGIN, MODEL_CONTRACT, ModelInput,
    ToolCall, ToolOutcome, ToolResult,
    frontend::{Turn, TurnPoll},
    harness::Extension,
    model::context::{ContextSource, ModelContext},
};
use phenix_graph::process::{ActivationJob, CompletedStep};
use phenix_graph::{
    CaptureHandle, ComponentDef, ContractValue, Failure, IngressHandle, InputKey, Interface,
    OutputKey, PortDef, Process, ProcessContext, ProcessEmission, Step, Value,
    compose::{ConnectionKey, Edit, Footprint, NetworkPatch},
    connection::Packet,
};
use phenix_kernel::{CallbackError, Contribution, ImportSpec, Key, host::Generation};
use phenix_plugin::{PluginInstance, Registrar};
use phenix_storage::{Address, Session};
use std::sync::{Arc, Mutex, Weak};
mod journal;
pub use journal::{ConversationCodec, Recovery, ToolAttempt, TurnAttempt};

/// A primary failure and a subsequent retirement or journal failure. The
/// original concrete causes and their code leases remain owned by this error.
#[derive(Debug)]
pub struct ConversationFailure {
    pub primary: CallbackError,
    pub cleanup: CallbackError,
}
impl std::fmt::Display for ConversationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}; conversation cleanup failed: {}",
            self.primary, self.cleanup
        )
    }
}
impl std::error::Error for ConversationFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.primary.as_ref())
    }
}
fn attach_cleanup(primary: CallbackError, cleanup: Result<(), CallbackError>) -> CallbackError {
    match cleanup {
        Ok(()) => primary,
        Err(cleanup) => Box::new(ConversationFailure { primary, cleanup }),
    }
}

/// An ordered exchange at a UTF-8 byte boundary in the assistant text.
/// The native outcome preserves success, failure and optional partial output.
/// No live invocation or provider handle escapes into durable history.
#[derive(Clone, Debug, PartialEq, Eq, ContractValue)]
#[contract(schema = "agent.conversation.tool-exchange")]
pub struct ToolExchange {
    pub position: u64,
    pub call: ToolCall,
    pub outcome: ToolOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq, ContractValue)]
#[contract(schema = "agent.conversation.turn")]
pub struct TurnRecord {
    pub prompt: String,
    pub assistant: String,
    pub tools: Vec<ToolExchange>,
}

const OWNER: &str = "conversation-feedback";
const CAPTURE: &str = "conversation-feedback";
const INTENT: &str = "conversation-intent";
const OUTCOME: &str = "conversation-outcome";
const IMPORT: ImportSpec = ImportSpec::new("feedback", CONTRACTS_PLUGIN, FEEDBACK_CONTRACT);

struct JournalPlugin(Conversation);
impl PluginInstance for JournalPlugin {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), phenix_plugin::Failure> {
        let history = self.0.clone();
        Contribution::dynamic("main", move |context| {
            let feedback = IMPORT.bind(context)?;
            let model = context.bind_import("model")?;
            Ok(journal_patch(
                feedback.path(),
                model.path(),
                history.clone(),
            ))
        })
        .require(&IMPORT)
        .import("model", Key::new(CONTRACTS_PLUGIN, MODEL_CONTRACT))
        .register(registrar)
    }
}

type JournalCallback<T> = Arc<dyn Fn(&ProcessContext, T) -> Result<T, Failure> + Send + Sync>;
struct Gate<T> {
    callback: JournalCallback<T>,
    emitted: bool,
}
impl<T: Clone + Send + Sync + 'static> Process for Gate<T> {
    fn step(&mut self, context: &mut ProcessContext) -> Result<Step, Failure> {
        if self.emitted {
            self.emitted = false;
            return Ok(Step::Complete);
        }
        if context.is_cancelled() {
            return Err(Failure::application_message("journal request cancelled"));
        }
        let Some(value) = context.take("input") else {
            return Ok(if context.is_eos("input") {
                Step::Finished
            } else {
                Step::Complete
            });
        };
        let value = value
            .borrow::<T>()
            .ok_or_else(|| Failure::application_message("journal input type mismatch"))?
            .clone();
        let result = (self.callback)(context, value)?;
        self.emitted = true;
        Ok(Step::Emit(ProcessEmission::new(
            "output",
            Value::local(result),
        )))
    }
}
fn gate<T: Clone + Send + Sync + 'static>(
    callback: impl Fn(&ProcessContext, T) -> Result<T, Failure> + Send + Sync + 'static,
) -> ComponentDef {
    let callback: JournalCallback<T> = Arc::new(callback);
    ComponentDef::primitive(
        Arc::new(
            Interface::new(
                [PortDef::local::<T>("input")],
                [PortDef::local::<T>("output")],
            )
            .unwrap(),
        ),
        Arc::new(move || Gate {
            callback: callback.clone(),
            emitted: false,
        }),
    )
}
fn journal_patch(feedback: &str, model: &str, history: Conversation) -> NetworkPatch {
    let intents = history.clone();
    let intent = gate(move |context, call: ToolCall| {
        let active = intents
            .active_attempt()
            .map_err(|error| Failure::external("journal unavailable", error))?;
        if context.is_cancelled() {
            return Err(Failure::application_message("journal request cancelled"));
        }
        active
            .dispatch(&call)
            .map_err(|error| Failure::external("could not persist tool intent", error))?;
        Ok(call)
    });
    let outcome = gate(move |context, input: ModelInput| {
        let ModelInput::ToolResult(result) = &input else {
            return Err(Failure::application_message(
                "journal expected checked tool feedback",
            ));
        };
        let active = history
            .active_attempt()
            .map_err(|error| Failure::external("journal unavailable", error))?;
        if context.is_cancelled() {
            return Err(Failure::application_message("journal request cancelled"));
        }
        active
            .feedback(result)
            .map_err(|error| Failure::external("could not persist tool outcome", error))?;
        Ok(input)
    });
    NetworkPatch::new([
        Edit::add(INTENT, intent),
        Edit::splice(
            (model, "tool"),
            (crate::TOOL_INVOCATION, "input"),
            (INTENT, "input"),
            (INTENT, "output"),
        ),
        Edit::add(OUTCOME, outcome),
        Edit::splice(
            (feedback, "output"),
            (model, "input"),
            (OUTCOME, "input"),
            (OUTCOME, "output"),
        ),
        Edit::expose_output(CAPTURE, (OUTCOME, "output")),
    ])
}

/// Bounded append-only attempt identities over one host-granted dataset.
/// Each attempt is revisioned through intent, outcome and settlement. Hosts
/// must not delete or overwrite records outside this API. Clones share a live
/// driver binding. The host must serialize access to this dataset across
/// separately opened instances; Storage CAS does not fence native effects.
#[derive(Clone)]
pub struct Conversation {
    session: Session,
    address: Address,
    max_turns: usize,
    max_turn_bytes: usize,
    active: Arc<Mutex<Weak<journal::Active>>>,
}
impl Conversation {
    pub fn new(
        session: Session,
        address: Address,
        max_turns: usize,
        max_turn_bytes: usize,
    ) -> Self {
        Self {
            session,
            address,
            max_turns,
            max_turn_bytes,
            active: Default::default(),
        }
    }

    /// Ordinary application gates on the loop's tool and checked-feedback edges.
    /// Both local and additional environments pass through them. A failed intent
    /// write emits no invocation. Capture observes only durably recorded outcomes.
    pub fn extension(&self) -> Extension {
        let history = self.clone();
        Extension::new(OWNER, JournalPlugin(self.clone()), move |options, model| {
            for (id, offer) in [
                ("feedback", Key::new(LOOP_PLUGIN, "feedback")),
                ("model", model.offer.clone()),
            ] {
                let import = Key::new(OWNER, id);
                if let Some(allow) = &mut options.imports.allow {
                    allow.insert((import.clone(), offer.clone()));
                }
                options.imports.selections.insert(import, offer);
            }
            let grants = &mut options
                .composition
                .entry(Key::new(OWNER, "main"))
                .or_default()
                .grants;
            grants.extend(journal_patch(crate::TOOL_FEEDBACK, &model.path, history).footprints());
            // Splicing needs authority for the concrete replacement edges too.
            for (from, to) in [
                ((model.path.as_str(), "tool"), (INTENT, "input")),
                ((INTENT, "output"), (crate::TOOL_INVOCATION, "input")),
                ((crate::TOOL_FEEDBACK, "output"), (OUTCOME, "input")),
                ((OUTCOME, "output"), (model.path.as_str(), "input")),
            ] {
                grants.insert(Footprint::Connection(ConnectionKey::new(
                    from.into(),
                    to.into(),
                )));
            }
            Ok(())
        })
    }

    /// Freeze completed history and explicitly reviewed interruption context
    /// at the next prompt. Unreviewed attempts are rejected at admission.
    pub fn context(&self, base: ModelContext) -> ContextSource {
        let history = self.clone();
        ContextSource::new(move || {
            let mut context = base.clone();
            context.history = history
                .load()
                .map_err(|error| Failure::external("history load failed", error))?;
            context.recovery = history
                .recoveries()
                .map_err(|error| Failure::external("recovery load failed", error))?
                .into_iter()
                .filter(|record| {
                    record.attempt.review.is_some() && !record.attempt.tools.is_empty()
                })
                .map(|record| record.summary())
                .collect();
            Ok(context)
        })
    }

    pub fn begin<'a>(
        &'a self,
        generation: &'a Generation,
        prompt: String,
    ) -> Result<ConversationTurn<'a>, CallbackError> {
        let ingress = generation
            .compiled()
            .bind_ingress(crate::PROMPT, InputKey::<String>::new(crate::PROMPT))?;
        self.begin_with(generation, &ingress, prompt.clone(), prompt)
    }

    /// The caller owns job execution and cancellation. The intent record is
    /// created before graph admission, so even process exit leaves evidence.
    pub fn begin_with<'a, T: Send + Sync + 'static>(
        &'a self,
        generation: &'a Generation,
        ingress: &IngressHandle<T>,
        input: T,
        prompt: String,
    ) -> Result<ConversationTurn<'a>, CallbackError> {
        let capture = generation
            .compiled()
            .bind_capture(CAPTURE, OutputKey::<ModelInput>::new(CAPTURE))?;
        let active = self.start_attempt(prompt)?;
        let mut turn = match Turn::begin_with(generation, ingress, input) {
            Ok(turn) => turn,
            Err(error) => {
                active.cancel();
                return Err(error);
            }
        };
        turn.observe(capture);
        Ok(ConversationTurn {
            turn,
            active,
            closed: false,
        })
    }

    /// Synchronous convenience using the same durable driver as external
    /// frontends. Streamed output and external effects cannot be rolled back.
    pub fn run_turn(
        &self,
        generation: &Generation,
        prompt: String,
        budget: usize,
        mut emit: impl FnMut(&AgentEvent),
    ) -> Result<(), CallbackError> {
        let mut wake = generation.with_session(|session| session.wake_listener())?;
        let mut turn = self.begin(generation, prompt)?;
        let result = (|| -> Result<(), CallbackError> {
            let mut remaining = budget;
            loop {
                match turn.poll()? {
                    ConversationPoll::Events(events) => {
                        for event in events {
                            emit(&event);
                        }
                    }
                    ConversationPoll::Job(job) => {
                        if remaining == 0 {
                            return Err(std::io::Error::other("turn step budget exhausted").into());
                        }
                        remaining -= 1;
                        turn.complete_job(job.run()).map_err(|(error, _)| error)?;
                    }
                    ConversationPoll::Waiting => {
                        wake.wait_timeout(std::time::Duration::from_millis(10));
                    }
                    ConversationPoll::Complete => return Ok(()),
                    ConversationPoll::ToolFinished(_) => {}
                    ConversationPoll::Observation { .. } => unreachable!("no extra capture"),
                }
            }
        })();
        result.map_err(|error| turn.cleanup_error(error))
    }
}

/// Durable frontend poll. A model completion event is provisional; only
/// Complete proves native settlement and successful persistence.
pub enum ConversationPoll {
    Events(Vec<AgentEvent>),
    ToolFinished(ToolResult),
    Observation { index: usize, packet: Packet },
    Job(ActivationJob),
    Waiting,
    Complete,
}

/// One native turn with durable intent/outcome gates. Partial assistant text
/// is flushed at tool boundaries and settlement, not every delta. Cancellation
/// performs no Storage writes; recovery retains the last committed boundary.
pub struct ConversationTurn<'a> {
    turn: Turn<'a>,
    active: Arc<journal::Active>,
    closed: bool,
}
impl ConversationTurn<'_> {
    pub fn observe(&mut self, capture: CaptureHandle) {
        self.turn.observe(capture);
    }
    pub fn poll(&mut self) -> Result<ConversationPoll, CallbackError> {
        if self.closed {
            return Err(std::io::Error::other("conversation turn is closed").into());
        }
        self.poll_inner().map_err(|error| self.cleanup_error(error))
    }
    fn poll_inner(&mut self) -> Result<ConversationPoll, CallbackError> {
        match self.turn.poll()? {
            TurnPoll::Events(events) => {
                for event in &events {
                    if let AgentEvent::Delta(text) = event {
                        self.active.delta(text)?;
                    }
                }
                Ok(ConversationPoll::Events(events))
            }
            TurnPoll::Observation { index: 0, packet } => {
                let Some(ModelInput::ToolResult(result)) = packet.value().borrow::<ModelInput>()
                else {
                    return Err(std::io::Error::other("expected journaled tool feedback").into());
                };
                Ok(ConversationPoll::ToolFinished(result.clone()))
            }
            TurnPoll::Observation { index, packet } => Ok(ConversationPoll::Observation {
                index: index - 1,
                packet,
            }),
            TurnPoll::Complete => {
                self.active.complete()?;
                self.closed = true;
                Ok(ConversationPoll::Complete)
            }
            TurnPoll::Job(job) => Ok(ConversationPoll::Job(job)),
            TurnPoll::Waiting => Ok(ConversationPoll::Waiting),
        }
    }
    pub fn complete_job(
        &self,
        completion: CompletedStep,
    ) -> Result<(), (CallbackError, Box<CompletedStep>)> {
        self.turn.complete_job(completion)
    }
    /// Retire native work without waiting for journal writes. An in-flight write
    /// may finish; its late native completion is rejected. Unknown effects require
    /// review after the old driver and its outstanding effects are retired.
    pub fn cancel(&mut self) -> Result<(), CallbackError> {
        if self.closed {
            return Ok(());
        }
        self.active.cancel();
        let retired = self.turn.cancel();
        self.closed = retired.is_ok();
        retired
    }

    fn cleanup_error(&mut self, primary: CallbackError) -> CallbackError {
        attach_cleanup(primary, self.cancel())
    }
}
impl Drop for ConversationTurn<'_> {
    fn drop(&mut self) {
        let _ = self.cancel();
    }
}
