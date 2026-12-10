//! Native account grants for the ACP management host. A selector supplied
//! by the peer never creates a grant or chooses a secret storage path.
use crate::{credentials, providers};
use phenix_credentials::{SecretSource, SecretStore};
use phenix_frontend_acp::{AccountSelector, Management, ManagementError, ManagementResult};
use phenix_provider::{
    AccountId, AccountIdentity, CredentialVerification, Limits, ProviderFactory,
};
use serde_json::{Value, json};
use std::{collections::HashSet, error::Error, io, sync::Arc};
use zeroize::Zeroizing;

type LaunchError = Box<dyn Error + Send + Sync>;

struct Grant {
    selector: AccountSelector,
    identity: AccountIdentity,
    factory: ProviderFactory,
    slot: Arc<dyn SecretStore>,
}

pub struct Host {
    grants: Vec<Grant>,
    limits: Limits,
}

fn denied() -> ManagementError {
    ManagementError::invalid_params().data("account not authorized by launcher")
}

fn unavailable() -> ManagementError {
    ManagementError::internal_error().data("credential operation unavailable")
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
        Ok(Self { grants, limits })
    }

    fn grant(&self, selector: &AccountSelector) -> ManagementResult<&Grant> {
        self.grants
            .iter()
            .find(|grant| &grant.selector == selector)
            .ok_or_else(denied)
    }

    fn verified(&self, grant: &Grant) -> bool {
        // A stored credential alone is never authentication evidence.
        if grant.slot.load().is_err() {
            return false;
        }
        let source: Arc<dyn SecretSource> = grant.slot.clone();
        let Ok(instance) =
            grant
                .factory
                .authorize(providers::plugins(), grant.identity.clone(), source)
        else {
            return false;
        };
        let result = instance.verify_credentials(providers::plugins(), self.limits, || false);
        instance.revoke();
        matches!(result, Ok(CredentialVerification::Accepted))
    }
}

impl Management for Host {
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
            CredentialVerification::Accepted => Ok(json!({"ok": true})),
            CredentialVerification::Rejected => {
                Err(ManagementError::invalid_params().data("credential rejected"))
            }
            CredentialVerification::Unsupported => Err(unavailable()),
        }
    }

    fn revoke(&mut self, account: AccountSelector) -> ManagementResult<Value> {
        let grant = self.grant(&account)?;
        grant.slot.clear().map_err(|_| unavailable())?;
        // API key removal is local only; it is not provider-side revocation.
        Ok(json!({"ok": true}))
    }
}
