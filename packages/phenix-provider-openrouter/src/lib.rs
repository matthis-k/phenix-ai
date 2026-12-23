//! OpenRouter provider declaration and authenticated key observation.
//! The inference protocol is shared with other Chat Completions providers.
use phenix_graph::Failure;
use phenix_provider::{
    ApiKey, ConnectionDefinition, CredentialVerification, CredentialVerifier, Endpoint,
    ObservationContext, ProtocolDefinition, ProviderDefinition,
};
use phenix_provider_sse::{Error, Request, get_json};
use serde_json::json;

pub fn definition() -> Result<ProviderDefinition, Failure> {
    let connection = ConnectionDefinition::new(
        "api",
        Endpoint::new("https://openrouter.ai/api/v1")?,
        ApiKey::bearer(),
        vec![ProtocolDefinition::named(
            "chat-completions",
            json!({ "route": "chat/completions", "catalog": "models" }),
        )?],
    )?
    .with_verifier(KeyVerifier);
    ProviderDefinition::new("openrouter", vec![connection])
}

struct KeyVerifier;

impl CredentialVerifier for KeyVerifier {
    fn verify(&self, context: ObservationContext<'_>) -> Result<CredentialVerification, Failure> {
        // Documented authenticated endpoint, not the public model catalog.
        // https://openrouter.ai/docs/api/api-reference/api-keys/get-current-api-key
        let target = context.authority.target("key")?;
        let authorization = target.authorize()?.into_headers();
        let headers: Vec<_> = authorization.iter().map(|header| header.as_str()).collect();
        interpret(get_json(
            Request {
                endpoint: target.url(),
                body: b"",
                headers: &headers,
                timeout: context.limits.timeout,
                response_bytes: context.limits.response_bytes,
            },
            context.cancelled,
        ))
    }
}

fn interpret(
    response: Result<Vec<u8>, Error<std::convert::Infallible>>,
) -> Result<CredentialVerification, Failure> {
    let body = match response {
        Ok(body) => body,
        Err(Error::Status(401)) => return Ok(CredentialVerification::Rejected),
        Err(error) => return Err(Failure::application_message(error.to_string())),
    };
    let invalid = || Failure::application_message("invalid OpenRouter key response");
    let value: serde_json::Value = serde_json::from_slice(&body).map_err(|_| invalid())?;
    // Require documented key metadata, not just an arbitrary successful HTTP
    // response. Never retain or return the label, which may contain key parts.
    let data = &value["data"];
    if data["label"].as_str().is_none_or(str::is_empty) || data["is_free_tier"].as_bool().is_none()
    {
        return Err(invalid());
    }
    Ok(CredentialVerification::Accepted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_valid_key_observation_is_accepted() {
        assert_eq!(
            interpret(Ok(
                br#"{"data":{"label":"redacted","is_free_tier":false}}"#.to_vec()
            ))
            .unwrap(),
            CredentialVerification::Accepted
        );
        assert_eq!(
            interpret(Err(Error::Status(401))).unwrap(),
            CredentialVerification::Rejected
        );
        for status in [403, 429, 500] {
            assert!(interpret(Err(Error::Status(status))).is_err());
        }
        for body in [
            "{}",
            r#"{"data":[]}"#,
            r#"{"data":{"label":"redacted"}}"#,
            r#"{"data":{"label":"","is_free_tier":true}}"#,
        ] {
            assert!(interpret(Ok(body.as_bytes().to_vec())).is_err());
        }
        assert!(interpret(Err(Error::Cancelled)).is_err());
    }
}
