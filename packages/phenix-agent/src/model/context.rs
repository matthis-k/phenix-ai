//! Provider-facing context, assembled by the trusted host from selected
//! contributions. It contains descriptions and instructions, not graph handles,
//! credentials, filesystem capabilities or unselected plugin contributions.

use crate::{conversation::TurnRecord, tools::ToolDescriptor};
use phenix_kernel::Key;
use phenix_plugin::Contribution;
use std::collections::BTreeMap;

pub type ToolCatalog = BTreeMap<String, BTreeMap<String, ToolDescriptor>>;

/// A model-visible skill declaration. Loading a plugin does not automatically
/// expose its instructions: the host chooses the contribution by identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub id: String,
    pub description: String,
    pub instructions: String,
}

impl Contribution for Skill {
    const KIND: &'static str = "agent.skill";

    fn id(&self) -> &str {
        &self.id
    }
}

/// A model-visible turn snapshot. Empty environment entries are meaningful.
/// It travels with the prompt, so plugins between the prompt step and the model
/// can change it without knowing the provider.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelContext {
    pub tools: ToolCatalog,
    pub skills: BTreeMap<Key, Skill>,
    pub history: Vec<TurnRecord>,
    /// Host-reviewed interrupted attempts. Descriptive evidence only; never
    /// authorization to replay a tool or assume an unknown effect was rolled back.
    pub recovery: Vec<String>,
}
