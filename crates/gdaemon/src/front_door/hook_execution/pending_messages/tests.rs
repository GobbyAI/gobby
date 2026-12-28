use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use gobby_ingress::handlers::agent::messages::PendingMessageReservations;
use gobby_workflows::event::SessionSource;
use serde_json::{Map, json};

use super::Delivery;

#[derive(Clone, Default)]
struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn agy_receipt_requires_complete_mail_in_an_ephemeral_step() {
    let book = PendingMessageReservations::default();
    let ids = vec!["fixture-message".to_owned()];
    let reservation = book
        .reserve("fixture-session", &ids, Instant::now())
        .unwrap();
    let delivery = Delivery {
        book: &book,
        session: "fixture-session".to_owned(),
        reservation,
        ids,
        context: "Mailbox heading\nComplete fixture message".to_owned(),
        grok_ids: Vec::new(),
        receipted: false,
    };

    for (label, steps, expected) in [
        (
            "wrong channel",
            json!([{"ephemeralMessage": "Other context"},
            {"userMessage": &delivery.context}]),
            false,
        ),
        (
            "paged prefix",
            json!([{"ephemeralMessage": "Mailbox heading\nComplete"}]),
            false,
        ),
        (
            "second ephemeral step",
            json!([{"ephemeralMessage": "Other context"},
            {"ephemeralMessage": &delivery.context}]),
            true,
        ),
    ] {
        let response = Map::from_iter([("injectSteps".to_owned(), steps)]);
        assert_eq!(
            delivery.appeared_in(SessionSource::Agy, &response),
            expected,
            "{label}",
        );
    }
}

#[test]
fn pending_message_release_failure_warns_with_reservation_identity() {
    const SESSION_ID: &str = "00000000-0000-4000-8000-000000000042";
    const MESSAGE_ID: &str = "00000000-0000-4000-8000-000000000043";
    const MESSAGE_CONTENT: &str = "synthetic private message content";

    let book = PendingMessageReservations::default();
    let now = Instant::now();
    let ids = vec![MESSAGE_ID.to_owned()];
    let reservation = book.reserve(SESSION_ID, &ids, now).unwrap();
    let token = reservation.token;
    assert!(book.pin(SESSION_ID, &reservation, &ids, now).unwrap());
    let delivery = Delivery {
        book: &book,
        session: SESSION_ID.to_owned(),
        reservation,
        ids,
        context: MESSAGE_CONTENT.to_owned(),
        grok_ids: Vec::new(),
        receipted: false,
    };
    book.poison_for_test();

    let output = LogWriter::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || drop(delivery));

    let bytes = output.0.lock().unwrap();
    let log = std::str::from_utf8(&bytes).unwrap();
    let warning = log
        .lines()
        .find(|line| line.contains("Native hook mailbox reservation release failed"))
        .expect("failed release must emit a WARN event");
    assert!(warning.contains("WARN"), "{warning}");
    let token_field = format!("reservation_token={token}");
    let session_field = format!("session_id={SESSION_ID}");
    assert!(
        warning.split_whitespace().any(|field| field == token_field),
        "{warning}"
    );
    assert!(
        warning
            .split_whitespace()
            .any(|field| field == session_field),
        "{warning}"
    );
    assert!(!log.contains(MESSAGE_ID), "{log}");
    assert!(!log.contains(MESSAGE_CONTENT), "{log}");
}
