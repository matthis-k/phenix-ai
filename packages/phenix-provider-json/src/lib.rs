//! Explicit bridges from native tool contracts to JSON provider protocols.
//! A native wire schema is not a JSON Schema; neither is inferred from the other.
//! No graph authority, plugin selection, or network protocol lives here.

use phenix_agent::{
    ToolCall, ToolOutcome, ToolValue,
    harness::ToolContributions,
    model::context::ToolCatalog,
    tools::{Tool, ToolDescriptor},
};
use phenix_graph::{ContractValue, Failure, Schema};
use phenix_plugin::{Contribution, ContributionHandle, PluginInstance, PluginSnapshot, Registrar};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

#[cfg(target_os = "linux")]
pub mod workspace;

type Decode = dyn Fn(Value) -> Result<ToolValue, Failure> + Send + Sync;
type Encode = dyn Fn(&ToolValue) -> Result<Value, Failure> + Send + Sync;

/// One explicit mapping for a complete native schema, not just its name.
#[derive(Clone)]
pub struct Codec {
    native: Schema,
    json_schema: Value,
    decode: Arc<Decode>,
    encode: Arc<Encode>,
    // Drop callbacks before releasing any revision whose code they use.
    leases: Vec<Arc<dyn Send + Sync>>,
}

impl Codec {
    pub fn new<T: ContractValue>(
        json_schema: Value,
        decode: impl Fn(Value) -> Result<T, Failure> + Send + Sync + 'static,
        encode: impl Fn(T) -> Result<Value, Failure> + Send + Sync + 'static,
    ) -> Self {
        Self {
            leases: Vec::new(),
            native: T::schema(),
            json_schema,
            decode: Arc::new(move |value| decode(value).map(|value| ToolValue::new(&value))),
            encode: Arc::new(move |value| encode(value.decode::<T>()?)),
        }
    }

    /// Use serde for ordinary serializable types. The caller supplies the
    /// provider-facing schema and is responsible for its semantic accuracy.
    pub fn serde<T: ContractValue + Serialize + DeserializeOwned>(json_schema: Value) -> Self {
        Self::new::<T>(
            json_schema,
            |value| serde_json::from_value(value).map_err(|_| fail("invalid JSON tool arguments")),
            |value| {
                serde_json::to_value(value).map_err(|_| fail("tool result JSON encoding failed"))
            },
        )
    }

    pub fn native(&self) -> &Schema {
        &self.native
    }

    pub fn json_schema(&self) -> &Value {
        &self.json_schema
    }

    pub fn decode(&self, value: Value) -> Result<ToolValue, Failure> {
        (self.decode)(value).map_err(|error| self.retain(error))
    }

    pub fn encode(&self, value: &ToolValue) -> Result<Value, Failure> {
        (self.encode)(value).map_err(|error| self.retain(error))
    }

    fn retain(&self, failure: Failure) -> Failure {
        self.leases
            .iter()
            .fold(failure, |error, lease| error.with_lease(lease.clone()))
    }
}

/// Text tools use the same registration mechanism as all other codecs.
/// Provider-specific argument envelopes belong in the protocol adapter.
pub fn text() -> Codec {
    Codec::serde::<String>(json!({"type": "string"}))
}

/// JSON mappings under a host-selected ID. A tool can use its offer ID
/// to attach scoped mappings to the same plugin revision.
#[derive(Clone)]
pub struct CodecContribution {
    id: String,
    codecs: Vec<Codec>,
}

impl CodecContribution {
    pub fn new(id: impl Into<String>, codecs: impl IntoIterator<Item = Codec>) -> Self {
        Self {
            id: id.into(),
            codecs: codecs.into_iter().collect(),
        }
    }

    fn leased(handle: ContributionHandle<Self>) -> Vec<Codec> {
        let handle = Arc::new(handle);
        handle
            .codecs
            .iter()
            .cloned()
            .map(|mut codec| {
                codec.leases.push(handle.clone());
                codec
            })
            .collect()
    }
}

impl Contribution for CodecContribution {
    const KIND: &'static str = "provider-json.codec";
    fn id(&self) -> &str {
        &self.id
    }
}

/// Publish a standard tool and its JSON adapters in one revision.
pub fn with_codecs(tool: Tool, codecs: impl IntoIterator<Item = Codec>) -> impl PluginInstance {
    struct IntegratedTool(Tool, CodecContribution);
    impl PluginInstance for IntegratedTool {
        fn contribute(&self, into: &mut Registrar) -> Result<(), phenix_plugin::Failure> {
            let mut bundle = Registrar::new(into.owner())?;
            self.0.contribute(&mut bundle)?;
            bundle.add(self.1.clone())?;
            into.merge(bundle.finish())
        }
    }
    let package = CodecContribution::new(tool.name(), codecs);
    IntegratedTool(tool, package)
}

#[derive(Clone, Default)]
pub struct Codecs {
    codecs: Vec<Codec>,
    tools: BTreeMap<String, BTreeMap<String, Vec<Codec>>>,
}

impl Codecs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, codec: Codec) -> Result<(), Failure> {
        Self::insert(&mut self.codecs, [codec], None)
    }

    /// Register a standalone integration chosen by the host. A conflict rejects
    /// the complete contribution. Binding codecs never grants a tool.
    pub fn register_selected(
        &mut self,
        snapshot: &PluginSnapshot,
        id: &str,
    ) -> Result<(), Failure> {
        let handle = snapshot
            .bind::<CodecContribution>(id, |_| Ok(()))
            .map_err(|error| Failure::external("could not bind selected JSON codec", error))?;
        Self::insert(&mut self.codecs, CodecContribution::leased(handle), None)
    }

    pub fn get(&self, schema: &Schema) -> Option<&Codec> {
        self.codecs.iter().find(|codec| codec.native() == schema)
    }

    /// Bind adapters from the chosen offers. A scoped mapping takes precedence
    /// over a host-wide mapping for the same schema.
    pub fn with_selected(mut self, tools: &ToolContributions) -> Result<Self, Failure> {
        for entry in tools.iter::<CodecContribution>() {
            let (environment, name, contribution) = entry
                .map_err(|error| Failure::external("could not bind selected JSON codec", error))?;
            self.insert_for(environment, name, CodecContribution::leased(contribution))?;
        }
        Ok(self)
    }

    /// Retain a scoped mapping explicitly, including for historical data.
    pub fn register_for(
        &mut self,
        environment: &str,
        name: &str,
        codec: Codec,
    ) -> Result<(), Failure> {
        self.insert_for(environment, name, [codec])
    }

    fn insert_for(
        &mut self,
        environment: &str,
        name: &str,
        codecs: impl IntoIterator<Item = Codec>,
    ) -> Result<(), Failure> {
        let entries = self
            .tools
            .entry(environment.into())
            .or_default()
            .entry(name.into())
            .or_default();
        Self::insert(entries, codecs, Some((environment, name)))
    }

    fn insert(
        entries: &mut Vec<Codec>,
        codecs: impl IntoIterator<Item = Codec>,
        scope: Option<(&str, &str)>,
    ) -> Result<(), Failure> {
        let previous = entries.len();
        for codec in codecs {
            if entries.iter().any(|entry| entry.native() == codec.native()) {
                entries.truncate(previous);
                return Err(match scope {
                    Some((environment, name)) => {
                        fail(format!("duplicate JSON codec for {environment}/{name}"))
                    }
                    None => fail("duplicate JSON codec for native tool schema"),
                });
            }
            entries.push(codec);
        }
        Ok(())
    }

    pub fn for_tool(&self, environment: &str, name: &str, schema: &Schema) -> Option<&Codec> {
        self.tools
            .get(environment)
            .and_then(|tools| tools.get(name))
            .and_then(|codecs| codecs.iter().find(|codec| codec.native() == schema))
            .or_else(|| self.get(schema))
    }

    /// Resolve only the selected model-visible tools, preserving environment
    /// identity. Missing codecs fail explicitly instead of hiding selected tools.
    pub fn bind(&self, catalog: &ToolCatalog) -> Result<Vec<Binding>, Failure> {
        let mut bindings = Vec::new();
        for (environment, tools) in catalog {
            for (name, descriptor) in tools {
                if &descriptor.name != name {
                    return Err(fail("inconsistent selected tool identity"));
                }
                let arguments = self
                    .for_tool(environment, name, &descriptor.arguments)
                    .ok_or_else(|| fail(format!("missing argument codec: {environment}/{name}")))?;
                let result = self
                    .for_tool(environment, name, &descriptor.result)
                    .ok_or_else(|| fail(format!("missing result codec: {environment}/{name}")))?;
                bindings.push(Binding {
                    environment: environment.clone(),
                    descriptor: descriptor.clone(),
                    arguments: arguments.clone(),
                    result: result.clone(),
                });
            }
        }
        Ok(bindings)
    }

    /// The JSON form of a call's outcome that models receive.
    pub fn outcome(&self, call: &ToolCall, outcome: &ToolOutcome) -> Result<Value, Failure> {
        let output = outcome
            .output()
            .map(|output| {
                self.for_tool(&call.environment, &call.name, output.schema())
                    .ok_or_else(|| fail("missing JSON codec for tool output"))?
                    .encode(output)
            })
            .transpose()?;
        Ok(json!({"output": output, "failure": outcome.failure()}))
    }
}

/// A selected tool's JSON-facing metadata and conversions, not an execution
/// handle. Provider adapters must still submit calls through the normal loop.
#[derive(Clone)]
pub struct Binding {
    environment: String,
    descriptor: ToolDescriptor,
    arguments: Codec,
    result: Codec,
}

impl Binding {
    pub fn environment(&self) -> &str {
        &self.environment
    }

    pub fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    pub fn arguments(&self) -> &Codec {
        &self.arguments
    }

    pub fn result(&self) -> &Codec {
        &self.result
    }

    /// Model-visible text that keeps equal names in two environments apart.
    pub fn description(&self) -> String {
        let ToolDescriptor {
            name, description, ..
        } = &self.descriptor;
        format!("{}/{name}: {description}", self.environment)
    }

    /// Providers require an object, while a native argument may be any JSON
    /// value. The object has exactly one field, `value`.
    pub fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"value": self.arguments.json_schema()},
            "required": ["value"],
            "additionalProperties": false
        })
    }

    /// Decode arguments that follow [`Self::parameters`]. This requests the
    /// tool; it does not run it.
    pub fn call(&self, arguments: &Value) -> Result<ToolCall, Failure> {
        let value = arguments
            .as_object()
            .filter(|object| object.len() == 1)
            .and_then(|object| object.get("value"))
            .ok_or_else(|| fail("tool arguments must be an object with only `value`"))?;
        Ok(ToolCall {
            name: self.descriptor.name.clone(),
            environment: self.environment.clone(),
            arguments: self.arguments.decode(value.clone())?,
        })
    }
}

fn fail(message: impl Into<String>) -> Failure {
    Failure::application_message(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn selected_codecs_and_escaping_failures_keep_the_plugin_revision_alive() {
        use phenix_plugin::{PluginCatalog, PluginInstance, Registrar};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Integration(Arc<AtomicUsize>);
        impl PluginInstance for Integration {
            fn contribute(&self, out: &mut Registrar) -> Result<(), phenix_plugin::Failure> {
                out.add(CodecContribution::new(
                    "conflicting",
                    [text(), Codec::serde::<i64>(json!({"type":"integer"}))],
                ))?;
                out.add(CodecContribution::new(
                    "number",
                    [Codec::new::<i64>(
                        json!({"type": "integer"}),
                        |value| value.as_i64().ok_or_else(|| fail("number required")),
                        |number| {
                            if number >= 0 {
                                Ok(json!(number))
                            } else {
                                Err(fail("negative result"))
                            }
                        },
                    )],
                ))
            }
        }
        impl Drop for Integration {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let mut catalog = PluginCatalog::new();
        let key = catalog
            .register("fixture.json", |drops| Ok(Integration(drops)))
            .unwrap();
        let mut loaded = catalog.instance();
        let selected = loaded.load(&key, drops.clone()).unwrap();
        let mut codecs = Codecs::new();
        assert!(codecs.register_selected(&selected, "not-selected").is_err());
        assert!(codecs.get(&i64::schema()).is_none());
        codecs.register_selected(&selected, "number").unwrap();
        assert!(codecs.register_selected(&selected, "number").is_err());
        assert!(codecs.register_selected(&selected, "conflicting").is_err());
        assert!(codecs.get(&String::schema()).is_none());
        let next = loaded.reload(&key, drops.clone()).unwrap();
        assert!(!Arc::ptr_eq(
            selected.revision_identity(),
            next.revision_identity()
        ));
        // A competing mapping for the identical complete schema cannot replace it.
        assert!(codecs.register_selected(&next, "number").is_err());

        let retained = codecs.get(&i64::schema()).unwrap().clone();
        drop(codecs);
        drop(selected);
        assert!(retained.encode(&ToolValue::new(&7_i64)).is_ok());
        let decode_error = retained.decode(json!("bad")).err().unwrap();
        let encode_error = retained.encode(&ToolValue::new(&-7_i64)).unwrap_err();
        drop(retained);
        drop(next);
        loaded.unload(&key).unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        drop(decode_error);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        drop(encode_error);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn typed_codecs_share_registration_without_special_text_path() {
        let mut codecs = Codecs::new();
        codecs.register(text()).unwrap();
        codecs
            .register(Codec::serde::<i64>(json!({"type": "integer"})))
            .unwrap();
        assert!(codecs.register(text()).is_err());

        let integer = codecs.get(&i64::schema()).unwrap();
        let native = integer.decode(json!(42)).unwrap();
        assert_eq!(native.decode::<i64>().unwrap(), 42);
        assert_eq!(integer.encode(&native).unwrap(), json!(42));
        assert!(integer.decode(json!("42")).is_err());
        assert!(integer.encode(&ToolValue::from("42")).is_err());
    }

    #[test]
    fn custom_mapping_needs_no_serde_implementation_on_native_type() {
        let codec = Codec::new::<String>(
            json!({"type": "object", "properties": {"value": {"type": "string"}}}),
            |value| {
                value["value"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| fail("missing value"))
            },
            |text| Ok(json!({"value": text})),
        );
        let value = codec.decode(json!({"value": "hello"})).unwrap();
        assert_eq!(value.as_text(), Some("hello"));
        assert_eq!(codec.encode(&value).unwrap(), json!({"value": "hello"}));
        assert!(codec.decode(json!({"value": 42})).is_err());
    }

    #[test]
    fn bindings_preserve_environment_identity_and_fail_closed_on_missing_codec() {
        let descriptor = ToolDescriptor {
            name: "lookup".into(),
            description: "Find a result".into(),
            arguments: String::schema(),
            result: i64::schema(),
        };
        let catalog = BTreeMap::from([
            (
                "remote".into(),
                BTreeMap::from([("lookup".into(), descriptor.clone())]),
            ),
            (
                "local".into(),
                BTreeMap::from([("lookup".into(), descriptor)]),
            ),
        ]);
        let mut codecs = Codecs::new();
        codecs.register(text()).unwrap();
        assert!(codecs.bind(&catalog).is_err());
        codecs
            .register(Codec::serde::<i64>(json!({"type": "integer"})))
            .unwrap();
        let bindings = codecs.bind(&catalog).unwrap();
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].environment(), "local");
        assert_eq!(bindings[1].environment(), "remote");
        assert_eq!(bindings[0].descriptor().name, "lookup");
        assert_eq!(
            bindings[0].arguments().json_schema(),
            &json!({"type": "string"})
        );
        assert_eq!(
            bindings[0].result().json_schema(),
            &json!({"type": "integer"})
        );
        let mut other = i64::schema();
        other.revision += 1;
        assert!(codecs.get(&other).is_none());
    }
}
