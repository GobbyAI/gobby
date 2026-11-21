//! The hub step's connect loop over a scripted connector on a paused clock, and the pure
//! classifiers and refusal text it is built from.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use deadpool_postgres::tokio_postgres::error::SqlState;
use gobby_core::schema::SchemaError;
use tracing::Level;
use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt;

use super::{
    ConnectError, ErrorClass, HubConnector, HubOutcome, STARTUP_RETRY_DELAYS, VERIFY_REFUSED,
    VerifyRefusal, apply_error_class, classify, connect_with_retry, verify_disposition,
};

/// Plan §5a's path sentinel.
const SENTINEL_PATH: &str = "/Users/sentinel-home/.gobby/x";

/// Python's admission line for a credential refusal (runner_init/helpers.py:93-100).
fn admission_line(class: &str) -> String {
    format!(
        "PostgreSQL hub admission failed ({class}); credentials were not modified. \
         If a password rotation was interrupted, resume it with \
         `gobby datastores rotate-password postgres`."
    )
}

/// Answers each attempt with the next scripted result and counts attempts. An attempt past the
/// script is an exit, so a test counts it instead of hanging.
struct ScriptedConnector {
    script: Mutex<VecDeque<Result<(), ConnectError>>>,
    attempts: AtomicUsize,
}

impl ScriptedConnector {
    fn answering(script: impl IntoIterator<Item = Result<(), ConnectError>>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.into_iter().collect()),
            attempts: AtomicUsize::new(0),
        })
    }

    fn attempts(&self) -> usize {
        self.attempts.load(Ordering::SeqCst)
    }
}

impl HubConnector for ScriptedConnector {
    type Client = ();

    fn connect_and_apply(&self) -> Result<(), ConnectError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        self.script
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_else(|| Err(ConnectError::Exit(anyhow::anyhow!("script exhausted"))))
    }
}

fn transient(text: &str) -> Result<(), ConnectError> {
    Err(ConnectError::Transient(text.to_owned()))
}

/// Records the message of every warn event.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl Warnings {
    fn messages(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Default)]
struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if *event.metadata().level() != Level::WARN {
            return;
        }
        let mut message = MessageOf::default();
        event.record(&mut message);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(message.0);
    }
}

#[test]
fn delays_are_pythons() {
    assert_eq!(
        STARTUP_RETRY_DELAYS,
        [250, 500, 1000, 2000].map(Duration::from_millis),
        "the delays of _POSTGRES_STARTUP_RETRY_DELAYS"
    );
}

#[tokio::test(start_paused = true)]
async fn unavailable_then_up_starts_within_the_delays() {
    let connector = ScriptedConnector::answering([
        transient("connection refused"),
        transient("connection refused"),
        transient("connection refused"),
        Ok(()),
    ]);
    let started = tokio::time::Instant::now();
    let outcome = connect_with_retry(connector.clone(), &STARTUP_RETRY_DELAYS).await;
    let elapsed = started.elapsed();

    assert_eq!(
        connector.attempts(),
        4,
        "three unavailable attempts, then up"
    );
    assert!(matches!(outcome, HubOutcome::Ready(())), "{outcome:?}");
    assert_eq!(
        elapsed,
        Duration::from_millis(1750),
        "the first three delays, slept between the attempts"
    );
}

#[tokio::test(start_paused = true)]
async fn unavailable_through_every_delay_exits_nonzero() {
    let warnings = Warnings::default();
    let _logs = tracing::subscriber::set_default(Registry::default().with(warnings.clone()));
    let connector = ScriptedConnector::answering(
        (0..5).map(|attempt| transient(&format!("connection refused {attempt}"))),
    );
    let outcome = connect_with_retry(connector.clone(), &STARTUP_RETRY_DELAYS).await;

    assert_eq!(connector.attempts(), 5, "one attempt, then one per delay");
    match outcome {
        HubOutcome::Exit(error) => assert!(
            error.to_string().contains("connection refused 4"),
            "the exit carries the last attempt's error: {error:#}"
        ),
        other => panic!("expected Exit after the last delay, got {other:?}"),
    }
    assert_eq!(
        warnings.messages(),
        [
            "PostgreSQL hub unavailable during startup (attempt 1); retrying in 0.25s: connection refused 0",
            "PostgreSQL hub unavailable during startup (attempt 2); retrying in 0.50s: connection refused 1",
            "PostgreSQL hub unavailable during startup (attempt 3); retrying in 1.00s: connection refused 2",
            "PostgreSQL hub unavailable during startup (attempt 4); retrying in 2.00s: connection refused 3",
        ],
        "Python's retry warning, once per retry"
    );
}

#[tokio::test(start_paused = true)]
async fn credential_refusal_exits_at_once_without_retry() {
    let connector = ScriptedConnector::answering([
        Err(ConnectError::Credential("InvalidPassword".to_owned())),
        Ok(()),
    ]);
    let outcome = connect_with_retry(connector.clone(), &STARTUP_RETRY_DELAYS).await;

    assert_eq!(
        connector.attempts(),
        1,
        "a credential refusal is never retried"
    );
    match outcome {
        HubOutcome::Exit(error) => {
            let text = error.to_string();
            assert_eq!(text, admission_line("InvalidPassword"));
            assert!(!text.contains("postgresql://"), "no DSN: {text}");
        }
        other => panic!("expected Exit, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn refused_is_returned_without_retry() {
    let refusal = VerifyRefusal::drift("schema receipt drift".to_owned());
    let connector =
        ScriptedConnector::answering([Err(ConnectError::Refused(refusal.clone())), Ok(())]);
    let outcome = connect_with_retry(connector.clone(), &STARTUP_RETRY_DELAYS).await;

    assert_eq!(connector.attempts(), 1, "a verify refusal is never retried");
    match outcome {
        HubOutcome::Refused(returned) => assert_eq!(returned, refusal),
        other => panic!("expected the refusal, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn apply_lock_error_exits_without_retry() {
    let held = SchemaError::ApplyLock(
        "another schema runner held the database apply lock for more than 600s".to_owned(),
    );
    let connector = ScriptedConnector::answering([Err(ConnectError::Exit(held.into())), Ok(())]);
    let outcome = connect_with_retry(connector.clone(), &STARTUP_RETRY_DELAYS).await;

    assert_eq!(
        connector.attempts(),
        1,
        "an apply-time error is never retried"
    );
    match outcome {
        HubOutcome::Exit(error) => assert!(
            error.to_string().starts_with("schema apply lock: "),
            "{error:#}"
        ),
        other => panic!("expected Exit, got {other:?}"),
    }
}

#[test]
fn classify_treats_a_missing_code_as_transient() {
    assert_eq!(
        classify(None, false),
        ErrorClass::Transient,
        "transient_schema_failure treats a missing code as transient"
    );
}

#[test]
fn classify_maps_sqlstates() {
    let cases = [
        (
            Some(&SqlState::INVALID_PASSWORD),
            false,
            ErrorClass::Credential,
        ),
        (
            Some(&SqlState::INVALID_AUTHORIZATION_SPECIFICATION),
            false,
            ErrorClass::Credential,
        ),
        (
            Some(&SqlState::CONNECTION_FAILURE),
            false,
            ErrorClass::Transient,
        ),
        (
            Some(&SqlState::ADMIN_SHUTDOWN),
            false,
            ErrorClass::Transient,
        ),
        (
            Some(&SqlState::UNDEFINED_TABLE),
            true,
            ErrorClass::Transient,
        ),
        (Some(&SqlState::UNDEFINED_TABLE), false, ErrorClass::Other),
    ];
    for (code, closed, expected) in cases {
        assert_eq!(
            classify(code, closed),
            expected,
            "code {:?}, closed {closed}",
            code.map(SqlState::code)
        );
    }
}

#[test]
fn apply_errors_are_exits() {
    let json = serde_json::from_str::<u8>("x").expect_err("x is not a number");
    let errors = [
        SchemaError::Unsupported("receipt mismatch for schema asset v421".to_owned()),
        SchemaError::InvalidSchema("Bad-Name".to_owned()),
        SchemaError::UnterminatedSql("$body$".to_owned()),
        SchemaError::ApplyLock("held".to_owned()),
        SchemaError::Verification("x".to_owned()),
        SchemaError::Json(json),
    ];
    for error in &errors {
        assert_eq!(apply_error_class(error), ErrorClass::Other, "{error}");
    }
}

#[test]
fn verify_refusal_public_reason_drops_the_detail() {
    let drift_detail = format!(
        "binary-embedded schema identity v503 does not match database schema v503: \
         schema verification failed: schema receipt drift at {SENTINEL_PATH}"
    );
    let mismatch_detail =
        "binary-embedded schema identity v3 does not match database schema v2".to_owned();
    let refusals = [
        (VerifyRefusal::drift(drift_detail.clone()), drift_detail),
        (
            VerifyRefusal::version_mismatch(mismatch_detail.clone()),
            mismatch_detail,
        ),
    ];
    for (refusal, detail) in refusals {
        assert_eq!(refusal.detail(), detail, "the detail is kept for the log");
        for public in [refusal.public_reason().to_owned(), refusal.to_string()] {
            assert_eq!(public, VERIFY_REFUSED, "detail: {detail}");
            assert!(
                !public.chars().any(|c| c.is_ascii_digit()),
                "no version: {public}"
            );
            assert!(!public.contains(SENTINEL_PATH), "no detail: {public}");
        }
    }
}

#[test]
fn verify_refusal_is_matched_by_type() {
    let typed = anyhow::Error::from(VerifyRefusal::version_mismatch("t".to_owned()));
    let text = anyhow::anyhow!("{typed}");

    assert_eq!(typed.to_string(), text.to_string(), "the same Display text");
    assert!(typed.downcast_ref::<VerifyRefusal>().is_some());
    assert!(
        text.downcast_ref::<VerifyRefusal>().is_none(),
        "equal text is not the type"
    );
}

#[test]
fn verify_driver_error_is_an_exit() {
    let refusal = VerifyRefusal::drift("schema receipt drift".to_owned());
    match verify_disposition(&anyhow::Error::from(refusal.clone())) {
        ConnectError::Refused(returned) => assert_eq!(returned, refusal),
        other => panic!("a VerifyRefusal is a refusal, got {other:?}"),
    }
    let plain = anyhow::anyhow!(
        "binary-embedded schema identity v503 does not match database schema v503: db error"
    );
    let typed = anyhow::Error::from(SchemaError::Verification("x".to_owned()));
    for error in [plain, typed] {
        assert!(
            matches!(verify_disposition(&error), ConnectError::Exit(_)),
            "an error that is not a VerifyRefusal exits: {error:#}"
        );
    }
}
