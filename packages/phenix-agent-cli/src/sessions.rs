//! Launcher-owned session identity and private storage. A matching binding
//! identifies a restore target and its configuration. Actual grants are issued anew.
use super::LocalFiles;
use phenix_agent::conversation::{Conversation, ConversationCodec};
use phenix_graph::ContractValue;
use phenix_storage::{Address, Codec, Error as StorageError, Grant, Operation, Registry, Scope};
use sha2::{Digest, Sha256};
use std::{error::Error, fs::File, io, path::Path};

#[derive(ContractValue, PartialEq, Eq)]
#[contract(schema = "agent.launcher.session-binding")]
pub(super) struct Binding {
    session: String,
    workspace: String,
    provider: String,
    model: String,
    grants: String,
}

impl Binding {
    pub fn new(
        session: &str,
        workspace: &str,
        provider: &str,
        model: &str,
        files: &LocalFiles,
    ) -> Self {
        // Keep command arguments and physical paths out of persisted metadata.
        let grants = serde_json::to_vec(&(
            files.workspace.is_some(),
            files.writable,
            &files.files,
            &files.commands,
        ))
        .expect("string maps serialize");
        Self {
            session: session.into(),
            workspace: workspace.into(),
            provider: provider.into(),
            model: model.into(),
            grants: format!("{:x}", Sha256::digest(grants)),
        }
    }
}

struct BindingCodec;
impl Codec for BindingCodec {
    type Value = Binding;
    fn schema(&self) -> phenix_storage::Schema {
        Binding::schema()
    }
    fn encode(&self, value: &Binding) -> phenix_storage::Result<Vec<u8>> {
        Ok(value.encode())
    }
    fn decode(&self, bytes: &[u8]) -> phenix_storage::Result<Binding> {
        Binding::decode(bytes).map_err(|error| StorageError::CodecCause {
            summary: "decode session binding",
            cause: Box::new(error),
        })
    }
}

#[cfg(unix)]
fn unix_file_key(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("file:{}:{}", metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
fn path_key(path: &Path) -> io::Result<String> {
    Ok(format!(
        "path:{}",
        path.canonicalize()?
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF8 workspace"))?
    ))
}

pub(super) fn file_key(file: &File, _path: &Path) -> io::Result<String> {
    #[cfg(unix)]
    {
        Ok(unix_file_key(&file.metadata()?))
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
        Ok(unix_file_key(&metadata))
    }
    #[cfg(not(unix))]
    {
        path_key(path)
    }
}

impl LocalFiles {
    pub fn workspace_key(&self, cwd: Option<&Path>, named: Option<&str>) -> io::Result<String> {
        let host = match &self.workspace {
            Some(root) => Some(file_key(root, Path::new("."))?),
            None if named.is_some() => Some(directory_key(&std::env::current_dir()?)?),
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
            (None, None) => directory_key(&std::env::current_dir()?),
        }
    }
}

fn bind(
    registry: &Registry,
    turns: &Address,
    wanted: &Binding,
    adopt: bool,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let address = Address::parse("store://conversation/binding")?;
    registry.register(&address, BindingCodec.schema())?;
    let session = registry.session([
        Grant::new(
            Scope::Dataset(address.clone()),
            [Operation::Read, Operation::Write],
        ),
        Grant::new(Scope::Dataset(turns.clone()), [Operation::Read]),
    ]);
    if let Some(saved) = session.get(&address, "identity", &BindingCodec)? {
        return verify(saved, wanted);
    }
    if !adopt && session.get(turns, "0", &ConversationCodec)?.is_some() {
        return Err(io::Error::other("unbound journal: verify its original workspace, model and grants, then use --adopt-unbound-session once").into());
    }
    match session.compare_exchange(&address, "identity", None, wanted, &BindingCodec) {
        Ok(_) => Ok(()),
        Err(StorageError::Conflict { .. }) => verify(
            session
                .get(&address, "identity", &BindingCodec)?
                .ok_or_else(|| io::Error::other("session binding disappeared"))?,
            wanted,
        ),
        Err(error) => Err(error.into()),
    }
}

fn verify(saved: Binding, wanted: &Binding) -> Result<(), Box<dyn Error + Send + Sync>> {
    if saved != *wanted {
        return Err(io::Error::other("session identity, workspace, provider, model or tool grants differ from the stored binding").into());
    }
    Ok(())
}

pub(super) fn history(
    path: &str,
    binding: Option<&Binding>,
    adopt: bool,
) -> Result<Conversation, Box<dyn Error + Send + Sync>> {
    let registry = Registry::new();
    if path == ":memory:" {
        registry.mount_memory("conversation")?;
    } else {
        registry.mount_sqlite("conversation", std::path::Path::new(path))?;
    }
    let address = Address::parse("store://conversation/turns")?;
    registry.register(&address, ConversationCodec.schema())?;
    if let Some(binding) = binding {
        bind(&registry, &address, binding, adopt)?;
    }
    let session = registry.session([Grant::new(
        Scope::Dataset(address.clone()),
        [Operation::Read, Operation::Write],
    )]);
    Ok(Conversation::new(session, address, None, None))
}

/// Exclusive launcher ownership prevents two ACP processes executing tools
/// against the same history. The OS releases the lock on process exit.
#[cfg(unix)]
pub(super) fn lock_session_root(root: &Path) -> io::Result<File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let metadata = std::fs::symlink_metadata(root)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("session root must be a private directory"));
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(root.join(".owner"))?;
    file.try_lock().map_err(io::Error::other)?;
    Ok(file)
}

#[cfg(not(unix))]
pub(super) fn lock_session_root(_: &Path) -> io::Result<File> {
    Err(io::Error::other("private session storage requires Unix"))
}

#[cfg(unix)]
pub(super) fn session_history(
    root: &Path,
    action: phenix_frontend_acp::SessionAction,
    id: &str,
    binding: &Binding,
    adopt: bool,
) -> Result<Conversation, Box<dyn Error + Send + Sync>> {
    use phenix_frontend_acp::SessionAction;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !id.starts_with("s-")
        || id.len() <= 2
        || id.len() > 96
        || !id[2..].bytes().all(|b| b.is_ascii_digit() || b == b'-')
    {
        return Err(io::Error::other("invalid session identity").into());
    }
    let directory = root.join(id);
    if action == SessionAction::Create {
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
    }
    let metadata = std::fs::symlink_metadata(&directory)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("session directory is not private").into());
    }
    let database = directory.join("conversation.sqlite");
    if action == SessionAction::Load {
        let metadata = std::fs::symlink_metadata(&database)?;
        if !metadata.is_file() {
            return Err(io::Error::other("invalid session database").into());
        }
    }
    history(
        database
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF8 session path"))?,
        Some(binding),
        adopt,
    )
}

#[cfg(not(unix))]
pub(super) fn session_history(
    _: &Path,
    _: phenix_frontend_acp::SessionAction,
    _: &str,
    _: &Binding,
    _: bool,
) -> Result<Conversation, Box<dyn Error + Send + Sync>> {
    Err(io::Error::other("private session storage requires Unix").into())
}
