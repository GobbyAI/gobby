//! The schema manifest check that must pass before a cutover stops the daemon.

use std::time::Duration;

use gobby_core::child::ProviderEnvironment;
use gobby_core::installed_set::Identity;

use super::build::Tools;
use super::Host;

pub(super) const DATABASE: &str = "DATABASE_URL";
pub(super) const SCHEMA_TEST_DATABASE: &str = "GOBBY_SCHEMA_TEST_DATABASE_URL";
const TIMEOUT: Duration = Duration::from_secs(600);
/// Exactly one test ran; a filter that matches nothing also exits 0.
const PASSED: &str = "test result: ok. 1 passed; 0 failed; 0 ignored;";

/// Run the manifest test for the candidate's `identity` against the isolated schema database.
pub(super) fn check(
    tools: &Tools<'_>,
    identity: &Identity,
    host: &impl Host,
) -> Result<(), String> {
    let identity = serde_json::to_string(identity).map_err(|error| error.to_string())?;
    let mut overlay = ProviderEnvironment::new();
    overlay.insert("GOBBY_EXPECTED_SCHEMA_IDENTITY".into(), identity.into());
    // An existing address wins, as Python's `setdefault`.
    if host.variable(DATABASE).is_none() {
        if let Some(database) = host.variable(SCHEMA_TEST_DATABASE) {
            overlay.insert(DATABASE.into(), database);
        }
    }
    tools
        .cargo(
            "catalog manifest freshness",
            &[
                "test",
                "--locked",
                "-p",
                "gobby-core",
                "--features",
                "postgres",
                "--test",
                "catalog_manifest_freshness",
                "catalog_manifest_is_fresh_for_embedded_assets",
                "--",
                "--exact",
            ],
            &["UPDATE_GCORE_SCHEMA_MANIFEST"],
            overlay,
            TIMEOUT,
        )
        .and_then(|output| {
            if output.contains(PASSED) {
                Ok(())
            } else {
                Err("mandatory catalog manifest freshness test did not run".into())
            }
        })
        .map_err(|error| {
            format!(
                "{error}. Start the isolated test hub or set {SCHEMA_TEST_DATABASE}; \
                 regenerate stale catalog/identity carriers"
            )
        })
}
