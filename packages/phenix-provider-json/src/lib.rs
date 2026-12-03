//! Explicit bridges from native tool contracts to JSON provider protocols.
//! A native wire schema is not a JSON Schema; neither is inferred from the other.
//! No graph authority, plugin selection, or network protocol lives here.

use phenix_agent::{ToolValue, model::context::ToolCatalog, tools::ToolDescriptor};
use phenix_graph::{ContractValue, Failure, Schema};
use phenix_plugin::{Contribution, PluginSnapshot};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::sync::Arc;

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
    // Dropped after the callbacks; a detached codec still owns its revision.
    lease: Option<Arc<dyn Send + Sync>>,
}

impl Codec {
    pub fn new<T: ContractValue>(
        json_schema: Value,
        decode: impl Fn(Value) -> Result<T, Failure> + Send + Sync + 'static,
        encode: impl Fn(T) -> Result<Value, Failure> + Send + Sync + 'static,
    ) -> Self {
        Self {
            native: T::schema(),
            json_schema,
            decode: Arc::new(move |value| decode(value).map(|value| ToolValue::new(&value))),
            encode: Arc::new(move |value| encode(value.decode::<T>()?)),
            lease: None,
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
        (self.decode)(value).map_err(|error| self.lease_failure(error))
    }

    pub fn encode(&self, value: &ToolValue) -> Result<Value, Failure> {
        (self.encode)(value).map_err(|error| self.lease_failure(error))
    }
    fn lease_failure(&self, error: Failure) -> Failure {
        match &self.lease {
            Some(lease) => error.with_lease(lease.clone()),
            None => error,
        }
    }
}

/// Text tools use the same registration mechanism as all other codecs.
/// Provider-specific argument envelopes belong in the protocol adapter.
pub fn text() -> Codec {
    Codec::serde::<String>(json!({"type": "string"}))
}

/// A JSON mapping offered by a plugin. IDs identify contributions, while
/// registration conflicts are checked by the complete native schema.
pub struct CodecContribution {
    id: String,
    codec: Codec,
}

impl CodecContribution {
    pub fn new(id: impl Into<String>, codec: Codec) -> Self {
        Self {
            id: id.into(),
            codec,
        }
    }
}

impl Contribution for CodecContribution {
    const KIND: &'static str = "provider-json.codec";

    fn id(&self) -> &str {
        &self.id
    }
}

#[derive(Clone, Default)]
pub struct Codecs {
    codecs: Vec<Codec>,
}

impl Codecs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, codec: Codec) -> Result<(), Failure> {
        if self.get(codec.native()).is_some() {
            return Err(fail("duplicate JSON codec for native tool schema"));
        }
        self.codecs.push(codec);
        Ok(())
    }

    /// Bind one host-selected contribution from an exact plugin revision.
    /// This does not select, activate or grant a native tool.
    pub fn register_selected(
        &mut self,
        snapshot: &PluginSnapshot,
        id: &str,
    ) -> Result<(), Failure> {
        let handle = snapshot
            .bind::<CodecContribution>(id, |_| Ok(()))
            .map_err(|cause| Failure::external("could not bind selected JSON codec", cause))?;
        let mut codec = handle.codec.clone();
        let lease = Arc::new(handle);
        // Retain any prior revision if an integration re-offers a leased codec.
        codec.lease = Some(Arc::new((codec.lease.take(), lease)));
        self.register(codec)
    }

    pub fn get(&self, schema: &Schema) -> Option<&Codec> {
        self.codecs.iter().find(|codec| codec.native() == schema)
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
                    .get(&descriptor.arguments)
                    .ok_or_else(|| fail(format!("missing argument codec: {environment}/{name}")))?;
                let result = self
                    .get(&descriptor.result)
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
                    "number",
                    Codec::new::<i64>(
                        json!({"type": "integer"}),
                        |value| value.as_i64().ok_or_else(|| fail("number required")),
                        |number| {
                            if number >= 0 {
                                Ok(json!(number))
                            } else {
                                Err(fail("negative result"))
                            }
                        },
                    ),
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
