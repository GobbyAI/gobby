//! A failed tool owner logs its session with the class of its error or a fixed reason, once and
//! nothing else. The caller still gets the fixed text.

use std::sync::PoisonError;

use tracing_subscriber::{Registry, layer::SubscriberExt};

use super::*;
use crate::hook_handlers::tool::BeforeToolSkillError;

const SECRET: &str = "private-fixture-text";

/// Every field but the message of each event the tool ports and their lane services log, as
/// `name=value`.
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
        let target = event.metadata().target();
        if target.ends_with("composer::tool_ports") || target.ends_with("lanes::tool") {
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

/// The one line a failure leaves: its session, then `cause`.
fn one_line(cause: &str) -> Vec<Vec<String>> {
    vec![vec![format!("session_id={SESSION}"), cause.to_owned()]]
}

#[test]
fn a_tool_owner_that_refuses_without_an_error_logs_its_reason_once() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let turns = RecordedTurns::default();
        let records = Records::default();
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));
        let moved = WakeBinding {
            external_id: SECRET,
            ..owner()
        };
        let start = BeforeToolTurn::Start;
        let wait = BeforeToolTurn::EnterWait(WaitKind::Approval);
        for (binding, execution_id, token, turn, reason) in [
            (None, Some("call"), None, start, "session not admitted"),
            (
                Some(moved),
                Some("call"),
                None,
                start,
                "session not admitted",
            ),
            (
                Some(owner()),
                None,
                Some(SECRET),
                wait,
                "wait without execution id",
            ),
            (
                Some(owner()),
                Some(SECRET),
                None,
                wait,
                "wait without token",
            ),
        ] {
            let (answer, calls) =
                transition(pool, &turns, binding, execution_id, token, turn).await;
            assert_unavailable(answer);
            assert_eq!(calls, []);
            assert_eq!(records.take(), one_line(&format!("reason={reason}")));
        }
        Ok(())
    })
}

#[test]
fn a_failed_skill_resolution_logs_its_reason_once_without_the_input() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let turns = RecordedTurns::default();
        let input = Map::from_iter([("skill".to_owned(), json!([SECRET]))]);
        let records = Records::default();
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));
        with_tools(pool, &turns, Some(owner()), Some("call"), async |tools| {
            let answer = tools.resolve_skill(&input, None, Some(SESSION)).await;
            assert!(
                matches!(&answer, Err(BeforeToolSkillError::Handler(HandlerError::Handler { message })) if message == "Skill tool name must be a string"),
                "{answer:?}"
            );
        })
        .await;
        assert_eq!(records.take(), one_line("reason=skill resolution failed"));
        Ok(())
    })
}

#[test]
fn a_binding_start_without_its_checkout_snapshot_logs_its_reason_once() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let event = tool_event(
            HookEventType::BeforeTool,
            json!({"tool_name": SECRET, "verification_execution_id": SECRET}),
        );
        let records = Records::default();
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));
        let answer = services(pool, NODE)
            .task_binding(owner(), &event, true)
            .await;
        assert!(
            matches!(&answer, Err(BeforeToolOwnershipError::Handler(HandlerError::SeamUnavailable { message })) if message == SNAPSHOT_UNAVAILABLE),
            "{answer:?}"
        );
        assert_eq!(
            records.take(),
            one_line("reason=checkout snapshot unavailable")
        );
        Ok(())
    })
}

/// The lane's store line already names the session and the class, so the port adds none.
#[test]
fn a_failed_binding_completion_logs_once_through_the_tool_ports() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        pool.get()
            .await?
            .batch_execute(
                "RESET ROLE;
                 ALTER TABLE session_variables RENAME TO private_fixture_variables",
            )
            .await?;
        let turns = RecordedTurns::default();
        let session = SESSION.to_string();
        let records = Records::default();
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));
        with_tools(pool, &turns, Some(owner()), Some("call"), async |tools| {
            // A shell call completes under the delivery's own deadline, any other without one.
            for tool in ["Edit", "Bash"] {
                let event = tool_event(
                    HookEventType::AfterTool,
                    json!({
                        "tool_name": tool,
                        "tool_input": {"command": SECRET},
                        "verification_execution_id": SECRET
                    }),
                );
                assert_unavailable(tools.complete_task_bindings(&event, &session).await);
                assert_eq!(
                    records.take(),
                    one_line("error_class=SQLSTATE 42P01"),
                    "{tool}"
                );
            }
        })
        .await;
        Ok(())
    })
}

#[test]
fn a_failed_tool_owner_logs_its_session_and_error_class_alone() -> anyhow::Result<()> {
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
            assert_eq!(records.take(), one_line("error_class=other"));

            let held = [pool.get().await?, pool.get().await?];
            assert_unavailable(tools.release_worktree_edit_calls(&event, &session).await);
            assert_eq!(records.take(), one_line("error_class=pool timeout"));
            drop(held);

            pool.get()
                .await?
                .batch_execute(
                    "RESET ROLE;
                     ALTER TABLE session_variables RENAME TO private_fixture_variables",
                )
                .await?;
            assert_unavailable(tools.release_worktree_edit_calls(&event, &session).await);
            assert_eq!(records.take(), one_line("error_class=SQLSTATE 42P01"));
            anyhow::Ok(())
        })
        .await
    })
}
