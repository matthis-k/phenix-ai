//! Native account grants for the ACP management host. A selector supplied
//! by the peer never creates a grant or chooses a secret storage path.
use crate::{
    ChatTools, LocalFiles, advanced,
    binding::{self, Access, Binding, Model},
    chat_host, credentials, open_history, providers, session_database,
};
use credentials::AccountStore;
use phenix_agent::model::status::ProviderStatus;
use phenix_agent::{frontend::TurnLimits, harness::Composition};
use phenix_credentials::{SecretError, SecretSource, SecretStore};
use phenix_frontend_acp::{
    AccountSelector, Management, ManagementError, ManagementResult, UsageQuery,
};
use phenix_frontend_acp::{ListSessionsResponse, Session, SessionAction, SessionInfo};
use phenix_provider::{
    AccountId, AccountIdentity, CredentialVerification, Limits, ProviderFactory, ProviderInstance,
};
use phenix_provider_openai::chatgpt;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::{
    collections::{BTreeMap, HashSet},
    error::Error,
    io,
    sync::Arc,
};
use uuid::Uuid;
use zeroize::Zeroizing;

type LaunchError = Box<dyn Error + Send + Sync>;

struct Grant {
    selector: AccountSelector,
    identity: AccountIdentity,
    factory: ProviderFactory,
    slot: Arc<dyn SecretStore>,
    browser: Option<chatgpt::Account>,
}

impl Grant {
    fn method(&self) -> &'static str {
        if self.browser.is_some() {
            chatgpt::METHOD
        } else {
            "api-key"
        }
    }
}

struct Attempt {
    id: String,
    selector: AccountSelector,
    pending: chatgpt::Pending,
}

struct Catalog {
    revision: u64,
    models: Vec<Value>,
    source: Arc<PinnedSecret>,
}

pub struct Host {
    grants: Vec<Grant>,
    attempt: Option<Attempt>,
    limits: Limits,
    revision: u64,
    catalogs: BTreeMap<String, Catalog>,
    sessions: Option<(PathBuf, TurnLimits)>,
    project: Option<std::fs::File>,
    anonymous: Vec<Model>,
    instances: BTreeMap<String, ProviderInstance>,
}

// Save the random enrollment ID and key together in the same
// credential slot. Only the ID goes in the journal. A new enrollment, even
// of the same bytes, must never authorize an earlier conversation.
fn save_enrollment(slot: &dyn SecretStore, key: Zeroizing<String>) -> Result<(), SecretError> {
    slot.save(Zeroizing::new(format!(
        "{}\n{}",
        Uuid::new_v4(),
        key.as_str()
    )))
}

struct PinnedSecret {
    source: Arc<dyn SecretSource>,
    enrollment: Uuid,
    expected: Option<Zeroizing<String>>,
}

impl PinnedSecret {
    fn new(slot: Arc<dyn SecretStore>) -> Result<Self, SecretError> {
        let expected = slot.load()?;
        let (id, key) = expected.split_once('\n').ok_or(SecretError::Unavailable)?;
        let enrollment = Uuid::parse_str(id).map_err(|_| SecretError::Unavailable)?;
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(SecretError::Unavailable);
        }
        Ok(Self {
            source: slot,
            enrollment,
            expected: Some(expected),
        })
    }
}

impl SecretSource for PinnedSecret {
    fn load(&self) -> Result<Zeroizing<String>, SecretError> {
        let current = self.source.load()?;
        let Some(expected) = &self.expected else {
            return Ok(current);
        };
        if current.as_str() != expected.as_str() {
            return Err(SecretError::Unavailable);
        }
        let (_, key) = current.split_once('\n').ok_or(SecretError::Unavailable)?;
        Ok(Zeroizing::new(key.to_owned()))
    }
}

fn anonymous_grant(spec: &str) -> Result<Model, LaunchError> {
    let parts: Vec<_> = spec.splitn(4, '/').collect();
    let [provider, connection, protocol, model] = parts.as_slice() else {
        return Err(io::Error::other("expected PROVIDER/CONNECTION/PROTOCOL/MODEL").into());
    };
    let factory = providers::select(provider, connection)
        .ok_or_else(|| io::Error::other("unknown anonymous connection"))?;
    if factory.requires_credential()
        || !factory.protocol_ids().any(|id| id == *protocol)
        || model.is_empty()
        || model.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(io::Error::other("invalid anonymous model grant").into());
    }
    Ok(Model {
        provider_id: (*provider).into(),
        connection_id: (*connection).into(),
        protocol_id: (*protocol).into(),
        model_id: (*model).into(),
    })
}

fn anonymous_offer(model: &Model) -> Value {
    json!({
        "anonymous": true, "provider_id": model.provider_id,
        "connection_id": model.connection_id, "protocol_id": model.protocol_id,
        "model_id": model.model_id,
    })
}

// The ACP client distinguishes removal from local storage and
// confirmation by the issuer. Never report a remote sign-out on failure.
fn sign_out_result(confirmed: bool) -> ManagementResult<Value> {
    if confirmed {
        Ok(json!({"ok":true}))
    } else {
        Err(ManagementError::invalid_params().data(json!({
            "format":"phenix.provider.error.v1","code":"RemoteRevocationUnconfirmed",
        })))
    }
}

#[test]
fn unconfirmed_remote_sign_out_is_an_explicit_warning() {
    assert_eq!(sign_out_result(true).unwrap()["ok"], true);
    let response = serde_json::to_value(sign_out_result(false).unwrap_err()).unwrap();
    assert_eq!(response["data"]["code"], "RemoteRevocationUnconfirmed");
}

#[test]
fn account_problems_name_a_category_without_provider_text() {
    use phenix_graph::Failure;
    use phenix_provider_sse::Error as Transport;
    let data = |failure: Failure| {
        serde_json::to_value(provider_problem(&failure)).unwrap()["data"].clone()
    };
    let transport = |error: Transport<std::convert::Infallible>| {
        data(Failure::external(format!("OpenAI {error}"), error))
    };
    let refused = transport(Transport::Status(403));
    assert_eq!(
        (&refused["reason"], &refused["status"]),
        (&json!("HttpStatus"), &json!(403))
    );
    assert_eq!(transport(Transport::Unavailable)["reason"], "Network");
    let other = data(Failure::application_message("secret detail"));
    assert_eq!(other["reason"], "Response");
    assert!(!other.to_string().contains("secret"));
    let locked = serde_json::to_value(credential_problem(SecretError::Unavailable)).unwrap();
    assert_eq!(locked["data"]["reason"], "CredentialStore");
}

/// Unknown values are null. `reported` tells an account without limits from a
/// provider that does not report usage.
fn usage_report(status: Option<ProviderStatus>) -> Value {
    let Some(status) = status else {
        return json!({"reported": false, "observed_at": null, "windows": []});
    };
    let windows: Vec<_> = status
        .windows
        .iter()
        .map(|window| {
            json!({
                "id": window.id, "label": window.label, "scope": window.scope,
                "model": window.model, "unit": window.unit, "limit": window.limit,
                "remaining": window.remaining, "resets_at": window.resets_at,
            })
        })
        .collect();
    json!({"reported": true, "observed_at": status.observed_at, "windows": windows})
}

fn denied() -> ManagementError {
    ManagementError::invalid_params().data("account not authorized by launcher")
}

fn unavailable() -> ManagementError {
    ManagementError::invalid_params().data(json!({
        "format": "phenix.provider.error.v1", "code": "Unavailable",
    }))
}

fn sign_in_required() -> ManagementError {
    ManagementError::invalid_params().data(json!({
        "format": "phenix.provider.error.v1", "code": "AuthenticationRequired",
    }))
}

/// `reason` names a fixed category that a client can explain. Provider
/// responses and credentials never appear here.
fn unavailable_because(reason: &str, status: Option<u32>) -> ManagementError {
    let mut data = json!({
        "format": "phenix.provider.error.v1", "code": "Unavailable", "reason": reason,
    });
    if let Some(status) = status {
        data["status"] = json!(status);
    }
    ManagementError::invalid_params().data(data)
}

fn credential_problem(error: SecretError) -> ManagementError {
    match error {
        SecretError::OAuthExchangeFailed => unavailable_because("TokenRefresh", None),
        _ => unavailable_because("CredentialStore", None),
    }
}

/// Explain a failed account request to the provider.
fn provider_problem(failure: &phenix_graph::Failure) -> ManagementError {
    use phenix_provider_sse::Error as Transport;
    let mut error: &(dyn Error + 'static) = failure;
    loop {
        if let Some(transport) = error.downcast_ref::<Transport<std::convert::Infallible>>() {
            return match transport {
                Transport::Status(status) => unavailable_because("HttpStatus", Some(*status)),
                Transport::Unavailable | Transport::Transfer | Transport::PartialTimeout => {
                    unavailable_because("Network", None)
                }
                _ => unavailable_because("Response", None),
            };
        }
        match error.source() {
            Some(source) => error = source,
            None => return unavailable_because("Response", None),
        }
    }
}

/// Called only under the private launcher root lock. Persist non-secret UUID
/// metadata; secrets belong in the granted credential store.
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
            return Err(io::Error::other("provider has no verified credential enrollment").into());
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
    /// Slot names are host-derived, not client-controlled.
    pub fn new(
        store: Option<&AccountStore>,
        specs: &[String],
        anonymous_specs: &[String],
        limits: Limits,
    ) -> Result<Self, LaunchError> {
        if specs.is_empty() && anonymous_specs.is_empty() {
            return Err(io::Error::other(
                "managed ACP requires an account or anonymous model grant",
            )
            .into());
        }
        let mut anonymous = Vec::new();
        for spec in anonymous_specs {
            let model = anonymous_grant(spec)?;
            if anonymous.contains(&model) {
                return Err(io::Error::other("duplicate anonymous model grant").into());
            }
            anonymous.push(model);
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
                return Err(
                    io::Error::other("provider has no verified credential enrollment").into(),
                );
            }
            let slot = store
                .ok_or_else(|| io::Error::other("managed accounts require a credential store"))?
                .slot(&format!("fbp.account.{provider}.{connection}.{profile_id}"))?;
            let browser = if *provider == "openai" && *connection == chatgpt::CONNECTION {
                // ACP begin selects a connection. Never guess which account
                // to overwrite if multiple browser grants would match.
                if grants.iter().any(|grant: &Grant| grant.browser.is_some()) {
                    return Err(io::Error::other("ambiguous ChatGPT account grants").into());
                }
                Some(chatgpt::Account::new(slot.clone(), id.as_uuid()))
            } else {
                None
            };
            grants.push(Grant {
                browser,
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
            attempt: None,
            limits,
            revision: 0,
            catalogs: BTreeMap::new(),
            sessions: None,
            project: None,
            instances: BTreeMap::new(),
            anonymous,
        })
    }

    pub fn enable_sessions(
        &mut self,
        root: PathBuf,
        limits: TurnLimits,
        project: Option<std::fs::File>,
    ) {
        self.project = project;
        self.sessions = Some((root, limits));
    }

    fn preset(&self) -> Option<binding::Preset> {
        self.project
            .as_ref()
            .map(|_| binding::Preset::AdvancedProjectV1)
    }

    fn take_attempt(
        &mut self,
        provider: &str,
        connection: &str,
        id: &str,
    ) -> ManagementResult<Attempt> {
        let attempt = self.attempt.as_ref().ok_or_else(denied)?;
        if attempt.selector.provider_id != provider
            || attempt.selector.connection_id != connection
            || attempt.id != id
        {
            return Err(denied());
        }
        self.attempt.take().ok_or_else(denied)
    }

    fn invalidate(&mut self, profile: &str) {
        if self
            .attempt
            .as_ref()
            .is_some_and(|a| a.selector.profile_id == profile)
        {
            self.attempt = None;
        }

        self.catalogs.remove(profile);
        self.instances.retain(|_, instance| {
            if instance.account().id.as_uuid().to_string() == profile {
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
        if let Some(browser) = &grant.browser {
            let (enrollment, source) = browser
                .pin()
                .map_err(credential_problem)?
                .ok_or_else(sign_in_required)?;
            return Ok(Arc::new(PinnedSecret {
                enrollment,
                source,
                expected: None,
            }));
        }
        if grant.slot.lookup().map_err(credential_problem)?.is_none() {
            return Err(sign_in_required());
        }
        PinnedSecret::new(grant.slot.clone())
            .map(Arc::new)
            .map_err(credential_problem)
    }

    fn verified_instance(
        &self,
        grant: &Grant,
        source: Arc<PinnedSecret>,
    ) -> ManagementResult<ProviderInstance> {
        // Keys pin exact bytes. OAuth pins a verified enrollment across refreshes.
        // Loading first tells a credential problem from a provider problem.
        source.load().map_err(credential_problem)?;
        let instance = grant
            .factory
            .authorize(providers::plugins(), grant.identity.clone(), source)
            .map_err(|_| unavailable())?;
        match instance.verify_credentials(providers::plugins(), self.limits, || false) {
            Ok(CredentialVerification::Accepted) => Ok(instance),
            outcome => {
                instance.revoke();
                Err(match outcome {
                    Err(failure) => provider_problem(&failure),
                    Ok(CredentialVerification::Rejected) => sign_in_required(),
                    Ok(_) => unavailable(),
                })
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

impl Host {
    pub fn can_resume(&self) -> bool {
        self.sessions.is_some()
    }

    fn anonymous_instance(&self, model: &Model) -> ManagementResult<ProviderInstance> {
        if !self.anonymous.contains(model) {
            return Err(denied());
        }
        let factory =
            providers::select(&model.provider_id, &model.connection_id).ok_or_else(denied)?;
        crate::authorize_provider(&factory, "anonymous").map_err(|_| denied())
    }

    fn select(&self, selection: Value) -> ManagementResult<(Model, Access, ProviderInstance)> {
        if selection.get("anonymous").is_none() {
            return self.select_account(selection);
        }
        let model = self
            .anonymous
            .iter()
            .find(|model| anonymous_offer(model) == selection)
            .ok_or_else(denied)?;
        Ok((
            model.clone(),
            Access::Anonymous,
            self.anonymous_instance(model)?,
        ))
    }

    fn select_account(
        &self,
        mut selection: Value,
    ) -> ManagementResult<(Model, Access, ProviderInstance)> {
        let object = selection.as_object_mut().ok_or_else(denied)?;
        let profile_id = object
            .remove("profile_id")
            .and_then(|v| v.as_str().map(str::to_owned))
            .ok_or_else(denied)?;
        let revision = object
            .remove("revision")
            .and_then(|v| v.as_u64())
            .ok_or_else(denied)?;
        let model: Model = serde_json::from_value(selection).map_err(|_| denied())?;
        let grant = self.grant(&AccountSelector {
            provider_id: model.provider_id.clone(),
            connection_id: model.connection_id.clone(),
            profile_id: profile_id.clone(),
        })?;
        let catalog = self.catalogs.get(&profile_id).ok_or_else(denied)?;
        if revision != catalog.revision
            || !catalog.models.iter().any(|entry| {
                entry["id"] == model.model_id
                    && entry["protocol_id"] == model.protocol_id
                    && entry["selectable"] == true
            })
        {
            return Err(denied());
        }
        let instance = self.verified_instance(grant, catalog.source.clone())?;
        Ok((
            model,
            Access::Account {
                profile_id,
                enrollment: catalog.source.enrollment,
            },
            instance,
        ))
    }

    fn compose(
        &mut self,
        id: &str,
        conversation: phenix_agent::conversation::Conversation,
        model: &Model,
        instance: ProviderInstance,
    ) -> ManagementResult<Session> {
        let (_, limits) = self.sessions.as_ref().ok_or_else(denied)?;
        let files = LocalFiles::parse(&[]).map_err(|_| unavailable())?;
        let base = ChatTools::basic(&files).map_err(|_| unavailable())?;
        let (tools, approval) = if let Some(project) = &self.project {
            let destination = format!("{} / {}", model.provider_id, model.model_id);
            let (tools, approval) = advanced::extend(base, project, &conversation, destination)
                .map_err(|_| unavailable())?;
            (tools, Some(approval))
        } else {
            (base, None)
        };
        let host = chat_host(
            &instance,
            &model.protocol_id,
            &model.model_id,
            tools,
            Composition {
                extensions: vec![conversation.extension(), phenix_frontend_acp::extension()],
                ..Default::default()
            },
            self.limits,
        )
        .map_err(|_| unavailable())?;
        if let Some(previous) = self.instances.insert(id.into(), instance) {
            previous.revoke();
        }
        let session = Session::new(host, conversation, *limits)
            .with_unavailability_check(crate::upstream_unavailable);
        Ok(match approval {
            Some(gate) => session.with_read_only_approval(gate),
            None => session,
        })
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
                let granted = self.grants.iter().find(|grant| {
                    grant.selector.provider_id == id
                        && grant.selector.connection_id == connection_id
                });
                let auth = match granted {
                    Some(grant) if grant.browser.is_some() => json!([{"id":grant.method(),
                        "label":"Sign in with ChatGPT","kind":"OAuthAuthorizationCode"}]),
                    Some(grant) => {
                        json!([{"id": grant.method(), "label": "API key", "kind": "ApiKey"}])
                    }
                    None => json!([]),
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
                    "import": grant.browser.is_none(),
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
                    "method_id": grant.method(),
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

    fn auth_begin(
        &mut self,
        provider: &str,
        connection: &str,
        method: &str,
    ) -> ManagementResult<Value> {
        let grant = self
            .grants
            .iter()
            .find(|grant| {
                grant.selector.provider_id == provider
                    && grant.selector.connection_id == connection
                    && grant.method() == method
            })
            .ok_or_else(denied)?;
        let (pending, url) = grant
            .browser
            .as_ref()
            .ok_or_else(denied)?
            .begin()
            .map_err(|_| unavailable())?;
        let id = Uuid::new_v4().to_string();
        self.attempt = Some(Attempt {
            id: id.clone(),
            selector: grant.selector.clone(),
            pending,
        });
        Ok(json!({"OpenBrowser":{"attempt_id":id,"url":url}}))
    }

    fn auth_cancel(
        &mut self,
        provider: &str,
        connection: &str,
        id: &str,
    ) -> ManagementResult<Value> {
        self.take_attempt(provider, connection, id)?;
        Ok(json!("Cancelled"))
    }

    fn auth_poll(&mut self, provider: &str, connection: &str, id: &str) -> ManagementResult<Value> {
        let mut attempt = self.take_attempt(provider, connection, id)?;
        match attempt.pending.poll() {
            Ok(chatgpt::Progress::Waiting) => {
                self.attempt = Some(attempt);
                Ok(json!("Pending"))
            }
            Ok(chatgpt::Progress::Expired) => Ok(json!("Expired")),
            Ok(chatgpt::Progress::Complete) => {
                self.invalidate(&attempt.selector.profile_id);
                let grant = self.grant(&attempt.selector)?;
                Ok(json!({"Completed":{"profile":{
                    "id":grant.selector.profile_id, "method_id":grant.method(),
                    "label":grant.identity.label.as_deref().unwrap_or(&grant.selector.profile_id)
                }}}))
            }
            Err(_) => Ok(json!({"Failed":{"reason":{"code":"AuthenticationRequired",
                "message":"ChatGPT sign-in failed. Check plan access and credential storage, then sign in again."}}})),
        }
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
                        .map_err(|failure| provider_problem(&failure))?;
                    for model in catalog.models {
                        models.push(json!({
                            "id": model,
                            "label": catalog.labels.get(&model).unwrap_or(&model),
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
        if grant.browser.is_some() {
            return Err(denied());
        }
        match credentials::enroll(
            providers::plugins(),
            &grant.factory,
            grant.identity.clone(),
            |key| save_enrollment(grant.slot.as_ref(), key),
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
                Err(ManagementError::invalid_params().data(json!({
                    "format": "phenix.provider.error.v1", "code": "AuthenticationRequired",
                })))
            }
            CredentialVerification::Unsupported => Err(unavailable()),
        }
    }

    fn advanced(&self) -> Option<Value> {
        self.project.as_ref().map(|_| advanced::capabilities())
    }

    fn anonymous_models(&self) -> Vec<Value> {
        self.anonymous.iter().map(anonymous_offer).collect()
    }

    fn create_session(
        &mut self,
        id: &str,
        cwd: &Path,
        selection: Value,
    ) -> ManagementResult<Session> {
        let (root, _) = self.sessions.as_ref().ok_or_else(denied)?;
        let (model, access, instance) = self.select(selection)?;
        let binding = Binding::new(id, cwd, model, access, self.preset()).map_err(|_| denied())?;
        let path = session_database(root, SessionAction::Create, id).map_err(|_| unavailable())?;
        let (registry, conversation) = open_history(&path).map_err(|_| unavailable())?;
        binding::create(&registry, &binding).map_err(|_| unavailable())?;
        self.compose(id, conversation, &binding.model, instance)
    }

    fn can_list_sessions(&self) -> bool {
        self.sessions.is_some()
    }

    fn list_sessions(
        &self,
        cwd: &Path,
        cursor: Option<&str>,
    ) -> ManagementResult<ListSessionsResponse> {
        const PAGE: usize = 32;
        let (root, _) = self.sessions.as_ref().ok_or_else(denied)?;
        // Session IDs contain the creation timestamp followed by the process
        // sequence number. The cursor is an opaque ID, never a path to open.
        let mut ids = Vec::new();
        for entry in std::fs::read_dir(root).map_err(|_| unavailable())? {
            let name = entry.map_err(|_| unavailable())?.file_name();
            let Some(name) = name.to_str() else { continue };
            let parts: Vec<_> = name.split('-').collect();
            if let ["s", _, stamp, seq] = parts.as_slice()
                && let (Ok(stamp), Ok(seq)) = (stamp.parse::<u128>(), seq.parse::<u64>())
            {
                ids.push((stamp, seq, name.to_owned()));
            }
        }
        ids.sort_unstable_by(|a, b| b.cmp(a));
        let start = match cursor {
            Some(id) => {
                ids.iter()
                    .position(|entry| entry.2 == id)
                    .ok_or_else(denied)?
                    + 1
            }
            None => 0,
        };
        let mut result = Vec::new();
        let mut next = None;
        for (index, (_, _, id)) in ids.iter().enumerate().skip(start) {
            let Ok(path) = session_database(root, SessionAction::Load, id) else {
                continue;
            };
            let Ok((registry, _)) = open_history(&path) else {
                continue;
            };
            let Ok(Some(binding)) = binding::read(&registry) else {
                continue;
            };
            if !binding.matches(id, cwd, self.preset()) {
                continue;
            }
            let model = binding.model;
            let visible = match binding.access {
                Access::Anonymous => self.anonymous.contains(&model),
                Access::Account { profile_id, .. } => self
                    .grant(&AccountSelector {
                        provider_id: model.provider_id.clone(),
                        connection_id: model.connection_id.clone(),
                        profile_id,
                    })
                    .is_ok(),
            };
            if !visible {
                continue;
            }
            let title = format!("{} / {}  ({id})", model.provider_id, model.model_id);
            result.push(SessionInfo::new(id.clone(), cwd.to_path_buf()).title(title));
            if result.len() == PAGE {
                if index + 1 < ids.len() {
                    next = Some(id.clone())
                }
                break;
            }
        }
        Ok(ListSessionsResponse::new(result).next_cursor(next))
    }

    fn load_session(&mut self, id: &str, cwd: &Path) -> ManagementResult<Session> {
        let (root, _) = self.sessions.as_ref().ok_or_else(denied)?;
        let path = session_database(root, SessionAction::Load, id).map_err(|_| denied())?;
        let (registry, conversation) = open_history(&path).map_err(|_| denied())?;
        let binding = binding::read(&registry)
            .map_err(|_| denied())?
            .filter(|value| value.matches(id, cwd, self.preset()))
            .ok_or_else(denied)?;
        let model = &binding.model;
        let instance = match binding.access {
            Access::Anonymous => self.anonymous_instance(model)?,
            Access::Account {
                profile_id,
                enrollment,
            } => {
                let grant = self.grant(&AccountSelector {
                    provider_id: model.provider_id.clone(),
                    connection_id: model.connection_id.clone(),
                    profile_id,
                })?;
                let source = Self::pinned_source(grant)?;
                if source.enrollment != enrollment {
                    return Err(denied());
                }
                let instance = self.verified_instance(grant, source)?;
                let catalog = instance
                    .discover(
                        providers::plugins(),
                        &model.protocol_id,
                        self.limits,
                        || false,
                    )
                    .map_err(|_| unavailable())?;
                if !catalog.models.contains(&model.model_id) {
                    return Err(denied());
                }
                instance
            }
        };
        self.compose(id, conversation, model, instance)
    }

    fn can_report_usage(&self) -> bool {
        self.sessions.is_some()
    }

    fn session_usage(&self, id: &str) -> ManagementResult<UsageQuery> {
        let instance = self.instances.get(id).ok_or_else(denied)?.clone();
        let limits = self.limits;
        Ok(Box::new(move || {
            instance
                .usage(providers::plugins(), limits, || false)
                .map(usage_report)
                .map_err(|failure| provider_problem(&failure))
        }))
    }

    fn can_switch_models(&self) -> bool {
        self.sessions.is_some()
    }

    fn switch_session(
        &mut self,
        id: &str,
        cwd: &Path,
        selection: Value,
    ) -> ManagementResult<Session> {
        let (root, _) = self.sessions.as_ref().ok_or_else(denied)?;
        let path = session_database(root, SessionAction::Load, id).map_err(|_| denied())?;
        let (registry, conversation) = open_history(&path).map_err(|_| denied())?;
        let stored = binding::edit(&registry)
            .map_err(|_| denied())?
            .filter(|stored| stored.binding().matches(id, cwd, self.preset()))
            .ok_or_else(denied)?;
        let (model, access, instance) = self.select(selection)?;
        stored
            .rebind(model.clone(), access)
            .map_err(|_| unavailable())?;
        self.compose(id, conversation, &model, instance)
    }

    fn revoke(&mut self, account: AccountSelector) -> ManagementResult<Value> {
        let grant = self.grant(&account)?;
        if let Some(browser) = grant.browser.clone() {
            self.invalidate(&account.profile_id);
            return sign_out_result(browser.sign_out().map_err(|_| unavailable())?);
        }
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
    fn anonymous_grants_never_downgrade_keyed_connections() {
        for spec in [
            "openrouter/api/chat-completions/model",
            "ovhcloud-anonymous/api/unknown/model",
            "ovhcloud-anonymous/api/chat-completions/",
            "ovhcloud-anonymous/api/chat-completions/bad name",
            "ovhcloud-anonymous/unknown/chat-completions/model",
        ] {
            assert!(anonymous_grant(spec).is_err());
        }
    }

    #[test]
    fn pinned_credentials_never_follow_slot_replacement_or_removal() {
        let slot = Arc::new(phenix_credentials::MemorySecret::new(Zeroizing::new(
            "original".into(),
        )));
        assert!(PinnedSecret::new(slot.clone()).is_err());
        save_enrollment(slot.as_ref(), Zeroizing::new("original".into())).unwrap();
        let source = PinnedSecret::new(slot.clone()).unwrap();
        assert_eq!(source.load().unwrap().as_str(), "original");
        save_enrollment(slot.as_ref(), Zeroizing::new("original".into())).unwrap();
        assert!(source.load().is_err());
        let next = PinnedSecret::new(slot.clone()).unwrap();
        assert_ne!(next.enrollment, source.enrollment);
        save_enrollment(slot.as_ref(), Zeroizing::new("other-account".into())).unwrap();
        assert!(next.load().is_err());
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
        assert!(provision_accounts(&root, &["groq/api".into()]).is_err());
        let registry = root.join(".accounts/openrouter.api.uuid");
        std::fs::write(&registry, "invalid").unwrap();
        assert!(provision_accounts(&root, &specs).is_err());
        drop(_lock);
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
#[cfg(target_os = "linux")]
fn both_presets_keep_granted_authentication_and_reject_key_import_for_browser_login() {
    let accounts: Vec<_> = ["openai/api", "openai/chatgpt", "openrouter/api"]
        .iter()
        .map(|pair| format!("{pair}/{}", Uuid::new_v4()))
        .collect();
    let mut host = Host::new(
        Some(&AccountStore::Keyring),
        &accounts,
        &[],
        Limits::default(),
    )
    .unwrap();
    let before = host.providers().unwrap();
    let capabilities = host.capabilities().unwrap();
    host.project = Some(std::fs::File::open(".").unwrap());
    assert_eq!(host.providers().unwrap(), before);
    assert_eq!(host.capabilities().unwrap(), capabilities);
    let account = host.grants[1].selector.clone();
    assert_eq!(capabilities["profiles"][1]["import"], false);
    assert!(
        host.import(account, Zeroizing::new("not-a-token".into()))
            .is_err()
    );
    assert!(host.auth_begin("openai", "api", chatgpt::METHOD).is_err());
    assert!(host.auth_begin("openai", "chatgpt", "api-key").is_err());
    assert!(host.auth_poll("openai", "chatgpt", "stale").is_err());
    let openai = before["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "openai")
        .unwrap();
    let connections = openai["connections"].as_array().unwrap();
    assert!(
        connections
            .iter()
            .any(|c| c["id"] == "chatgpt"
                && c["auth_methods"][0]["kind"] == "OAuthAuthorizationCode")
    );
    assert!(
        connections
            .iter()
            .any(|c| c["id"] == "api" && c["auth_methods"][0]["kind"] == "ApiKey")
    );
}
