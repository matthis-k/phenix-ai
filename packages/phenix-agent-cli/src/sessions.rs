//! Preselected journals bind before their conversation is exposed to a frontend.
use super::{LocalFiles, binding};
use phenix_agent::conversation::{Conversation, ConversationCodec};
use phenix_storage::{
    Address, Codec, Error as StorageError, Grant, Operation, Registry, Schema, Scope,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{error::Error, fs::File, io, path::Path};

type LaunchError = Box<dyn Error + Send + Sync>;

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    session: String,
    workspace: String,
    model: binding::Model,
    grants: String,
}

impl Binding {
    pub fn new(
        session: &str,
        workspace: String,
        model: binding::Model,
        files: &LocalFiles,
    ) -> Self {
        // Store a deterministic digest rather than paths or command arguments.
        let grants = serde_json::to_vec(&(
            files.workspace.is_some(),
            files.writable,
            &files.files,
            &files.commands,
        ))
        .expect("string maps serialize");
        Self {
            session: session.into(),
            workspace,
            model,
            grants: format!("{:x}", Sha256::digest(grants)),
        }
    }
}

struct BindingCodec;

impl Codec for BindingCodec {
    type Value = Binding;

    fn schema(&self) -> Schema {
        Schema {
            name: "agent.launcher.session-binding".into(),
            revision: 1,
            structure: "session,workspace,model,grants".into(),
            codec: "json".into(),
        }
    }

    fn encode(&self, value: &Binding) -> phenix_storage::Result<Vec<u8>> {
        serde_json::to_vec(value).map_err(|_| StorageError::Codec("invalid session binding".into()))
    }

    fn decode(&self, bytes: &[u8]) -> phenix_storage::Result<Binding> {
        serde_json::from_slice(bytes)
            .map_err(|_| StorageError::Codec("invalid session binding".into()))
    }
}

#[cfg(unix)]
fn object_key(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("file:{}:{}", metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
fn path_key(path: &Path) -> io::Result<String> {
    Ok(format!(
        "path:{}",
        path.canonicalize()?
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF8 grant path"))?
    ))
}

pub(super) fn file_key(file: &File, _path: &Path) -> io::Result<String> {
    #[cfg(unix)]
    {
        Ok(object_key(&file.metadata()?))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        path_key(_path)
    }
}

fn directory_key(path: &Path) -> io::Result<String> {
    let metadata = std::fs::metadata(path)?;
    if !metadata.is_dir() {
        return Err(io::Error::other("workspace must be a directory"));
    }
    #[cfg(unix)]
    {
        Ok(object_key(&metadata))
    }
    #[cfg(not(unix))]
    path_key(path)
}

impl LocalFiles {
    pub fn workspace_key(&self, cwd: Option<&Path>, named: Option<&str>) -> io::Result<String> {
        let host = match &self.workspace {
            Some(root) => Some(file_key(root, Path::new("."))?),
            None if named.is_some() => Some(directory_key(Path::new("."))?),
            None => None,
        };
        let presented = cwd.map(directory_key).transpose()?;
        if let (Some(host), Some(client)) = (&host, &presented)
            && host != client
        {
            return Err(io::Error::other(
                "requested workspace differs from the launcher workspace",
            ));
        }
        match (named, host.or(presented)) {
            (Some(id), _) => Ok(format!("project:{id}")),
            (None, Some(key)) => Ok(key),
            (None, None) => directory_key(Path::new(".")),
        }
    }
}

pub(super) fn open(path: &str) -> Result<(Registry, Conversation), LaunchError> {
    let registry = Registry::new();
    if path == ":memory:" {
        registry.mount_memory("conversation")?;
    } else {
        registry.mount_sqlite("conversation", Path::new(path))?;
    }
    let turns = Address::parse("store://conversation/turns")?;
    registry.register(&turns, ConversationCodec.schema())?;
    let session = registry.session([Grant::new(
        Scope::Dataset(turns.clone()),
        [Operation::Read, Operation::Write],
    )]);
    Ok((registry, Conversation::new(session, turns, None, None)))
}

pub(super) fn history(
    path: &str,
    wanted: &Binding,
    adopt: bool,
) -> Result<Conversation, LaunchError> {
    let (registry, conversation) = open(path)?;
    if binding::read(&registry)?.is_some() {
        return Err(io::Error::other("managed history requires its managed launcher").into());
    }
    let address = Address::parse("store://conversation/binding")?;
    let turns = Address::parse("store://conversation/turns")?;
    registry.register(&address, BindingCodec.schema())?;
    let session = registry.session([
        Grant::new(
            Scope::Dataset(address.clone()),
            [Operation::Read, Operation::Write],
        ),
        Grant::new(Scope::Dataset(turns.clone()), [Operation::Read]),
    ]);
    let saved = match session.get(&address, "identity", &BindingCodec)? {
        Some(saved) => saved,
        None => {
            // Index zero is present even when the only record is an interrupted attempt.
            if !adopt && session.get(&turns, "0", &ConversationCodec)?.is_some() {
                return Err(io::Error::other("unbound journal: verify its original workspace, provider, model and grants, then use --adopt-unbound-session once").into());
            }
            match session.compare_exchange(&address, "identity", None, wanted, &BindingCodec) {
                Ok(_) => return Ok(conversation),
                Err(StorageError::Conflict { .. }) => session
                    .get(&address, "identity", &BindingCodec)?
                    .ok_or_else(|| io::Error::other("session binding disappeared"))?,
                Err(error) => return Err(error.into()),
            }
        }
    };
    if saved != *wanted {
        return Err(io::Error::other("session identity, workspace, provider, model or tool grants differ from the stored binding").into());
    }
    Ok(conversation)
}
