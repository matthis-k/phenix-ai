//! Host-selected provider declarations. Protocol implementation and
//! credentials are independent; no provider-specific branch runs in the graph.
use phenix_plugin::{Contribution, PluginCatalog, PluginSet};
use phenix_provider::{Anonymous, ApiKey, Endpoint, ProviderDefinition, ProviderFactory};
use phenix_provider_openai::ChatCompletions;
use std::sync::OnceLock;

fn chat(id: &str, base: &str, protocol: ChatCompletions) -> ProviderDefinition {
    ProviderDefinition::single(
        id,
        Endpoint::new(base).expect("trusted provider endpoint"),
        ApiKey::bearer(),
        protocol,
    )
    .expect("trusted provider declaration")
}

pub fn plugins() -> &'static PluginSet {
    static PROVIDERS: OnceLock<PluginSet> = OnceLock::new();
    PROVIDERS.get_or_init(|| {
        let definitions = [
            phenix_provider_openai::definition().expect("trusted OpenAI declaration"),
            phenix_provider_openrouter::definition().expect("trusted OpenRouter declaration"),
            chat(
                "opencode-zen",
                "https://opencode.ai/inference",
                ChatCompletions::with_routes("openai/v1/chat/completions", Some("v1/models")),
            ),
            chat(
                "opencode-go",
                "https://opencode.ai/inference/go",
                ChatCompletions::with_routes("openai/v1/chat/completions", Some("v1/models")),
            ),
            chat(
                "deepseek",
                "https://api.deepseek.com",
                ChatCompletions::default(),
            ),
            chat(
                "groq",
                "https://api.groq.com/openai/v1",
                ChatCompletions::default(),
            ),
            chat(
                "gemini",
                "https://generativelanguage.googleapis.com/v1beta/openai",
                ChatCompletions::default(),
            ),
            chat(
                "mistral",
                "https://api.mistral.ai/openai/v1",
                ChatCompletions::with_routes("chat/completions", None),
            ),
            chat(
                "together",
                "https://api.together.ai/v1",
                ChatCompletions::with_routes("chat/completions", None),
            ),
            chat(
                "cerebras",
                "https://api.cerebras.ai/v1",
                ChatCompletions::with_routes("chat/completions", None),
            ),
            chat(
                "zai",
                "https://api.z.ai/api/paas/v4",
                ChatCompletions::with_routes("chat/completions", None),
            ),
            ProviderDefinition::single(
                "ovhcloud-anonymous",
                Endpoint::new("https://oai.endpoints.kepler.ai.cloud.ovh.net/v1")
                    .expect("trusted OVHcloud endpoint"),
                Anonymous,
                ChatCompletions::with_routes("chat/completions", None)
                    .without_parallel_tool_calls_parameter(),
            )
            .expect("trusted anonymous provider declaration"),
        ];
        let mut catalog = PluginCatalog::new();
        let registered: Vec<_> = definitions
            .into_iter()
            .map(|provider| {
                let key = catalog
                    .register(format!("provider.{}", provider.id()), Ok)
                    .expect("unique provider plugin");
                (key, provider)
            })
            .collect();
        let mut plugins = catalog.instance();
        for (key, provider) in registered {
            plugins
                .load(&key, provider)
                .expect("trusted provider plugin");
        }
        plugins
    })
}

/// Report actual loaded declarations, not a second list of provider names.
/// Presence describes host configuration, not remote authentication or
/// verified model-level compatibility.
pub fn ids() -> Vec<String> {
    let mut ids = Vec::new();
    for snapshot in plugins().snapshots() {
        for (_, kind, id) in snapshot.keys() {
            if kind == ProviderDefinition::KIND {
                ids.push(id.to_owned());
            }
        }
    }
    ids.sort();
    ids
}

/// Declaration metadata for management clients; never a model offer or
/// verified account. Iterate actual loaded revisions instead of an ID table.
pub fn descriptions() -> Result<serde_json::Value, phenix_graph::Failure> {
    let mut providers = Vec::new();
    for snapshot in plugins().snapshots() {
        for (_, kind, id) in snapshot.keys() {
            if kind != ProviderDefinition::KIND {
                continue;
            }
            let definition = snapshot
                .get::<ProviderDefinition>(id)
                .ok_or_else(|| phenix_graph::Failure::application_message("provider missing"))?;
            let mut connections = Vec::new();
            for connection in definition.connection_ids() {
                let factory = ProviderFactory::select(plugins(), snapshot.name(), id, connection)?;
                connections.push(serde_json::json!({
                    "id": connection,
                    "protocols": factory.protocol_ids().collect::<Vec<_>>(),
                    "requires_credential": factory.requires_credential(),
                    "supports_credential_verification": factory.supports_credential_verification(),
                }));
            }
            providers.push(serde_json::json!({
                "id": id,
                "plugin": snapshot.name(),
                "revision": snapshot.revision(),
                "connections": connections,
            }));
        }
    }
    Ok(serde_json::Value::Array(providers))
}

pub fn select(id: &str, connection: &str) -> Option<ProviderFactory> {
    ProviderFactory::select(plugins(), &format!("provider.{id}"), id, connection).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn management_metadata_reports_declared_verification_not_authentication() {
        let catalog = descriptions().unwrap();
        let providers = catalog.as_array().unwrap();
        assert_eq!(providers.len(), ids().len());
        let connection = |id: &str| {
            &providers
                .iter()
                .find(|provider| provider["id"] == id)
                .unwrap()["connections"][0]
        };
        assert_eq!(connection("openrouter")["requires_credential"], true);
        assert_eq!(
            connection("openrouter")["supports_credential_verification"],
            true
        );
        assert_eq!(
            connection("openai")["supports_credential_verification"],
            true
        );
        assert_eq!(
            connection("ovhcloud-anonymous")["requires_credential"],
            false
        );
        assert!(connection("openrouter").get("authenticated").is_none());
        let plan = select("openai", "chatgpt").unwrap();
        assert!(plan.supports_credential_verification());
        assert_eq!(plan.protocol_ids().collect::<Vec<_>>(), vec!["responses"]);
        assert_eq!(
            connection("openai")["protocols"],
            serde_json::json!(["chat-completions"])
        );
    }

    #[test]
    fn provider_names_are_unique_and_selection_is_explicit() {
        let ids = ids();
        assert_eq!(ids.len(), plugins().snapshots().count());
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
        for id in ids {
            let selected = select(&id, "api").unwrap();
            assert_eq!(selected.plugin_id(), format!("provider.{id}"));
        }
        assert!(select("missing", "api").is_none());
    }
}
