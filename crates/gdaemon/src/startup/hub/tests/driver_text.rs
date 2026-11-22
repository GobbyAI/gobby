//! A PostgreSQL error the hub step retains. The isolated test hub raises errors whose message,
//! detail and hint each carry a marker, and every one reaches the hub step through the production
//! classifiers or the identity steps' error conversions. The server's text must never reach a
//! retry warning, the exhausted-attempts error, the exit text or the key adoption warning; the
//! SQLSTATE does, and the classification does not change.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Result;
use gobby_core::hub_identity::IdentityError;
use gobby_core::local_api_key::AdoptionError;
use gobby_core::schema::SchemaError;
use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt;

use super::Warnings;
use super::verify_loss::test_database_url;
use crate::startup::hub::{
    ConnectError, HubConnector, HubOutcome, STARTUP_RETRY_DELAYS, apply_failure, connect_failure,
    connect_with_retry, identity_outcome, verify_disposition, warn_adoption_failure,
};

/// The server text the raised error carries: its message, its detail and its hint.
const MARKERS: [&str; 3] = [
    "sentinel-server-message-5e1d",
    "sentinel-server-detail-5e1d",
    "sentinel-server-hint-5e1d",
];

/// A SQLSTATE the hub step retries: the server cannot accept connections yet.
const RETRIED: &str = "57P03";

/// A SQLSTATE that ends the hub step at once: an undefined table.
const ENDS: &str = "42P01";

/// A SQLSTATE in class 28: a refused password.
const REFUSED_PASSWORD: &str = "28P01";

/// Where a driver error enters the hub step.
#[derive(Clone, Copy, Debug)]
enum Site {
    /// The connect, through the production connector's connect classifier.
    Connect,
    /// The schema read or apply.
    Apply,
    /// The verify, with the context `verify_database_identity` gives a driver error.
    Verify,
}

impl Site {
    fn disposition(self, error: postgres::Error) -> ConnectError {
        match self {
            Self::Connect => connect_failure(
                anyhow::Error::from(error).context("failed to connect to the Gobby PostgreSQL hub"),
            ),
            Self::Apply => apply_failure(SchemaError::Postgres(error)),
            Self::Verify => verify_disposition(
                &anyhow::Error::from(SchemaError::Postgres(error))
                    .context("schema verify could not read database schema v5"),
            ),
        }
    }
}

/// A plain connection to the isolated test hub.
fn test_hub(database_url: &str) -> Result<postgres::Client> {
    let config: postgres::Config = database_url.parse()?;
    anyhow::ensure!(
        config.get_dbname().unwrap_or_default().ends_with("_test"),
        "these tests require an isolated *_test database"
    );
    Ok(config.connect(postgres::NoTls)?)
}

/// Has the test hub raise one error with `code` whose message, detail and hint are the markers.
fn raise(client: &mut postgres::Client, code: &str) -> Result<postgres::Error> {
    let [message, detail, hint] = MARKERS;
    let statement = format!(
        "DO $$ BEGIN RAISE EXCEPTION '{message}' USING DETAIL = '{detail}', HINT = '{hint}', \
         ERRCODE = '{code}'; END $$"
    );
    match client.batch_execute(&statement) {
        Ok(()) => anyhow::bail!("the test hub raised no error for SQLSTATE {code}"),
        Err(error) => Ok(error),
    }
}

/// Raises a fresh marked error on every attempt and hands it to `site`'s classifier.
struct RaisingConnector {
    client: Mutex<postgres::Client>,
    code: &'static str,
    site: Site,
    attempts: AtomicUsize,
}

impl HubConnector for RaisingConnector {
    type Client = ();

    fn connect_and_apply(&self) -> Result<(), ConnectError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let mut client = self.client.lock().unwrap_or_else(PoisonError::into_inner);
        match raise(&mut client, self.code) {
            Ok(error) => Err(self.site.disposition(error)),
            Err(setup) => Err(ConnectError::Exit(setup.context("fixture setup failed"))),
        }
    }
}

/// What one hub step run over a raising connector printed: its attempts, its retry warnings and
/// its exit error in each rendering (plain, with its chain, and Debug).
struct Run {
    attempts: usize,
    warnings: Vec<String>,
    exit: Vec<String>,
}

/// Runs the hub step on a paused clock over a connector that raises `code` at `site`.
fn run_hub_step_over(database_url: &str, code: &'static str, site: Site) -> Result<Run> {
    let connector = Arc::new(RaisingConnector {
        client: Mutex::new(test_hub(database_url)?),
        code,
        site,
        attempts: AtomicUsize::new(0),
    });
    let warnings = Warnings::default();
    let _logs = tracing::subscriber::set_default(Registry::default().with(warnings.clone()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()?;
    let outcome = runtime.block_on(connect_with_retry(
        Arc::clone(&connector),
        &STARTUP_RETRY_DELAYS,
    ));
    let exit = match outcome {
        HubOutcome::Exit(error) => vec![
            format!("{error}"),
            format!("{error:#}"),
            format!("{error:?}"),
        ],
        other => anyhow::bail!("{site:?} {code}: expected an exit, got {other:?}"),
    };
    Ok(Run {
        attempts: connector.attempts.load(Ordering::SeqCst),
        warnings: warnings.messages(),
        exit,
    })
}

/// Each text that carries a marker, or that `must_name` says must name `code` and does not.
fn offending(label: &str, texts: &[String], code: &str, must_name: &[bool]) -> Vec<String> {
    let sqlstate = format!("SQLSTATE {code}");
    texts
        .iter()
        .zip(must_name)
        .filter(|(text, must)| {
            MARKERS.iter().any(|marker| text.contains(marker))
                || (**must && !text.contains(&sqlstate))
        })
        .map(|(text, _)| format!("{label}: {text:?}"))
        .collect()
}

/// The raised error itself carries the markers in its server fields, so a clean rendering is
/// the hub step's doing.
fn assert_the_fixture_carries_the_markers(database_url: &str, code: &str) -> Result<()> {
    let error = raise(&mut test_hub(database_url)?, code)?;
    let server = error.as_db_error().map(|db| {
        (
            db.code().code().to_owned(),
            db.message().to_owned(),
            db.detail().map(str::to_owned),
            db.hint().map(str::to_owned),
        )
    });
    let [message, detail, hint] = MARKERS.map(str::to_owned);
    assert_eq!(
        server,
        Some((code.to_owned(), message, Some(detail), Some(hint))),
        "the test hub raised a server error with SQLSTATE {code} and the markers"
    );
    Ok(())
}

#[test]
fn a_retried_server_error_prints_its_sqlstate_and_none_of_its_server_text() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    assert_the_fixture_carries_the_markers(&database_url, RETRIED)?;
    let mut leaks = Vec::new();
    for site in [Site::Connect, Site::Apply, Site::Verify] {
        let mut client = test_hub(&database_url)?;
        let disposition = site.disposition(raise(&mut client, RETRIED)?);
        assert!(
            matches!(disposition, ConnectError::Transient(_)),
            "{site:?}: SQLSTATE {RETRIED} is retried, got {disposition:?}"
        );
        let run = run_hub_step_over(&database_url, RETRIED, site)?;
        assert_eq!(
            (run.attempts, run.warnings.len()),
            (5, 4),
            "{site:?}: one attempt, then one per delay, and one warning per retry"
        );
        let every = vec![true; run.warnings.len()];
        leaks.extend(offending(
            &format!("{site:?} warning"),
            &run.warnings,
            RETRIED,
            &every,
        ));
        leaks.extend(offending(
            &format!("{site:?} exhausted-attempts error"),
            &run.exit,
            RETRIED,
            &[false, true, false],
        ));
    }
    assert!(
        leaks.is_empty(),
        "every retry warning and exhausted-attempts error names SQLSTATE {RETRIED} and none of \
         the server's message, detail or hint:\n{}",
        leaks.join("\n")
    );
    Ok(())
}

#[test]
fn a_server_error_that_ends_the_hub_step_prints_its_sqlstate_and_none_of_its_server_text()
-> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    assert_the_fixture_carries_the_markers(&database_url, ENDS)?;
    let mut client = test_hub(&database_url)?;
    let credential = [
        (Site::Connect, "OperationalError"),
        (Site::Apply, "InvalidPassword"),
        (Site::Verify, "InvalidPassword"),
    ];
    for (site, class) in credential {
        let disposition = site.disposition(raise(&mut client, REFUSED_PASSWORD)?);
        assert!(
            matches!(&disposition, ConnectError::Admission(named) if named == class),
            "{site:?}: SQLSTATE {REFUSED_PASSWORD} is an admission failure named {class}, got \
             {disposition:?}"
        );
    }
    let mut leaks = Vec::new();
    for site in [Site::Apply, Site::Verify] {
        let disposition = site.disposition(raise(&mut client, ENDS)?);
        assert!(
            matches!(disposition, ConnectError::Exit(_)),
            "{site:?}: SQLSTATE {ENDS} ends the hub step, got {disposition:?}"
        );
        let run = run_hub_step_over(&database_url, ENDS, site)?;
        assert_eq!(
            (run.attempts, run.warnings.len()),
            (1, 0),
            "{site:?}: one attempt and no retry"
        );
        leaks.extend(offending(
            &format!("{site:?} exit text"),
            &run.exit,
            ENDS,
            &[false, true, false],
        ));
    }
    assert!(
        leaks.is_empty(),
        "every exit text names SQLSTATE {ENDS} and none of the server's message, detail or \
         hint:\n{}",
        leaks.join("\n")
    );
    Ok(())
}

#[test]
fn an_identity_step_driver_error_exits_with_its_sqlstate_and_none_of_its_server_text() -> Result<()>
{
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let mut client = test_hub(&database_url)?;
    let raised = raise(&mut client, ENDS)?;
    // The identity steps' `?` turns a driver error into an identity error through this `From`.
    let exit = match identity_outcome::<()>(Err(IdentityError::from(raised))) {
        HubOutcome::Exit(error) => vec![
            format!("{error}"),
            format!("{error:#}"),
            format!("{error:?}"),
        ],
        other => anyhow::bail!("an identity driver error ends the hub step, got {other:?}"),
    };
    let leaks = offending("identity exit text", &exit, ENDS, &[true, true, true]);
    assert!(
        leaks.is_empty(),
        "an identity step's exit names SQLSTATE {ENDS} and none of the server's message, detail \
         or hint:\n{}",
        leaks.join("\n")
    );
    Ok(())
}

/// The warnings one failed key adoption logs.
fn adoption_warnings(error: AdoptionError) -> Vec<String> {
    let warnings = Warnings::default();
    let _logs = tracing::subscriber::set_default(Registry::default().with(warnings.clone()));
    warn_adoption_failure(error);
    warnings.messages()
}

#[test]
fn a_key_adoption_driver_error_warns_its_sqlstate_and_none_of_its_server_text() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let mut client = test_hub(&database_url)?;
    let statement = AdoptionError::from(raise(&mut client, ENDS)?);
    let sole_user = AdoptionError::from(IdentityError::from(raise(&mut client, ENDS)?));
    let mut leaks = Vec::new();
    for (label, error) in [("statement", statement), ("sole user", sole_user)] {
        let warnings = adoption_warnings(error);
        assert_eq!(warnings.len(), 1, "{label}: one warning, got {warnings:?}");
        leaks.extend(offending(
            &format!("{label} adoption warning"),
            &warnings,
            ENDS,
            &[true],
        ));
    }
    assert!(
        leaks.is_empty(),
        "every adoption warning names SQLSTATE {ENDS} and none of the server's message, detail \
         or hint:\n{}",
        leaks.join("\n")
    );
    Ok(())
}

#[test]
fn a_key_adoption_error_without_a_driver_error_warns_its_own_text() {
    let refused = "credential state changed; reread bootstrap before writing";
    assert_eq!(
        adoption_warnings(AdoptionError::Refused(refused.to_owned())),
        vec![format!("Local API key adoption failed: {refused}")]
    );
    assert_eq!(
        adoption_warnings(AdoptionError::InvalidBootstrap),
        vec![
            "Local API key adoption failed: bootstrap.yaml is not a valid Gobby bootstrap; run \
             gobby install"
                .to_owned()
        ]
    );
}
