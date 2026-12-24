//! Provider-side model adaptation. Model backends supply decisions and deltas;
//! the graph owns the feedback cycle and dispatches tools.

use crate::{AgentEvent, CONTRACTS_PLUGIN, MODEL_CONTRACT, ModelInput, ToolCall, model_contract};
use phenix_graph::process::Cancellation;
use phenix_graph::{
    ComponentDef, Failure as GraphFailure, Process, ProcessContext, ProcessEmission, Step, Value,
};
use phenix_kernel::{Contribution, Key};
use phenix_plugin::{Failure, PluginInstance, Registrar};
use std::{borrow::Cow, collections::BTreeSet, sync::Arc};

pub mod command;
pub mod context;
pub mod fake;
pub mod selection;
pub mod status;

use status::{ProviderReport, ProviderStatus};

/// Advertised metadata, not authorization. Capability names are open;
/// independent providers may add capabilities without changing Graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelProfile {
    pub provider: String,
    pub model: String,
    pub capabilities: BTreeSet<String>,
    pub context_tokens: Option<u64>,
}

impl ModelProfile {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            capabilities: BTreeSet::new(),
            context_tokens: None,
        }
    }

    pub fn capability(mut self, name: impl Into<String>) -> Self {
        self.capabilities.insert(name.into());
        self
    }

    pub fn context_tokens(mut self, tokens: u64) -> Self {
        self.context_tokens = Some(tokens);
        self
    }
}

/// Catalogue entry for one offer in this plugin revision. The offer identity
/// is independent of the provider's model name and the component's placement.
pub struct OfferedModelProfile {
    pub offer: String,
    pub profile: ModelProfile,
}

impl phenix_plugin::Contribution for OfferedModelProfile {
    const KIND: &'static str = "agent.model-profile";

    fn id(&self) -> &str {
        &self.offer
    }
}

/// A response ends with exactly one terminal item: a tool call or completion.
/// The adapter drops the stream at that item; any remaining items are unused.
pub enum ModelOutput {
    /// Report the profile supplied to this response, not a provider assertion.
    Info,
    Status(ProviderStatus),
    Delta(String),
    Tool(ToolCall),
    Complete,
}

/// A model failure that the user can fix, worded for them. Frontends may show
/// it; all other failure text stays private. The text is static, except for
/// short identifiers such as an error code, so it cannot carry provider prose
/// or credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelProblem {
    message: Cow<'static, str>,
    usage_limit: bool,
}

impl ModelProblem {
    pub const fn new(message: &'static str) -> Self {
        Self {
            message: Cow::Borrowed(message),
            usage_limit: false,
        }
    }

    /// The account used up a limit. Not for a short pause between requests.
    pub const fn usage_limit(message: &'static str) -> Self {
        Self {
            message: Cow::Borrowed(message),
            usage_limit: true,
        }
    }

    /// Append what identifies the failure: "message (HTTP 400, code)".
    /// Anything that does not look like an identifier is left out.
    pub fn detailed<'a>(message: &'static str, details: impl IntoIterator<Item = &'a str>) -> Self {
        let details: Vec<_> = details
            .into_iter()
            .filter(|detail| {
                (1..=64).contains(&detail.len())
                    && detail
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b" _.-/+[]".contains(&byte))
            })
            .collect();
        if details.is_empty() {
            return Self::new(message);
        }
        Self {
            message: format!("{message} ({}).", details.join(", ")).into(),
            usage_limit: false,
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn is_usage_limit(&self) -> bool {
        self.usage_limit
    }

    /// Recover the problem across driver and graph failure boundaries only.
    pub fn from_error<'a>(mut error: &'a (dyn std::error::Error + 'static)) -> Option<&'a Self> {
        while error.is::<crate::frontend::TurnFailure>() || error.is::<GraphFailure>() {
            error = error.source()?;
        }
        error.downcast_ref()
    }
}

impl std::fmt::Display for ModelProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ModelProblem {}

impl From<ModelProblem> for GraphFailure {
    fn from(problem: ModelProblem) -> Self {
        GraphFailure::external(problem.message.clone(), problem)
    }
}

pub type ModelStream = Box<dyn Iterator<Item = Result<ModelOutput, GraphFailure>> + Send>;

/// Provider-specific state lives in the backend, not in the graph library. A
/// prompt carries the turn's context; tool feedback does not repeat it.
/// This immediate adapter is cooperative between items; implementations
/// which block inside respond/next block their executing worker.
pub trait ModelBackend: Send + 'static {
    fn respond(
        &mut self,
        input: ModelInput,
        profile: &ModelProfile,
        cancellation: Option<Cancellation>,
    ) -> Result<ModelStream, GraphFailure>;
}

/// Ordinary model provider plugin. Construction and registration derive the
/// canonical ports, contract claim and event/tool fanout.
pub struct Model {
    producer: String,
    offer: String,
    path: String,
    profile: ModelProfile,
    definition: ComponentDef,
}

impl Model {
    pub fn new<B: ModelBackend>(
        path: impl Into<String>,
        profile: ModelProfile,
        factory: impl Fn() -> B + Send + Sync + 'static,
    ) -> Self {
        let runtime_profile = profile.clone();
        let definition = ComponentDef::primitive(
            model_contract().required().clone(),
            Arc::new(move || ModelProcess {
                backend: factory(),
                profile: runtime_profile.clone(),
                state: State::Idle,
            }),
        );
        Self {
            producer: "main".into(),
            offer: "model".into(),
            path: path.into(),
            profile,
            definition,
        }
    }

    /// Name this registration and its offer when a plugin bundles models.
    pub fn with_offer(mut self, producer: impl Into<String>, offer: impl Into<String>) -> Self {
        self.producer = producer.into();
        self.offer = offer.into();
        self
    }
}

impl PluginInstance for Model {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), Failure> {
        let mut bundle = Registrar::new(registrar.owner())?;
        Contribution::offered_component(
            &self.producer,
            &self.path,
            &self.offer,
            Key::new(CONTRACTS_PLUGIN, MODEL_CONTRACT),
            &model_contract(),
            self.definition.clone(),
        )?
        .register(&mut bundle)?;
        bundle.add(OfferedModelProfile {
            offer: self.offer.clone(),
            profile: self.profile.clone(),
        })?;
        registrar.merge(bundle.finish())
    }
}

enum State {
    Idle,
    Streaming(ModelStream),
    Dispatch(ToolCall),
    Done,
}

struct ModelProcess<B> {
    backend: B,
    profile: ModelProfile,
    state: State,
}

impl<B: ModelBackend> Process for ModelProcess<B> {
    fn step(&mut self, context: &mut ProcessContext) -> Result<Step, GraphFailure> {
        if context.is_cancelled() {
            return Err(GraphFailure::application_message(
                "model activation cancelled",
            ));
        }
        if matches!(self.state, State::Idle) {
            let Some(value) = context.take("input") else {
                return Ok(if context.is_eos("input") {
                    Step::Finished
                } else {
                    Step::Complete
                });
            };
            let input = value
                .borrow::<ModelInput>()
                .ok_or_else(|| GraphFailure::application_message("model expected typed input"))?
                .clone();
            self.state = State::Streaming(self.backend.respond(
                input,
                &self.profile,
                context.cancellation(),
            )?);
        }
        match std::mem::replace(&mut self.state, State::Idle) {
            State::Idle => unreachable!("initialized above"),
            State::Streaming(mut stream) => {
                let next = stream.next().ok_or_else(|| {
                    GraphFailure::application_message("model stream ended without terminal output")
                })??;
                match next {
                    ModelOutput::Info => {
                        self.state = State::Streaming(stream);
                        Ok(event(AgentEvent::ModelInfo(self.profile.clone())))
                    }
                    ModelOutput::Status(status) => {
                        self.state = State::Streaming(stream);
                        Ok(event(AgentEvent::ProviderStatus(ProviderReport {
                            provider: self.profile.provider.clone(),
                            model: self.profile.model.clone(),
                            status,
                        })))
                    }
                    ModelOutput::Delta(delta) => {
                        self.state = State::Streaming(stream);
                        Ok(event(AgentEvent::Delta(delta)))
                    }
                    ModelOutput::Tool(call) => {
                        self.state = State::Dispatch(call.clone());
                        Ok(event(AgentEvent::ToolRequested(call)))
                    }
                    ModelOutput::Complete => {
                        self.state = State::Done;
                        Ok(event(AgentEvent::Completed))
                    }
                }
            }
            State::Dispatch(call) => {
                self.state = State::Done;
                Ok(Step::Emit(ProcessEmission::new("tool", Value::local(call))))
            }
            State::Done => Ok(Step::Complete),
        }
    }
}

fn event(event: AgentEvent) -> Step {
    Step::Emit(ProcessEmission::new("events", Value::local(event)))
}
