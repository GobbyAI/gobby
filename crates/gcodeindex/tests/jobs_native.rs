//! The code-index step registration's own surface (#26937): the cut predicate adds no second
//! switch, a lease without the family context builds no step, the edit trigger's step (#26944)
//! needs the shared trigger too, and neither a refusal nor a failed projection clear carries
//! any part of the hub's connection string.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gobby_code::node::hub::job_maintenance::ProjectionTargets;
use gobby_codeindex::jobs::native::{
    CUT, cut_active, maintenance_step, projection_clear, sync_step, trigger_step,
};
use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::periodic::NativeContext;
use gobby_core::postgres_pool::{Pool, PoolSettings};

/// A hub DSN no test reaches: port 1 on loopback refuses every connection.
const DSN: &str = "postgresql://gobby_mnt_x:native-secret-4417@127.0.0.1:1/gobby";
const SECRET: &str = "native-secret-4417";
const PROJECT: &str = "a7c1e0d2-4b3f-4e5a-9c8d-1f2e3d4c5b6a";

/// No part of the connection string: its credential, its role, its address.
fn assert_no_connection_string(text: &str) {
    for part in [SECRET, "gobby_mnt_x", "127.0.0.1:1", "postgresql://"] {
        assert!(!text.contains(part), "{part} in {text}");
    }
}

fn context(home: &Path) -> NativeContext<'_> {
    NativeContext {
        database_url: DSN,
        home,
        fence: None,
        family: None,
        native_families: None,
        clock: None,
    }
}

#[test]
fn cut_predicate_accepts_only_the_code_index_cut() {
    let home = tempfile::tempdir().expect("home");
    let context = context(home.path());

    assert!(cut_active(CUT, &context));
    assert!(!cut_active("CP-WAVE2-CUT", &context));
    assert!(!cut_active("", &context));
}

/// The hook adapter inserts the trigger into the family context's extensions. Without it the
/// step would tick a trigger nothing notifies, so it refuses to build.
#[test]
fn trigger_step_builds_only_with_the_shared_trigger() {
    let home = tempfile::tempdir().expect("home");
    std::fs::write(
        home.path().join("machine_id"),
        "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01",
    )
    .expect("machine id");
    let fence = gobby_core::write_fence::WriteFence::new("test-deployment", 1);
    let built = |extensions: Extensions, fenced: bool| {
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let pool = Pool::build(
            DSN,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-edit-trigger-test".to_owned(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("unconnected pool")
        .with_fence(fence.clone());
        let family = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::new(pool)),
            config,
            home: home.path().to_path_buf(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let native = NativeContext {
            family: Some(&family),
            fence: fenced.then_some(&fence),
            ..context(home.path())
        };
        if !fenced {
            for result in [
                sync_step(&native),
                maintenance_step(&native),
                trigger_step(&native),
            ] {
                let Err(error) = result else {
                    panic!("a daemon step built without a lease fence");
                };
                assert!(error.to_string().contains("fence"));
                assert_no_connection_string(&format!("{error} {error:?}"));
            }
        }
        trigger_step(&native)
    };

    let mut shared = Extensions::new();
    shared.insert(EditTrigger::new());
    assert!(
        built(shared, true).is_ok(),
        "the step builds with the shared trigger"
    );

    let mut shared = Extensions::new();
    shared.insert(EditTrigger::new());
    assert!(built(shared, false).is_err());

    let Err(error) = built(Extensions::new(), true) else {
        panic!("the trigger step built without the shared trigger");
    };
    assert!(
        error.to_string().contains("edit trigger"),
        "the refusal names what is missing: {error}"
    );
    assert_no_connection_string(&format!("{error} {error:?}"));
}

#[test]
fn no_step_builds_without_the_family_context() {
    let home = tempfile::tempdir().expect("home");
    let context = context(home.path());

    for (name, built) in [
        ("maintenance", maintenance_step(&context)),
        ("sync", sync_step(&context)),
        ("trigger", trigger_step(&context)),
    ] {
        let Err(error) = built else {
            panic!("{name} step built without a family context");
        };
        assert_no_connection_string(&format!("{name}: {error} {error:?}"));
    }
}

#[test]
fn failed_projection_clear_names_no_hub_credential() {
    let clear = projection_clear(
        DSN.to_owned(),
        ProjectionTargets {
            machine_id: "machine-1".to_owned(),
            falkor: None,
            qdrant: None,
        },
    );

    let error = clear(PROJECT).expect_err("an unreachable hub fails the clear");

    assert!(!error.is_empty());
    assert_no_connection_string(&error);
}
