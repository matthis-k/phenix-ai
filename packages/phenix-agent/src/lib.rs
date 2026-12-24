//! Application-level agent contracts and a basic feedback network.
//!
//! The model and tool are independently selected contributions. The loop owns
//! only wiring; the model owns response decisions and the tool owns execution.
//! These local Rust messages are not a provider or protocol wire format.

use model::context::ModelContext;
use phenix_graph::{
    ComponentDef, Contract, ContractValue, Failure as GraphFailure, Interface, NetworkError,
    PortDef, Process, ProcessContext, ProcessEmission, ProcessFactory, Step, Value,
    compose::{ConnectionKey, Edit, Footprint, NetworkPatch},
    network::{ConnectionDef, PortPath},
    runtime::{PolicyDeclaration, Readiness, ReadinessPolicy, ReadinessSnapshot},
};
use phenix_kernel::{CandidateArtifacts, ContractDefinition, Contribution, Key};
use phenix_plugin::{Failure, PluginInstance, Registrar};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
    sync::Arc,
};
use tools::{bind_tools, declare_tools, named_edges, named_grants, named_router, tool_port};

pub mod conversation;
pub mod diagnostics;
pub mod environment;
pub mod frontend;
pub mod harness;
pub mod local;
pub mod mock;
pub mod model;
pub mod tools;
pub use tools::ToolValue;

/// A turn starts with a prompt and can continue with tool feedback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelInput {
    Prompt(TurnPrompt),
    ToolResult(ToolResult),
}

impl ModelInput {
    /// A prompt without tools, skills or history.
    pub fn prompt(text: impl Into<String>) -> Self {
        Self::Prompt(TurnPrompt {
            text: text.into(),
            context: Arc::default(),
        })
    }
}

/// A prompt and everything else the model sees for this turn. The loop starts
/// it with the selected tools and skills. Plugins can extend or trim the
/// context on the connection between the prompt step and the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnPrompt {
    pub text: String,
    pub context: Arc<ModelContext>,
}

/// A tool's domain outcome is data for the model, not a scheduler failure.
/// Failed executions may carry partial output; a reason is mandatory. Absence
/// of output does not invent a value or require an unrelated result codec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolOutcome {
    Succeeded {
        output: ToolValue,
    },
    Failed {
        output: Option<ToolValue>,
        reason: String,
    },
}

#[derive(ContractValue)]
#[contract(schema = "agent.tool-outcome")]
struct StoredToolOutcome {
    output: Option<ToolValue>,
    failure: Option<String>,
}

impl ContractValue for ToolOutcome {
    fn schema() -> phenix_graph::Schema {
        StoredToolOutcome::schema()
    }

    fn encode(&self) -> Vec<u8> {
        StoredToolOutcome {
            output: self.output().cloned(),
            failure: self.failure().map(str::to_owned),
        }
        .encode()
    }

    fn decode(bytes: &[u8]) -> Result<Self, GraphFailure> {
        match StoredToolOutcome::decode(bytes)? {
            StoredToolOutcome {
                output,
                failure: Some(reason),
            } => Ok(Self::Failed { output, reason }),
            StoredToolOutcome {
                output: Some(output),
                failure: None,
            } => Ok(Self::Succeeded { output }),
            StoredToolOutcome {
                output: None,
                failure: None,
            } => Err(GraphFailure::application_message(
                "successful tool outcome requires output",
            )),
        }
    }
}

impl ToolOutcome {
    pub fn output(&self) -> Option<&ToolValue> {
        match self {
            Self::Succeeded { output } => Some(output),
            Self::Failed { output, .. } => output.as_ref(),
        }
    }

    pub fn failure(&self) -> Option<&str> {
        match self {
            Self::Succeeded { .. } => None,
            Self::Failed { reason, .. } => Some(reason),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, ContractValue)]
#[contract(schema = "agent.tool-call")]
pub struct ToolCall {
    pub name: String,
    pub arguments: ToolValue,
    pub environment: String,
}

/// One local invocation, distinct even when two calls have identical arguments.
/// Cloning preserves identity; constructing another invocation never does.
/// This is not a durable identifier or proof that an external effect occurred.
#[derive(Clone, Debug)]
pub struct ToolInvocation(Arc<ToolCall>);

impl ToolInvocation {
    pub fn new(call: ToolCall) -> Self {
        Self(Arc::new(call))
    }

    pub fn call(&self) -> &ToolCall {
        &self.0
    }

    pub fn complete(self, outcome: ToolOutcome) -> ToolResult {
        ToolResult {
            invocation: self,
            outcome,
        }
    }
}

impl PartialEq for ToolInvocation {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ToolInvocation {}

/// Tool feedback binds an outcome to the dispatched invocation, not a user prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolResult {
    invocation: ToolInvocation,
    outcome: ToolOutcome,
}

impl ToolResult {
    pub fn invocation(&self) -> &ToolInvocation {
        &self.invocation
    }

    pub fn outcome(&self) -> &ToolOutcome {
        &self.outcome
    }
}

/// Ordered model events on the public capture. Completion is explicit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentEvent {
    ModelInfo(model::ModelProfile),
    ProviderStatus(model::status::ProviderReport),
    ToolRequested(ToolCall),
    Delta(String),
    Completed,
}

pub const CONTRACTS_PLUGIN: &str = "agent-contracts";
pub const LOOP_PLUGIN: &str = "agent-loop";
pub const MODEL_CONTRACT: &str = "model";
pub const TOOL_CONTRACT: &str = "tool";
pub const PROMPT_CONTRACT: &str = "prompt";
pub const FEEDBACK_CONTRACT: &str = "feedback";
pub const PROMPT: &str = "prompt";
pub const EVENTS: &str = "events";
const PROMPT_ADAPTER: &str = "agent-prompt";
const TOOL_INVOCATION: &str = "agent-tool-invocation";
const TOOL_ROUTER: &str = "agent-tool-router";
const LOCAL_ROUTER: &str = "agent-local-tool-router";
const TOOL_FEEDBACK: &str = "agent-tool-feedback";
const UNAVAILABLE: &str = "unavailable";

fn environment_port(environment: &str) -> String {
    format!("env-{environment}")
}

fn capacity() -> NonZeroUsize {
    NonZeroUsize::new(1).unwrap()
}

fn port(process: &str, name: &str) -> PortPath {
    PortPath {
        process: process.into(),
        port: name.into(),
    }
}

pub fn model_contract() -> Contract {
    Contract::new(
        "agent/model@1",
        Arc::new(
            Interface::new(
                [PortDef::local::<ModelInput>("input")],
                [
                    PortDef::local::<ToolCall>("tool"),
                    PortDef::local::<AgentEvent>("events"),
                ],
            )
            .unwrap(),
        ),
    )
    .unwrap()
}

pub fn tool_contract() -> Contract {
    Contract::new(
        "agent/tool@1",
        Arc::new(
            Interface::new(
                [PortDef::local::<ToolInvocation>("input")],
                [PortDef::local::<ToolResult>("output")],
            )
            .unwrap(),
        ),
    )
    .unwrap()
}

/// Typed prompt ingress seam. Frontends attach to its input; its output carries
/// the turn's initial model context.
pub fn prompt_contract() -> Contract {
    Contract::new(
        "agent/prompt@1",
        Arc::new(
            Interface::new(
                [PortDef::local::<String>("input")],
                [PortDef::local::<ModelInput>("output")],
            )
            .unwrap(),
        ),
    )
    .unwrap()
}

/// Correlated feedback is an ordinary observable application seam.
pub fn feedback_contract() -> Contract {
    Contract::new(
        "agent/feedback@1",
        Arc::new(
            Interface::new(
                [
                    PortDef::local::<ToolInvocation>("expected"),
                    PortDef::local::<ToolResult>("input"),
                ],
                [PortDef::local::<ModelInput>("output")],
            )
            .unwrap(),
        ),
    )
    .unwrap()
}

/// Shared application contracts are available independently of any loop preset.
pub struct AgentContracts;

impl PluginInstance for AgentContracts {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), Failure> {
        registrar.add(ContractDefinition {
            id: MODEL_CONTRACT.into(),
            contract: model_contract(),
        })?;
        registrar.add(ContractDefinition {
            id: TOOL_CONTRACT.into(),
            contract: tool_contract(),
        })?;
        registrar.add(ContractDefinition {
            id: FEEDBACK_CONTRACT.into(),
            contract: feedback_contract(),
        })?;
        registrar.add(ContractDefinition {
            id: PROMPT_CONTRACT.into(),
            contract: prompt_contract(),
        })
    }
}

/// Standalone local agent loop. Additional routing is an ordinary extension.
pub struct AgentLoop {
    local_tools: BTreeSet<String>,
    context: Arc<ModelContext>,
}

impl AgentLoop {
    pub fn new(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            local_tools: names.into_iter().map(Into::into).collect(),
            context: Arc::default(),
        }
    }

    /// Start every turn with this context.
    pub fn with_context(mut self, context: ModelContext) -> Self {
        self.context = Arc::new(context);
        self
    }
}

// The same router mechanism is usable with either a failure or a forwarding
// fallback. The fallback port's type follows its actual behavior.
fn tool_router<T: Send + Sync + 'static>(
    environments: BTreeSet<String>,
    fallback: fn(ToolInvocation) -> T,
) -> Result<ComponentDef, phenix_graph::InterfaceError> {
    invocation_router(
        environments,
        |call| &call.environment,
        environment_port,
        fallback,
    )
}

fn invocation_router<T: Send + Sync + 'static>(
    routes: BTreeSet<String>,
    select: fn(&ToolCall) -> &str,
    output_port: fn(&str) -> String,
    fallback: fn(ToolInvocation) -> T,
) -> Result<ComponentDef, phenix_graph::InterfaceError> {
    ComponentDef::route(
        routes
            .into_iter()
            .map(|name| {
                let port = output_port(&name);
                (name, port)
            })
            .collect(),
        UNAVAILABLE,
        move |invocation: &ToolInvocation| select(invocation.call()),
        fallback,
    )
}

/// Match feedback against the exact invocation within the request before it
/// reaches the model. The sequential loop expects feedback in dispatch order.
struct ToolFeedbackFactory;

impl ProcessFactory for ToolFeedbackFactory {
    fn spawn(&self) -> Box<dyn Process> {
        Box::new(ToolFeedback { emitted: false })
    }

    fn readiness(&self) -> Readiness {
        Readiness::from_policy(ToolFeedbackReadiness)
    }
}

/// Dispatch publishes the expectation and routed invocation atomically, so a
/// result without an expectation is unsolicited, not an incomplete valid join.
/// Leave expectations queued until a result arrives.
struct ToolFeedbackReadiness;

impl ReadinessPolicy for ToolFeedbackReadiness {
    fn declaration(&self) -> PolicyDeclaration {
        PolicyDeclaration {
            rule: None,
            correlated: true,
        }
    }

    fn select(&self, snapshot: &ReadinessSnapshot) -> Vec<String> {
        let available = |name: &str| {
            snapshot
                .heads
                .iter()
                .any(|head| head.port == name && head.available)
        };
        if !available("input") {
            return vec![];
        }
        if available("expected") {
            vec!["expected".into(), "input".into()]
        } else {
            vec!["input".into()]
        }
    }

    fn notification_driven(&self) -> bool {
        true
    }
}

struct ToolFeedback {
    emitted: bool,
}

impl Process for ToolFeedback {
    fn step(&mut self, context: &mut ProcessContext) -> Result<Step, GraphFailure> {
        if self.emitted {
            self.emitted = false;
            return Ok(Step::Complete);
        }
        match (context.take("expected"), context.take("input")) {
            (Some(expected), Some(result)) => {
                let expected = expected.borrow::<ToolInvocation>().ok_or_else(|| {
                    GraphFailure::application_message("feedback expected a tool invocation")
                })?;
                let result = result.borrow::<ToolResult>().ok_or_else(|| {
                    GraphFailure::application_message("feedback expected a tool result")
                })?;
                if expected != result.invocation() {
                    return Err(GraphFailure::application_message(
                        "tool feedback does not match dispatched invocation",
                    ));
                }
                self.emitted = true;
                Ok(Step::Emit(ProcessEmission::new(
                    "output",
                    Value::local(ModelInput::ToolResult(result.clone())),
                )))
            }
            (None, None) => Ok(if context.is_eos("expected") && context.is_eos("input") {
                Step::Finished
            } else {
                Step::Complete
            }),
            (None, Some(_)) => Err(GraphFailure::application_message(
                "unsolicited tool feedback",
            )),
            (Some(_), None) => Err(GraphFailure::application_message("unpaired tool feedback")),
        }
    }
}

impl PluginInstance for AgentLoop {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), Failure> {
        let names = self.local_tools.clone();
        let turn_context = self.context.clone();
        declare_tools(
            Contribution::new("main", NetworkPatch::new([]))
                .import("model", Key::new(CONTRACTS_PLUGIN, MODEL_CONTRACT)),
            &names,
            tool_port,
        )
        .offer(
            "prompt",
            PROMPT_ADAPTER,
            Key::new(CONTRACTS_PLUGIN, PROMPT_CONTRACT),
        )
        .offer(
            "feedback",
            TOOL_FEEDBACK,
            Key::new(CONTRACTS_PLUGIN, FEEDBACK_CONTRACT),
        )
        .prepare(move |context| {
            let model = context.bind_import("model")?;
            let model_input = model.input::<ModelInput>("input")?;
            let model_tool = model.output::<ToolCall>("tool")?;
            let events = model.output::<AgentEvent>("events")?;
            let router = tool_router(["local".into()].into(), |invocation| {
                invocation.complete(ToolOutcome::Failed {
                    output: None,
                    reason: "environment unavailable".into(),
                })
            })?;
            let tools = bind_tools(context, &names, tool_port)?;
            let turn_context = turn_context.clone();
            let mut edits = vec![
                Edit::Add {
                    path: TOOL_INVOCATION.into(),
                    definition: Arc::new(ComponentDef::map(ToolInvocation::new)),
                },
                context.connect_bound_output(
                    &model_tool,
                    port(TOOL_INVOCATION, "input"),
                    capacity(),
                )?,
                Edit::Add {
                    path: TOOL_ROUTER.into(),
                    definition: Arc::new(router),
                },
                Edit::Connect(ConnectionDef {
                    from: port(TOOL_INVOCATION, "output"),
                    to: port(TOOL_ROUTER, "input"),
                    capacity: capacity(),
                }),
                Edit::Add {
                    path: TOOL_FEEDBACK.into(),
                    definition: Arc::new(
                        ComponentDef::primitive(
                            feedback_contract().required().clone(),
                            Arc::new(ToolFeedbackFactory),
                        )
                        .claim(&feedback_contract())?,
                    ),
                },
                Edit::Connect(ConnectionDef {
                    from: port(TOOL_INVOCATION, "output"),
                    to: port(TOOL_FEEDBACK, "expected"),
                    capacity: capacity(),
                }),
                Edit::Connect(ConnectionDef {
                    from: port(TOOL_ROUTER, UNAVAILABLE),
                    to: port(TOOL_FEEDBACK, "input"),
                    capacity: capacity(),
                }),
                Edit::Connect(ConnectionDef {
                    from: port(TOOL_FEEDBACK, "output"),
                    to: port(model.path(), model_input.name()),
                    capacity: capacity(),
                }),
                Edit::Add {
                    path: PROMPT_ADAPTER.into(),
                    definition: Arc::new(
                        ComponentDef::map(move |text: String| {
                            ModelInput::Prompt(TurnPrompt {
                                text,
                                context: turn_context.clone(),
                            })
                        })
                        .claim(&prompt_contract())
                        .expect("prompt adapter implements its declared contract"),
                    ),
                },
                Edit::Connect(ConnectionDef {
                    from: port(PROMPT_ADAPTER, "output"),
                    to: port(model.path(), model_input.name()),
                    capacity: capacity(),
                }),
                Edit::ExposeInput {
                    name: PROMPT.into(),
                    targets: vec![port(PROMPT_ADAPTER, "input")],
                    capacity: capacity(),
                },
                context.expose_bound_output(EVENTS, &events)?,
                Edit::add(LOCAL_ROUTER, named_router(names.clone())?),
                Edit::connect(
                    (TOOL_ROUTER, "env-local"),
                    (LOCAL_ROUTER, "input"),
                    capacity(),
                ),
            ];
            edits.extend(named_edges(LOCAL_ROUTER, &tools));
            Ok(CandidateArtifacts {
                patch: Some(NetworkPatch::new(edits)),
                ..Default::default()
            })
        })
        .register(registrar)
    }
}

/// Exact host grants for the configured graph; names are not authority by themselves.
pub fn loop_grants(model: &str, tools: &BTreeMap<String, String>) -> Vec<Footprint> {
    let mut grants = vec![
        Footprint::Component(TOOL_INVOCATION.into()),
        Footprint::Connection(ConnectionKey::new(
            port(model, "tool"),
            port(TOOL_INVOCATION, "input"),
        )),
        Footprint::Component(TOOL_ROUTER.into()),
        Footprint::Connection(ConnectionKey::new(
            port(TOOL_INVOCATION, "output"),
            port(TOOL_ROUTER, "input"),
        )),
        Footprint::Component(TOOL_FEEDBACK.into()),
        Footprint::Connection(ConnectionKey::new(
            port(TOOL_INVOCATION, "output"),
            port(TOOL_FEEDBACK, "expected"),
        )),
        Footprint::Connection(ConnectionKey::new(
            port(TOOL_ROUTER, UNAVAILABLE),
            port(TOOL_FEEDBACK, "input"),
        )),
        Footprint::Connection(ConnectionKey::new(
            port(TOOL_FEEDBACK, "output"),
            port(model, "input"),
        )),
        Footprint::Component(PROMPT_ADAPTER.into()),
        Footprint::Connection(ConnectionKey::new(
            port(PROMPT_ADAPTER, "output"),
            port(model, "input"),
        )),
        Footprint::InputExport(PROMPT.into()),
        Footprint::OutputExport(EVENTS.into()),
        Footprint::Connection(ConnectionKey::new(
            port(TOOL_ROUTER, "env-local"),
            port(LOCAL_ROUTER, "input"),
        )),
    ];
    grants.extend(named_grants(LOCAL_ROUTER, tools));
    grants
}

/// Check the complete shape and claim when defining a provider component.
pub fn claimed(
    definition: ComponentDef,
    contract: &Contract,
) -> Result<Arc<ComponentDef>, NetworkError> {
    Ok(Arc::new(definition.claim(contract)?))
}

#[cfg(test)]
mod tool_outcome_tests {
    use super::*;

    #[test]
    fn durable_outcomes_preserve_absent_and_typed_partial_results() {
        for outcome in [
            ToolOutcome::Succeeded {
                output: ToolValue::new(&42_i64),
            },
            ToolOutcome::Failed {
                output: None,
                reason: "denied".into(),
            },
            ToolOutcome::Failed {
                output: Some(ToolValue::new(&7_i64)),
                reason: "partial".into(),
            },
        ] {
            assert_eq!(ToolOutcome::decode(&outcome.encode()).unwrap(), outcome);
        }
        assert!(
            ToolOutcome::decode(
                &StoredToolOutcome {
                    output: None,
                    failure: None
                }
                .encode()
            )
            .is_err()
        );
    }
}
