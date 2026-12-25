//! A failed tool owner logs the class of its error and nothing else. The caller still gets the
//! fixed text.

use std::sync::PoisonError;

use tracing_subscriber::{Registry, layer::SubscriberExt};

use super::*;

const SECRET: &str = "private-fixture-text";

/// Every field but the message of each event the tool ports log, as `name=value`.
#[derive(Clone, Default)]
struct Records(Arc<Mutex<Vec<Vec<String>>>>);

impl Records {
    fn take(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[derive(Default)]
struct Fields(Vec<String>);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let value = format!("{value:?}");
        assert!(!value.contains(SECRET), "{} is private", field.name());
        if field.name() != "message" {
            self.0.push(format!("{}={value}", field.name()));
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Records {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target().ends_with("composer::tool_ports") {
            let mut fields = Fields::default();
            event.record(&mut fields);
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(fields.0);
        }
    }
}

fn assert_unavailable<T: std::fmt::Debug>(outcome: Result<T, HandlerError>) {
    assert!(
        matches!(&outcome, Err(HandlerError::SeamUnavailable { message }) if message == "Scoped tool hook owner unavailable"),
        "{outcome:?}"
    );
}

#[test]
fn a_failed_tool_owner_logs_its_error_class_alone() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let turns = RecordedTurns::default();
        let session = SESSION.to_string();
        let event = tool_event(
            HookEventType::AfterTool,
            json!({"tool_name": "Edit", "tool_input": {"file_path": SECRET}}),
        );
        let records = Records::default();
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));
        with_tools(pool, &turns, Some(owner()), Some("call"), async |tools| {
            tools.release_worktree_edit_calls(&event, &session).await?;
            assert_eq!(records.take(), Vec::<Vec<String>>::new(), "no failure");

            assert_unavailable(
                tools
                    .adopt_shell_writes(&event, &session, Some(SECRET))
                    .await,
            );
            assert_eq!(records.take(), [["error_class=other"]]);

            let held = [pool.get().await?, pool.get().await?];
            assert_unavailable(tools.release_worktree_edit_calls(&event, &session).await);
            assert_eq!(records.take(), [["error_class=pool timeout"]]);
            drop(held);

            pool.get()
                .await?
                .batch_execute("ALTER TABLE session_variables RENAME TO private_fixture_variables")
                .await?;
            assert_unavailable(tools.release_worktree_edit_calls(&event, &session).await);
            assert_unavailable(
                tools
                    .reserve_edit_path(&event, SESSION)
                    .await
                    .map_err(|error| match error {
                        BeforeToolOwnershipError::Handler(error) => error,
                        BeforeToolOwnershipError::Refused(message) => {
                            HandlerError::Handler { message }
                        }
                    }),
            );
            assert_eq!(
                records.take(),
                [
                    ["error_class=SQLSTATE 42P01"],
                    ["error_class=SQLSTATE 42P01"]
                ]
            );
            anyhow::Ok(())
        })
        .await
    })
}
