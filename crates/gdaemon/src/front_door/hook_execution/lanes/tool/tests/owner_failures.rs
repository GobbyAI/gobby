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
fn bash_without_a_background_output_path_skips_the_job_tree_checkout() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let turns = RecordedTurns::default();
        let session = SESSION.to_string();
        let records = Records::default();
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));
        with_tools(pool, &turns, Some(owner()), Some("call"), async |tools| {
            for output in [
                "done",
                "Command running in background with ID: job",
            ] {
                let event = tool_event(
                    HookEventType::AfterTool,
                    json!({"tool_name": "Bash", "tool_response": output}),
                );
                let expired = pool
                    .capture_fence()
                    .with_cutoff(tokio::time::Instant::now(), Duration::from_secs(30));
                let result = expired.scope(tools.receipt_job_tree(&event, &session)).await;
                assert!(
                    matches!(result, Ok(None)),
                    "a Bash call without a background output path does not need owner admission: {result:?}"
                );
                assert!(records.take().is_empty());
            }
            anyhow::Ok(())
        })
        .await
    })
}

#[test]
fn bash_with_a_background_output_path_attempts_the_job_tree_checkout() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let turns = RecordedTurns::default();
        let session = SESSION.to_string();
        let records = Records::default();
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));
        with_tools(pool, &turns, Some(owner()), Some("call"), async |tools| {
            let event = tool_event(
                HookEventType::AfterTool,
                json!({
                    "tool_name": "Bash",
                    "tool_response": "Command running in background with ID: job. Output is being written to: /tmp/job-receipt-fixture.log."
                }),
            );
            let _held = [pool.get().await?, pool.get().await?];
            let cutoff = pool.capture_fence().with_cutoff(
                tokio::time::Instant::now() + Duration::from_millis(250),
                Duration::from_secs(30),
            );
            assert_unavailable(cutoff.scope(tools.receipt_job_tree(&event, &session)).await);
            assert_checkout_refusal(&records, "receipt_job_tree", "hook cutoff expired", 2, true);
            anyhow::Ok(())
        })
        .await
    })
}

#[test]
fn a_scoped_hook_cutoff_is_distinct_from_a_full_pool() -> anyhow::Result<()> {
    with_pool(json!({}), async |pool| {
        let turns = RecordedTurns::default();
        let session = SESSION.to_string();
        let records = Records::default();
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));
        with_tools(pool, &turns, Some(owner()), Some("call"), async |tools| {
            // Both calls stop at the admission read. An unrelated execution ID
            // keeps the rest of the finish operation out of this fixture.
            let expired = pool
                .capture_fence()
                .with_cutoff(tokio::time::Instant::now(), Duration::from_secs(30));
            assert_unavailable(
                expired
                    .scope(tools.finish_git_operation_call(&session, "unrelated"))
                    .await,
            );
            assert_eq!(
                assert_checkout_refusal(&records, "finish_git_operation_call", "hook cutoff expired", 0, false),
                0,
                "an expired cutoff never starts a checkout"
            );

            let held = [pool.get().await?, pool.get().await?];
            let caller_cutoff = pool.capture_fence().with_cutoff(
                tokio::time::Instant::now() + Duration::from_millis(250),
                Duration::from_secs(30),
            );
            assert_unavailable(
                caller_cutoff
                    .scope(tools.finish_git_operation_call(&session, "unrelated"))
                    .await,
            );
            let wait = assert_checkout_refusal(&records, "finish_git_operation_call", "hook cutoff expired", 2, true);
            assert!((100..5_000).contains(&wait), "cutoff wait was {wait} ms");

            let live = pool.capture_fence().with_cutoff(
                tokio::time::Instant::now() + Duration::from_secs(30),
                Duration::from_secs(30),
            );
            assert_unavailable(
                live.scope(tools.finish_git_operation_call(&session, "unrelated"))
                    .await,
            );
            let wait = assert_checkout_refusal(&records, "finish_git_operation_call", "pool timeout", 2, true);
            assert!(
                (5_000..15_000).contains(&wait),
                "expected the 5 s pool budget to end the wait before the 30 s hook cutoff, waited {wait} ms"
            );
            drop(held);

            tools
                .finish_git_operation_call(&session, "unrelated")
                .await?;
            assert!(records.take().is_empty(), "the next admission succeeded");
            anyhow::Ok(())
        })
        .await
    })
}

fn assert_checkout_refusal(
    records: &Records,
    operation: &str,
    class: &str,
    in_use: u64,
    attempted: bool,
) -> u64 {
    let logs = records.take();
    assert_eq!(logs.len(), 1, "one warning per refusal: {logs:?}");
    let fields = &logs[0];
    assert!(
        fields.contains(&format!("session_id={SESSION}")),
        "{fields:?}"
    );
    assert!(
        fields.contains(&format!("error_class={class}")),
        "{fields:?}"
    );
    assert_eq!(
        fields.len(),
        9,
        "unexpected fields outside HTTP delivery: {fields:?}"
    );
    assert!(
        fields
            .iter()
            .any(|field| field == "owner=\"tool_hook_admission\""),
        "{fields:?}"
    );
    assert!(
        fields.contains(&format!("operation={operation:?}")),
        "{fields:?}"
    );
    assert!(
        fields.contains(&format!("checkout_attempted={attempted}")),
        "{fields:?}"
    );
    let number = |name: &str| {
        let prefix = format!("{name}=");
        fields
            .iter()
            .find_map(|field| field.strip_prefix(prefix.as_str()))
            .unwrap_or_else(|| panic!("missing {name} in {fields:?}"))
            .parse::<u64>()
            .unwrap_or_else(|_| panic!("invalid {name} in {fields:?}"))
    };
    assert_eq!(number("pool_max_size"), 2);
    assert_eq!(number("pool_in_use"), in_use);
    assert_eq!(
        number("checkout_hold_ms"),
        0,
        "admission never got a connection"
    );
    number("checkout_wait_ms")
}

#[test]
fn serve_pool_acquisition_uses_the_registered_runtime_timeout() -> anyhow::Result<()> {
    const KEY: &str = "database_concurrency.serve_pool_acquire_timeout_ms";

    with_pool(json!({}), async |pool| {
        crate::native_pools::resolve_outcome(pool, 8).await;
        assert_eq!(pool.acquire_timeout(), Duration::from_secs(5));
        {
            let client = pool.get().await?;
            client.batch_execute("RESET ROLE").await?;
            client
                .execute(
                    "INSERT INTO config_store (key, value) VALUES ($1, '250')
                     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                    &[&KEY],
                )
                .await?;
        }
        crate::native_pools::resolve_outcome(pool, 8).await;
        assert_eq!(pool.acquire_timeout(), Duration::from_millis(250));
        assert_eq!(
            gobby_core::config::exact_key_default(KEY),
            Some(&json!(5000))
        );
        Ok(())
    })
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
            assert_checkout_refusal(
                &records,
                "release_worktree_edit_calls",
                "pool timeout",
                2,
                true,
            );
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
