use std::sync::Arc;
use std::time::Instant;

use gobby_codeindex::jobs::native::trigger_step;
use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::periodic::NativeContext;

use super::install;

#[test]
fn serve_shares_an_idle_edit_trigger_with_the_native_tick() {
    const DATABASE_URL: &str = "postgresql://fixture@127.0.0.1:9/fixture";
    let home = tempfile::tempdir().expect("an isolated home");
    std::fs::write(
        home.path().join("machine_id"),
        "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01",
    )
    .expect("the fixture machine id");
    let pool = crate::native_pools::build_serve(DATABASE_URL).expect("an unconnected pool");
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    install(&mut extensions);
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
            fence: None,
            family: Some(&family),
            native_families: None,
            clock: None,
        })
        .is_ok(),
        "the native edit tick can bind to the composed family"
    );
}
