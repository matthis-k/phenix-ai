mod support;
use phenix_graph::{
    ComponentDef,
    compose::{Edit, Footprint, NetworkPatch},
};
use phenix_kernel::{BuildOptions, ConfigurationError, Contribution, Kernel, Key};
use phenix_plugin::{Failure, PluginInstance, Registrar};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct Bundle {
    dependency: bool,
    callbacks: Arc<AtomicUsize>,
}
impl PluginInstance for Bundle {
    fn contribute(&self, into: &mut Registrar) -> Result<(), Failure> {
        let mut selected = Contribution::new(
            "chosen",
            NetworkPatch::new([Edit::add("chosen", ComponentDef::map(|n: i64| n))]),
        );
        if self.dependency {
            selected = selected.after([Key::new(into.owner(), "helper")]);
        }
        selected.register(into)?;
        Contribution::new("helper", NetworkPatch::new([])).register(into)?;
        let calls = self.callbacks.clone();
        Contribution::new("inactive", NetworkPatch::new([]))
            .prepare(move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(Default::default())
            })
            .register(into)
    }
}
fn build(
    dependency: bool,
    selected: &[&str],
    grant: bool,
    callbacks: Arc<AtomicUsize>,
) -> Result<Kernel, phenix_kernel::ResolutionError> {
    let snapshot = support::snapshot(
        "bundle",
        Bundle {
            dependency,
            callbacks,
        },
    );
    let mut options = BuildOptions {
        enabled_contributions: Some(
            selected
                .iter()
                .map(|name| Key::new("bundle", *name))
                .collect(),
        ),
        ..Default::default()
    };
    if grant {
        options
            .composition
            .entry(Key::new("bundle", "chosen"))
            .or_default()
            .grants
            .insert(Footprint::Component("chosen".into()));
    }
    Kernel::build_with_options("selection", [snapshot], options)
}

#[test]
fn activation_is_explicit_and_never_grants_writes_or_dependencies() {
    let callbacks = Arc::new(AtomicUsize::new(0));
    assert!(build(false, &["chosen"], true, callbacks.clone()).is_ok());
    assert!(build(false, &["chosen"], false, callbacks.clone()).is_err());
    let missing = build(true, &["chosen"], true, callbacks.clone())
        .err()
        .unwrap();
    assert!(
        matches!(missing, phenix_kernel::ResolutionError::Invalid(ref cause) if matches!(cause.as_ref(), ConfigurationError::MissingDependency { .. }))
    );
    assert!(build(true, &["chosen", "helper"], true, callbacks.clone()).is_ok());
    let unknown = build(false, &["absent"], true, callbacks.clone())
        .err()
        .unwrap();
    assert!(
        matches!(unknown, phenix_kernel::ResolutionError::Invalid(ref cause) if matches!(cause.as_ref(), ConfigurationError::UnknownContribution { .. }))
    );
    assert_eq!(callbacks.load(Ordering::SeqCst), 0);
}

#[test]
fn an_inactive_import_does_not_resolve_or_run_its_callback() {
    struct InactiveImport;
    impl PluginInstance for InactiveImport {
        fn contribute(&self, into: &mut Registrar) -> Result<(), Failure> {
            Contribution::new("inactive", NetworkPatch::new([]))
                .import("missing", Key::new("absent", "contract"))
                .prepare(|_| panic!("inactive preparation must not run"))
                .register(into)
        }
    }
    let snapshot = support::snapshot("bundle", InactiveImport);
    let options = BuildOptions {
        enabled_contributions: Some(Default::default()),
        ..Default::default()
    };
    Kernel::build_with_options("empty", [snapshot.clone()], options).unwrap();
    assert!(
        Kernel::build_with_options("default-all", [snapshot], BuildOptions::default()).is_err()
    );
}
