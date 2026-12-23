//! Outside provider plugin for the launcher's Nix override.
use humantime as _;
use phenix_graph::Failure;
use phenix_provider::{ApiKey, Endpoint, ProviderDefinition};
use phenix_provider_openai::ChatCompletions;

pub fn definition() -> Result<ProviderDefinition, Failure> {
    ProviderDefinition::single(
        "example-rust",
        Endpoint::new("https://rust.example.com/v1")?,
        ApiKey::bearer(),
        ChatCompletions::default(),
    )
}
