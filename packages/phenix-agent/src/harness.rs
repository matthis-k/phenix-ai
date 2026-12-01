//! Host composition of explicitly selected tools, resources and a model.
//! Both profiles use the same local loop; P2 adds ordinary environment routes.

use crate::{
    AgentContracts, AgentLoop, CONTRACTS_PLUGIN, LOOP_PLUGIN,
    environment::{EnvironmentRoutes, environment_grants, environment_tool_import},
    loop_grants,
    model::{
        context::{ModelContext, Skill},
        selection::ModelSelection,
    },
    tools::{SelectedTool, Tool, select_tools, tool_port},
};
use phenix_graph::{ValidatedResourceSet, compose::Footprint, runtime::RequestFailurePolicy};
use phenix_kernel::{
    BuildOptions, CallbackError, Key, OfferedComponent, contribution_keys, host::KernelHost,
};
use phenix_plugin::{Failure, PluginCatalog, PluginInstance, Registrar};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
};

const MODEL: &str = "harness-model";
const ROUTES: &str = "harness-environments";

/// Host-selected tool declarations and grants. Tool code cannot select its
/// own capabilities. Empty environments reject every named call.
#[derive(Default)]
pub struct Environment {
    tools: Vec<(Tool, ValidatedResourceSet)>,
    plugins: Vec<ToolPlugin>,
}

struct ToolPlugin {
    owner: String,
    instance: Box<dyn PluginInstance>,
    selected: BTreeMap<String, ValidatedResourceSet>,
}

impl Environment {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_tool(self, tool: Tool) -> Self {
        self.with_resources(tool, ValidatedResourceSet::default())
    }

    pub fn with_resources(mut self, tool: Tool, resources: ValidatedResourceSet) -> Self {
        self.tools.push((tool, resources));
        self
    }

    /// Select ordinary named tool offers from an independent plugin.
    /// Preserve the original owner and placement. Activate and grant only
    /// selected offer producers. Required helper contributions need explicit
    /// host activation and grants through an extension policy.
    pub fn with_plugin(
        mut self,
        owner: impl Into<String>,
        instance: impl PluginInstance + 'static,
        selected: BTreeMap<String, ValidatedResourceSet>,
    ) -> Self {
        self.plugins.push(ToolPlugin {
            owner: owner.into(),
            instance: Box::new(instance),
            selected,
        });
        self
    }
}

/// Explicit host selection of an independent plugin and its trusted policy.
/// The policy callback receives selected model metadata, not a runtime handle.
/// Candidate validation still enforces every exact import and edit grant.
type ExtensionPolicy =
    Box<dyn FnOnce(&mut BuildOptions, &OfferedComponent) -> Result<(), CallbackError>>;

pub struct Extension {
    owner: String,
    instance: Box<dyn PluginInstance>,
    policy: ExtensionPolicy,
}

impl Extension {
    pub fn new(
        owner: impl Into<String>,
        instance: impl PluginInstance + 'static,
        policy: impl FnOnce(&mut BuildOptions, &OfferedComponent) -> Result<(), CallbackError> + 'static,
    ) -> Self {
        Self {
            owner: owner.into(),
            instance: Box::new(instance),
            policy: Box::new(policy),
        }
    }
}

/// Host policy independent of how plugins are loaded. A tool plugin, a skill
/// plugin, or a general extension can contribute selected model-visible skills.
#[derive(Default)]
pub struct Composition {
    pub extensions: Vec<Extension>,
    pub skills: BTreeSet<Key>,
}

struct HostPlugin(Box<dyn PluginInstance>);

impl PluginInstance for HostPlugin {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), Failure> {
        self.0.contribute(registrar)
    }
}

type ModelFactory<'a> = Box<dyn FnOnce(&ModelContext) -> Result<HostPlugin, CallbackError> + 'a>;

/// Host-configured candidates, each with an ordinary plugin identity.
/// Factories receive the same selected model-visible context.
#[derive(Default)]
pub struct Models<'a> {
    candidates: Vec<(String, ModelFactory<'a>)>,
}

impl<'a> Models<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_provider<M: PluginInstance + 'static>(
        self,
        owner: impl Into<String>,
        factory: impl FnOnce(&ModelContext) -> M + 'a,
    ) -> Self {
        self.try_with_provider(owner, move |context| Ok(factory(context)))
    }

    /// Fallible host configuration does not require panicking in a factory.
    pub fn try_with_provider<M: PluginInstance + 'static>(
        mut self,
        owner: impl Into<String>,
        factory: impl FnOnce(&ModelContext) -> Result<M, CallbackError> + 'a,
    ) -> Self {
        self.candidates.push((
            owner.into(),
            Box::new(move |context| {
                factory(context).map(|instance| HostPlugin(Box::new(instance)))
            }),
        ));
        self
    }
}

/// Convenience for one candidate, using exactly the same selection path.
pub fn compose<M: PluginInstance + 'static>(
    make_model: impl FnOnce(&ModelContext) -> M,
    local: Environment,
    additional: BTreeMap<String, Environment>,
    composition: Composition,
) -> Result<KernelHost, CallbackError> {
    try_compose(
        |context| Ok(make_model(context)),
        local,
        additional,
        composition,
    )
}

/// Fallible variant of the same single-candidate composition path.
pub fn try_compose<M: PluginInstance + 'static>(
    make_model: impl FnOnce(&ModelContext) -> Result<M, CallbackError>,
    local: Environment,
    additional: BTreeMap<String, Environment>,
    composition: Composition,
) -> Result<KernelHost, CallbackError> {
    compose_selected(
        Models::new().try_with_provider(MODEL, make_model),
        ModelSelection::default(),
        local,
        additional,
        composition,
    )
}

/// Stage candidate models for discovery, publish only the selected plugin
/// revision, and grant only its selected model component. Ambiguity and
/// missing matches fail closed. Factories must be safe to construct even
/// when their candidate is not selected.
pub fn compose_selected(
    models: Models<'_>,
    selection: ModelSelection,
    local: Environment,
    mut additional: BTreeMap<String, Environment>,
    composition: Composition,
) -> Result<KernelHost, CallbackError> {
    if additional.contains_key("local") {
        return Err(std::io::Error::other("local environment is already selected").into());
    }
    additional.insert("local".into(), local);
    let mut catalog = PluginCatalog::new();
    let contracts = catalog.register(CONTRACTS_PLUGIN, |_: ()| Ok(AgentContracts))?;
    let agent = catalog.register(LOOP_PLUGIN, Ok)?;
    let mut model_factories = Vec::new();
    for (owner, factory) in models.candidates {
        model_factories.push((catalog.register(owner, Ok)?, factory));
    }
    let routes_key = catalog.register(ROUTES, Ok)?;
    let mut extension_stages = Vec::new();
    for extension in composition.extensions {
        let key = catalog.register(&extension.owner, Ok)?;
        extension_stages.push((key, HostPlugin(extension.instance), extension.policy));
    }
    let mut options = BuildOptions {
        enabled_contributions: Some([Key::new(LOOP_PLUGIN, "main")].into()),
        ..Default::default()
    };
    options.execution.max_requests = NonZeroUsize::new(1).unwrap();
    options.execution.capture_capacity = NonZeroUsize::new(1).unwrap();
    options.execution.request_failure_policy = RequestFailurePolicy::RestartAffectedProcess;
    options.imports.allow = Some(Default::default());
    let mut providers = Vec::new();
    let mut placements = BTreeMap::new();
    for (environment, mut configured) in additional {
        // Inline declarations are ordinary plugins too, not a second
        // registration path or a group that erases independent provenance.
        for (tool, resources) in configured.tools {
            let name = tool.name().to_owned();
            let path = format!("tool-{}-{environment}-{}", environment.len(), tool.path());
            let owner = format!("inline-{}-{environment}-{name}", environment.len());
            configured.plugins.push(ToolPlugin {
                owner,
                instance: Box::new(tool.placement(path)),
                selected: BTreeMap::from([(name, resources)]),
            });
        }
        placements.insert(environment.clone(), BTreeMap::new());
        for plugin in configured.plugins {
            let key = catalog.register(&plugin.owner, Ok)?;
            providers.push((
                environment.clone(),
                key,
                HostPlugin(plugin.instance),
                plugin.selected,
            ));
        }
    }
    let mut host = KernelHost::new(catalog.instance());
    let mut stages = vec![host.plugins().prepare_load(&contracts, ())?];
    let mut context = ModelContext::default();
    for (environment, key, instance, grants) in providers {
        let stage = host.plugins().prepare_load(&key, instance)?;
        let snapshot = stage
            .candidate()
            .ok_or_else(|| std::io::Error::other("selected tool plugin has no snapshot"))?;
        let mut discovered = SelectedTool::discover([snapshot])?;
        let selected = placements
            .get_mut(&environment)
            .expect("configured environment");
        for (name, resources) in grants {
            let tool = discovered.remove(&name).ok_or_else(|| {
                std::io::Error::other(format!("selected tool offer missing: {name}"))
            })?;
            let path = tool.path.clone();
            if selected.insert(name, tool).is_some() {
                return Err(std::io::Error::other("duplicate tool name in environment").into());
            }
            if options
                .execution
                .resources
                .insert(path, resources)
                .is_some()
            {
                return Err(std::io::Error::other("duplicate tool placement").into());
            }
        }
        stages.push(stage);
    }
    let mut tool_placements = BTreeMap::new();
    for (environment, selected) in placements {
        for tool in selected.values() {
            let (producer, footprint) = tool.required_component();
            options
                .enabled_contributions
                .as_mut()
                .unwrap()
                .insert(producer.clone());
            options
                .composition
                .entry(producer)
                .or_default()
                .grants
                .insert(footprint);
        }
        if environment == "local" {
            select_tools(&mut options, LOOP_PLUGIN, &selected, tool_port);
        } else {
            select_tools(&mut options, ROUTES, &selected, |name| {
                environment_tool_import(&environment, name)
            });
        }
        context
            .tools
            .insert(environment.clone(), SelectedTool::catalog(&selected)?);
        tool_placements.insert(
            environment,
            selected
                .into_iter()
                .map(|(name, tool)| (name, tool.path))
                .collect::<BTreeMap<_, _>>(),
        );
    }

    // Stage all extensions before constructing the model. Skill selection
    // is independent of the plugin's other roles or contribution types.
    let mut extension_policies = Vec::new();
    for (key, instance, policy) in extension_stages {
        let stage = host.plugins().prepare_load(&key, instance)?;
        options
            .enabled_contributions
            .as_mut()
            .unwrap()
            .extend(contribution_keys(
                &stage.candidate().expect("loaded extension"),
            ));
        stages.push(stage);
        extension_policies.push(policy);
    }
    let snapshots = host.plugins().candidate_snapshots(&stages)?;
    for key in composition.skills {
        let skill = snapshots
            .iter()
            .find(|snapshot| snapshot.name() == key.owner)
            .and_then(|snapshot| snapshot.get::<Skill>(&key.id))
            .ok_or_else(|| {
                std::io::Error::other(format!("selected skill missing: {}/{}", key.owner, key.id))
            })?;
        context.skills.insert(key, (*skill).clone());
    }
    let model_stages = model_factories
        .into_iter()
        .map(|(key, factory)| -> Result<_, CallbackError> {
            Ok(host.plugins().prepare_load(&key, factory(&context)?)?)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let snapshots = host.plugins().candidate_snapshots(&model_stages)?;
    let model_offer = selection.select(snapshots)?.component;
    let model_stage = model_stages
        .into_iter()
        .find(|stage| stage.name() == model_offer.offer.owner)
        .ok_or_else(|| std::io::Error::other("selected model has no candidate stage"))?;
    let model_import = Key::new(LOOP_PLUGIN, "model");
    options
        .enabled_contributions
        .as_mut()
        .unwrap()
        .insert(model_offer.producer.clone());
    options
        .imports
        .allow
        .as_mut()
        .expect("explicit host policy")
        .insert((model_import.clone(), model_offer.offer.clone()));
    options
        .imports
        .selections
        .insert(model_import, model_offer.offer.clone());
    options
        .composition
        .entry(model_offer.producer.clone())
        .or_default()
        .grants
        .insert(Footprint::Component(model_offer.path.clone()));

    let local = tool_placements
        .remove("local")
        .expect("local environment inserted");
    options
        .composition
        .entry(Key::new(LOOP_PLUGIN, "main"))
        .or_default()
        .grants
        .extend(loop_grants(&model_offer.path, &local));
    stages.push(
        host.plugins()
            .prepare_load(&agent, AgentLoop::new(local.into_keys()))?,
    );
    stages.push(model_stage);
    if !tool_placements.is_empty() {
        options
            .enabled_contributions
            .as_mut()
            .unwrap()
            .insert(Key::new(ROUTES, "main"));
        options
            .composition
            .entry(Key::new(ROUTES, "main"))
            .or_default()
            .grants
            .extend(environment_grants(&tool_placements));
        stages.push(
            host.plugins().prepare_load(
                &routes_key,
                EnvironmentRoutes {
                    environments: tool_placements
                        .into_iter()
                        .map(|(environment, tools)| (environment, tools.into_keys().collect()))
                        .collect(),
                },
            )?,
        );
    }
    // The model was constructed using these selections. An extension can
    // declare additional imports but cannot silently replace that view.
    let selected_imports = options.imports.selections.clone();
    let selected_contributions = options.enabled_contributions.clone().unwrap();
    for policy in extension_policies {
        policy(&mut options, &model_offer)?;
    }
    // Model backends and their turn snapshots are currently session-local,
    // not request-local. Extensions may not widen admission behind their back.
    if options.execution.max_requests.get() != 1 {
        return Err(std::io::Error::other("agent harness requires one active request").into());
    }
    if !options
        .enabled_contributions
        .as_ref()
        .is_some_and(|active| selected_contributions.is_subset(active))
    {
        return Err(
            std::io::Error::other("extension changed selected contribution activation").into(),
        );
    }
    for (import, offer) in selected_imports {
        if options.imports.selections.get(&import) != Some(&offer) {
            return Err(std::io::Error::other(
                "extension changed a model-visible selection after context assembly",
            )
            .into());
        }
    }
    let candidate = host.prepare(stages, options, "agent-harness", |_| Ok(()))?;
    host.publish(candidate)?;
    Ok(host)
}
