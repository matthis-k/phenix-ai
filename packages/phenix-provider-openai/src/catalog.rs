//! Provider-owned model catalog observation. A listing is not proof of
//! inference entitlement, quota, or compatibility with the native Model.
use super::{ChatEndpoint, Limits, fail};
use phenix_credentials::SecretSource;
use phenix_graph::Failure;
use serde_json::Value;
use std::collections::BTreeSet;
use zeroize::Zeroizing;

/// Reported model IDs scoped to the exact selected provider. The caller must
/// not advertise these as executable offers without protocol/capability checks.
#[derive(Debug, PartialEq, Eq)]
pub struct ModelCatalog {
    pub provider: String,
    pub models: Vec<String>,
}

/// Query the catalog declared by a trusted provider, using only the explicitly
/// supplied credential source. No credential lookup, fallback, or model
/// selection occurs. The response is committed only after complete validation.
pub fn discover_models(
    endpoint: ChatEndpoint,
    credentials: &dyn SecretSource,
    limits: Limits,
    cancelled: impl Fn() -> bool,
) -> Result<ModelCatalog, Failure> {
    let url = endpoint
        .catalog
        .ok_or_else(|| fail("provider has no declared model catalog"))?;
    if cancelled() {
        return Err(fail("model catalog request cancelled"));
    }
    let key = credentials.load().map_err(|error| fail(error.to_string()))?;
    if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(fail("invalid model catalog credential"));
    }
    let authorization = Zeroizing::new(format!("Authorization: Bearer {}", key.as_str()));
    let body = phenix_provider_sse::get_json(
        phenix_provider_sse::Request {
            endpoint: url,
            body: b"",
            headers: &[authorization.as_str()],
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
    Ok(ModelCatalog {
        provider: endpoint.provider_id().into(),
        models,
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use phenix_credentials::MemorySecret;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread,
        time::Duration,
    };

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
            let url = Box::leak(url.into_boxed_str());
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
                socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                socket.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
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
            let endpoint = ChatEndpoint {
                provider: "fixture",
                endpoint: "https://example.invalid/chat/completions",
                catalog: Some(url),
            };
            let result = discover_models(
                endpoint,
                &credential,
                Limits {
                    timeout: Some(Duration::from_secs(5)),
                    response_bytes: Some(budget),
                    ..Default::default()
                },
                || false,
            );
            server.join().unwrap();
            if succeeds {
                assert_eq!(
                    result.unwrap(),
                    ModelCatalog {
                        provider: "fixture".into(),
                        models: vec!["fixture".into()],
                    }
                );
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn cancellation_and_missing_catalog_fail_before_network() {
        let credential = MemorySecret::new(Zeroizing::new("fixture-key".into()));
        let custom = ChatEndpoint::new("custom", "https://example.invalid/chat").unwrap();
        assert!(discover_models(custom, &credential, Limits::default(), || false).is_err());
        assert!(
            discover_models(ChatEndpoint::OPENAI, &credential, Limits::default(), || true).is_err()
        );
    }
}
