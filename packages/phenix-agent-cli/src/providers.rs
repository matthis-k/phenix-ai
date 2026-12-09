//! Host-selected provider declarations. Protocol implementation and
//! credentials are independent; no provider-specific branch runs in the graph.
use phenix_provider::{ApiKey, Endpoint, ProviderDefinition, SelectedProvider};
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

fn providers() -> &'static [ProviderDefinition] {
    static PROVIDERS: OnceLock<Vec<ProviderDefinition>> = OnceLock::new();
    PROVIDERS.get_or_init(|| {
        vec![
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
        ]
    })
}

pub fn select(id: &str) -> Option<SelectedProvider> {
    providers()
        .iter()
        .find(|provider| provider.id() == id)
        .map(|provider| {
            provider
                .select("api", "chat-completions")
                .expect("trusted launcher selection")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_names_are_unique_and_selection_is_explicit() {
        let mut ids = std::collections::BTreeSet::new();
        for provider in providers() {
            assert!(ids.insert(provider.id()));
            assert!(select(provider.id()).is_some());
        }
        assert!(select("missing").is_none());
    }
}
