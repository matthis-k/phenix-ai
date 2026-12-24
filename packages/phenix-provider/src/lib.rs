//! Provider authoring: the selected protocol creates an ordinary Model plugin.
//! No second runtime, credential registry or agent loop.
use phenix_agent::model::{Model, status::ProviderStatus};
use phenix_credentials::SecretSource;
use phenix_graph::Failure;
use phenix_plugin::{Contribution, ContributionHandle, PluginInstance, PluginSet, Registrar};
use phenix_provider_json::Codecs;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use url::Url;
use uuid::Uuid;
use zeroize::Zeroizing;

mod usage;
pub use usage::{UsageReporter, units_left, unix_time};

fn fail(message: &str) -> Failure {
    Failure::application_message(message)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Trusted HTTPS base and relative routes. No origin or base-path escape.
/// The transport must also deny redirects.
#[derive(Clone, Debug)]
pub struct Endpoint(Url);

impl Endpoint {
    pub fn new(base: &str) -> Result<Self, Failure> {
        if base
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
            || base.contains(['@', '\\', '?', '#'])
        {
            return Err(fail("invalid provider endpoint"));
        }
        let base = if base.ends_with('/') {
            base.to_owned()
        } else {
            format!("{base}/")
        };
        let url = Url::parse(&base).map_err(|_| fail("invalid provider endpoint"))?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(fail(
                "provider endpoint must be HTTPS without user information",
            ));
        }
        Ok(Self(url))
    }

    pub fn route(&self, relative: &str) -> Result<String, Failure> {
        Ok(self.resolve(relative)?.into())
    }

    fn resolve(&self, relative: &str) -> Result<Url, Failure> {
        if relative.is_empty()
            || relative.split('/').any(|segment| {
                segment.is_empty()
                    || matches!(segment, "." | "..")
                    || !segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
            })
        {
            return Err(fail("invalid relative provider route"));
        }
        let url = self
            .0
            .join(relative)
            .map_err(|_| fail("invalid provider route"))?;
        if url.origin() != self.0.origin() || !url.path().starts_with(self.0.path()) {
            return Err(fail("provider route escaped endpoint"));
        }
        Ok(url)
    }
}

/// Host policy, not provider-reported model limits. All fields are opt-in.
#[derive(Clone, Copy, Debug, Default)]
pub struct Limits {
    pub request_bytes: Option<usize>,
    pub response_bytes: Option<usize>,
    pub completion_tokens: Option<u32>,
    pub timeout: Option<Duration>,
}

/// Request authorization is separate from authentication attempts and storage.
/// An authentication implementation receives the host-bound, read-only source.
/// Returned header values must not be logged or persisted.
pub trait RequestAuthentication: Send + Sync {
    /// A declaration either requires a credential or explicitly uses none.
    /// Missing credentials never trigger anonymous fallback.
    fn requires_credential(&self) -> bool {
        true
    }

    fn authorize(
        &self,
        target: &Url,
        credential: Option<&dyn SecretSource>,
    ) -> Result<Authorization, Failure>;
}

/// Explicit anonymous access; never reads or forwards a credential.
pub struct Anonymous;

impl RequestAuthentication for Anonymous {
    fn requires_credential(&self) -> bool {
        false
    }

    fn authorize(
        &self,
        _target: &Url,
        credential: Option<&dyn SecretSource>,
    ) -> Result<Authorization, Failure> {
        if credential.is_some() {
            return Err(fail(
                "anonymous authentication does not accept a credential",
            ));
        }
        Ok(Authorization {
            names: BTreeSet::new(),
            headers: Vec::new(),
        })
    }
}

enum KeyHeader {
    Bearer,
    Named(String),
}

pub struct ApiKey(KeyHeader);

impl ApiKey {
    pub fn bearer() -> Self {
        Self(KeyHeader::Bearer)
    }

    pub fn header(name: &str) -> Result<Self, Failure> {
        let lower = name.to_ascii_lowercase();
        if !matches!(lower.as_str(), "x-api-key" | "api-key" | "x-goog-api-key") {
            return Err(fail("invalid API key header"));
        }
        Ok(Self(KeyHeader::Named(lower)))
    }
}

impl RequestAuthentication for ApiKey {
    fn authorize(
        &self,
        _target: &Url,
        credential: Option<&dyn SecretSource>,
    ) -> Result<Authorization, Failure> {
        let key = credential
            .ok_or_else(|| fail("provider credential required"))?
            .load()
            .map_err(|error| Failure::application_message(error.to_string()))?;
        if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(fail("invalid provider credential"));
        }
        match &self.0 {
            KeyHeader::Bearer => Authorization::header(
                "authorization",
                Zeroizing::new(format!("Bearer {}", key.as_str())),
            ),
            KeyHeader::Named(name) => Authorization::header(name, key),
        }
    }
}

/// Validated, non-debuggable request authorization. Routing and framing
/// headers are not credential material. No raw header injection.
pub struct Authorization {
    names: BTreeSet<String>,
    headers: Vec<Zeroizing<String>>,
}

impl Authorization {
    pub fn header(name: &str, value: Zeroizing<String>) -> Result<Self, Failure> {
        Self {
            names: BTreeSet::new(),
            headers: Vec::new(),
        }
        .with_header(name, value)
    }

    pub fn with_header(mut self, name: &str, value: Zeroizing<String>) -> Result<Self, Failure> {
        let lower = name.to_ascii_lowercase();
        if lower.is_empty()
            || !lower
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || matches!(
                lower.as_str(),
                "host"
                    | "content-length"
                    | "content-type"
                    | "transfer-encoding"
                    | "connection"
                    | "upgrade"
                    | "expect"
                    | "te"
                    | "trailer"
                    | "accept"
                    | "accept-encoding"
                    | "cookie"
                    | "set-cookie"
            )
            || lower.starts_with("proxy-")
            || value.is_empty()
            || !value.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
            || !self.names.insert(lower.clone())
        {
            return Err(fail("invalid or duplicate authorization header"));
        }
        self.headers
            .push(Zeroizing::new(format!("{lower}: {}", value.as_str())));
        Ok(self)
    }

    pub fn into_headers(self) -> Vec<Zeroizing<String>> {
        self.headers
    }
}

/// A request destination resolved within the bound connection. Only the
/// selected account can create this object; callers cannot replace its URL
/// or credential source. Trusted in-process code is not a security sandbox.
#[derive(Clone)]
pub struct RequestTarget {
    url: Url,
    auth: Arc<dyn RequestAuthentication>,
    credential: Option<Arc<dyn SecretSource>>,
    active: Arc<AtomicBool>,
    lease: ProviderLease,
}

impl RequestTarget {
    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    pub fn authorize(&self) -> Result<Authorization, Failure> {
        require_active(&self.active)?;
        let authorization = self
            .auth
            .authorize(&self.url, self.credential.as_deref())
            .map_err(|error| error.with_lease(self.lease.clone()))?;
        require_active(&self.active)?;
        Ok(authorization)
    }
}

/// Narrow authority for a single host-selected account and endpoint.
/// Protocol and discovery code never receive the raw SecretSource.
#[derive(Clone)]
pub struct RequestAuthority {
    endpoint: Endpoint,
    auth: Arc<dyn RequestAuthentication>,
    credential: Option<Arc<dyn SecretSource>>,
    active: Arc<AtomicBool>,
    lease: ProviderLease,
}

impl RequestAuthority {
    pub fn target(&self, relative: &str) -> Result<RequestTarget, Failure> {
        require_active(&self.active)?;
        Ok(RequestTarget {
            url: self.endpoint.resolve(relative)?,
            auth: self.auth.clone(),
            credential: self.credential.clone(),
            active: self.active.clone(),
            lease: self.lease.clone(),
        })
    }
}

/// Inputs for one selected model contribution. Host-selected credentials and
/// tool codecs are independent of provider identity.
pub struct ModelBuild {
    pub provider: String,
    pub model: String,
    pub authority: RequestAuthority,
    pub codecs: Codecs,
    pub limits: Limits,
}

pub trait ModelProtocol: Send + Sync {
    fn id(&self) -> &str;
    fn model(&self, build: ModelBuild) -> Result<Model, Failure>;

    fn default_discovery(&self) -> Option<Arc<dyn ModelDiscovery>> {
        None
    }
}

pub struct ObservationContext<'a> {
    pub authority: &'a RequestAuthority,
    pub limits: Limits,
    pub cancelled: &'a dyn Fn() -> bool,
}

/// A current observation of a credential at a provider-owned endpoint.
/// Acceptance is neither proof of model entitlement nor a durable login state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialVerification {
    Accepted,
    Rejected,
    Unsupported,
}

pub trait CredentialVerifier: Send + Sync {
    fn verify(&self, context: ObservationContext<'_>) -> Result<CredentialVerification, Failure>;
}

/// A label is for display only. Always use the exact provider ID for
/// selection, persistence, authorization checks and inference.
pub struct ModelListing {
    pub id: String,
    pub label: Option<String>,
}

impl From<String> for ModelListing {
    fn from(id: String) -> Self {
        Self { id, label: None }
    }
}

/// Catalog observations are not executable offers or proof of login.
pub trait ModelDiscovery: Send + Sync {
    fn discover(&self, context: ObservationContext<'_>) -> Result<Vec<String>, Failure>;

    /// Providers can return display names from the same observation without
    /// a second request or a cache shared between accounts.
    fn listings(&self, context: ObservationContext<'_>) -> Result<Vec<ModelListing>, Failure> {
        Ok(self
            .discover(context)?
            .into_iter()
            .map(ModelListing::from)
            .collect())
    }
}

pub struct ModelCatalog {
    pub plugin: String,
    pub revision: u64,
    pub provider: String,
    pub connection: String,
    pub protocol: String,
    /// Local account metadata, not a provider-verified remote identity.
    pub account: AccountIdentity,
    pub instance: InstanceId,
    pub models: Vec<String>,
    pub labels: std::collections::BTreeMap<String, String>,
}

/// A protocol offered by a plugin. Provider declarations refer to it by ID and
/// supply options, so neither side depends on the other's crate.
///
/// ```
/// # use phenix_provider::{ModelBuild, ModelProtocol, ProtocolFactory};
/// # struct Echo;
/// # impl ModelProtocol for Echo {
/// #     fn id(&self) -> &str { "echo" }
/// #     fn model(&self, _: ModelBuild) -> Result<phenix_agent::model::Model, phenix_graph::Failure> {
/// #         unimplemented!()
/// #     }
/// # }
/// // A plugin adds this to its registrar.
/// let offer = ProtocolFactory::new("echo", |_options| Ok(Echo));
/// ```
#[derive(Clone)]
pub struct ProtocolFactory {
    id: String,
    build: Arc<BuildProtocol>,
}

type BuildProtocol = dyn Fn(&Value) -> Result<Arc<dyn ModelProtocol>, Failure> + Send + Sync;

impl ProtocolFactory {
    /// `build` validates the options and must return a protocol with this ID.
    pub fn new<P: ModelProtocol + 'static>(
        id: &str,
        build: impl Fn(&Value) -> Result<P, Failure> + Send + Sync + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            build: Arc::new(move |options| Ok(Arc::new(build(options)?))),
        }
    }
}

impl Contribution for ProtocolFactory {
    const KIND: &'static str = "agent.provider-protocol";

    fn id(&self) -> &str {
        &self.id
    }
}

#[derive(Clone)]
enum ProtocolSource {
    Embedded(Arc<dyn ModelProtocol>),
    Named(Value),
}

/// A protocol used by a connection: embedded in the provider, or named and
/// resolved from the loaded plugins when the host selects the connection.
#[derive(Clone)]
pub struct ProtocolDefinition {
    id: String,
    source: ProtocolSource,
    discovery: Option<Arc<dyn ModelDiscovery>>,
}

impl ProtocolDefinition {
    pub fn new(protocol: impl ModelProtocol + 'static) -> Result<Self, Failure> {
        let id = protocol.id().to_owned();
        if !valid_id(&id) {
            return Err(fail("invalid provider protocol identity"));
        }
        Ok(Self {
            id,
            discovery: protocol.default_discovery(),
            source: ProtocolSource::Embedded(Arc::new(protocol)),
        })
    }

    /// Refer to the [`ProtocolFactory`] with this ID in any loaded plugin.
    pub fn named(id: &str, options: Value) -> Result<Self, Failure> {
        if !valid_id(id) {
            return Err(fail("invalid provider protocol identity"));
        }
        Ok(Self {
            id: id.into(),
            source: ProtocolSource::Named(options),
            discovery: None,
        })
    }

    pub fn with_discovery(mut self, discovery: impl ModelDiscovery + 'static) -> Self {
        self.discovery = Some(Arc::new(discovery));
        self
    }

    fn resolve(
        &self,
        plugins: &PluginSet,
        leases: &mut Vec<ContributionHandle<ProtocolFactory>>,
    ) -> Result<ResolvedProtocol, Failure> {
        let id = &self.id;
        let (protocol, discovery) = match &self.source {
            ProtocolSource::Embedded(protocol) => (protocol.clone(), None),
            ProtocolSource::Named(options) => {
                let mut offers = plugins
                    .snapshots()
                    .filter_map(|snapshot| snapshot.get::<ProtocolFactory>(id));
                let offer = offers
                    .next()
                    .ok_or_else(|| fail(&format!("no loaded plugin offers protocol {id:?}")))?;
                if offers.next().is_some() {
                    return Err(fail(&format!("several plugins offer protocol {id:?}")));
                }
                let lease = Arc::new(offer.clone());
                let protocol = (offer.build)(options).map_err(|error| error.with_lease(lease))?;
                if protocol.id() != id {
                    return Err(fail(&format!("plugin built a protocol other than {id:?}")));
                }
                leases.push(offer);
                let discovery = protocol.default_discovery();
                (protocol, discovery)
            }
        };
        Ok(ResolvedProtocol {
            id: id.clone(),
            protocol,
            discovery: self.discovery.clone().or(discovery),
        })
    }
}

#[derive(Clone)]
struct ResolvedProtocol {
    id: String,
    protocol: Arc<dyn ModelProtocol>,
    discovery: Option<Arc<dyn ModelDiscovery>>,
}

#[derive(Clone)]
pub struct ConnectionDefinition {
    id: String,
    endpoint: Endpoint,
    auth: Arc<dyn RequestAuthentication>,
    verifier: Option<Arc<dyn CredentialVerifier>>,
    usage: Option<Arc<dyn UsageReporter>>,
    protocols: Vec<ProtocolDefinition>,
}

impl ConnectionDefinition {
    pub fn new(
        id: &str,
        endpoint: Endpoint,
        auth: impl RequestAuthentication + 'static,
        protocols: Vec<ProtocolDefinition>,
    ) -> Result<Self, Failure> {
        let mut ids = BTreeSet::new();
        if !valid_id(id)
            || protocols.is_empty()
            || protocols.iter().any(|protocol| !ids.insert(&protocol.id))
        {
            return Err(fail("invalid or duplicate connection protocol"));
        }
        Ok(Self {
            id: id.into(),
            endpoint,
            auth: Arc::new(auth),
            verifier: None,
            usage: None,
            protocols,
        })
    }

    pub fn with_verifier(mut self, verifier: impl CredentialVerifier + 'static) -> Self {
        self.verifier = Some(Arc::new(verifier));
        self
    }

    /// Opt in to usage reports. See [`ProviderInstance::usage`].
    pub fn with_usage(mut self, reporter: impl UsageReporter + 'static) -> Self {
        self.usage = Some(Arc::new(reporter));
        self
    }
}

/// A declaration, not a loaded plugin instance or an authority token.
#[derive(Clone)]
pub struct ProviderDefinition {
    id: String,
    connections: Vec<ConnectionDefinition>,
}

impl ProviderDefinition {
    pub fn new(id: &str, connections: Vec<ConnectionDefinition>) -> Result<Self, Failure> {
        let mut ids = BTreeSet::new();
        if !valid_id(id)
            || connections.is_empty()
            || connections
                .iter()
                .any(|connection| !ids.insert(&connection.id))
        {
            return Err(fail("invalid or duplicate provider connection"));
        }
        Ok(Self {
            id: id.into(),
            connections,
        })
    }

    /// Common authoring path; the host still explicitly selects the connection
    /// and protocol when instantiating the provider.
    pub fn single(
        id: &str,
        endpoint: Endpoint,
        auth: impl RequestAuthentication + 'static,
        protocol: impl ModelProtocol + 'static,
    ) -> Result<Self, Failure> {
        Self::new(
            id,
            vec![ConnectionDefinition::new(
                "api",
                endpoint,
                auth,
                vec![ProtocolDefinition::new(protocol)?],
            )?],
        )
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Declared connection identities, independent of account state.
    pub fn connection_ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.connections
            .iter()
            .map(|connection| connection.id.as_str())
    }
}

impl Contribution for ProviderDefinition {
    const KIND: &'static str = "agent.provider-definition";

    fn id(&self) -> &str {
        &self.id
    }
}

impl PluginInstance for ProviderDefinition {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), phenix_plugin::Failure> {
        registrar.add(self.clone())
    }
}

/// Keeps the provider's revision and those of its named protocols alive.
struct Revisions {
    provider: ContributionHandle<ProviderDefinition>,
    protocols: Vec<ContributionHandle<ProtocolFactory>>,
}

type ProviderLease = Arc<Revisions>;

/// Durable local account identity chosen by the host. A caller may restore
/// this ID from its own persisted account metadata. It grants no authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AccountId(Uuid);

impl AccountId {
    pub fn generate() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    pub fn as_uuid(self) -> Uuid {
        self.0
    }

    pub fn parse(id: &str) -> Result<Self, Failure> {
        Uuid::parse_str(id)
            .map(Self)
            .map_err(|_| fail("invalid account identity"))
    }
}

/// Optional UI metadata. Names do not participate in credential binding.
#[derive(Clone, Debug)]
pub struct AccountIdentity {
    pub id: AccountId,
    pub label: Option<String>,
}

/// Identity of one local authorization grant. Clones retain it; new grants
/// get distinct IDs, including grants for the same account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InstanceId(Uuid);

impl InstanceId {
    pub fn as_uuid(self) -> Uuid {
        self.0
    }
}

/// Host-selected factory for one connection of an exact loaded definition.
/// No credentials or account state live in the factory.
#[derive(Clone)]
pub struct ProviderFactory {
    plugin: String,
    revision: u64,
    provider: String,
    connection: ConnectionDefinition,
    protocols: Vec<ResolvedProtocol>,
    lease: ProviderLease,
}

impl ProviderFactory {
    /// Resolve only committed contributions from the host's live plugin set.
    /// Fails if a protocol named by the connection has no single offer.
    pub fn select(
        plugins: &PluginSet,
        plugin: &str,
        provider: &str,
        connection: &str,
    ) -> Result<Self, Failure> {
        let snapshot = plugins
            .snapshots()
            .find(|snapshot| snapshot.name() == plugin)
            .ok_or_else(|| fail("provider plugin is not loaded"))?;
        let definition = snapshot
            .get::<ProviderDefinition>(provider)
            .ok_or_else(|| fail("provider contribution is not loaded"))?;
        let connection = definition
            .connections
            .iter()
            .find(|candidate| candidate.id == connection)
            .ok_or_else(|| fail("unknown provider connection"))?
            .clone();
        let mut leases = Vec::new();
        let protocols = connection
            .protocols
            .iter()
            .map(|protocol| protocol.resolve(plugins, &mut leases))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            plugin: plugin.into(),
            revision: snapshot.revision(),
            provider: provider.into(),
            connection,
            protocols,
            lease: Arc::new(Revisions {
                provider: definition,
                protocols: leases,
            }),
        })
    }

    fn require_current(&self, plugins: &PluginSet) -> Result<(), Failure> {
        let loaded = |revision: &Arc<()>| {
            plugins
                .snapshots()
                .any(|snapshot| Arc::ptr_eq(snapshot.revision_identity(), revision))
        };
        if loaded(self.lease.provider.revision_identity())
            && self
                .lease
                .protocols
                .iter()
                .all(|protocol| loaded(protocol.revision_identity()))
        {
            Ok(())
        } else {
            Err(fail(
                "provider selection is stale or belongs to another host",
            ))
        }
    }

    /// Protocols declared by this exact selected connection.
    pub fn protocol_ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.connection
            .protocols
            .iter()
            .map(|protocol| protocol.id.as_str())
    }

    /// Whether this connection requires a secret, not whether one is stored.
    pub fn requires_credential(&self) -> bool {
        self.connection.auth.requires_credential()
    }

    /// Whether a provider-owned remote verification operation is declared.
    /// This does not imply that any account is authenticated.
    pub fn supports_credential_verification(&self) -> bool {
        self.connection.verifier.is_some()
    }

    /// Whether this connection opted in to usage reports.
    pub fn reports_usage(&self) -> bool {
        self.connection.usage.is_some()
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin
    }

    /// Issue one independent local authorization grant and construct its
    /// instance. This does not verify the remote identity or credential.
    /// Calling this twice creates independent grants, even for one source.
    pub fn authorize(
        &self,
        plugins: &PluginSet,
        account: AccountIdentity,
        credential: Arc<dyn SecretSource>,
    ) -> Result<ProviderInstance, Failure> {
        self.bind(plugins, account, Some(credential))
    }

    pub fn authorize_anonymous(
        &self,
        plugins: &PluginSet,
        account: AccountIdentity,
    ) -> Result<ProviderInstance, Failure> {
        self.bind(plugins, account, None)
    }

    fn bind(
        &self,
        plugins: &PluginSet,
        account: AccountIdentity,
        credential: Option<Arc<dyn SecretSource>>,
    ) -> Result<ProviderInstance, Failure> {
        self.require_current(plugins)?;
        if self.connection.auth.requires_credential() != credential.is_some() {
            return Err(fail(
                "credential source does not match provider authentication",
            ));
        }
        if account
            .label
            .as_ref()
            .is_some_and(|label| label.trim().is_empty() || label.chars().any(char::is_control))
        {
            return Err(fail("invalid account display label"));
        }
        Ok(ProviderInstance {
            factory: self.clone(),
            account,
            id: InstanceId(Uuid::new_v4()),
            authority: RequestAuthority {
                endpoint: self.connection.endpoint.clone(),
                auth: self.connection.auth.clone(),
                credential,
                active: Arc::new(AtomicBool::new(true)),
                lease: self.lease.clone(),
            },
        })
    }
}

/// A locally authorized instance, not proof of remote login. Independent
/// instances share the definition but not grants. Clones share one grant.
#[derive(Clone)]
pub struct ProviderInstance {
    factory: ProviderFactory,
    account: AccountIdentity,
    id: InstanceId,
    authority: RequestAuthority,
}

fn require_active(active: &AtomicBool) -> Result<(), Failure> {
    if active.load(Ordering::Acquire) {
        Ok(())
    } else {
        Err(fail("provider instance authorization revoked"))
    }
}

/// The native model contribution keeps its declaration revision alive even
/// when a protocol returns a model that does not retain RequestAuthority.
pub struct BoundModel {
    model: Model,
    _lease: ProviderLease,
}

impl PluginInstance for BoundModel {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), phenix_plugin::Failure> {
        self.model.contribute(registrar)
    }
}

impl ProviderInstance {
    pub fn id(&self) -> InstanceId {
        self.id
    }

    pub fn account(&self) -> &AccountIdentity {
        &self.account
    }

    pub fn plugin_id(&self) -> &str {
        self.factory.plugin_id()
    }

    /// Deny future authorization through this instance and all its clones.
    /// Does not clear a shared credential store, revoke a remote token, or
    /// cancel requests already authorized and in flight.
    pub fn revoke(&self) {
        self.authority.active.store(false, Ordering::Release);
    }

    /// Ask the provider about this exact credential without inference or
    /// implicit fallback. No observation is cached as authentication state.
    pub fn verify_credentials(
        &self,
        plugins: &PluginSet,
        limits: Limits,
        cancelled: impl Fn() -> bool,
    ) -> Result<CredentialVerification, Failure> {
        self.factory.require_current(plugins)?;
        require_active(&self.authority.active)?;
        if cancelled() {
            return Err(fail("credential verification cancelled"));
        }
        let Some(verifier) = &self.factory.connection.verifier else {
            return Ok(CredentialVerification::Unsupported);
        };
        let outcome = verifier
            .verify(ObservationContext {
                authority: &self.authority,
                limits,
                cancelled: &cancelled,
            })
            .map_err(|error| error.with_lease(self.factory.lease.clone()))?;
        if cancelled() {
            return Err(fail("credential verification cancelled"));
        }
        require_active(&self.authority.active)?;
        Ok(outcome)
    }

    /// Ask how much of its limits this account has left, without inference.
    /// `None` means that the connection does not report usage. A caller that
    /// compares accounts must treat that as unknown.
    pub fn usage(
        &self,
        plugins: &PluginSet,
        limits: Limits,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<ProviderStatus>, Failure> {
        self.factory.require_current(plugins)?;
        require_active(&self.authority.active)?;
        let Some(reporter) = &self.factory.connection.usage else {
            return Ok(None);
        };
        let windows = reporter
            .report(ObservationContext {
                authority: &self.authority,
                limits,
                cancelled: &cancelled,
            })
            .map_err(|error| error.with_lease(self.factory.lease.clone()))?;
        if cancelled() {
            return Err(fail("usage report cancelled"));
        }
        require_active(&self.authority.active)?;
        Ok(Some(ProviderStatus {
            observed_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|now| now.as_secs()),
            windows,
            ..Default::default()
        }))
    }

    fn protocol(&self, plugins: &PluginSet, id: &str) -> Result<&ResolvedProtocol, Failure> {
        self.factory.require_current(plugins)?;
        require_active(&self.authority.active)?;
        self.factory
            .protocols
            .iter()
            .find(|protocol| protocol.id == id)
            .ok_or_else(|| fail("unknown connection protocol"))
    }

    pub fn model(
        &self,
        plugins: &PluginSet,
        protocol: &str,
        model: &str,
        codecs: Codecs,
        limits: Limits,
    ) -> Result<BoundModel, Failure> {
        let protocol = self.protocol(plugins, protocol)?;
        let model = protocol
            .protocol
            .model(ModelBuild {
                provider: self.factory.provider.clone(),
                model: model.into(),
                authority: self.authority.clone(),
                codecs,
                limits,
            })
            .map_err(|error| error.with_lease(self.factory.lease.clone()))?;
        require_active(&self.authority.active)?;
        Ok(BoundModel {
            model,
            _lease: self.factory.lease.clone(),
        })
    }

    pub fn discover(
        &self,
        plugins: &PluginSet,
        protocol: &str,
        limits: Limits,
        cancelled: impl Fn() -> bool,
    ) -> Result<ModelCatalog, Failure> {
        let protocol = self.protocol(plugins, protocol)?;
        let discovery = protocol
            .discovery
            .as_ref()
            .ok_or_else(|| fail("provider has no declared model catalog"))?;
        if cancelled() {
            return Err(fail("model catalog request cancelled"));
        }
        let listings = discovery
            .listings(ObservationContext {
                authority: &self.authority,
                limits,
                cancelled: &cancelled,
            })
            .map_err(|error| error.with_lease(self.factory.lease.clone()))?;
        if cancelled() {
            return Err(fail("model catalog request cancelled"));
        }
        require_active(&self.authority.active)?;
        let mut labels = std::collections::BTreeMap::new();
        let models = listings
            .into_iter()
            .map(|listing| {
                if let Some(label) = listing.label {
                    labels.insert(listing.id.clone(), label);
                }
                listing.id
            })
            .collect();
        Ok(ModelCatalog {
            labels,
            plugin: self.factory.plugin.clone(),
            revision: self.factory.revision,
            provider: self.factory.provider.clone(),
            connection: self.factory.connection.id.clone(),
            protocol: protocol.id.clone(),
            account: self.account.clone(),
            instance: self.id,
            models,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phenix_credentials::{MemorySecret, SecretStore};
    use phenix_plugin::{PluginCatalog, PluginKey};

    fn loaded(provider: ProviderDefinition) -> (PluginSet, PluginKey<ProviderDefinition>) {
        let mut catalog = PluginCatalog::new();
        let key = catalog.register("provider.custom", Ok).unwrap();
        let mut plugins = catalog.instance();
        plugins.load(&key, provider).unwrap();
        (plugins, key)
    }

    fn select(plugins: &PluginSet) -> ProviderFactory {
        ProviderFactory::select(plugins, "provider.custom", "custom", "api").unwrap()
    }

    fn account(label: &str) -> AccountIdentity {
        AccountIdentity {
            id: AccountId::generate(),
            label: Some(label.into()),
        }
    }

    struct Fixture;

    impl ModelProtocol for Fixture {
        fn id(&self) -> &str {
            "fixture"
        }

        fn model(&self, _: ModelBuild) -> Result<Model, Failure> {
            Err(fail("fixture does not perform inference"))
        }
    }

    struct Alternate;

    impl ModelProtocol for Alternate {
        fn id(&self) -> &str {
            "alternate"
        }

        fn model(&self, _: ModelBuild) -> Result<Model, Failure> {
            Err(fail("fixture does not perform inference"))
        }
    }

    struct Catalog;

    impl ModelDiscovery for Catalog {
        fn discover(&self, context: ObservationContext<'_>) -> Result<Vec<String>, Failure> {
            let target = context.authority.target("models")?;
            assert_eq!(target.url(), "https://example.org/v1/models");
            assert_eq!(
                target.authorize()?.into_headers()[0].as_str(),
                "authorization: Bearer fixture"
            );
            Ok(vec!["observed".into()])
        }
    }

    struct Verify;

    impl CredentialVerifier for Verify {
        fn verify(
            &self,
            context: ObservationContext<'_>,
        ) -> Result<CredentialVerification, Failure> {
            let target = context.authority.target("key")?;
            let headers = target.authorize()?.into_headers();
            Ok(if headers[0].as_str() == "authorization: Bearer fixture" {
                CredentialVerification::Accepted
            } else {
                CredentialVerification::Rejected
            })
        }
    }

    #[test]
    fn credential_verification_is_explicit_and_account_scoped() {
        let connection = ConnectionDefinition::new(
            "api",
            Endpoint::new("https://example.org/v1").unwrap(),
            ApiKey::bearer(),
            vec![ProtocolDefinition::new(Fixture).unwrap()],
        )
        .unwrap()
        .with_verifier(Verify);
        let definition = ProviderDefinition::new("custom", vec![connection]).unwrap();
        let (plugins, _) = loaded(definition);
        let factory = select(&plugins);
        let secret = Arc::new(MemorySecret::new(Zeroizing::new("fixture".into())));
        let instance = factory
            .authorize(&plugins, account("local"), secret.clone())
            .unwrap();
        let verify = || instance.verify_credentials(&plugins, Limits::default(), || false);
        // Without an opted-in reporter, usage is unknown and nothing is asked.
        let usage = || instance.usage(&plugins, Limits::default(), || false);
        assert_eq!(usage().unwrap(), None);
        assert_eq!(verify().unwrap(), CredentialVerification::Accepted);
        secret.save(Zeroizing::new("other".into())).unwrap();
        assert_eq!(verify().unwrap(), CredentialVerification::Rejected);
        assert!(
            instance
                .verify_credentials(&plugins, Limits::default(), || true)
                .is_err()
        );
        instance.revoke();
        assert!(verify().is_err());
    }

    #[test]
    fn anonymous_grants_never_fall_back_or_receive_secrets() {
        let anonymous = ProviderDefinition::single(
            "custom",
            Endpoint::new("https://example.org/v1").unwrap(),
            Anonymous,
            Fixture,
        )
        .unwrap();
        let (plugins, _) = loaded(anonymous);
        let factory = select(&plugins);
        let secret = Arc::new(MemorySecret::new(Zeroizing::new("fixture".into())));
        assert!(
            factory
                .authorize(&plugins, account("secret"), secret)
                .is_err()
        );
        let instance = factory
            .authorize_anonymous(&plugins, account("anonymous"))
            .unwrap();
        let target = instance.authority.target("models").unwrap();
        assert!(target.authorize().unwrap().into_headers().is_empty());
        instance.revoke();
        assert!(target.authorize().is_err());

        let key_required = ProviderDefinition::single(
            "custom",
            Endpoint::new("https://example.org/v1").unwrap(),
            ApiKey::bearer(),
            Fixture,
        )
        .unwrap();
        let (plugins, _) = loaded(key_required);
        assert!(
            select(&plugins)
                .authorize_anonymous(&plugins, account("anonymous"))
                .is_err()
        );
    }

    #[test]
    fn endpoint_routes_cannot_escape_the_declared_base() {
        let endpoint = Endpoint::new("https://example.org/v1").unwrap();
        assert_eq!(
            endpoint.route("chat/completions").unwrap(),
            "https://example.org/v1/chat/completions"
        );
        for route in [
            "//evil.org",
            "../models",
            "%2e%2e/models",
            "models?secret",
            "/models",
        ] {
            assert!(endpoint.route(route).is_err());
        }
        for base in [
            "http://example.org",
            "https://user@example.org",
            "https://example.org?q=x",
        ] {
            assert!(Endpoint::new(base).is_err());
        }
    }

    #[test]
    fn explicit_credentials_rotate_and_invalid_headers_are_rejected() {
        let key = MemorySecret::new(Zeroizing::new("first".into()));
        let auth = ApiKey::header("X-API-Key").unwrap();
        let target = Url::parse("https://example.org").unwrap();
        assert_eq!(
            auth.authorize(&target, Some(&key)).unwrap().into_headers()[0].as_str(),
            "x-api-key: first"
        );
        key.save(Zeroizing::new("second".into())).unwrap();
        assert_eq!(
            auth.authorize(&target, Some(&key)).unwrap().into_headers()[0].as_str(),
            "x-api-key: second"
        );
        assert!(ApiKey::header("Host").is_err());
        key.save(Zeroizing::new("x\r\ny".into())).unwrap();
        assert!(auth.authorize(&target, Some(&key)).is_err());
        key.clear().unwrap();
        assert!(auth.authorize(&target, Some(&key)).is_err());
    }

    #[test]
    fn bound_targets_deny_route_escape_before_secret_access() {
        let provider = ProviderDefinition::single(
            "custom",
            Endpoint::new("https://example.org/v1").unwrap(),
            ApiKey::bearer(),
            Fixture,
        )
        .unwrap();
        let (plugins, _) = loaded(provider);
        let selected = select(&plugins);
        let first = Arc::new(MemorySecret::new(Zeroizing::new("first".into())));
        let second = Arc::new(MemorySecret::new(Zeroizing::new("second".into())));
        let personal = account("Personal");
        let a = selected
            .authorize(&plugins, personal.clone(), first.clone())
            .unwrap();
        let b = selected
            .authorize(&plugins, account("Personal"), second)
            .unwrap();
        assert_ne!(a.account().id, b.account().id);
        assert_ne!(a.id(), b.id());
        assert_eq!(
            a.verify_credentials(&plugins, Limits::default(), || false)
                .unwrap(),
            CredentialVerification::Unsupported
        );
        for route in ["../other", "//evil.org", "https://evil.org"] {
            assert!(a.authority.target(route).is_err());
        }
        let a_target = a.authority.target("models").unwrap();
        let b_target = b.authority.target("models").unwrap();
        assert_eq!(
            a_target.authorize().unwrap().into_headers()[0].as_str(),
            "authorization: Bearer first"
        );
        assert_eq!(
            b_target.authorize().unwrap().into_headers()[0].as_str(),
            "authorization: Bearer second"
        );
        let a_clone = a.clone();
        assert_eq!(a.id(), a_clone.id());
        let same_source = selected
            .authorize(&plugins, personal, first.clone())
            .unwrap();
        assert_eq!(a.account().id, same_source.account().id);
        assert_ne!(a.id(), same_source.id());
        a.revoke();
        assert!(a_target.authorize().is_err());
        assert!(a_clone.authority.target("models").is_err());
        assert!(b_target.authorize().is_ok());
        let target = same_source.authority.target("models").unwrap();
        assert!(target.authorize().is_ok());
        first.clear().unwrap();
        assert!(target.authorize().is_err());
        assert!(b_target.authorize().is_ok());
    }

    #[test]
    fn stale_and_foreign_revisions_cannot_issue_new_grants() {
        let declaration = || {
            ProviderDefinition::single(
                "custom",
                Endpoint::new("https://example.org/v1").unwrap(),
                ApiKey::bearer(),
                Fixture,
            )
            .unwrap()
        };
        let (mut plugins, key) = loaded(declaration());
        let selected = select(&plugins);
        let secret = Arc::new(MemorySecret::new(Zeroizing::new("fixture".into())));
        let bound = selected
            .authorize(&plugins, account("local"), secret.clone())
            .unwrap();
        let (foreign, _) = loaded(declaration());
        assert!(
            selected
                .authorize(&foreign, account("local"), secret.clone())
                .is_err()
        );
        plugins.reload(&key, declaration()).unwrap();
        assert!(
            selected
                .authorize(&plugins, account("local"), secret.clone())
                .is_err()
        );
        let failure = bound
            .model(
                &plugins,
                "fixture",
                "model",
                Codecs::new(),
                Limits::default(),
            )
            .err()
            .expect("stale revision must fail before invoking model protocol");
        assert_eq!(
            failure.summary(),
            "provider selection is stale or belongs to another host"
        );
        assert!(
            select(&plugins)
                .authorize(&plugins, account("local"), secret)
                .is_ok()
        );
        plugins.unload(&key).unwrap();
        assert!(ProviderFactory::select(&plugins, "provider.custom", "custom", "api").is_err());
    }

    #[test]
    fn named_protocols_are_resolved_from_loaded_plugins() {
        struct Offers;
        impl PluginInstance for Offers {
            fn contribute(&self, registrar: &mut Registrar) -> Result<(), phenix_plugin::Failure> {
                registrar.add(ProtocolFactory::new("fixture", |options| {
                    if options["valid"] == true {
                        Ok(Fixture)
                    } else {
                        Err(fail("bad options"))
                    }
                }))?;
                registrar.add(ProtocolFactory::new("mismatch", |_| Ok(Fixture)))
            }
        }
        let provider = |protocol: &str, valid: bool| {
            let options = serde_json::json!({ "valid": valid });
            let connection = ConnectionDefinition::new(
                "api",
                Endpoint::new("https://example.org/v1").unwrap(),
                Anonymous,
                vec![ProtocolDefinition::named(protocol, options).unwrap()],
            )
            .unwrap();
            ProviderDefinition::new("custom", vec![connection]).unwrap()
        };
        let mut catalog = PluginCatalog::new();
        let custom = catalog.register("provider.custom", Ok).unwrap();
        let first = catalog.register("first", |()| Ok(Offers)).unwrap();
        let second = catalog.register("second", |()| Ok(Offers)).unwrap();
        let mut plugins = catalog.instance();
        let error = |plugins: &PluginSet| {
            ProviderFactory::select(plugins, "provider.custom", "custom", "api")
                .err()
                .unwrap()
                .summary()
                .to_owned()
        };

        // The provider loads first: resolution does not depend on order.
        plugins.load(&custom, provider("fixture", true)).unwrap();
        assert_eq!(
            error(&plugins),
            r#"no loaded plugin offers protocol "fixture""#
        );
        plugins.load(&first, ()).unwrap();
        let selected = select(&plugins);
        assert_eq!(selected.protocol_ids().collect::<Vec<_>>(), ["fixture"]);
        assert!(selected.authorize_anonymous(&plugins, account("a")).is_ok());

        plugins.load(&second, ()).unwrap();
        assert_eq!(
            error(&plugins),
            r#"several plugins offer protocol "fixture""#
        );
        plugins.unload(&second).unwrap();

        // Replacing the protocol plugin invalidates earlier selections.
        plugins.reload(&first, ()).unwrap();
        assert!(
            selected
                .authorize_anonymous(&plugins, account("a"))
                .is_err()
        );

        plugins.reload(&custom, provider("fixture", false)).unwrap();
        assert_eq!(error(&plugins), "bad options");
        plugins.reload(&custom, provider("mismatch", true)).unwrap();
        assert_eq!(
            error(&plugins),
            r#"plugin built a protocol other than "mismatch""#
        );
    }

    #[test]
    fn authorization_rejects_routing_and_header_injection() {
        for name in ["Host", "Content-Length", "Proxy-Authorization", "bad:name"] {
            assert!(Authorization::header(name, Zeroizing::new("value".into())).is_err());
        }
        assert!(Authorization::header("x-key", Zeroizing::new("a\r\nb".into())).is_err());
        let authorization = Authorization::header("x-key", Zeroizing::new("a".into())).unwrap();
        assert!(
            authorization
                .with_header("X-Key", Zeroizing::new("b".into()))
                .is_err()
        );
    }

    #[test]
    fn selection_is_exact_and_discovery_is_independently_replaceable() {
        let connection = || {
            ConnectionDefinition::new(
                "api",
                Endpoint::new("https://example.org/v1").unwrap(),
                ApiKey::bearer(),
                vec![
                    ProtocolDefinition::new(Fixture)
                        .unwrap()
                        .with_discovery(Catalog),
                    ProtocolDefinition::new(Alternate)
                        .unwrap()
                        .with_discovery(Catalog),
                ],
            )
            .unwrap()
        };
        assert!(ProviderDefinition::new("custom", vec![connection(), connection()]).is_err());
        let provider = ProviderDefinition::new("custom", vec![connection()]).unwrap();
        let (plugins, _) = loaded(provider);
        assert!(ProviderFactory::select(&plugins, "provider.custom", "custom", "missing").is_err());
        let selected = select(&plugins);
        let credential = Arc::new(MemorySecret::new(Zeroizing::new("fixture".into())));
        assert!(
            selected
                .authorize(&plugins, account(""), credential.clone())
                .is_err()
        );
        let bound = selected
            .authorize(&plugins, account("personal"), credential)
            .unwrap();
        assert!(
            bound
                .discover(&plugins, "missing", Limits::default(), || false)
                .is_err()
        );
        let catalog = bound
            .discover(&plugins, "fixture", Limits::default(), || false)
            .unwrap();
        assert_eq!(catalog.plugin, "provider.custom");
        assert_eq!(catalog.revision, 1);
        assert_eq!(catalog.provider, "custom");
        assert_eq!(catalog.connection, "api");
        assert_eq!(catalog.protocol, "fixture");
        assert_eq!(catalog.account.label.as_deref(), Some("personal"));
        assert_eq!(catalog.account.id, bound.account().id);
        assert_eq!(catalog.instance, bound.id());
        assert_eq!(catalog.models, vec!["observed".to_owned()]);
        assert!(catalog.labels.is_empty());
        let alternate = bound
            .discover(&plugins, "alternate", Limits::default(), || false)
            .unwrap();
        assert_eq!(alternate.protocol, "alternate");
        assert_eq!(alternate.account.id, catalog.account.id);
        assert_eq!(alternate.instance, catalog.instance);
        assert_eq!(alternate.models, catalog.models);
        assert!(
            bound
                .discover(&plugins, "fixture", Limits::default(), || true)
                .is_err()
        );
    }
}
