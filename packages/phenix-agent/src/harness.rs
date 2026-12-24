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
    tools::{SelectedTool, select_tools, tool_port},
};
use phenix_graph::{compose::Footprint, runtime::RequestFailurePolicy};
use phenix_kernel::{
    BuildOptions, CallbackError, Key, OfferedComponent, contribution_keys, host::KernelHost,
};
use phenix_plugin::{Failure, PluginCatalog, PluginInstance, Registrar};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
};

/// Owner of the single model provided by the composition helpers.
pub const DEFAULT_MODEL_PLUGIN: &str = "harness-model";
const ROUTES: &str = "harness-environments";

mod environment;
pub use environment::{Environment, ToolContributions};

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

type ModelFactory<'a> =
    Box<dyn FnOnce(&ModelContext, &ToolContributions) -> Result<HostPlugin, CallbackError> + 'a>;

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
        self,
        owner: impl Into<String>,
        factory: impl FnOnce(&ModelContext) -> Result<M, CallbackError> + 'a,
    ) -> Self {
        self.try_with_tool_contributions(owner, |context, _| factory(context))
    }

    /// The host may bind typed adapter contributions from the selected tool
    /// revisions. Only the resulting adapter configuration reaches the model.
    pub fn try_with_tool_contributions<M: PluginInstance + 'static>(
        mut self,
        owner: impl Into<String>,
        factory: impl FnOnce(&ModelContext, &ToolContributions) -> Result<M, CallbackError> + 'a,
    ) -> Self {
        self.candidates.push((
            owner.into(),
            Box::new(move |context, tools| {
                factory(context, tools).map(|instance| HostPlugin(Box::new(instance)))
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
        Models::new().try_with_provider(DEFAULT_MODEL_PLUGIN, make_model),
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
    let mut enabled = BTreeSet::from([Key::new(LOOP_PLUGIN, "main")]);
    let mut options = BuildOptions::default();
    options.execution.max_requests = NonZeroUsize::new(1).unwrap();
    options.execution.capture_capacity = NonZeroUsize::new(1).unwrap();
    options.execution.request_failure_policy = RequestFailurePolicy::RestartAffectedProcess;
    options.imports.allow = Some(Default::default());
    let mut environments = BTreeMap::new();
    for (name, configured) in additional {
        let registered = configured.register(&name, &mut catalog)?;
        environments.insert(name, registered);
    }
    let mut host = KernelHost::new(catalog.instance());
    let mut stages = vec![host.plugins().prepare_load(&contracts, ())?];
    let mut context = ModelContext::default();
    let mut tool_placements = BTreeMap::new();
    let mut tool_contributions = ToolContributions::default();
    for (environment, configured) in environments {
        let selected = configured.stage(
            &environment,
            host.plugins(),
            &mut stages,
            &mut options,
            &mut tool_contributions,
        )?;
        for tool in selected.values() {
            let (producer, footprint) = tool.required_component();
            enabled.insert(producer.clone());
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
        enabled.extend(contribution_keys(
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
            Ok(host
                .plugins()
                .prepare_load(&key, factory(&context, &tool_contributions)?)?)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let snapshots = host.plugins().candidate_snapshots(&model_stages)?;
    let model_offer = selection.select(snapshots)?.component;
    let model_stage = model_stages
        .into_iter()
        .find(|stage| stage.name() == model_offer.offer.owner)
        .ok_or_else(|| std::io::Error::other("selected model has no candidate stage"))?;
    let model_import = Key::new(LOOP_PLUGIN, "model");
    enabled.insert(model_offer.producer.clone());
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
    stages.push(host.plugins().prepare_load(
        &agent,
        AgentLoop::new(local.into_keys()).with_context(context),
    )?);
    stages.push(model_stage);
    if !tool_placements.is_empty() {
        enabled.insert(Key::new(ROUTES, "main"));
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
    // The loop context and model were built from these selections. An extension
    // can declare additional imports but cannot silently replace that view.
    let selected_imports = options.imports.selections.clone();
    options.enabled_contributions = Some(enabled.clone());
    let selected_paths = options.component_placements.clone();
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
        .is_some_and(|active| enabled.is_subset(active))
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
    if selected_paths
        .iter()
        .any(|(offer, path)| options.component_placements.get(offer) != Some(path))
        || options
            .component_placements
            .get(&model_offer.offer)
            .is_some_and(|path| path != &model_offer.path)
    {
        return Err(
            std::io::Error::other("extension changed a selected component placement").into(),
        );
    }
    let candidate = host.prepare(stages, options, "agent-harness", |_| Ok(()))?;
    host.publish(candidate)?;
    Ok(host)
}
