use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use gobby_codeindex::jobs::native::{FAMILY, trigger_step};
use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::bootstrap::{RouteBackend, RunMode};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::periodic::NativeContext;
use gobby_core::write_fence::WriteFence;

use super::install_for_native;
use crate::front_door::registry::FAMILIES;

#[test]
fn serve_exposes_no_edit_trigger_without_a_native_hub_consumer() {
    for (mode, backend) in [
        (RunMode::Hub, None),
        (RunMode::Hub, Some(RouteBackend::Proxy)),
        (RunMode::Hub, Some(RouteBackend::Compare)),
        (RunMode::Node, Some(RouteBackend::Native)),
    ] {
        let mut routes = BTreeMap::new();
        if let Some(backend) = backend {
            routes.insert(FAMILY.to_owned(), backend);
        }
        let mut extensions = Extensions::new();
        install_for_native(&mut extensions, mode, FAMILIES, &routes);
        assert!(
            extensions.get::<EditTrigger>().is_none(),
            "unexpected edit trigger for {mode:?} with {backend:?}"
        );
    }
}

#[test]
fn serve_exposes_the_edit_trigger_for_native_standalone() {
    let mut extensions = Extensions::new();
    let routes = BTreeMap::from([(FAMILY.to_owned(), RouteBackend::Native)]);
    install_for_native(&mut extensions, RunMode::Standalone, FAMILIES, &routes);
    assert!(extensions.get::<EditTrigger>().is_some());
}

#[test]
fn serve_shares_an_idle_edit_trigger_with_the_native_tick() {
    const DATABASE_URL: &str = "postgresql://fixture@127.0.0.1:9/fixture";
    let home = tempfile::tempdir().expect("an isolated home");
    std::fs::write(
        home.path().join("machine_id"),
        "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01",
    )
    .expect("the fixture machine id");
    let fence = WriteFence::new("test-deployment", 1);
    let pool = crate::native_pools::build_serve(DATABASE_URL)
        .expect("an unconnected pool")
        .with_fence(fence.clone());
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    let routes = BTreeMap::from([(FAMILY.to_owned(), RouteBackend::Native)]);
    install_for_native(&mut extensions, RunMode::Hub, FAMILIES, &routes);
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config,
        home: home.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: extensions.clone(),
    });
    let notifier_trigger = extensions
        .get::<EditTrigger>()
        .expect("serve installs the shared edit trigger");
    let family_trigger = family
        .extension::<EditTrigger>()
        .expect("the native family can retrieve the edit trigger");
    assert!(Arc::ptr_eq(&notifier_trigger, &family_trigger));
    assert!(!family_trigger.is_ready(Instant::now()));
    assert!(
        trigger_step(&NativeContext {
            database_url: DATABASE_URL,
            home: home.path(),
            fence: Some(&fence),
            family: Some(&family),
            native_families: None,
            clock: None,
        })
        .is_ok(),
        "the native edit tick can bind to the composed family"
    );
}
