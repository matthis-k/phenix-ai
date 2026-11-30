//! Completed conversation turns using ordinary granted Storage datasets.
//! One explicitly bound dataset per conversation. No graph storage engine,
//! credentials, implicit filesystem path, or process-global session identity.

use crate::{
    AgentEvent, CONTRACTS_PLUGIN, FEEDBACK_CONTRACT, LOOP_PLUGIN, ModelInput, ToolCall, ToolResult,
    ToolOutcome, ToolValue, feedback_contract,
    frontend::{Turn, TurnPoll},
    harness::Extension,
    model::context::{ContextSource, ModelContext},
};
use phenix_graph::process::{ActivationJob, CompletedStep};
use phenix_graph::{
    CaptureHandle, ContractValue, Failure, IngressHandle, InputKey, OutputKey,
    compose::{NetworkPatch, PatchBuilder, PatchComponent},
    connection::Packet,
};
use phenix_kernel::{CallbackError, Contribution, ImportSpec, Key, host::Generation};
use phenix_plugin::{PluginInstance, Registrar};
use phenix_storage::{Address, Codec, Error, Schema, Session};

/// An ordered exchange at a UTF-8 byte boundary in the assistant text.
/// The failure is absent on success. No live invocation or provider handle
/// escapes into durable history.
#[derive(Clone, Debug, PartialEq, Eq, ContractValue)]
#[contract(schema = "agent.conversation.tool-exchange")]
pub struct ToolExchange {
    pub position: u64,
    pub call: ToolCall,
    pub output: ToolValue,
    pub failure: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, ContractValue)]
#[contract(schema = "agent.conversation.turn")]
pub struct TurnRecord {
    pub prompt: String,
    pub assistant: String,
    pub tools: Vec<ToolExchange>,
}

const OBSERVER: &str = "conversation-feedback";
const CAPTURE: &str = "conversation-feedback";
const IMPORT: ImportSpec = ImportSpec::new("feedback", CONTRACTS_PLUGIN, FEEDBACK_CONTRACT);

struct FeedbackCapture;

impl PluginInstance for FeedbackCapture {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), phenix_plugin::Failure> {
        Contribution::dynamic("main", |context| {
            let feedback = IMPORT.bind(context)?;
            Ok(capture_patch(feedback.path())?)
        })
        .require(&IMPORT)
        .register(registrar)
    }
}

fn capture_patch(path: &str) -> Result<NetworkPatch, phenix_graph::NetworkError> {
    let feedback = PatchComponent::at(path, feedback_contract().required().clone());
    let mut patch = PatchBuilder::new(crate::capacity());
    patch.expose_output(
        CAPTURE,
        &feedback.output(OutputKey::<ModelInput>::new("output"))?,
    );
    Ok(patch.finish())
}

/// Select this ordinary extension when the frontend wants durable tool
/// exchanges. It observes the existing checked feedback seam.
pub fn extension() -> Extension {
    Extension::new(OBSERVER, FeedbackCapture, |options, _| {
        let import = Key::new(OBSERVER, "feedback");
        let offer = Key::new(LOOP_PLUGIN, "feedback");
        if let Some(allow) = &mut options.imports.allow {
            allow.insert((import.clone(), offer.clone()));
        }
        options.imports.selections.insert(import, offer);
        options
            .composition
            .entry(Key::new(OBSERVER, "main"))
            .or_default()
            .grants
            .extend(capture_patch(crate::TOOL_FEEDBACK)?.footprints());
        Ok(())
    })
}

pub struct TurnCodec;

impl Codec for TurnCodec {
    type Value = TurnRecord;

    fn schema(&self) -> Schema {
        TurnRecord::schema()
    }

    fn encode(&self, value: &TurnRecord) -> phenix_storage::Result<Vec<u8>> {
        Ok(value.encode())
    }

    fn decode(&self, bytes: &[u8]) -> phenix_storage::Result<TurnRecord> {
        TurnRecord::decode(bytes).map_err(|error| Error::CodecCause {
            summary: "decode conversation turn",
            cause: Box::new(error),
        })
    }
}

/// Bounded append-only view over a host-granted dataset. The host must not
/// delete or overwrite its records. Competing appends at the same sequence
/// conflict atomically rather than overwriting a committed turn.
#[derive(Clone)]
pub struct Conversation {
    session: Session,
    address: Address,
    max_turns: usize,
    max_turn_bytes: usize,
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
        }
    }

    pub fn load(&self) -> phenix_storage::Result<Vec<TurnRecord>> {
        let mut turns = Vec::new();
        for index in 0..self.max_turns {
            let Some(turn) = self
                .session
                .get(&self.address, &index.to_string(), &TurnCodec)?
            else {
                break;
            };
            self.validate(&turn)?;
            turns.push(turn);
        }
        Ok(turns)
    }

    fn validate(&self, turn: &TurnRecord) -> phenix_storage::Result<()> {
        if turn.encode().len() > self.max_turn_bytes {
            return Err(Error::Codec("conversation turn exceeds byte limit".into()));
        }
        let mut previous = 0;
        for exchange in &turn.tools {
            let position = usize::try_from(exchange.position)
                .map_err(|_| Error::Codec("invalid tool position".into()))?;
            if position < previous || !turn.assistant.is_char_boundary(position) {
                return Err(Error::Codec("invalid tool position".into()));
            }
            previous = position;
        }
        Ok(())
    }

    pub fn append(&self, index: usize, turn: &TurnRecord) -> phenix_storage::Result<()> {
        self.validate(turn)?;
        if index >= self.max_turns {
            return Err(Error::Codec("conversation capacity exhausted".into()));
        }
        if index > 0
            && self
                .session
                .get(&self.address, &(index - 1).to_string(), &TurnCodec)?
                .is_none()
        {
            return Err(Error::Codec(
                "conversation append would create a gap".into(),
            ));
        }
        self.session
            .compare_exchange(&self.address, &index.to_string(), None, turn, &TurnCodec)?;
        Ok(())
    }

    /// Load prior committed turns at the next prompt, not at plugin startup.
    /// The context adapter freezes the returned view for that feedback cycle.
    pub fn context(&self, base: ModelContext) -> ContextSource {
        let history = self.clone();
        ContextSource::new(move || {
            let mut context = base.clone();
            context.history = history
                .load()
                .map_err(|error| Failure::application_message(error.to_string()))?;
            Ok(context)
        })
    }

    /// Begin one durable turn using the ordinary native request driver.
    /// The caller owns job execution and explicit cancellation.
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

    /// Use the selected frontend's ordinary ingress. The trusted host
    /// supplies the canonical text recorded for that exact submitted input.
    pub fn begin_with<'a, T: Send + Sync + 'static>(
        &'a self,
        generation: &'a Generation,
        ingress: &IngressHandle<T>,
        input: T,
        prompt: String,
    ) -> Result<ConversationTurn<'a>, CallbackError> {
        let index = self.load()?.len();
        if index >= self.max_turns || prompt.len() > self.max_turn_bytes {
            return Err(std::io::Error::other("conversation capacity exhausted").into());
        }
        let capture = generation
            .compiled()
            .bind_capture(CAPTURE, OutputKey::<ModelInput>::new(CAPTURE))?;
        let mut turn = Turn::begin_with(generation, ingress, input)?;
        turn.observe(capture);
        Ok(ConversationTurn {
            turn,
            conversation: self,
            index,
            bytes: prompt.len(),
            record: Some(TurnRecord {
                prompt,
                assistant: String::new(),
                tools: Vec::new(),
            }),
            requested: Vec::new(),
            completed: Vec::new(),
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
                        return Err(std::io::Error::other(
                            "turn requires an external wake or worker",
                        )
                        .into());
                    }
                    ConversationPoll::Complete => return Ok(()),
                    ConversationPoll::ToolFinished(_) => {}
                    ConversationPoll::Observation { .. } => unreachable!("no extra capture"),
                }
            }
        })();
        result.map_err(|error| turn.turn.cleanup_error(error))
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

/// Incremental persistence adapter. Native Turn remains the sole owner of
/// admission, scheduling, correlation, ticket retirement and request release.
/// Complete is returned only after the transcript has been committed.
pub struct ConversationTurn<'a> {
    turn: Turn<'a>,
    conversation: &'a Conversation,
    index: usize,
    bytes: usize,
    record: Option<TurnRecord>,
    requested: Vec<(u64, ToolCall)>,
    completed: Vec<(ToolCall, ToolValue, Option<String>)>,
}

impl ConversationTurn<'_> {
    fn account(&mut self, amount: usize) -> Result<(), CallbackError> {
        self.bytes = self.bytes.saturating_add(amount);
        if self.bytes > self.conversation.max_turn_bytes {
            return Err(std::io::Error::other("conversation turn exceeds byte limit").into());
        }
        Ok(())
    }

    fn record_event(&mut self, event: &AgentEvent) -> Result<(), CallbackError> {
        match event {
            AgentEvent::Delta(text) => {
                self.account(text.len())?;
                self.record
                    .as_mut()
                    .expect("active conversation turn")
                    .assistant
                    .push_str(text);
            }
            AgentEvent::ToolRequested(call) => {
                self.account(call.encode().len())?;
                let position = self
                    .record
                    .as_ref()
                    .expect("active conversation turn")
                    .assistant
                    .len() as u64;
                self.requested.push((position, call.clone()));
            }
            _ => {}
        }
        Ok(())
    }

    /// Register a frontend-owned observation before driving the turn.
    /// Indices exclude the private persistence capture.
    pub fn observe(&mut self, capture: CaptureHandle) {
        self.turn.observe(capture);
    }

    /// Poll the native driver, exposing correlated feedback and selected captures.
    /// On failure cancel or drop this turn; it cannot be resumed.
    pub fn poll(&mut self) -> Result<ConversationPoll, CallbackError> {
        if self.record.is_none() {
            return Err(std::io::Error::other("conversation turn is closed").into());
        }
        let result = self.poll_inner();
        if result.is_err() {
            self.record = None;
        }
        result
    }

    fn poll_inner(&mut self) -> Result<ConversationPoll, CallbackError> {
        match self.turn.poll()? {
            TurnPoll::Events(events) => {
                for event in &events {
                    self.record_event(event)?;
                }
                Ok(ConversationPoll::Events(events))
            }
            TurnPoll::Observation { index: 0, packet } => {
                let Some(ModelInput::ToolResult(result)) =
                    packet.value().borrow::<ModelInput>()
                else {
                    return Err(std::io::Error::other("expected correlated tool result").into());
                };
                let (output, failure) = match result.outcome() {
                    ToolOutcome::Succeeded { output } => (output, None),
                    ToolOutcome::Failed { output, reason } => (output, Some(reason)),
                };
                self.account(
                    output
                        .encode()
                        .len()
                        .saturating_add(failure.map_or(0, String::len)),
                )?;
                self.completed.push((
                    result.invocation().call().clone(),
                    output.clone(),
                    failure.cloned(),
                ));
                Ok(ConversationPoll::ToolFinished(result.clone()))
            }
            TurnPoll::Observation { index, packet } => {
                Ok(ConversationPoll::Observation {
                    index: index - 1,
                    packet,
                })
            }
            TurnPoll::Complete => {
                let mut record = self.record.take().expect("active conversation turn");
                if self.requested.len() != self.completed.len() {
                    return Err(std::io::Error::other("incomplete conversation turn").into());
                }
                for ((position, call), (actual, output, failure)) in
                    self.requested.drain(..).zip(self.completed.drain(..))
                {
                    if call != actual {
                        return Err(std::io::Error::other(
                            "conversation tool feedback mismatch",
                        )
                        .into());
                    }
                    record.tools.push(ToolExchange {
                        position,
                        call,
                        output,
                        failure,
                    });
                }
                self.conversation.append(self.index, &record)?;
                Ok(ConversationPoll::Complete)
            }
            TurnPoll::Job(job) => Ok(ConversationPoll::Job(job)),
            TurnPoll::Waiting => Ok(ConversationPoll::Waiting),
        }
    }

    /// Submit the native job completion without changing ticket ownership.
    pub fn complete_job(
        &self,
        completion: CompletedStep,
    ) -> Result<(), (CallbackError, Box<CompletedStep>)> {
        self.turn.complete_job(completion)
    }

    /// Retire the native request and discard its uncommitted transcript.
    pub fn cancel(&mut self) -> Result<(), CallbackError> {
        self.record = None;
        self.turn.cancel()
    }
}
