//! ChatGPT-plan OAuth model discovery, not the API-key /v1/models shape.
//! Only a provider with fresh, verified OAuth status and exact account scope
//! may use this *untrusted wire-data* parser to offer executable models.
use serde_json::Value;
use std::collections::BTreeSet;

// Entries carry complete model instructions, so a real catalog is large.
const MAX_CATALOG_BYTES: usize = 16 * 1024 * 1024;
const MAX_MODELS: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatGptModel {
    pub slug: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogError {
    TooLarge,
    InvalidShape,
}

fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 128
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:/".contains(&b))
}

fn valid_display_name(label: &str) -> bool {
    !label.is_empty() && label.len() <= 128 && !label.chars().any(char::is_control)
}

/// Preserve server ordering and show only visibility:list, per SIWC docs.
/// A populated catalog does not by itself prove plan scope or inference quota.
pub fn parse_chatgpt_models(body: &[u8]) -> Result<Vec<ChatGptModel>, CatalogError> {
    if body.len() > MAX_CATALOG_BYTES {
        return Err(CatalogError::TooLarge);
    }
    let json: Value = serde_json::from_slice(body).map_err(|_| CatalogError::InvalidShape)?;
    let models = json
        .get("models")
        .and_then(Value::as_array)
        .ok_or(CatalogError::InvalidShape)?;
    if models.len() > MAX_MODELS {
        return Err(CatalogError::TooLarge);
    }
    // One entry this client cannot use must not hide the other models or
    // turn a valid sign-in into a failed one.
    let mut result = Vec::new();
    let mut ids = BTreeSet::new();
    for entry in models {
        let field = |name| entry.get(name).and_then(Value::as_str);
        // New/undocumented visibility values are never selectable.
        if field("visibility") != Some("list") {
            continue;
        }
        let Some(slug) = field("slug").filter(|slug| valid_slug(slug)) else {
            continue;
        };
        if !ids.insert(slug) {
            continue;
        }
        let label = field("display_name").filter(|label| valid_display_name(label));
        result.push(ChatGptModel {
            slug: slug.to_owned(),
            display_name: label.unwrap_or(slug).to_owned(),
        });
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_documented_visible_models_in_original_order() {
        let response = br#"{"models":[
          {"slug":"gpt-6.1-sol","display_name":"GPT 6.1 Sol","visibility":"list"},
          {"slug":"hidden-preview","display_name":"Preview","visibility":"hidden"},
          {"slug":"gpt-5.6","display_name":"GPT 5.6","visibility":"list"}
        ]}"#;
        assert_eq!(
            parse_chatgpt_models(response).unwrap(),
            vec![
                ChatGptModel {
                    slug: "gpt-6.1-sol".into(),
                    display_name: "GPT 6.1 Sol".into(),
                },
                ChatGptModel {
                    slug: "gpt-5.6".into(),
                    display_name: "GPT 5.6".into(),
                },
            ]
        );
    }

    #[test]
    fn oauth_schema_is_not_the_api_key_list_response() {
        assert_eq!(
            parse_chatgpt_models(br#"{"object":"list","data":[{"id":"gpt-5"}]}"#),
            Err(CatalogError::InvalidShape)
        );
    }

    #[test]
    fn unusable_entries_do_not_hide_other_models() {
        let response = br#"{"models":[
          {"slug":"ok","display_name":"First","visibility":"list"},
          {"slug":"ok","display_name":"Second","visibility":"list"},
          {"slug":"","display_name":"Missing","visibility":"list"},
          {"slug":"bad\nslug","display_name":"Wrong","visibility":"list"},
          {"slug":"no-visibility","display_name":"Unknown"},
          {"slug":"hidden-without-name","visibility":"hide"},
          {"slug":"unnamed","visibility":"list"}
        ]}"#;
        let models: Vec<_> = parse_chatgpt_models(response)
            .unwrap()
            .into_iter()
            .map(|model| (model.slug, model.display_name))
            .collect();
        assert_eq!(
            models,
            vec![
                ("ok".into(), "First".into()),
                ("unnamed".into(), "unnamed".into())
            ]
        );
    }

    #[test]
    fn catalogs_with_model_instructions_are_accepted() {
        let instructions = "x".repeat(20 * 1024);
        let models: Vec<_> = (0..40)
            .map(|index| {
                serde_json::json!({"slug": format!("model-{index}"), "display_name": "Model",
                    "visibility": "list", "base_instructions": instructions})
            })
            .collect();
        let body = serde_json::to_vec(&serde_json::json!({ "models": models })).unwrap();
        assert_eq!(parse_chatgpt_models(&body).unwrap().len(), 40);
    }

    #[test]
    fn invalid_catalogs_fail_closed() {
        for body in [br#"{"models":"not-an-array"}"#.as_slice(), br#"not-json"#] {
            assert_eq!(parse_chatgpt_models(body), Err(CatalogError::InvalidShape));
        }
        assert_eq!(
            parse_chatgpt_models(&vec![b' '; MAX_CATALOG_BYTES + 1]),
            Err(CatalogError::TooLarge)
        );
    }
}
