//! Provider selection through actual host composition and turn execution.

use phenix_agent::{
    AgentEvent,
    frontend::run_turn,
    harness::{self, Composition, Environment, Models},
    mock::MockModel,
    model::{fake, selection::ModelSelection},
};
use phenix_kernel::Key;
use std::collections::BTreeMap;

fn candidates() -> Models<'static> {
    Models::new()
        .with_provider("provider-a", |_| MockModel {
            label: "small".into(),
            use_tool: false,
            ..Default::default()
        })
        .with_provider("provider-b", |context| fake::provider(context.clone()))
}

#[test]
fn selected_provider_executes_and_unselected_revision_is_not_published() {
    for advanced in [false, true] {
        let additional = if advanced {
            BTreeMap::from([("remote".into(), Environment::new())])
        } else {
            BTreeMap::new()
        };
        let host = harness::compose_selected(
            candidates(),
            ModelSelection {
                required_capabilities: ["reasoning".into()].into(),
                ..Default::default()
            },
            Environment::new(),
            additional,
            Composition::default(),
        )
        .unwrap();
        let names: Vec<_> = host
            .plugins()
            .snapshots()
            .map(|snapshot| snapshot.name().to_owned())
            .collect();
        assert!(names.iter().any(|name| name == "provider-b"));
        assert!(!names.iter().any(|name| name == "provider-a"));

        let generation = host.active().unwrap();
        let mut events = Vec::new();
        run_turn(&generation, "context".into(), Default::default(), |event| {
            events.push(event.clone());
        })
        .unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ModelInfo(profile) if profile.provider == "fake-provider"
        )));
        let context = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::Delta(text) => Some(text),
                _ => None,
            })
            .unwrap();
        assert!(context.contains("local"));
        assert_eq!(context.contains("remote"), advanced);
    }
}

#[test]
fn explicit_offer_runs_the_other_provider() {
    let host = harness::compose_selected(
        candidates(),
        ModelSelection {
            offer: Some(Key::new("provider-a", "model")),
            ..Default::default()
        },
        Environment::new(),
        BTreeMap::new(),
        Composition::default(),
    )
    .unwrap();
    let generation = host.active().unwrap();
    let mut answer = String::new();
    run_turn(&generation, "hello".into(), Default::default(), |event| {
        if let AgentEvent::Delta(text) = event {
            answer.push_str(text);
        }
    })
    .unwrap();
    assert_eq!(answer, "small: hello");
}

#[test]
fn ambiguity_and_missing_candidates_are_not_implicit_defaults() {
    for (selection, expected) in [
        (ModelSelection::default(), "ambiguous model selection"),
        (
            ModelSelection {
                provider: Some("absent".into()),
                ..Default::default()
            },
            "no matching model offer",
        ),
    ] {
        let error = harness::compose_selected(
            candidates(),
            selection,
            Environment::new(),
            BTreeMap::new(),
            Composition::default(),
        )
        .err()
        .expect("selection must fail");
        assert!(error.to_string().contains(expected));
    }
}

struct ModelBundle;

impl phenix_plugin::PluginInstance for ModelBundle {
    fn contribute(
        &self,
        registrar: &mut phenix_plugin::Registrar,
    ) -> Result<(), phenix_plugin::Failure> {
        use phenix_agent::model::{Model, ModelProfile, context::ModelContext};
        for (offer, model, capability) in [
            ("fast", "chat/tiny", "text"),
            ("deep", "chat/large", "vision"),
        ] {
            Model::new(
                format!("process-{offer}"),
                ModelProfile::new("cloud", model).capability(capability),
                ModelContext::default(),
                move || MockModel {
                    label: model.into(),
                    use_tool: false,
                    ..Default::default()
                },
            )
            .with_offer(format!("build-{offer}"), offer)
            .contribute(registrar)?;
        }
        Ok(())
    }
}

#[test]
fn profiles_select_and_run_their_own_offers_within_one_revision() {
    let build = |selection| {
        harness::compose_selected(
            Models::new().with_provider("independent", |_| ModelBundle),
            selection,
            Environment::new(),
            BTreeMap::new(),
            Composition::default(),
        )
    };
    for (offer, model, capability, other) in [
        ("fast", "chat/tiny", "text", "deep"),
        ("deep", "chat/large", "vision", "fast"),
    ] {
        let selection = ModelSelection {
            provider: Some("cloud".into()),
            model: Some(model.into()),
            required_capabilities: [capability.into()].into(),
            ..Default::default()
        };
        let host = build(selection.clone()).unwrap();
        let generation = host.active().unwrap();
        assert!(
            generation
                .compiled()
                .inspect(&format!("process-{other}"))
                .is_err()
        );
        let published = selection.select(host.plugins().snapshots()).unwrap();
        assert_eq!(published.component.offer, Key::new("independent", offer));
        assert_eq!(
            published.component.producer,
            Key::new("independent", format!("build-{offer}"))
        );
        let mut answer = String::new();
        run_turn(&generation, "prompt".into(), Default::default(), |event| {
            if let AgentEvent::Delta(text) = event {
                answer.push_str(text);
            }
        })
        .unwrap();
        assert_eq!(answer, format!("{model}: prompt"));
    }
    let provider = ModelSelection {
        provider: Some("cloud".into()),
        ..Default::default()
    };
    assert!(
        build(provider)
            .err()
            .unwrap()
            .to_string()
            .contains("ambiguous")
    );
    let mismatch = ModelSelection {
        offer: Some(Key::new("independent", "fast")),
        required_capabilities: ["vision".into()].into(),
        ..Default::default()
    };
    assert!(
        build(mismatch)
            .err()
            .unwrap()
            .to_string()
            .contains("no matching model offer")
    );
}
