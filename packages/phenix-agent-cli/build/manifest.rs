//! The plugin manifest format: an object keyed by plugin name, whose values
//! are keyed by contribution kind. `provider` is the only kind so far.
//!
//! A provider is either a Rust entry point (`package`, `entry`) or data for a
//! protocol adapter (`id`, `endpoint`, `auth`, `protocol`). `package` names the
//! Cargo dependency that owns `entry`, for tools that edit Cargo dependencies.
//!
//! Unknown keys and malformed entry paths are errors here. The provider library
//! validates endpoints, routes and identities when the plugins load.
use serde::Deserialize;
use std::{collections::BTreeMap, fmt::Write};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plugin {
    // Becomes optional once a second contribution kind exists.
    provider: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    package: String,
    entry: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    id: String,
    endpoint: String,
    auth: Auth,
    protocol: Protocol,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Auth {
    Bearer,
    Anonymous,
    /// An API key sent in the named header.
    Header(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Protocol {
    ChatCompletions(ChatCompletions),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatCompletions {
    route: String,
    catalog: Option<String>,
    /// Set to false for endpoints that reject the `parallel_tool_calls` field.
    #[serde(default = "yes")]
    parallel_tool_calls_parameter: bool,
}

fn yes() -> bool {
    true
}

/// Emit a slice expression of `(plugin name, constructor)` pairs.
pub fn generate(json: &str) -> Result<String, String> {
    let plugins: BTreeMap<String, Plugin> =
        serde_json::from_str(json).map_err(|error| error.to_string())?;
    let mut code = String::from("&[\n");
    for (name, plugin) in plugins {
        let constructor =
            provider(plugin.provider).map_err(|error| format!("plugin {name:?}: {error}"))?;
        writeln!(code, "    ({name:?}, {constructor}),").expect("write to string");
    }
    code.push_str("]\n");
    Ok(code)
}

fn provider(value: serde_json::Value) -> Result<String, String> {
    if value.get("entry").is_some() || value.get("package").is_some() {
        let Entry { package, entry } =
            serde_json::from_value(value).map_err(|error| error.to_string())?;
        if package.is_empty() || !is_path(&entry) {
            return Err(format!(
                "expected a package and a crate::function entry, got {package:?} and {entry:?}"
            ));
        }
        return Ok(format!("::{entry}"));
    }
    let Declaration {
        id,
        endpoint,
        auth,
        protocol: Protocol::ChatCompletions(chat),
    } = serde_json::from_value(value).map_err(|error| error.to_string())?;
    let auth = match auth {
        Auth::Bearer => "ApiKey::bearer()".into(),
        Auth::Anonymous => "Anonymous".into(),
        Auth::Header(name) => format!("ApiKey::header({name:?})?"),
    };
    let ChatCompletions { route, catalog, .. } = &chat;
    let mut protocol = format!("ChatCompletions::with_routes({route:?}, {catalog:?})");
    if !chat.parallel_tool_calls_parameter {
        protocol.push_str(".without_parallel_tool_calls_parameter()");
    }
    Ok(format!(
        "|| ProviderDefinition::single({id:?}, Endpoint::new({endpoint:?})?, {auth}, {protocol})"
    ))
}

fn is_path(entry: &str) -> bool {
    entry.contains("::")
        && entry.split("::").all(|segment| {
            !segment.starts_with(|c: char| c.is_ascii_digit())
                && !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
}
