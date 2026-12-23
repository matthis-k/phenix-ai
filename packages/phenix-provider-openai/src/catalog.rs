//! Provider-owned model catalog observation. A listing is not proof of
//! inference entitlement, quota, or compatibility with the native Model.
use super::{Limits, fail};
use phenix_graph::Failure;
use phenix_provider::{Authorization, ModelDiscovery, ModelListing, ObservationContext};
use serde_json::Value;
use std::{borrow::Cow, collections::BTreeSet};

/// Catalog format shared by compatible providers. Its route can differ from
/// the inference route; credentials and provider identity are not embedded.
pub struct OpenAiCatalog {
    route: Cow<'static, str>,
}

impl OpenAiCatalog {
    pub fn new(route: impl Into<Cow<'static, str>>) -> Self {
        Self {
            route: route.into(),
        }
    }
}

impl ModelDiscovery for OpenAiCatalog {
    fn discover(&self, context: ObservationContext<'_>) -> Result<Vec<String>, Failure> {
        let target = context.authority.target(&self.route)?;
        fetch_models(
            target.url(),
            || target.authorize(),
            context.limits,
            context.cancelled,
        )
    }
}

fn fetch_models(
    url: &str,
    authorize: impl FnOnce() -> Result<Authorization, Failure>,
    limits: Limits,
    cancelled: impl Fn() -> bool,
) -> Result<Vec<String>, Failure> {
    if cancelled() {
        return Err(fail("model catalog request cancelled"));
    }
    let authorization = authorize()?.into_headers();
    let headers: Vec<_> = authorization.iter().map(|value| value.as_str()).collect();
    let body = phenix_provider_sse::get_json(
        phenix_provider_sse::Request {
            endpoint: url,
            body: b"",
            headers: &headers,
            timeout: limits.timeout,
            response_bytes: limits.response_bytes,
        },
        &cancelled,
    )
    .map_err(|error| fail(error.to_string()))?;
    let models = parse(&body)?;
    if cancelled() {
        return Err(fail("model catalog request cancelled"));
    }
    Ok(models)
}

fn parse(body: &[u8]) -> Result<Vec<String>, Failure> {
    let invalid = || fail("invalid model catalog response");
    let value: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    let data = value["data"].as_array().ok_or_else(invalid)?;
    let mut models = BTreeSet::new();
    for entry in data {
        let id = entry["id"]
            .as_str()
            .filter(|id| !id.is_empty() && !id.chars().any(|c| c.is_control() || c.is_whitespace()))
            .ok_or_else(invalid)?;
        if !models.insert(id.to_owned()) {
            return Err(invalid());
        }
    }
    Ok(models.into_iter().collect())
}

/// Only the official OpenAI declaration may use this authenticated catalog
/// for enrollment. Compatible public catalogs cannot verify an API key.
pub(super) enum AccountCatalog {
    Api,
    Plan,
}

impl AccountCatalog {
    fn observe(
        &self,
        context: ObservationContext<'_>,
    ) -> Result<Option<Vec<ModelListing>>, Failure> {
        use phenix_provider_sse::{Error, Request, get_json};
        let target = context.authority.target("models")?;
        let headers = target.authorize()?.into_headers();
        let headers: Vec<_> = headers.iter().map(|value| value.as_str()).collect();
        let body = match get_json(
            Request {
                endpoint: target.url(),
                body: b"",
                headers: &headers,
                timeout: context.limits.timeout,
                response_bytes: context.limits.response_bytes,
            },
            context.cancelled,
        ) {
            Ok(body) => body,
            Err(Error::Status(401)) => return Ok(None),
            Err(error) => return Err(Failure::external(format!("OpenAI {error}"), error)),
        };
        self.parse_listings(&body).map(Some)
    }

    fn parse_listings(&self, body: &[u8]) -> Result<Vec<ModelListing>, Failure> {
        match self {
            Self::Api => Ok(parse(body)?.into_iter().map(ModelListing::from).collect()),
            Self::Plan => super::chatgpt::siwc_models::parse_chatgpt_models(body)
                .map(|entries| {
                    entries
                        .into_iter()
                        .map(|model| ModelListing {
                            id: model.slug,
                            label: Some(model.display_name),
                        })
                        .collect()
                })
                .map_err(|_| fail("invalid ChatGPT model catalog")),
        }
    }
}

impl phenix_provider::CredentialVerifier for AccountCatalog {
    fn verify(
        &self,
        context: ObservationContext<'_>,
    ) -> Result<phenix_provider::CredentialVerification, Failure> {
        use phenix_provider::CredentialVerification::{Accepted, Rejected};
        Ok(if self.observe(context)?.is_some() {
            Accepted
        } else {
            Rejected
        })
    }
}

impl ModelDiscovery for AccountCatalog {
    fn discover(&self, context: ObservationContext<'_>) -> Result<Vec<String>, Failure> {
        Ok(self
            .listings(context)?
            .into_iter()
            .map(|model| model.id)
            .collect())
    }

    fn listings(&self, context: ObservationContext<'_>) -> Result<Vec<ModelListing>, Failure> {
        self.observe(context)?
            .ok_or_else(|| fail("OpenAI authentication required"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phenix_credentials::{MemorySecret, SecretSource};
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread,
        time::Duration,
    };
    use zeroize::Zeroizing;

    #[test]
    fn chatgpt_names_cannot_replace_model_ids_or_cross_into_api_billing() {
        let body=br#"{"models":[{"slug":"abc","display_name":"Assistant","visibility":"list"},{"slug":"internal","display_name":"Hidden","visibility":"hide"}]}"#;
        let entries = AccountCatalog::Plan.parse_listings(body).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "abc");
        assert_eq!(entries[0].label.as_deref(), Some("Assistant"));
        assert!(AccountCatalog::Api.parse_listings(body).is_err());
        assert!(
            AccountCatalog::Plan
                .parse_listings(br#"{"data":[{"id":"abc"}]}"#)
                .is_err()
        );
    }

    fn fixture_authorization(credential: &dyn SecretSource) -> Result<Authorization, Failure> {
        let key = credential.load().map_err(|error| fail(error.to_string()))?;
        Authorization::header(
            "authorization",
            Zeroizing::new(format!("Bearer {}", key.as_str())),
        )
    }

    #[test]
    fn catalog_is_deterministic_and_rejects_malformed_entries() {
        assert_eq!(
            parse(br#"{"data":[{"id":"z","extra":1},{"id":"a"}]}"#).unwrap(),
            vec!["a".to_owned(), "z".to_owned()]
        );
        assert!(parse(br#"{"data":[]}"#).unwrap().is_empty());
        for body in [
            r#"{"data":[{"id":"valid"},{}]}"#,
            r#"{"data":[{"id":"a"},{"id":"a"}]}"#,
            r#"{"data":[{"id":"bad\nname"}]}"#,
            r#"{"error":{"message":"secret"}}"#,
        ] {
            assert!(parse(body.as_bytes()).is_err());
        }
    }

    #[test]
    fn catalog_uses_explicit_credential_and_rejects_non_success() {
        for (status, media, budget, succeeds) in [
            ("200 OK", "application/json; charset=utf-8", 1024, true),
            ("401 Unauthorized", "application/json", 1024, false),
            ("302 Found", "application/json", 1024, false),
            ("200 OK", "text/html", 1024, false),
            ("200 OK", "application/json", 1, false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/v1/models", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let server = thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(std::time::Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("fixture accept: {error}"),
                    }
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line.trim_end(), "GET /v1/models HTTP/1.1");
                let mut authorized = false;
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("authorization")
                    {
                        authorized = value.trim() == "Bearer fixture-key";
                    }
                }
                assert!(authorized);
                let body = r#"{"data":[{"id":"fixture"}]}"#;
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: {media}\r\nContent-Length: {}\r\nLocation: http://127.0.0.1:1/\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            });
            let credential = MemorySecret::new(Zeroizing::new("fixture-key".into()));
            let result = fetch_models(
                &url,
                || fixture_authorization(&credential),
                Limits {
                    timeout: Some(Duration::from_secs(5)),
                    response_bytes: Some(budget),
                    ..Default::default()
                },
                || false,
            );
            server.join().unwrap();
            if succeeds {
                assert_eq!(result.unwrap(), vec!["fixture".to_owned()]);
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn cancellation_fails_before_network() {
        let credential = MemorySecret::new(Zeroizing::new("fixture-key".into()));
        assert!(
            fetch_models(
                "https://example.invalid/models",
                || fixture_authorization(&credential),
                Limits::default(),
                || true,
            )
            .is_err()
        );
    }
}
