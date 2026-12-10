//! Native account grants for the ACP management host. A selector supplied
//! by the peer never creates a grant or chooses a secret storage path.
use crate::{LocalFiles, chat_host, credentials, providers, session_history};
use phenix_agent::{frontend::TurnLimits, harness::Composition};
use phenix_credentials::{SecretError, SecretSource, SecretStore};
use phenix_frontend_acp::{AccountSelector, Management, ManagementError, ManagementResult};
use phenix_provider::{
    AccountId, AccountIdentity, CredentialVerification, Limits, ProviderFactory, ProviderInstance,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::{
    collections::{BTreeMap, HashSet},
    error::Error,
    io,
    sync::Arc,
};
use zeroize::Zeroizing;

type LaunchError = Box<dyn Error + Send + Sync>;

struct Grant {
    selector: AccountSelector,
    identity: AccountIdentity,
    factory: ProviderFactory,
    slot: Arc<dyn SecretStore>,
}

struct Catalog {
    revision: u64,
    models: Vec<Value>,
    source: Arc<PinnedSecret>,
}

pub struct Host {
    grants: Vec<Grant>,
    limits: Limits,
    revision: u64,
    catalogs: BTreeMap<String, Catalog>,
    sessions: Option<(PathBuf, TurnLimits)>,
    instances: Vec<(String, ProviderInstance)>,
}

/// A conversation may not silently change remote account when a stored key
/// is rotated or cleared, even by another process. Keep a zeroizing snapshot
/// solely to compare against the current slot on every provider request.
struct PinnedSecret {
    slot: Arc<dyn SecretStore>,
    expected: Zeroizing<String>,
}

impl SecretSource for PinnedSecret {
    fn load(&self) -> Result<Zeroizing<String>, SecretError> {
        let current = self.slot.load()?;
        if current.as_str() != self.expected.as_str() {
            return Err(SecretError::Unavailable);
        }
        Ok(current)
    }
}

fn denied() -> ManagementError {
    ManagementError::invalid_params().data("account not authorized by launcher")
}

fn unavailable() -> ManagementError {
    ManagementError::internal_error().data("credential operation unavailable")
}

/// Called only under the private launcher root lock. Persist non-secret UUID
/// metadata; the OS keyring remains the exclusive secret store.
#[cfg(unix)]
pub fn provision_accounts(root: &Path, specs: &[String]) -> Result<Vec<String>, LaunchError> {
    use std::{
        fs::{self, DirBuilder, OpenOptions},
        io::{Read, Write},
        os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    };

    let directory = root.join(".accounts");
    match DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(&directory)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("account registry must be private").into());
    }
    let mut accounts = Vec::new();
    let mut seen = HashSet::new();
    for spec in specs {
        let (provider, connection) = spec
            .split_once('/')
            .ok_or_else(|| io::Error::other("expected PROVIDER/CONNECTION"))?;
        let selector = AccountSelector {
            provider_id: provider.into(),
            connection_id: connection.into(),
            profile_id: "provision".into(),
        };
        if !selector.valid() || !seen.insert(spec) {
            return Err(io::Error::other("invalid or duplicate provider grant").into());
        }
        let factory = providers::select(provider, connection)
            .ok_or_else(|| io::Error::other("unknown provider connection"))?;
        if !factory.requires_credential() || !factory.supports_credential_verification() {
            return Err(io::Error::other("provider has no verified key enrollment").into());
        }
        let path = directory.join(format!("{provider}.{connection}.uuid"));
        let id = match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if !metadata.is_file()
                    || metadata.permissions().mode() & 0o077 != 0
                    || metadata.len() != 36
                {
                    return Err(io::Error::other("invalid account registry entry").into());
                }
                let mut value = String::new();
                fs::File::open(&path)?.take(37).read_to_string(&mut value)?;
                let id = AccountId::parse(&value)?;
                if value != id.as_uuid().to_string() {
                    return Err(io::Error::other("invalid account registry identity").into());
                }
                id
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let id = AccountId::generate();
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)?;
                file.write_all(id.as_uuid().to_string().as_bytes())?;
                file.sync_all()?;
                id
            }
            Err(error) => return Err(error.into()),
        };
        accounts.push(format!("{provider}/{connection}/{}=Personal", id.as_uuid()));
    }
    Ok(accounts)
}

#[cfg(not(unix))]
pub fn provision_accounts(_: &Path, _: &[String]) -> Result<Vec<String>, LaunchError> {
    Err(io::Error::other("private account registry requires Unix").into())
}

impl Host {
    /// Each grant names an exact UUID chosen by the trusted launcher.
    /// Keyring names are host-derived, not client-controlled.
    pub fn new(backend: &str, specs: &[String], limits: Limits) -> Result<Self, LaunchError> {
        if backend != "keyring" || specs.is_empty() {
            return Err(
                io::Error::other("managed ACP requires explicit keyring account grants").into(),
            );
        }
        let mut grants = Vec::new();
        let mut seen = HashSet::new();
        for spec in specs {
            let (selector, label) = spec
                .split_once('=')
                .map_or((spec.as_str(), None), |(selector, label)| {
                    (selector, Some(label))
                });
            let parts: Vec<_> = selector.split('/').collect();
            let [provider, connection, profile] = parts.as_slice() else {
                return Err(io::Error::other("expected PROVIDER/CONNECTION/UUID[=LABEL]").into());
            };
            let id = AccountId::parse(profile)?;
            let profile_id = id.as_uuid().to_string();
            let selector = AccountSelector {
                provider_id: (*provider).into(),
                connection_id: (*connection).into(),
                profile_id: profile_id.clone(),
            };
            if !selector.valid() || !seen.insert(id) {
                return Err(io::Error::other("invalid or duplicate account grant").into());
            }
            if label.is_some_and(|label| {
                label.trim().is_empty() || label.len() > 128 || label.chars().any(char::is_control)
            }) {
                return Err(io::Error::other("invalid account label").into());
            }
            let factory = providers::select(provider, connection)
                .ok_or_else(|| io::Error::other("unknown provider connection"))?;
            if !factory.requires_credential() || !factory.supports_credential_verification() {
                return Err(io::Error::other("provider has no verified key enrollment").into());
            }
            let slot = credentials::store(&format!(
                "keyring:fbp.account.{provider}.{connection}.{profile_id}"
            ))?;
            grants.push(Grant {
                selector,
                identity: AccountIdentity {
                    id,
                    label: label.map(str::to_owned),
                },
                factory,
                slot,
            });
        }
        Ok(Self {
            grants,
            limits,
            revision: 0,
            catalogs: BTreeMap::new(),
            sessions: None,
            instances: Vec::new(),
        })
    }

    pub fn enable_sessions(&mut self, root: PathBuf, limits: TurnLimits) {
        self.sessions = Some((root, limits));
    }

    fn invalidate(&mut self, profile: &str) {
        self.catalogs.remove(profile);
        self.instances.retain(|(id, instance)| {
            if id == profile {
                instance.revoke();
                false
            } else {
                true
            }
        });
    }

    fn grant(&self, selector: &AccountSelector) -> ManagementResult<&Grant> {
        self.grants
            .iter()
            .find(|grant| &grant.selector == selector)
            .ok_or_else(denied)
    }

    fn pinned_source(grant: &Grant) -> ManagementResult<Arc<PinnedSecret>> {
        let expected = grant.slot.load().map_err(|_| unavailable())?;
        Ok(Arc::new(PinnedSecret {
            slot: grant.slot.clone(),
            expected,
        }))
    }

    fn verified_instance(
        &self,
        grant: &Grant,
        source: Arc<PinnedSecret>,
    ) -> ManagementResult<ProviderInstance> {
        // Verify the exact bytes attached to the observation. A changed
        // slot fails closed instead of changing the selected account.
        let instance = grant
            .factory
            .authorize(providers::plugins(), grant.identity.clone(), source)
            .map_err(|_| unavailable())?;
        match instance.verify_credentials(providers::plugins(), self.limits, || false) {
            Ok(CredentialVerification::Accepted) => Ok(instance),
            _ => {
                instance.revoke();
                Err(unavailable())
            }
        }
    }

    fn verified(&self, grant: &Grant) -> bool {
        Self::pinned_source(grant)
            .and_then(|source| self.verified_instance(grant, source))
            .map(|instance| instance.revoke())
            .is_ok()
    }
}

impl Management for Host {
    fn can_create_sessions(&self) -> bool {
        self.sessions.is_some()
    }

    fn providers(&mut self) -> ManagementResult<Value> {
        let descriptions = providers::descriptions().map_err(|_| unavailable())?;
        let mut entries = Vec::new();
        for provider in descriptions.as_array().ok_or_else(unavailable)? {
            let id = provider["id"].as_str().ok_or_else(unavailable)?;
            let mut connections = Vec::new();
            for connection in provider["connections"].as_array().ok_or_else(unavailable)? {
                let connection_id = connection["id"].as_str().ok_or_else(unavailable)?;
                let granted = self.grants.iter().any(|grant| {
                    grant.selector.provider_id == id
                        && grant.selector.connection_id == connection_id
                });
                let auth = if granted {
                    json!([{"id": "api-key", "label": "API key", "kind": "ApiKey"}])
                } else {
                    json!([])
                };
                connections.push(json!({
                    "id": connection_id,
                    "label": connection_id,
                    "auth_methods": auth,
                    "protocols": connection["protocols"],
                }));
            }
            entries.push(json!({
                "id": id,
                "label": id,
                "connections": connections,
            }));
        }
        // The launcher loads an immutable catalog for this process.
        Ok(json!({"revision": 1, "providers": entries}))
    }

    fn capabilities(&mut self) -> ManagementResult<Value> {
        let profiles: Vec<_> = self
            .grants
            .iter()
            .map(|grant| {
                json!({
                    "provider_id": grant.selector.provider_id,
                    "connection_id": grant.selector.connection_id,
                    "profile_id": grant.selector.profile_id,
                    "import": true,
                    "revoke": true,
                    "bind_environment": false,
                })
            })
            .collect();
        Ok(json!({"profiles": profiles}))
    }

    fn status(&mut self, provider: &str, connection: &str) -> ManagementResult<Value> {
        let profiles: Vec<_> = self
            .grants
            .iter()
            .filter(|grant| {
                grant.selector.provider_id == provider && grant.selector.connection_id == connection
            })
            .map(|grant| {
                let status = if self.verified(grant) {
                    json!("Authenticated")
                } else {
                    json!({"Unavailable": {"reason": "No currently verified credential"}})
                };
                json!({
                    "id": grant.selector.profile_id,
                    "label": grant.identity.label.as_deref().unwrap_or(&grant.selector.profile_id),
                    "method_id": "api-key",
                    "status": status,
                })
            })
            .collect();
        if profiles.is_empty() {
            return Err(denied());
        }
        Ok(json!({
            "provider_id": provider,
            "connection_id": connection,
            "profiles": profiles,
        }))
    }

    fn models(
        &mut self,
        account: AccountSelector,
        cursor: Option<&str>,
        limit: usize,
    ) -> ManagementResult<Value> {
        let grant = self.grant(&account)?;
        let offset = if let Some(cursor) = cursor {
            let (revision, offset) = cursor.split_once(':').ok_or_else(denied)?;
            let revision: u64 = revision.parse().map_err(|_| denied())?;
            let offset: usize = offset.parse().map_err(|_| denied())?;
            let catalog = self.catalogs.get(&account.profile_id).ok_or_else(denied)?;
            if revision != catalog.revision || offset == 0 || offset >= catalog.models.len() {
                return Err(denied());
            }
            catalog.source.load().map_err(|_| unavailable())?;
            offset
        } else {
            let source = Self::pinned_source(grant)?;
            let instance = self.verified_instance(grant, source.clone())?;
            let result = (|| -> ManagementResult<Vec<Value>> {
                let mut models = Vec::new();
                for protocol in grant.factory.protocol_ids() {
                    let catalog = instance
                        .discover(providers::plugins(), protocol, self.limits, || false)
                        .map_err(|_| unavailable())?;
                    for model in catalog.models {
                        models.push(json!({
                            "id": model,
                            "label": model,
                            "connection_id": account.connection_id,
                            "protocol_id": protocol,
                            "endpoint_id": account.connection_id,
                            "selectable": self.sessions.is_some(),
                            "origin": "Discovered",
                        }));
                    }
                }
                Ok(models)
            })();
            instance.revoke();
            let models = result?;
            self.revision = self.revision.checked_add(1).ok_or_else(unavailable)?;
            self.catalogs.insert(
                account.profile_id.clone(),
                Catalog {
                    revision: self.revision,
                    models,
                    source,
                },
            );
            0
        };
        let catalog = self.catalogs.get(&account.profile_id).ok_or_else(denied)?;
        let end = offset.saturating_add(limit).min(catalog.models.len());
        let next_cursor =
            (end < catalog.models.len()).then(|| format!("{}:{end}", catalog.revision));
        Ok(json!({
            "profile_id": account.profile_id,
            "revision": catalog.revision,
            "models": &catalog.models[offset..end],
            "next_cursor": next_cursor,
        }))
    }

    fn import(
        &mut self,
        account: AccountSelector,
        secret: Zeroizing<String>,
    ) -> ManagementResult<Value> {
        let grant = self.grant(&account)?;
        match credentials::enroll(
            providers::plugins(),
            &grant.factory,
            grant.identity.clone(),
            grant.slot.as_ref(),
            secret,
            self.limits,
            || false,
        )
        .map_err(|_| unavailable())?
        {
            CredentialVerification::Accepted => {
                self.invalidate(&account.profile_id);
                Ok(json!({"ok": true}))
            }
            CredentialVerification::Rejected => {
                Err(ManagementError::invalid_params().data("credential rejected"))
            }
            CredentialVerification::Unsupported => Err(unavailable()),
        }
    }

    fn create_session(
        &mut self,
        id: &str,
        _cwd: &Path,
        selection: Value,
    ) -> ManagementResult<phenix_frontend_acp::Session> {
        let root = self.sessions.as_ref().ok_or_else(denied)?;
        let field = |key: &str| {
            selection[key]
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(denied)
        };
        let account = AccountSelector {
            provider_id: field("provider_id")?.into(),
            connection_id: field("connection_id")?.into(),
            profile_id: field("profile_id")?.into(),
        };
        let grant = self.grant(&account)?;
        let protocol = field("protocol_id")?;
        let model = field("model_id")?;
        let revision = selection["revision"].as_u64().ok_or_else(denied)?;
        if selection.as_object().is_none_or(|value| value.len() != 6) {
            return Err(denied());
        }
        let catalog = self.catalogs.get(&account.profile_id).ok_or_else(denied)?;
        if catalog.revision != revision
            || !catalog.models.iter().any(|entry| {
                entry["id"] == model
                    && entry["protocol_id"] == protocol
                    && entry["selectable"] == true
            })
        {
            return Err(denied());
        }
        let instance = self.verified_instance(grant, catalog.source.clone())?;
        let result = (|| -> Result<_, LaunchError> {
            let conversation =
                session_history(&root.0, phenix_frontend_acp::SessionAction::Create, id)?;
            let files = LocalFiles::parse(&[])?;
            let host = chat_host(
                &instance,
                &conversation,
                protocol,
                model,
                &files,
                Composition {
                    extensions: vec![conversation.extension(), phenix_frontend_acp::extension()],
                    ..Default::default()
                },
                self.limits,
            )?;
            Ok(phenix_frontend_acp::Session::new(
                host,
                conversation,
                root.1,
            ))
        })();
        match result {
            Ok(session) => {
                self.instances.push((account.profile_id, instance));
                Ok(session)
            }
            Err(_) => {
                instance.revoke();
                Err(unavailable())
            }
        }
    }

    fn revoke(&mut self, account: AccountSelector) -> ManagementResult<Value> {
        let grant = self.grant(&account)?;
        grant.slot.clear().map_err(|_| unavailable())?;
        self.invalidate(&account.profile_id);
        // API key removal is local only; it is not provider-side revocation.
        Ok(json!({"ok": true}))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn pinned_credentials_never_follow_slot_replacement_or_removal() {
        let slot = Arc::new(phenix_credentials::MemorySecret::new(Zeroizing::new(
            "original".into(),
        )));
        let source = PinnedSecret {
            slot: slot.clone(),
            expected: slot.load().unwrap(),
        };
        assert_eq!(source.load().unwrap().as_str(), "original");
        slot.save(Zeroizing::new("other-account".into())).unwrap();
        assert!(source.load().is_err());
        slot.clear().unwrap();
        assert!(source.load().is_err());
    }

    #[test]
    fn provisioned_account_identity_survives_restart_and_corruption_fails_closed() {
        let root = std::env::temp_dir().join(format!(
            "phenix-managed-registry-{}",
            AccountId::generate().as_uuid()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let _lock = crate::lock_session_root(&root).unwrap();
        let specs = vec!["openrouter/api".into()];
        let first = provision_accounts(&root, &specs).unwrap();
        let second = provision_accounts(&root, &specs).unwrap();
        assert_eq!(first, second);
        assert!(provision_accounts(&root, &["openai/api".into()]).is_err());
        let registry = root.join(".accounts/openrouter.api.uuid");
        std::fs::write(&registry, "invalid").unwrap();
        assert!(provision_accounts(&root, &specs).is_err());
        drop(_lock);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
