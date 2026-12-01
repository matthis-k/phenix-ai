//! Independently authored bundles: selecting an offer must not activate siblings.
use phenix_agent::{
    AgentEvent, CONTRACTS_PLUGIN, MODEL_CONTRACT,
    frontend::run_turn,
    harness::{self, Composition, Environment, Models},
    mock::MockModel,
    model::selection::ModelSelection,
    tools::Tool,
};
use phenix_graph::{ComponentDef, Process, ProcessContext, Step, ValidatedResourceSet};
use phenix_kernel::{Contribution, Key};
use phenix_plugin::{Failure, PluginInstance, Registrar};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

struct Tools(Arc<AtomicUsize>);
impl PluginInstance for Tools {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), Failure> {
        Tool::new("selected", |text: String| Ok(text.to_uppercase())).register(registrar)?;
        let spawned = self.0.clone();
        Tool::stateful(
            "unused",
            move || {
                spawned.fetch_add(1, Ordering::SeqCst);
            },
            |_, text: String| Ok(text),
        )
        .register(registrar)
    }
}

#[test]
fn tool_subset_executes_in_both_profiles_without_spawning_siblings() {
    for advanced in [false, true] {
        let unused = Arc::new(AtomicUsize::new(0));
        let tools = Environment::new().with_plugin(
            "tools",
            Tools(unused.clone()),
            [("selected".into(), ValidatedResourceSet::default())].into(),
        );
        let (local, additional, environment) = if advanced {
            (
                Environment::new(),
                [("remote".into(), tools)].into(),
                "remote",
            )
        } else {
            (tools, BTreeMap::new(), "local")
        };
        let host = harness::compose(
            |context| {
                assert!(!context.tools[environment].contains_key("unused"));
                MockModel {
                    environment: environment.into(),
                    tool_by_prompt: [("hello".into(), "selected".into())].into(),
                    ..Default::default()
                }
            },
            local,
            additional,
            Composition::default(),
        )
        .unwrap();
        let generation = host.active().unwrap();
        assert!(generation.compiled().inspect("unused").is_err());
        let mut answer = String::new();
        run_turn(&generation, "hello".into(), 256, |event| {
            if let AgentEvent::Delta(text) = event {
                answer.push_str(text);
            }
        })
        .unwrap();
        assert_eq!(answer, "mock: HELLO");
        assert_eq!(unused.load(Ordering::SeqCst), 0);
    }
}

struct Idle;
impl Process for Idle {
    fn step(&mut self, _: &mut ProcessContext) -> Result<Step, phenix_graph::Failure> {
        Ok(Step::Complete)
    }
}
struct ModelsInOneRevision(Arc<AtomicUsize>);
impl PluginInstance for ModelsInOneRevision {
    fn contribute(&self, registrar: &mut Registrar) -> Result<(), Failure> {
        for name in ["small", "large"] {
            let prepared = self.0.clone();
            Contribution::offered_component(
                name,
                format!("model-{name}"),
                name,
                Key::new(CONTRACTS_PLUGIN, MODEL_CONTRACT),
                &phenix_agent::model_contract(),
                ComponentDef::primitive(
                    phenix_agent::model_contract().required().clone(),
                    Arc::new(|| Idle),
                ),
            )?
            .prepare(move |_| {
                if name == "large" {
                    prepared.fetch_add(1, Ordering::SeqCst);
                }
                Ok(Default::default())
            })
            .register(registrar)?;
        }
        Ok(())
    }
}

#[test]
fn explicit_model_offer_selects_its_producer_without_preparing_siblings() {
    let prepared = Arc::new(AtomicUsize::new(0));
    let host = harness::compose_selected(
        Models::new().with_provider("provider", |_| ModelsInOneRevision(prepared.clone())),
        ModelSelection {
            offer: Some(Key::new("provider", "small")),
            ..Default::default()
        },
        Environment::new(),
        BTreeMap::new(),
        Composition::default(),
    )
    .unwrap();
    let generation = host.active().unwrap();
    assert!(generation.compiled().inspect("model-small").is_ok());
    assert!(generation.compiled().inspect("model-large").is_err());
    assert_eq!(prepared.load(Ordering::SeqCst), 0);
}
