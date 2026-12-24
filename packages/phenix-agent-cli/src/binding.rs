//! A managed journal carries its non-secret binding in the same SQLite store.
//! Only the launcher has a grant to read or create this record. The agent
//! gets the independent conversation dataset and cannot change the binding.
use phenix_storage::{
    Address, Codec, Error, Grant, Operation, Registry, Result, Revisioned, Schema, Scope,
};
use serde::{Deserialize, Serialize};
use std::{io, path::Path};
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub provider_id: String,
    pub connection_id: String,
    pub protocol_id: String,
    pub model_id: String,
}

/// A fresh random ID accompanies each successful import in the keyring.
/// This identifier is independent of the key and carries no key material.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Access {
    Anonymous,
    Account {
        profile_id: String,
        enrollment: Uuid,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    session_id: String,
    workspace: (u64, u64),
    pub model: Model,
    pub access: Access,
    // Basic records predate selectable environments. A missing preset
    // must never upgrade an existing session to project access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preset: Option<Preset>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Preset {
    AdvancedProjectV1,
}

// Identify the launcher's working directory
// across same-filesystem renames and aliases. Copies need a new session.
#[cfg(unix)]
fn workspace(cwd: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let identity = |path: &Path| -> io::Result<_> {
        let dir = std::fs::metadata(path)?;
        if !dir.is_dir() {
            return Err(io::Error::other("workspace must be a directory"));
        }
        Ok((dir.dev(), dir.ino()))
    };
    let project = identity(Path::new("."))?;
    if identity(cwd)? != project {
        return Err(io::Error::other("ACP project differs from launcher"));
    }
    Ok(project)
}

#[cfg(not(unix))]
fn workspace(_: &Path) -> io::Result<(u64, u64)> {
    Err(io::Error::other("managed journals require Unix"))
}

impl Binding {
    pub fn new(
        id: &str,
        cwd: &Path,
        model: Model,
        access: Access,
        preset: Option<Preset>,
    ) -> io::Result<Self> {
        Ok(Self {
            session_id: id.into(),
            workspace: workspace(cwd)?,
            model,
            access,
            preset,
        })
    }

    pub fn matches(&self, id: &str, cwd: &Path, preset: Option<Preset>) -> bool {
        self.preset == preset
            && self.session_id == id
            && workspace(cwd).is_ok_and(|value| self.workspace == value)
    }
}

struct BindingCodec;

impl Codec for BindingCodec {
    type Value = Binding;
    fn schema(&self) -> Schema {
        Schema {
            name: "phenix.managed.session".into(),
            revision: 1,
            structure: "session,workspace,model,access".into(),
            codec: "json".into(),
        }
    }
    fn encode(&self, value: &Binding) -> Result<Vec<u8>> {
        serde_json::to_vec(value).map_err(|_| Error::Codec("invalid session binding".into()))
    }
    fn decode(&self, bytes: &[u8]) -> Result<Binding> {
        serde_json::from_slice(bytes).map_err(|_| Error::Codec("invalid session binding".into()))
    }
}

fn dataset(
    registry: &Registry,
    operations: impl IntoIterator<Item = Operation>,
) -> Result<(phenix_storage::Session, Address)> {
    let address = Address::parse("store://conversation/managed")?;
    registry.register(&address, BindingCodec.schema())?;
    let session = registry.session([Grant::new(Scope::Dataset(address.clone()), operations)]);
    Ok((session, address))
}

pub fn read(registry: &Registry) -> Result<Option<Binding>> {
    let (session, address) = dataset(registry, [Operation::Read])?;
    session.get(&address, "binding", &BindingCodec)
}

pub fn create(registry: &Registry, binding: &Binding) -> Result<()> {
    let (session, address) = dataset(registry, [Operation::Write])?;
    session.compare_exchange(&address, "binding", None, binding, &BindingCodec)?;
    Ok(())
}

/// A stored binding that the launcher may point at another model.
pub struct Editable {
    session: phenix_storage::Session,
    address: Address,
    current: Revisioned<Binding>,
}

pub fn edit(registry: &Registry) -> Result<Option<Editable>> {
    let (session, address) = dataset(registry, [Operation::Read, Operation::Write])?;
    let current = session.get_revisioned(&address, "binding", &BindingCodec)?;
    Ok(current.map(|current| Editable {
        session,
        address,
        current,
    }))
}

impl Editable {
    pub fn binding(&self) -> &Binding {
        &self.current.value
    }

    /// A concurrent change is a conflict.
    pub fn rebind(self, model: Model, access: Access) -> Result<()> {
        let binding = Binding {
            model,
            access,
            ..self.current.value
        };
        self.session.compare_exchange(
            &self.address,
            "binding",
            Some(&self.current.revision),
            &binding,
            &BindingCodec,
        )?;
        Ok(())
    }
}
