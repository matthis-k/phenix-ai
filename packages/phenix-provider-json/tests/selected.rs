use phenix_agent::{
    harness::{self, Composition, Environment, Models},
    mock::MockModel,
    tools::Tool,
};
use phenix_graph::{ContractValue, Failure};
use phenix_plugin::{Contribution, PluginInstance, Registrar};
use phenix_provider_json::{Codec, CodecContribution, Codecs, text, with_codecs};
use serde_json::json;
use std::sync::Arc;

struct WrongType;
impl Contribution for WrongType {
    const KIND: &'static str = CodecContribution::KIND;
    fn id(&self) -> &str {
        "wrong-type"
    }
}

struct IndependentTools {
    label: &'static str,
    _revision: Arc<()>,
}
impl PluginInstance for IndependentTools {
    fn contribute(&self, into: &mut Registrar) -> Result<(), phenix_plugin::Failure> {
        let label = self.label;
        let code = Codec::new::<i64>(
            json!({"type":"string"}),
            |_| Err(Failure::application_message("fixture decode failed")),
            move |value| Ok(json!(format!("{label}:{value}"))),
        );
        with_codecs(
            Tool::new("selected", |_: String| Ok::<_, String>(1_i64)),
            [code],
        )
        .contribute(into)?;
        Tool::new("hidden", Ok::<String, String>).register(into)?;
        // A conflict in an unselected sibling must not participate in binding.
        into.add(CodecContribution::new("hidden", [text(), text()]))?;
        Tool::new("wrong-type", Ok::<String, String>).register(into)?;
        into.add(WrongType)?;
        Ok(())
    }
}

#[test]
fn scoped_mappings_retain_the_selected_revision_through_escaping_errors() {
    let token = Arc::new(());
    let retained = Arc::downgrade(&token);
    let environment = |name, token| {
        Environment::new().with_plugin(
            name,
            IndependentTools {
                label: name,
                _revision: token,
            },
            [("selected".into(), Default::default())].into(),
        )
    };
    let mut exported = None;
    let models = Models::new().try_with_tool_contributions("fixture", |context, selected| {
        let mut common = Codecs::new();
        common.register(text())?;
        let codecs = common.with_selected(selected)?;
        let bindings = codecs.bind(&context.tools)?;
        assert_eq!(bindings.len(), 2);
        for binding in bindings {
            let native = phenix_agent::ToolValue::new(&7_i64);
            let owner = if binding.environment() == "local" {
                "local-plugin"
            } else {
                "remote-plugin"
            };
            assert_eq!(
                binding.result().encode(&native)?,
                json!(format!("{owner}:7"))
            );
        }
        exported = codecs
            .for_tool("local", "selected", &i64::schema())
            .cloned();
        Ok(MockModel::default())
    });
    let host = harness::compose_selected(
        models,
        Default::default(),
        environment("local-plugin", token),
        [("remote".into(), environment("remote-plugin", Arc::new(())))].into(),
        Composition::default(),
    )
    .unwrap();
    drop(host);
    let codec = exported.unwrap();
    assert!(retained.upgrade().is_some());
    let error = codec.decode(json!("bad")).unwrap_err();
    drop(codec);
    assert!(retained.upgrade().is_some());
    drop(error);
    assert!(retained.upgrade().is_none());
}

#[test]
fn selected_malformed_companions_fail_before_the_model_runs() {
    for (name, expected) in [
        ("hidden", "duplicate JSON codec for local/hidden"),
        ("wrong-type", "could not bind selected JSON codec"),
    ] {
        let tools = Environment::new().with_plugin(
            "fixture",
            IndependentTools {
                label: "fixture",
                _revision: Arc::new(()),
            },
            [(name.into(), Default::default())].into(),
        );
        let models = Models::new().try_with_tool_contributions("model", |_, selected| {
            let mut common = Codecs::new();
            common.register(text())?;
            common.with_selected(selected)?;
            Ok(MockModel::default())
        });
        let error = harness::compose_selected(
            models,
            Default::default(),
            tools,
            Default::default(),
            Default::default(),
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains(expected), "{error}");
    }
}
