//! The plugin manifest format: an object keyed by plugin name. Each value has
//! exactly one of these forms:
//!
//! - `plugin`: a Rust entry point (`package`, `entry`) returning a
//!   `Result<impl PluginInstance, Failure>`. It can contribute anything.
//!   `package` names the Cargo dependency that owns `entry`, for tools that
//!   edit Cargo dependencies.
//! - `provider`: data for a provider (`id`, `endpoint`, `auth`, `protocol`).
//!   `protocol` maps protocol IDs to options for the plugin offering them.
//!
//! Unknown keys and malformed entry paths are errors here. Endpoints,
//! identities, protocols and their options are validated when plugins load.
use serde::Deserialize;
use std::{collections::BTreeMap, fmt::Write};

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Plugin {
    Plugin(Entry),
    Provider(Provider),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    package: String,
    entry: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Provider {
    id: String,
    endpoint: String,
    auth: Auth,
    protocol: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Auth {
    Bearer,
    Anonymous,
    /// An API key sent in the named header.
    Header(String),
}

/// Emit a slice expression of `(plugin name, constructor)` pairs.
pub fn generate(json: &str) -> Result<String, String> {
    let plugins: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(json).map_err(|error| error.to_string())?;
    let mut code = String::from("&[\n");
    for (name, plugin) in plugins {
        let constructor = serde_json::from_value(plugin)
            .map_err(|error| error.to_string())
            .and_then(constructor)
            .map_err(|error| format!("plugin {name:?}: {error}"))?;
        writeln!(code, "    ({name:?}, || {constructor}),").expect("write to string");
    }
    code.push_str("]\n");
    Ok(code)
}

fn constructor(plugin: Plugin) -> Result<String, String> {
    let provider = match plugin {
        Plugin::Plugin(Entry { package, entry }) => {
            if package.is_empty() || !is_path(&entry) {
                return Err(format!(
                    "expected a package and a crate::function entry, got {package:?} and {entry:?}"
                ));
            }
            return Ok(format!("Ok(Box::new(::{entry}()?))"));
        }
        Plugin::Provider(provider) => provider,
    };
    let Provider {
        id,
        endpoint,
        auth,
        protocol,
    } = provider;
    let auth = match auth {
        Auth::Bearer => "::phenix_provider::ApiKey::bearer()".into(),
        Auth::Anonymous => "::phenix_provider::Anonymous".into(),
        Auth::Header(name) => format!("::phenix_provider::ApiKey::header({name:?})?"),
    };
    let protocols: Vec<_> = protocol
        .into_iter()
        .map(|(id, options)| (id, options.to_string()))
        .collect();
    Ok(format!(
        "provider({id:?}, {endpoint:?}, {auth}, &{protocols:?})"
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
