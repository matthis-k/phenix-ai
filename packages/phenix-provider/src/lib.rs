//! Provider authoring: the selected protocol creates an ordinary Model plugin.
//! No second runtime, credential registry or agent loop.
use phenix_agent::model::{Model, context::ContextSource};
use phenix_credentials::SecretSource;
use phenix_graph::Failure;
use phenix_provider_json::Codecs;
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use url::Url;
use zeroize::Zeroizing;

fn fail(message: &str) -> Failure {
    Failure::application_message(message)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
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
    fn authorize(
        &self,
        target: &Url,
        credential: &dyn SecretSource,
    ) -> Result<Authorization, Failure>;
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
        credential: &dyn SecretSource,
    ) -> Result<Authorization, Failure> {
        let key = credential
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
    credential: Arc<dyn SecretSource>,
}

impl RequestTarget {
    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    pub fn authorize(&self) -> Result<Authorization, Failure> {
        self.auth.authorize(&self.url, self.credential.as_ref())
    }
}

/// Narrow authority for a single host-selected account and endpoint.
/// Protocol and discovery code never receive the raw SecretSource.
#[derive(Clone)]
pub struct RequestAuthority {
    endpoint: Endpoint,
    auth: Arc<dyn RequestAuthentication>,
    credential: Arc<dyn SecretSource>,
}

impl RequestAuthority {
    pub fn target(&self, relative: &str) -> Result<RequestTarget, Failure> {
        Ok(RequestTarget {
            url: self.endpoint.resolve(relative)?,
            auth: self.auth.clone(),
            credential: self.credential.clone(),
        })
    }
}

/// Inputs for one selected model contribution. Host-selected credentials and
/// tool codecs are independent of provider identity.
pub struct ModelBuild {
    pub provider: String,
    pub model: String,
    pub authority: RequestAuthority,
    pub context: ContextSource,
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

pub struct DiscoveryContext<'a> {
    pub authority: &'a RequestAuthority,
    pub limits: Limits,
    pub cancelled: &'a dyn Fn() -> bool,
}

/// Catalog observations are not executable offers or proof of login.
pub trait ModelDiscovery: Send + Sync {
    fn discover(&self, context: DiscoveryContext<'_>) -> Result<Vec<String>, Failure>;
}

pub struct ModelCatalog {
    pub provider: String,
    pub connection: String,
    pub protocol: String,
    /// Local account label, not a provider-verified remote identity.
    pub account: String,
    pub models: Vec<String>,
}

#[derive(Clone)]
pub struct ProtocolDefinition {
    id: String,
    protocol: Arc<dyn ModelProtocol>,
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
            protocol: Arc::new(protocol),
        })
    }

    pub fn with_discovery(mut self, discovery: impl ModelDiscovery + 'static) -> Self {
        self.discovery = Some(Arc::new(discovery));
        self
    }
}

pub struct ConnectionDefinition {
    id: String,
    endpoint: Endpoint,
    auth: Arc<dyn RequestAuthentication>,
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
            protocols,
        })
    }
}

/// A declaration, not a loaded plugin instance or an authority token.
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

    pub fn select(&self, connection: &str, protocol: &str) -> Result<SelectedProvider, Failure> {
        let selected = self
            .connections
            .iter()
            .find(|candidate| candidate.id == connection)
            .ok_or_else(|| fail("unknown provider connection"))?;
        let protocol = selected
            .protocols
            .iter()
            .find(|candidate| candidate.id == protocol)
            .ok_or_else(|| fail("unknown connection protocol"))?;
        Ok(SelectedProvider {
            provider: self.id.clone(),
            connection: selected.id.clone(),
            endpoint: selected.endpoint.clone(),
            auth: selected.auth.clone(),
            protocol: protocol.clone(),
        })
    }
}

/// Host-selected description without credential authority.
#[derive(Clone)]
pub struct SelectedProvider {
    provider: String,
    connection: String,
    endpoint: Endpoint,
    auth: Arc<dyn RequestAuthentication>,
    protocol: ProtocolDefinition,
}

impl SelectedProvider {
    /// Explicit host grant. The label identifies a local account slot, not a
    /// verified remote identity. No credentials are loaded during binding.
    pub fn bind_account(
        &self,
        account: &str,
        credential: Arc<dyn SecretSource>,
    ) -> Result<AccountBinding, Failure> {
        if account.trim().is_empty() || account.chars().any(char::is_control) {
            return Err(fail("invalid local account identity"));
        }
        Ok(AccountBinding {
            selection: self.clone(),
            account: account.into(),
            authority: RequestAuthority {
                endpoint: self.endpoint.clone(),
                auth: self.auth.clone(),
                credential,
            },
        })
    }
}

/// Opaque host-bound account. It cannot be reused with a different provider,
/// connection, protocol or credential without an explicit new host grant.
/// This is a local authority binding, not proof of remote authentication.
#[derive(Clone)]
pub struct AccountBinding {
    selection: SelectedProvider,
    account: String,
    authority: RequestAuthority,
}

impl AccountBinding {
    pub fn model(
        &self,
        model: &str,
        context: impl Into<ContextSource>,
        codecs: Codecs,
        limits: Limits,
    ) -> Result<Model, Failure> {
        self.selection.protocol.protocol.model(ModelBuild {
            provider: self.selection.provider.clone(),
            model: model.into(),
            authority: self.authority.clone(),
            context: context.into(),
            codecs,
            limits,
        })
    }

    pub fn discover(
        &self,
        limits: Limits,
        cancelled: impl Fn() -> bool,
    ) -> Result<ModelCatalog, Failure> {
        let discovery = self
            .selection
            .protocol
            .discovery
            .as_ref()
            .ok_or_else(|| fail("provider has no declared model catalog"))?;
        if cancelled() {
            return Err(fail("model catalog request cancelled"));
        }
        let models = discovery.discover(DiscoveryContext {
            authority: &self.authority,
            limits,
            cancelled: &cancelled,
        })?;
        if cancelled() {
            return Err(fail("model catalog request cancelled"));
        }
        Ok(ModelCatalog {
            provider: self.selection.provider.clone(),
            connection: self.selection.connection.clone(),
            protocol: self.selection.protocol.id.clone(),
            account: self.account.clone(),
            models,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phenix_credentials::{MemorySecret, SecretStore};

    struct Fixture;

    impl ModelProtocol for Fixture {
        fn id(&self) -> &str {
            "fixture"
        }

        fn model(&self, _: ModelBuild) -> Result<Model, Failure> {
            Err(fail("fixture does not perform inference"))
        }
    }

    struct Catalog;

    impl ModelDiscovery for Catalog {
        fn discover(&self, context: DiscoveryContext<'_>) -> Result<Vec<String>, Failure> {
            let target = context.authority.target("models")?;
            assert_eq!(target.url(), "https://example.org/v1/models");
            assert_eq!(
                target.authorize()?.into_headers()[0].as_str(),
                "authorization: Bearer fixture"
            );
            Ok(vec!["observed".into()])
        }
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
            auth.authorize(&target, &key).unwrap().into_headers()[0].as_str(),
            "x-api-key: first"
        );
        key.save(Zeroizing::new("second".into())).unwrap();
        assert_eq!(
            auth.authorize(&target, &key).unwrap().into_headers()[0].as_str(),
            "x-api-key: second"
        );
        assert!(ApiKey::header("Host").is_err());
        key.save(Zeroizing::new("x\r\ny".into())).unwrap();
        assert!(auth.authorize(&target, &key).is_err());
        key.clear().unwrap();
        assert!(auth.authorize(&target, &key).is_err());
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
        let selected = provider.select("api", "fixture").unwrap();
        let first = Arc::new(MemorySecret::new(Zeroizing::new("first".into())));
        let second = Arc::new(MemorySecret::new(Zeroizing::new("second".into())));
        let a = selected.bind_account("a", first.clone()).unwrap();
        let b = selected.bind_account("b", second).unwrap();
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
        first.clear().unwrap();
        assert!(a_target.authorize().is_err());
        assert!(b_target.authorize().is_ok());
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
                ],
            )
            .unwrap()
        };
        assert!(ProviderDefinition::new("custom", vec![connection(), connection()]).is_err());
        let provider = ProviderDefinition::new("custom", vec![connection()]).unwrap();
        assert!(provider.select("missing", "fixture").is_err());
        assert!(provider.select("api", "missing").is_err());
        let selected = provider.select("api", "fixture").unwrap();
        let credential = Arc::new(MemorySecret::new(Zeroizing::new("fixture".into())));
        assert!(selected.bind_account("", credential.clone()).is_err());
        let bound = selected.bind_account("personal", credential).unwrap();
        let catalog = bound.discover(Limits::default(), || false).unwrap();
        assert_eq!(catalog.provider, "custom");
        assert_eq!(catalog.connection, "api");
        assert_eq!(catalog.protocol, "fixture");
        assert_eq!(catalog.account, "personal");
        assert_eq!(catalog.models, vec!["observed".to_owned()]);
        assert!(bound.discover(Limits::default(), || true).is_err());
    }
}
