//! The code-index step registration's own surface (#26937): the cut predicate adds no second
//! switch, a lease without the family context builds neither step, and neither refusal nor a
//! failed projection clear carries any part of the hub's connection string.

use std::path::Path;

use gobby_code::node::hub::job_maintenance::ProjectionTargets;
use gobby_codeindex::jobs::native::{
    CUT, cut_active, maintenance_step, projection_clear, sync_step,
};
use gobby_core::periodic::NativeContext;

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

#[test]
fn neither_step_builds_without_the_family_context() {
    let home = tempfile::tempdir().expect("home");
    let context = context(home.path());

    for (name, built) in [
        ("maintenance", maintenance_step(&context)),
        ("sync", sync_step(&context)),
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
