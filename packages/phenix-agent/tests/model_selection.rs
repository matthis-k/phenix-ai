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
        run_turn(&generation, "context".into(), 256, |event| {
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
    run_turn(&generation, "hello".into(), 256, |event| {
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
