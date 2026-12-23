use super::HostPlugin;
use crate::tools::{SelectedTool, Tool};
use phenix_graph::ValidatedResourceSet;
use phenix_kernel::{BuildOptions, CallbackError};
use phenix_plugin::{
    Contribution, ContributionHandle, PluginCatalog, PluginInstance, PluginKey, PluginSet,
    PluginSnapshot, StagedPlugin,
};
use std::collections::BTreeMap;

/// Host-selected tool declarations and grants. Tool code cannot select its
/// own capabilities. Empty environments reject every named call.
#[derive(Default)]
pub struct Environment {
    tools: Vec<(Tool, ValidatedResourceSet)>,
    plugins: Vec<ToolPlugin>,
    placements: BTreeMap<String, String>,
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

    /// Choose an exact graph path for a selected, placeable offer in this
    /// environment. By default, the harness qualifies each reusable tool
    /// definition's declared path with the environment name.
    pub fn place_tool(mut self, name: impl Into<String>, path: impl Into<String>) -> Self {
        self.placements.insert(name.into(), path.into());
        self
    }

    /// Select ordinary named tool offers from an independent plugin.
    /// Preserve the original owner. Activate and grant only the selected
    /// producers at their final paths. Required helper contributions need explicit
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

/// Typed companions to the offers selected for each tool environment. Handles
/// retain the exact contributing revision. This view has no execution grants.
#[derive(Default)]
pub struct ToolContributions {
    entries: Vec<(String, String, PluginSnapshot)>,
}

impl ToolContributions {
    /// Absent companions are optional. A selected declaration with the wrong
    /// concrete type is a binding failure and retains its plugin context.
    pub fn iter<C: Contribution>(
        &self,
    ) -> impl Iterator<Item = Result<(&str, &str, ContributionHandle<C>), phenix_plugin::Failure>>
    {
        self.entries
            .iter()
            .filter_map(|(environment, name, snapshot)| {
                let declared = snapshot
                    .keys()
                    .any(|(_, kind, id)| kind == C::KIND && id == name);
                declared.then(|| {
                    snapshot
                        .bind::<C>(name, |_| Ok(()))
                        .map(|handle| (environment.as_str(), name.as_str(), handle))
                })
            })
    }
}

pub(super) struct RegisteredEnvironment {
    plugins: Vec<(PluginKey<HostPlugin>, ToolPlugin)>,
    placements: BTreeMap<String, String>,
}

impl Environment {
    pub(super) fn register(
        mut self,
        name: &str,
        catalog: &mut PluginCatalog,
    ) -> Result<RegisteredEnvironment, CallbackError> {
        for (tool, resources) in self.tools {
            let id = tool.name().to_owned();
            self.plugins.push(ToolPlugin {
                owner: format!("inline-{}-{name}-{id}", name.len()),
                instance: Box::new(tool),
                selected: [(id, resources)].into(),
            });
        }
        let mut plugins = Vec::new();
        for plugin in self.plugins {
            plugins.push((catalog.register(&plugin.owner, Ok)?, plugin));
        }
        Ok(RegisteredEnvironment {
            plugins,
            placements: self.placements,
        })
    }
}

impl RegisteredEnvironment {
    pub(super) fn stage(
        self,
        environment: &str,
        plugins: &PluginSet,
        stages: &mut Vec<StagedPlugin>,
        options: &mut BuildOptions,
        contributions: &mut ToolContributions,
    ) -> Result<BTreeMap<String, SelectedTool>, CallbackError> {
        let mut paths = self.placements;
        let mut selected = BTreeMap::new();
        for (key, plugin) in self.plugins {
            let stage = plugins.prepare_load(&key, HostPlugin(plugin.instance))?;
            let snapshot = stage.candidate().expect("loaded tool plugin");
            let mut discovered = SelectedTool::discover([snapshot.clone()])?;
            for (name, resources) in plugin.selected {
                let mut tool = discovered.remove(&name).ok_or_else(|| {
                    std::io::Error::other(format!("selected tool offer missing: {name}"))
                })?;
                let explicit = paths.remove(&name);
                if tool.placeable {
                    if let Some(path) = explicit {
                        tool.path = path;
                    } else {
                        tool.path =
                            format!("tool-{}-{environment}-{}", environment.len(), tool.path);
                    }
                    options
                        .component_placements
                        .insert(tool.offer.clone(), tool.path.clone());
                } else if explicit.is_some() {
                    return Err(std::io::Error::other(format!(
                        "tool has a fixed component path: {name}"
                    ))
                    .into());
                }
                if options
                    .execution
                    .resources
                    .insert(tool.path.clone(), resources)
                    .is_some()
                {
                    return Err(std::io::Error::other("duplicate tool placement").into());
                }
                contributions
                    .entries
                    .push((environment.into(), name.clone(), snapshot.clone()));
                if selected.insert(name, tool).is_some() {
                    return Err(std::io::Error::other("duplicate tool name in environment").into());
                }
            }
            stages.push(stage);
        }
        if let Some((name, _)) = paths.first_key_value() {
            return Err(std::io::Error::other(format!(
                "placement names an unselected tool: {environment}/{name}"
            ))
            .into());
        }
        Ok(selected)
    }
}
