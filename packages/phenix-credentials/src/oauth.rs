//! OAuth 2.0 public-client authorization code + PKCE, delegated to oauth2.
//! The host owns the browser, callback listener and HTTP transport policy.
//! Never use an API key as an OAuth client secret.
use crate::{SecretError, SecretSource, SecretStore};
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, CsrfToken, EndpointNotSet, EndpointSet,
    PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, RefreshToken, Scope, SyncHttpClient,
    TokenResponse, TokenUrl,
    basic::{BasicClient, BasicTokenResponse, BasicTokenType},
};
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use zeroize::{Zeroize, Zeroizing};

mod loopback;
mod transport;
pub use loopback::LoopbackLogin;
pub use transport::TokenHttp;

type Client = BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Binding {
    client_id: String,
    authorization_url: String,
    token_url: String,
    scopes: Vec<String>,
}

#[derive(Clone)]
pub struct OAuthClient {
    client: Client,
    scopes: Vec<Scope>,
    binding: Binding,
}

impl OAuthClient {
    /// Native public clients use an explicit HTTPS authorization/token endpoint
    /// and a numeric loopback HTTP redirect, or an explicit HTTPS redirect.
    pub fn new(
        client_id: String,
        authorization_url: String,
        token_url: String,
        redirect_url: String,
        scopes: Vec<String>,
    ) -> Result<Self, SecretError> {
        let invalid = SecretError::InvalidOAuthConfiguration;
        let auth = AuthUrl::new(authorization_url).map_err(|_| invalid)?;
        let token = TokenUrl::new(token_url).map_err(|_| invalid)?;
        let redirect = RedirectUrl::new(redirect_url).map_err(|_| invalid)?;
        if client_id.is_empty()
            || [auth.url(), token.url()].iter().any(|url| {
                url.scheme() != "https"
                    || url.host_str().is_none()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.fragment().is_some()
            })
        {
            return Err(invalid);
        }
        let url = redirect.url();
        let loopback = url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
            && url.port().is_some();
        if !(loopback || url.scheme() == "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.query().is_some()
        {
            return Err(invalid);
        }
        let mut bound_scopes = scopes.clone();
        bound_scopes.sort();
        bound_scopes.dedup();
        let binding = Binding {
            client_id: client_id.clone(),
            authorization_url: auth.url().to_string(),
            token_url: token.url().to_string(),
            scopes: bound_scopes,
        };
        let client = BasicClient::new(ClientId::new(client_id))
            .set_auth_uri(auth)
            .set_token_uri(token)
            .set_redirect_uri(redirect);
        Ok(Self {
            client,
            scopes: scopes.into_iter().map(Scope::new).collect(),
            binding,
        })
    }

    /// Restore a refreshable session from an explicitly assigned, exclusive
    /// secret slot. Never send a stored token to a different client or endpoint.
    /// Access tokens are deliberately not persisted; obtain a fresh one.
    pub fn resume<C: SyncHttpClient + Send + Sync>(
        &self,
        store: Arc<dyn SecretStore>,
        http: C,
    ) -> Result<OAuthSession<C>, SecretError> {
        let encoded = store.load()?;
        let saved: SavedRefresh =
            serde_json::from_str(&encoded).map_err(|_| SecretError::InvalidEncoding)?;
        if saved.binding != self.binding || saved.refresh.is_empty() {
            return Err(SecretError::InvalidOAuthConfiguration);
        }
        let response = self
            .client
            .exchange_refresh_token(&RefreshToken::new(saved.refresh.clone()))
            .request(&http)
            .map_err(|_| SecretError::OAuthExchangeFailed)?;
        let tokens = Tokens::new(response, Some(Zeroizing::new(saved.refresh.clone())))?;
        let session = OAuthSession {
            client: self.client.clone(),
            binding: self.binding.clone(),
            http,
            tokens: Mutex::new(Some(tokens)),
            store: None,
        };
        session.persist_to(store)
    }

    /// Open this URL in the host's browser. The pending state is single-use,
    /// client-bound and short-lived. Do not log it or its URL.
    pub fn begin(&self) -> (String, PendingLogin) {
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let (url, state) = self
            .client
            .authorize_url(CsrfToken::new_random)
            .add_scopes(self.scopes.clone())
            .set_pkce_challenge(challenge)
            .url();
        (
            url.to_string(),
            PendingLogin {
                client: self.client.clone(),
                binding: self.binding.clone(),
                state,
                verifier,
                started: Instant::now(),
            },
        )
    }
}

pub struct PendingLogin {
    client: Client,
    binding: Binding,
    state: CsrfToken,
    verifier: PkceCodeVerifier,
    started: Instant,
}

impl PendingLogin {
    /// Accept the complete callback URL from the host's browser integration.
    /// The destination, state and single code are checked before exchanging.
    /// Supply a bounded HTTPS client that refuses redirects and does not log
    /// request/response bodies, such as TokenHttp.
    pub fn finish<C: SyncHttpClient + Send + Sync>(
        self,
        callback: Zeroizing<String>,
        http: C,
    ) -> Result<OAuthSession<C>, SecretError> {
        let code = self.validate_callback(&callback)?;
        let response = self
            .client
            .exchange_code(AuthorizationCode::new(code.to_string()))
            .set_pkce_verifier(self.verifier)
            .request(&http)
            .map_err(|_| SecretError::OAuthExchangeFailed)?;
        Ok(OAuthSession {
            client: self.client,
            binding: self.binding,
            http,
            tokens: Mutex::new(Some(Tokens::new(response, None)?)),
            store: None,
        })
    }

    fn validate_callback(&self, callback: &str) -> Result<Zeroizing<String>, SecretError> {
        let invalid = SecretError::InvalidOAuthCallback;
        if self.started.elapsed() > Duration::from_secs(600) || callback.len() > 16 * 1024 {
            return Err(invalid);
        }
        let parsed = RedirectUrl::new(callback.to_owned()).map_err(|_| invalid)?;
        let url = parsed.url();
        let expected = self.client.redirect_uri().ok_or(invalid)?.url();
        let mut destination = url.clone();
        destination.set_query(None);
        if &destination != expected || url.fragment().is_some() {
            return Err(invalid);
        }
        let mut code = None;
        let mut state = None;
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "error" => return Err(invalid),
                "code" if code.is_none() && !value.is_empty() => {
                    code = Some(Zeroizing::new(value.into_owned()));
                }
                "state" if state.is_none() && !value.is_empty() => {
                    state = Some(CsrfToken::new(value.into_owned()));
                }
                "code" | "state" => return Err(invalid),
                _ => {}
            }
        }
        if state.as_ref() != Some(&self.state) {
            return Err(invalid);
        }
        code.ok_or(invalid)
    }
}

#[derive(Deserialize)]
struct SavedRefresh {
    binding: Binding,
    refresh: String,
}

impl Drop for SavedRefresh {
    fn drop(&mut self) {
        self.refresh.zeroize();
    }
}

#[derive(Serialize)]
struct RefreshRecord<'a> {
    binding: &'a Binding,
    refresh: &'a str,
}

fn save_refresh(
    store: &dyn SecretStore,
    binding: &Binding,
    tokens: &Tokens,
) -> Result<(), SecretError> {
    let refresh = tokens
        .refresh
        .as_ref()
        .filter(|token| !token.is_empty())
        .ok_or(SecretError::Unavailable)?;
    let record = RefreshRecord { binding, refresh };
    let encoded = serde_json::to_string(&record).map_err(|_| SecretError::InvalidEncoding)?;
    store.save(Zeroizing::new(encoded))
}

struct Tokens {
    access: Zeroizing<String>,
    refresh: Option<Zeroizing<String>>,
    refresh_at: Option<Instant>,
    expires_at: Option<Instant>,
    dirty: bool,
}

impl Tokens {
    fn new(
        response: BasicTokenResponse,
        previous_refresh: Option<Zeroizing<String>>,
    ) -> Result<Self, SecretError> {
        if response.token_type() != &BasicTokenType::Bearer
            || response.access_token().secret().is_empty()
        {
            return Err(SecretError::OAuthExchangeFailed);
        }
        let now = Instant::now();
        let (refresh_at, expires_at) = match response.expires_in() {
            Some(lifetime) => {
                let expires = now
                    .checked_add(lifetime)
                    .ok_or(SecretError::OAuthExchangeFailed)?;
                let margin = (lifetime / 2).min(Duration::from_secs(30));
                (Some(expires - margin), Some(expires))
            }
            None => (None, None),
        };
        Ok(Self {
            access: Zeroizing::new(response.access_token().secret().to_owned()),
            refresh: response
                .refresh_token()
                .map(|token| Zeroizing::new(token.secret().to_owned()))
                .or(previous_refresh),
            refresh_at,
            expires_at,
            dirty: false,
        })
    }
}

/// The provider sees only the current access token, through the same read-only
/// source as API keys. Refreshes are serialized. Persistence is opt-in and
/// stores only refresh credentials. The host must exclusively own the slot;
/// multiple sessions/processes sharing it are not coordinated.
pub struct OAuthSession<C> {
    client: Client,
    binding: Binding,
    http: C,
    tokens: Mutex<Option<Tokens>>,
    store: Option<Arc<dyn SecretStore>>,
}

impl<C> OAuthSession<C> {
    /// Attach an explicitly selected slot after login. A session without a
    /// refresh token cannot be resumed and must remain memory-only.
    pub fn persist_to(mut self, store: Arc<dyn SecretStore>) -> Result<Self, SecretError> {
        if self.store.is_some() {
            return Err(SecretError::InvalidOAuthConfiguration);
        }
        {
            let guard = self.tokens.lock().map_err(|_| SecretError::Unavailable)?;
            let tokens = guard.as_ref().ok_or(SecretError::Unavailable)?;
            save_refresh(store.as_ref(), &self.binding, tokens)?;
        }
        self.store = Some(store);
        Ok(self)
    }

    /// Locally discard tokens and clear the assigned slot. This is not
    /// remote revocation. A failed clear requires host-side remediation.
    pub fn revoke(&self) -> Result<(), SecretError> {
        let mut guard = self.tokens.lock().map_err(|_| SecretError::Unavailable)?;
        *guard = None;
        if let Some(store) = &self.store {
            store.clear()?;
        }
        Ok(())
    }
}

impl<C: SyncHttpClient + Send + Sync> SecretSource for OAuthSession<C> {
    fn load(&self) -> Result<Zeroizing<String>, SecretError> {
        let mut guard = self.tokens.lock().map_err(|_| SecretError::Unavailable)?;
        let tokens = guard.as_mut().ok_or(SecretError::Unavailable)?;
        if tokens.dirty
            && let Some(store) = &self.store
        {
            save_refresh(store.as_ref(), &self.binding, tokens)?;
            tokens.dirty = false;
        }
        let now = Instant::now();
        if tokens.refresh_at.is_some_and(|time| now >= time)
            && let Some(refresh) = &tokens.refresh
        {
            let response = self
                .client
                .exchange_refresh_token(&RefreshToken::new(refresh.to_string()))
                .request(&self.http)
                .map_err(|_| SecretError::OAuthExchangeFailed)?;
            *tokens = Tokens::new(response, tokens.refresh.clone())?;
            if let Some(store) = &self.store {
                // Keep the rotated credential in memory even if persistence
                // fails; retry saving before returning an access token.
                tokens.dirty = true;
                save_refresh(store.as_ref(), &self.binding, tokens)?;
                tokens.dirty = false;
            }
        }
        if tokens.expires_at.is_some_and(|time| Instant::now() >= time) {
            return Err(SecretError::Unavailable);
        }
        Ok(tokens.access.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oauth2::{HttpRequest, HttpResponse};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn client() -> OAuthClient {
        OAuthClient::new(
            "native-client".into(),
            "https://login.example/authorize".into(),
            "https://login.example/token".into(),
            "http://127.0.0.1:12345/callback".into(),
            vec!["read".into()],
        )
        .unwrap()
    }

    #[test]
    fn pkce_state_exchange_refresh_and_local_revocation() {
        let (url, pending) = client().begin();
        let parsed = AuthUrl::new(url).unwrap();
        let parameters: std::collections::BTreeMap<_, _> =
            parsed.url().query_pairs().into_owned().collect();
        assert_eq!(parameters["code_challenge_method"], "S256");
        assert!(parameters.contains_key("code_challenge"));
        let calls = AtomicUsize::new(0);
        let http = |request: HttpRequest| {
            assert_eq!(request.uri().to_string(), "https://login.example/token");
            let body = std::str::from_utf8(request.body()).unwrap();
            let reply = if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                assert!(body.contains("grant_type=authorization_code"));
                assert!(body.contains("code_verifier="));
                r#"{"access_token":"first","refresh_token":"refresh","token_type":"Bearer","expires_in":0}"#
            } else {
                assert!(body.contains("grant_type=refresh_token"));
                assert!(body.contains("refresh_token=refresh"));
                r#"{"access_token":"second","refresh_token":"rotated","token_type":"Bearer","expires_in":3600}"#
            };
            Ok::<_, std::io::Error>(
                oauth2::http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(reply.as_bytes().to_vec())
                    .unwrap(),
            )
        };
        let callback = format!(
            "http://127.0.0.1:12345/callback?code=code&state={}",
            parameters["state"]
        );
        let session = pending.finish(Zeroizing::new(callback), http).unwrap();
        assert_eq!(session.load().unwrap().as_str(), "second");
        assert_eq!(session.load().unwrap().as_str(), "second");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        session.revoke().unwrap();
        assert_eq!(session.load().err(), Some(SecretError::Unavailable));
    }

    #[test]
    fn persist_refresh_resume_and_reject_different_client() {
        use crate::MemorySecret;

        let client = client();
        let store = Arc::new(MemorySecret::new(Zeroizing::new(String::new())));
        let (url, pending) = client.begin();
        let parsed = AuthUrl::new(url).unwrap();
        let state = parsed
            .url()
            .query_pairs()
            .find(|(key, _)| key == "state")
            .unwrap()
            .1;
        let callback = format!("http://127.0.0.1:12345/callback?code=code&state={state}");
        let initial = |_: HttpRequest| {
            Ok::<_, std::io::Error>(
                oauth2::http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(br#"{"access_token":"access-one","refresh_token":"refresh-one","token_type":"Bearer","expires_in":3600}"#.to_vec())
                    .unwrap(),
            )
        };
        let session = pending
            .finish(Zeroizing::new(callback), initial)
            .unwrap()
            .persist_to(store.clone())
            .unwrap();
        assert_eq!(session.load().unwrap().as_str(), "access-one");
        assert!(!store.load().unwrap().contains("access-one"));
        drop(session);

        let wrong = OAuthClient::new(
            "different-client".into(),
            "https://login.example/authorize".into(),
            "https://login.example/token".into(),
            "http://127.0.0.1:0/callback".into(),
            vec!["read".into()],
        )
        .unwrap();
        let never = |_: HttpRequest| -> Result<HttpResponse, std::io::Error> {
            panic!("different binding must not send a refresh token")
        };
        assert_eq!(
            wrong.resume(store.clone(), never).err(),
            Some(SecretError::InvalidOAuthConfiguration)
        );
        let refresh = |request: HttpRequest| {
            assert!(
                std::str::from_utf8(request.body())
                    .unwrap()
                    .contains("refresh_token=refresh-one")
            );
            Ok::<_, std::io::Error>(
                oauth2::http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(br#"{"access_token":"access-two","refresh_token":"refresh-two","token_type":"Bearer","expires_in":3600}"#.to_vec())
                    .unwrap(),
            )
        };
        let resumed = client.resume(store.clone(), refresh).unwrap();
        assert_eq!(resumed.load().unwrap().as_str(), "access-two");
        assert!(store.load().unwrap().contains("refresh-two"));
        assert!(!store.load().unwrap().contains("refresh-one"));
        resumed.revoke().unwrap();
        assert_eq!(store.load().err(), Some(SecretError::Unavailable));
        assert_eq!(resumed.load().err(), Some(SecretError::Unavailable));
    }

    #[test]
    fn invalid_callbacks_never_call_token_endpoint() {
        for template in [
            "http://127.0.0.1:12345/callback?code=code&state=wrong",
            "http://127.0.0.1:12346/callback?code=code&state=STATE",
            "http://127.0.0.1:12345/other?code=code&state=STATE",
            "http://127.0.0.1:12345/callback?code=code&state=STATE&state=STATE",
            "http://127.0.0.1:12345/callback?code=code&code=other&state=STATE",
            "http://127.0.0.1:12345/callback?code=code&state=STATE#fragment",
            "http://127.0.0.1:12345/callback?error=denied&code=code&state=STATE",
            "http://127.0.0.1:12345/callback?state=STATE",
        ] {
            let (url, pending) = client().begin();
            let parsed = AuthUrl::new(url).unwrap();
            let state = parsed
                .url()
                .query_pairs()
                .find(|(key, _)| key == "state")
                .unwrap()
                .1;
            let callback = template.replace("STATE", &state);
            let http = |_: HttpRequest| -> Result<HttpResponse, std::io::Error> {
                panic!("invalid callback must not exchange a code")
            };
            assert_eq!(
                pending.finish(Zeroizing::new(callback), http).err(),
                Some(SecretError::InvalidOAuthCallback)
            );
        }
    }
}
