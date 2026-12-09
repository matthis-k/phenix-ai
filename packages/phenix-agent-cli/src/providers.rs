//! Host-selected provider declarations. Protocol implementation and
//! credentials are independent; no provider-specific branch runs in the graph.
use phenix_plugin::{PluginCatalog, PluginSet};
use phenix_provider::{ApiKey, Endpoint, ProviderDefinition, ProviderFactory};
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
            chat(
                "openai",
                "https://api.openai.com/v1",
                ChatCompletions::default(),
            ),
            chat(
                "openrouter",
                "https://openrouter.ai/api/v1",
                ChatCompletions::default(),
            ),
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

pub fn select(id: &str) -> Option<ProviderFactory> {
    ProviderFactory::select(
        plugins(),
        &format!("provider.{id}"),
        id,
        "api",
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_names_are_unique_and_selection_is_explicit() {
        assert_eq!(plugins().snapshots().count(), 4);
        for id in ["openai", "openrouter", "opencode-zen", "opencode-go"] {
            let selected = select(id).unwrap();
            assert_eq!(selected.plugin_id(), format!("provider.{id}"));
        }
        assert!(select("missing").is_none());
    }
}
