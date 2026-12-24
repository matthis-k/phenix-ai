//! OpenRouter provider declaration and authenticated key observation.
//! The inference protocol is shared with other Chat Completions providers.
use phenix_agent::model::status::QuotaWindow;
use phenix_graph::Failure;
use phenix_provider::{
    ApiKey, ConnectionDefinition, CredentialVerification, CredentialVerifier, Endpoint,
    ObservationContext, ProtocolDefinition, ProviderDefinition, UsageReporter, units_left,
    unix_time,
};
use phenix_provider_sse::{Error, Request, get_json};
use serde_json::{Value, json};
use std::convert::Infallible;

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
    .with_verifier(Key)
    .with_usage(Key);
    ProviderDefinition::new("openrouter", vec![connection])
}

/// Observations of the key itself.
struct Key;

impl CredentialVerifier for Key {
    fn verify(&self, context: ObservationContext<'_>) -> Result<CredentialVerification, Failure> {
        interpret(fetch(context)?)
    }
}

impl UsageReporter for Key {
    fn report(&self, context: ObservationContext<'_>) -> Result<Vec<QuotaWindow>, Failure> {
        let body = fetch(context)?
            .map_err(|error| Failure::external(format!("OpenRouter {error}"), error))?;
        budgets(&body)
    }
}

type Response = Result<Vec<u8>, Error<Infallible>>;

/// Documented authenticated endpoint, not the public model catalog.
/// <https://openrouter.ai/docs/api/api-reference/api-keys/get-current-api-key>
fn fetch(context: ObservationContext<'_>) -> Result<Response, Failure> {
    let target = context.authority.target("key")?;
    let authorization = target.authorize()?.into_headers();
    let headers: Vec<_> = authorization.iter().map(|header| header.as_str()).collect();
    Ok(get_json(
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

/// Spending limits of the key, its owner and its workspace. The credit balance
/// is not part of this response.
fn budgets(body: &[u8]) -> Result<Vec<QuotaWindow>, Failure> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|error| Failure::external("invalid OpenRouter key response", error))?;
    let budgets = value["data"]["budgets"]
        .as_array()
        .ok_or_else(|| Failure::application_message("OpenRouter reported no budgets"))?;
    let cents = |amount: &Value| amount.as_f64().map(|usd| units_left(usd * 100.0));
    Ok(budgets
        .iter()
        .enumerate()
        .filter_map(|(index, budget)| {
            let scope = budget["scope"].as_str().unwrap_or("budget");
            Some(QuotaWindow {
                id: format!("{scope}-{index}"),
                label: match budget["reset_interval"].as_str() {
                    Some("daily") => "day",
                    Some("weekly") => "week",
                    Some("monthly") => "month",
                    _ => "budget",
                }
                .into(),
                scope: scope.into(),
                model: None,
                unit: "usd-cents".into(),
                limit: cents(&budget["limit_usd"]),
                remaining: Some(cents(&budget["remaining_usd"])?),
                resets_at: budget["resets_at"].as_str().and_then(unix_time),
            })
        })
        .collect())
}

fn interpret(response: Response) -> Result<CredentialVerification, Failure> {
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
    fn budgets_keep_unknown_values_absent() {
        let body = json!({"data": {"budgets": [
            {"scope": "key_limit", "limit_usd": 50, "remaining_usd": 17.5,
                "reset_interval": "weekly", "resets_at": "2026-10-12T00:00:00.000Z"},
            {"scope": "workspace", "limit_usd": 10, "remaining_usd": -0.2,
                "reset_interval": null, "resets_at": null},
            {"scope": "member"},
        ]}});
        let windows = budgets(body.to_string().as_bytes()).unwrap();
        let shown: Vec<_> = windows
            .iter()
            .map(|w| (w.label.as_str(), w.limit, w.remaining, w.resets_at))
            .collect();
        assert_eq!(
            shown,
            [
                ("week", Some(5000), Some(1750), Some(1_791_763_200)),
                ("budget", Some(1000), Some(0), None),
            ]
        );
        assert!(budgets(br#"{"data":{"budgets":[]}}"#).unwrap().is_empty());
        assert!(budgets(br#"{"data":{}}"#).is_err());
    }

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
