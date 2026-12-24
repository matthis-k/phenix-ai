//! Durable conversation attempts and completed turns over granted Storage.
//! Intent is committed before dispatch; checked feedback before model continuation.
//! Interrupted effects remain explicit and require review, never automatic retry.
use crate::{
    AgentEvent, CONTRACTS_PLUGIN, FEEDBACK_CONTRACT, LOOP_PLUGIN, MODEL_CONTRACT, ModelInput,
    PROMPT_CONTRACT, ToolCall, ToolOutcome, ToolResult,
    frontend::{Turn, TurnLimits, TurnPoll, attach_cleanup},
    harness::Extension,
    model::context::ModelContext,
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
pub use journal::{ConversationCodec, ConversationHistory, Recovery, ToolAttempt, TurnAttempt};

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
const HISTORY: &str = "conversation-history";
const RECENT_OWNER: &str = "conversation-recent-turns";
const RECENT: &str = "conversation-recent-turns";
const MODEL: ImportSpec = ImportSpec::new("model", CONTRACTS_PLUGIN, MODEL_CONTRACT);
const PROMPT: ImportSpec = ImportSpec::new("prompt", CONTRACTS_PLUGIN, PROMPT_CONTRACT);
const IMPORT: ImportSpec = ImportSpec::new("feedback", CONTRACTS_PLUGIN, FEEDBACK_CONTRACT);

struct JournalPlugin(Conversation);
impl PluginInstance for JournalPlugin {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), phenix_plugin::Failure> {
        let history = self.0.clone();
        Contribution::dynamic("main", move |context| {
            let feedback = IMPORT.bind(context)?;
            let model = MODEL.bind(context)?;
            let prompt = PROMPT.bind(context)?;
            Ok(journal_patch(
                prompt.path(),
                feedback.path(),
                model.path(),
                history.clone(),
            ))
        })
        .require(&IMPORT)
        .require(&MODEL)
        .require(&PROMPT)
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
/// Change the context of each prompt on its way to the model.
fn context_step(
    change: impl Fn(&mut ModelContext) -> Result<(), Failure> + Send + Sync + 'static,
) -> ComponentDef {
    gate(move |_, input: ModelInput| {
        let ModelInput::Prompt(mut prompt) = input else {
            return Err(Failure::application_message(
                "context step expected a prompt",
            ));
        };
        change(Arc::make_mut(&mut prompt.context))?;
        Ok(ModelInput::Prompt(prompt))
    })
}

struct RecentTurns(usize);
impl PluginInstance for RecentTurns {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), phenix_plugin::Failure> {
        let keep = self.0;
        Contribution::dynamic("main", move |context| {
            Ok(recent_patch(MODEL.bind(context)?.path(), keep))
        })
        .require(&MODEL)
        .after([Key::new(OWNER, "main")])
        .register(registrar)
    }
}

fn recent_patch(model: &str, keep: usize) -> NetworkPatch {
    let trim = context_step(move |context| {
        let skip = context.history.len().saturating_sub(keep);
        context.history.drain(..skip);
        Ok(())
    });
    NetworkPatch::new([
        Edit::add(RECENT, trim),
        Edit::splice(
            (HISTORY, "output"),
            (model, "input"),
            (RECENT, "input"),
            (RECENT, "output"),
        ),
    ])
}

/// Show the model only the newest `keep` completed turns. Requires
/// [`Conversation::extension`]; the stored history stays complete.
pub fn recent_turns(keep: usize) -> Extension {
    Extension::new(RECENT_OWNER, RecentTurns(keep), move |options, model| {
        let import = Key::new(RECENT_OWNER, "model");
        if let Some(allow) = &mut options.imports.allow {
            allow.insert((import.clone(), model.offer.clone()));
        }
        options
            .imports
            .selections
            .insert(import, model.offer.clone());
        let grants = &mut options
            .composition
            .entry(Key::new(RECENT_OWNER, "main"))
            .or_default()
            .grants;
        grants.extend(recent_patch(&model.path, keep).footprints());
        for (from, to) in [
            ((HISTORY, "output"), (RECENT, "input")),
            ((RECENT, "output"), (model.path.as_str(), "input")),
        ] {
            grants.insert(Footprint::Connection(ConnectionKey::new(
                from.into(),
                to.into(),
            )));
        }
        Ok(())
    })
}

fn journal_patch(prompt: &str, feedback: &str, model: &str, history: Conversation) -> NetworkPatch {
    let intents = history.clone();
    let intent = gate(move |context, call: ToolCall| {
        let active = intents
            .active_attempt()
            .map_err(|error| Failure::external("journal unavailable", error))?;
        if context.is_cancelled() {
            return Err(Failure::application_message("journal request cancelled"));
        }
        active.dispatch(&call)?;
        Ok(call)
    });
    let records = history.clone();
    let load = context_step(move |context| records.add_history(context));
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
        Edit::add(HISTORY, load),
        Edit::splice(
            (prompt, "output"),
            (model, "input"),
            (HISTORY, "input"),
            (HISTORY, "output"),
        ),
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
    max_turns: Option<usize>,
    max_turn_bytes: Option<usize>,
    active: Arc<Mutex<Weak<journal::Active>>>,
}
impl Conversation {
    pub fn new(
        session: Session,
        address: Address,
        max_turns: Option<usize>,
        max_turn_bytes: Option<usize>,
    ) -> Self {
        Self {
            session,
            address,
            max_turns,
            max_turn_bytes,
            active: Default::default(),
        }
    }

    /// Ordinary steps on the loop's prompt, tool and checked-feedback edges. The
    /// prompt step adds this conversation to the model's context.
    /// Tools in local and additional environments pass through them. A failed intent
    /// write emits no invocation. Capture observes only durably recorded outcomes.
    pub fn extension(&self) -> Extension {
        let history = self.clone();
        Extension::new(OWNER, JournalPlugin(self.clone()), move |options, model| {
            for (id, offer) in [
                ("feedback", Key::new(LOOP_PLUGIN, "feedback")),
                ("prompt", Key::new(LOOP_PLUGIN, "prompt")),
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
            grants.extend(
                journal_patch(
                    crate::PROMPT_ADAPTER,
                    crate::TOOL_FEEDBACK,
                    &model.path,
                    history,
                )
                .footprints(),
            );
            // Splicing needs authority for the concrete replacement edges too.
            for (from, to) in [
                ((crate::PROMPT_ADAPTER, "output"), (HISTORY, "input")),
                ((HISTORY, "output"), (model.path.as_str(), "input")),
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
    fn add_history(&self, context: &mut ModelContext) -> Result<(), Failure> {
        let records = self
            .read_history()
            .map_err(|error| Failure::external("history load failed", error))?;
        context.history = records.turns;
        context.recovery = records
            .recoveries
            .into_iter()
            .filter(|record| record.attempt.review.is_some() && !record.attempt.tools.is_empty())
            .map(|record| record.summary())
            .collect();
        Ok(())
    }

    pub fn begin<'a>(
        &'a self,
        generation: &'a Generation,
        prompt: String,
        limits: TurnLimits,
    ) -> Result<ConversationTurn<'a>, CallbackError> {
        let ingress = generation
            .compiled()
            .bind_ingress(crate::PROMPT, InputKey::<String>::new(crate::PROMPT))?;
        self.begin_with(generation, &ingress, prompt.clone(), prompt, limits)
    }

    /// The caller owns job execution and cancellation. The intent record is
    /// created before graph admission, so even process exit leaves evidence.
    pub fn begin_with<'a, T: Send + Sync + 'static>(
        &'a self,
        generation: &'a Generation,
        ingress: &IngressHandle<T>,
        input: T,
        prompt: String,
        limits: TurnLimits,
    ) -> Result<ConversationTurn<'a>, CallbackError> {
        let capture = generation
            .compiled()
            .bind_capture(CAPTURE, OutputKey::<ModelInput>::new(CAPTURE))?;
        let active = self.start_attempt(prompt, limits.max_tool_calls)?;
        let mut turn = match Turn::begin_with(generation, ingress, input, limits) {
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
        limits: TurnLimits,
        mut emit: impl FnMut(&AgentEvent),
    ) -> Result<(), CallbackError> {
        let mut wake = generation.with_session(|session| session.wake_listener())?;
        let mut turn = self.begin(generation, prompt, limits)?;
        let result = (|| -> Result<(), CallbackError> {
            loop {
                match turn.poll()? {
                    ConversationPoll::Events(events) => {
                        for event in events {
                            emit(&event);
                        }
                    }
                    ConversationPoll::Job(job) => {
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
