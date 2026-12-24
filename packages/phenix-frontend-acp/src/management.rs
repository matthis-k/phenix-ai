//! Optional host-granted management operations. ACP owns wire decoding;
//! account storage, verification and authority remain in the native host.
use agent_client_protocol as acp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use zeroize::{Zeroize, Zeroizing};

/// Exact selector, not proof of authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSelector {
    pub provider_id: String,
    pub connection_id: String,
    pub profile_id: String,
}

impl AccountSelector {
    pub fn valid(&self) -> bool {
        [&self.provider_id, &self.connection_id, &self.profile_id]
            .into_iter()
            .all(|id| {
                !id.is_empty()
                    && id.len() <= 64
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            })
    }
}

/// A prepared provider request. It runs apart from the host, so that a slow
/// provider does not hold up other management requests.
pub type UsageQuery = Box<dyn FnOnce() -> acp::Result<Value> + Send>;

/// A host implements only operations it explicitly authorizes.
/// Responses and errors must never expose credentials or provider bodies.
pub trait Management {
    fn providers(&mut self) -> acp::Result<Value>;
    fn capabilities(&mut self) -> acp::Result<Value>;
    fn status(&mut self, provider: &str, connection: &str) -> acp::Result<Value>;
    fn auth_begin(
        &mut self,
        _provider: &str,
        _connection: &str,
        _method_id: &str,
    ) -> acp::Result<Value> {
        Err(acp::Error::method_not_found())
    }
    fn auth_poll(
        &mut self,
        _provider: &str,
        _connection: &str,
        _attempt_id: &str,
    ) -> acp::Result<Value> {
        Err(acp::Error::method_not_found())
    }
    fn auth_cancel(
        &mut self,
        _provider: &str,
        _connection: &str,
        _attempt_id: &str,
    ) -> acp::Result<Value> {
        Err(acp::Error::method_not_found())
    }
    fn models(
        &mut self,
        _account: AccountSelector,
        _cursor: Option<&str>,
        _limit: usize,
    ) -> acp::Result<Value> {
        Err(acp::Error::method_not_found())
    }
    fn import(&mut self, account: AccountSelector, secret: Zeroizing<String>)
    -> acp::Result<Value>;
    fn revoke(&mut self, account: AccountSelector) -> acp::Result<Value>;

    fn can_create_sessions(&self) -> bool {
        false
    }

    /// Named anonymous routes are distinct from verified accounts.
    fn anonymous_models(&self) -> Vec<Value> {
        Vec::new()
    }

    /// Optional host-selected Advanced preset. The peer cannot request it.
    fn advanced(&self) -> Option<Value> {
        None
    }

    fn can_list_sessions(&self) -> bool {
        false
    }

    /// List local metadata only. Every load must still check authorization.
    fn list_sessions(
        &self,
        _cwd: &Path,
        _cursor: Option<&str>,
    ) -> acp::Result<super::ListSessionsResponse> {
        Err(acp::Error::method_not_found())
    }

    /// Revalidate the durable binding even when this session is already live.
    fn load_session(&mut self, _id: &str, _cwd: &Path) -> acp::Result<super::Session> {
        Err(acp::Error::method_not_found())
    }

    fn can_report_usage(&self) -> bool {
        false
    }

    /// Prepare a usage report for the account bound to a live session.
    fn session_usage(&self, _id: &str) -> acp::Result<UsageQuery> {
        Err(acp::Error::method_not_found())
    }

    fn can_switch_models(&self) -> bool {
        false
    }

    /// Continue a session with another explicitly selected model. The host
    /// validates the selection as for a new session and rebinds the journal.
    /// The new provider receives the earlier conversation.
    fn switch_session(
        &mut self,
        _id: &str,
        _cwd: &Path,
        _selection: Value,
    ) -> acp::Result<super::Session> {
        Err(acp::Error::method_not_found())
    }

    /// A managed session is composed only after the host validates an
    /// explicit selection. The wire metadata is a selector, not authority.
    fn create_session(
        &mut self,
        _id: &str,
        _cwd: &Path,
        _selection: Value,
    ) -> acp::Result<super::Session> {
        Err(acp::Error::method_not_found())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[request(method = "_phenix/providers/list", response = Value)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProviderList {
    scope: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[request(method = "_phenix/providers/auth/status", response = Value)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProviderStatus {
    scope: String,
    provider_id: String,
    connection_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[request(method = "_phenix/providers/models", response = Value)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProviderModels {
    scope: String,
    provider_id: String,
    connection_id: String,
    profile_id: String,
    cursor: Option<String>,
    limit: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[request(method = "_phenix/session/usage", response = Value)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionUsage {
    pub(crate) session_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[request(method = "_phenix/credentials/capabilities", response = Value)]
#[serde(deny_unknown_fields)]
pub(crate) struct Capabilities {}

#[derive(Clone, Serialize, Deserialize, acp::JsonRpcRequest)]
#[request(method = "_phenix/credentials/import", response = Value)]
#[serde(deny_unknown_fields)]
pub(crate) struct Import {
    provider_id: String,
    connection_id: String,
    profile_id: String,
    secret: String,
}

impl std::fmt::Debug for Import {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CredentialImport([redacted])")
    }
}

impl Drop for Import {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[request(method = "_phenix/credentials/revoke", response = Value)]
#[serde(deny_unknown_fields)]
pub(crate) struct Revoke {
    provider_id: String,
    connection_id: String,
    profile_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[request(method = "_phenix/providers/auth/begin", response = Value)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuthBegin {
    scope: String,
    provider_id: String,
    connection_id: String,
    method_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[request(method = "_phenix/providers/auth/poll", response = Value)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuthPoll {
    scope: String,
    provider_id: String,
    connection_id: String,
    attempt_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[request(method = "_phenix/providers/auth/cancel", response = Value)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuthCancel {
    scope: String,
    provider_id: String,
    connection_id: String,
    attempt_id: String,
}

pub(crate) enum Request {
    AuthBegin(AuthBegin),
    AuthPoll(AuthPoll),
    AuthCancel(AuthCancel),

    Providers(ProviderList),
    Status(ProviderStatus),
    Models(ProviderModels),
    Capabilities,
    Import(Import),
    Revoke(Revoke),
}

impl Request {
    pub(crate) fn dispatch(self, host: &mut dyn Management) -> acp::Result<Value> {
        match self {
            Self::Providers(request) if request.scope == "user" => host.providers(),
            Self::Status(request) if request.scope == "user" => {
                let selector = AccountSelector {
                    provider_id: request.provider_id,
                    connection_id: request.connection_id,
                    profile_id: "status".into(),
                };
                if !selector.valid() {
                    return Err(super::invalid("invalid provider connection"));
                }
                host.status(&selector.provider_id, &selector.connection_id)
            }
            Self::Models(request) if request.scope == "user" => {
                let selector = AccountSelector {
                    provider_id: request.provider_id,
                    connection_id: request.connection_id,
                    profile_id: request.profile_id,
                };
                if !selector.valid() || !(1..=256).contains(&request.limit) {
                    return Err(super::invalid("invalid model catalog request"));
                }
                host.models(selector, request.cursor.as_deref(), request.limit)
            }
            Self::AuthBegin(request) if request.scope == "user" => {
                let selector = AccountSelector {
                    provider_id: request.provider_id,
                    connection_id: request.connection_id,
                    profile_id: request.method_id,
                };
                if !selector.valid() {
                    return Err(super::invalid("invalid authorization selector"));
                }
                host.auth_begin(
                    &selector.provider_id,
                    &selector.connection_id,
                    &selector.profile_id,
                )
            }
            Self::AuthPoll(request) if request.scope == "user" => {
                let selector = AccountSelector {
                    provider_id: request.provider_id,
                    connection_id: request.connection_id,
                    profile_id: request.attempt_id,
                };
                if !selector.valid() {
                    return Err(super::invalid("invalid authorization selector"));
                }
                host.auth_poll(
                    &selector.provider_id,
                    &selector.connection_id,
                    &selector.profile_id,
                )
            }
            Self::AuthCancel(request) if request.scope == "user" => {
                let selector = AccountSelector {
                    provider_id: request.provider_id,
                    connection_id: request.connection_id,
                    profile_id: request.attempt_id,
                };
                if !selector.valid() {
                    return Err(super::invalid("invalid authorization selector"));
                }
                host.auth_cancel(
                    &selector.provider_id,
                    &selector.connection_id,
                    &selector.profile_id,
                )
            }
            Self::Capabilities => host.capabilities(),
            Self::Import(mut request) => {
                let account = AccountSelector {
                    provider_id: std::mem::take(&mut request.provider_id),
                    connection_id: std::mem::take(&mut request.connection_id),
                    profile_id: std::mem::take(&mut request.profile_id),
                };
                let secret = Zeroizing::new(std::mem::take(&mut request.secret));
                if !account.valid()
                    || secret.is_empty()
                    || secret.len() > 16 * 1024
                    || !secret.bytes().all(|byte| byte.is_ascii_graphic())
                {
                    return Err(super::invalid("invalid credential import"));
                }
                host.import(account, secret)
            }
            Self::Revoke(request) => {
                let account = AccountSelector {
                    provider_id: request.provider_id,
                    connection_id: request.connection_id,
                    profile_id: request.profile_id,
                };
                if !account.valid() {
                    return Err(super::invalid("invalid account selector"));
                }
                host.revoke(account)
            }
            _ => Err(super::invalid("unsupported management scope")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct Host {
        imports: usize,
    }

    impl Management for Host {
        fn providers(&mut self) -> acp::Result<Value> {
            Ok(json!({"revision": 1, "providers": []}))
        }
        fn capabilities(&mut self) -> acp::Result<Value> {
            Ok(json!({"profiles": []}))
        }
        fn status(&mut self, _: &str, _: &str) -> acp::Result<Value> {
            Ok(json!({"profiles": []}))
        }
        fn import(&mut self, _: AccountSelector, _: Zeroizing<String>) -> acp::Result<Value> {
            self.imports += 1;
            Ok(json!({"ok": true}))
        }
        fn revoke(&mut self, _: AccountSelector) -> acp::Result<Value> {
            Ok(json!({"ok": true}))
        }
    }

    #[test]
    fn import_validation_precedes_host_dispatch_and_debug_redacts() {
        let request = |profile: &str, secret: &str| Import {
            provider_id: "provider".into(),
            connection_id: "api".into(),
            profile_id: profile.into(),
            secret: secret.into(),
        };
        let mut host = Host::default();
        assert!(!format!("{:?}", request("personal", "fixture-key")).contains("fixture-key"));
        assert!(
            Request::Import(request("../other", "fixture-key"))
                .dispatch(&mut host)
                .is_err()
        );
        assert!(
            Request::Import(request("personal", "bad\nkey"))
                .dispatch(&mut host)
                .is_err()
        );
        assert_eq!(host.imports, 0);
        assert_eq!(
            Request::Import(request("personal", "fixture-key"))
                .dispatch(&mut host)
                .unwrap()["ok"],
            true
        );
        assert_eq!(host.imports, 1);
    }
}
