//! Delivery of a finished pipeline run to its waiters and subscribed sessions.
//!
//! Mirrors `_notify_completion` (`src/gobby/workflows/pipeline_executor_events.py:36-79`),
//! `CompletionEventRegistry.notify` (`src/gobby/events/completion_registry.py:120-223`) and
//! the notice of `src/gobby/events/wake_notifications.py:70-115`. Python keeps a completed
//! run's subscriber rows; here a delivered row is removed.

use std::future::pending;
use std::io;
use std::sync::{Arc, Mutex};

use gobby_agents::completion_wait::{
    CompletionRead, CompletionUnread, CompletionWaiter, DurableCompletion,
};
use gobby_agents::messaging::{Mailbox, Message, WakeDispatcher, WakeOutcome};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::route_family::BoxFut;
use gobby_daemon::pipeline_host::ExecutionCompletions;
use gobby_pipelines::executions::{CreateExecution, PipelineExecution};
use gobby_pipelines::executor::{
    ApprovalManager, BoxFuture, CommandRunner, CompletionDelivery, ExecOutcome, ExecRequest,
    ExecuteRequest, Executor, WaitHost,
};
use gobby_pipelines::model;
use gobby_pipelines::render::StepRenderer;
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::time::timeout;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use uuid::Uuid;

use super::pipeline_wait_host::{
    DONE, FIRST, Fixture, LIMIT, NAME, PROJECT, Reads, SECOND, host, object, request,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Wake {
    Delivered,
    Declined,
    Failed,
}

/// A live wake that records the sessions of each dispatch.
pub(crate) struct Dispatcher {
    reply: Wake,
    batches: Mutex<Vec<Vec<Uuid>>>,
}

impl Dispatcher {
    pub(crate) fn new(reply: Wake) -> Arc<Self> {
        Arc::new(Self {
            reply,
            batches: Mutex::default(),
        })
    }

    fn batches(&self) -> Vec<Vec<Uuid>> {
        self.batches.lock().unwrap().clone()
    }
}

impl WakeDispatcher for Dispatcher {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        let mut sessions: Vec<_> = messages.iter().map(|message| message.to_session).collect();
        sessions.sort_unstable();
        self.batches.lock().unwrap().push(sessions);
        let reply = match self.reply {
            Wake::Failed => Err(DomainError::new(
                DomainErrorClass::Unavailable,
                "synthetic-wake-text",
            )),
            reply => Ok(messages
                .iter()
                .map(|message| WakeOutcome {
                    message_id: message.id,
                    session_id: message.to_session,
                    delivered: reply == Wake::Delivered,
                    details: json!({}),
                })
                .collect()),
        };
        Box::pin(async move { reply })
    }
}

pub(crate) fn completions(
    fx: &Fixture,
    waiter: &Arc<CompletionWaiter>,
    wake: &Arc<Dispatcher>,
) -> ExecutionCompletions {
    let mailbox = Mailbox::new(Arc::clone(&fx.pool), wake.clone());
    ExecutionCompletions::new(Arc::clone(&fx.pool), Arc::clone(waiter), Arc::new(mailbox))
}

/// Completions nobody waits on, whose wakes are delivered.
fn plain(fx: &Fixture) -> ExecutionCompletions {
    completions(fx, &Arc::default(), &Dispatcher::new(Wake::Delivered))
}

fn subscribe(fx: &Fixture, completion: Uuid, sessions: &[Uuid]) {
    for session in sessions {
        fx.query(
            "INSERT INTO completion_subscribers (completion_id, session_id)
             VALUES ($1, $2) ON CONFLICT DO NOTHING RETURNING session_id",
            &[&completion, session],
        );
    }
}

/// The sessions still subscribed to `completion`, in id order.
fn subscribers(fx: &Fixture, completion: Uuid) -> Vec<Uuid> {
    fx.query(
        "SELECT session_id FROM completion_subscribers WHERE completion_id = $1 ORDER BY 1",
        &[&completion],
    )
    .iter()
    .map(|row| row.get(0))
    .collect()
}

/// `(content, metadata)` of each notice in a session's mailbox, oldest first.
fn notices(fx: &Fixture, session: Uuid) -> Vec<(String, Value)> {
    fx.query(
        "SELECT content, metadata_json FROM inter_session_messages
         WHERE to_session = $1 AND from_session = $1
           AND message_type = 'completion_notification' AND priority = 'normal'
         ORDER BY sent_at, id",
        &[&session],
    )
    .iter()
    .map(|row| (row.get(0), row.get(1)))
    .collect()
}

/// The notice of an ending without a prompt.
fn notice(id: Uuid, mut result: Value) -> (String, Value) {
    result["completion_id"] = json!(id);
    result["completion_message"] = json!("");
    ("Completion available".to_owned(), result)
}

fn completed(outputs: Value) -> Value {
    json!({"status": "completed", "pipeline_name": NAME, "outputs": outputs})
}

fn failed(error: &str) -> Value {
    json!({"status": "failed", "pipeline_name": NAME, "error": error})
}

/// Makes every notice to `session` fail with `text`.
fn refuse_notices(fx: &Fixture, session: Uuid, text: &str) {
    fx.sql(&format!(
        "CREATE FUNCTION refuse_notice() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION '{text}'; END $$;
         CREATE TRIGGER refuse_notice BEFORE INSERT ON inter_session_messages FOR EACH ROW
             WHEN (NEW.to_session = '{session}') EXECUTE FUNCTION refuse_notice();"
    ));
}

#[test]
fn completion_releases_every_waiter() {
    let Some(fx) = Fixture::new() else { return };
    let outputs = json!({"n": 1});
    let id = fx.execution("completed", Some(outputs.clone()), None);
    let waiter = Arc::default();
    let host = host(&waiter, Reads(Ok(DurableCompletion::Pending)));
    let completions = completions(&fx, &waiter, &Dispatcher::new(Wake::Delivered));
    let sent = object(outputs.clone());
    let (first, second, ()) = fx.run(async {
        tokio::join!(
            host.wait(request(id, None)),
            host.wait(request(id, None)),
            completions.notify_completion(id, "completed", NAME, Some(&sent), None),
        )
    });
    assert_eq!(first, Ok(completed(outputs.clone())));
    assert_eq!(second, Ok(completed(outputs)));
}

/// Waiters come before subscribers, so neither a refused nor a blocked notice holds them.
#[test]
fn waiters_are_released_when_the_mailbox_fails() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.execution("failed", Some(json!({"error": "synthetic"})), None);
    subscribe(&fx, id, &[FIRST]);
    let waiter = Arc::default();
    let host = host(&waiter, Reads(Ok(DurableCompletion::Pending)));
    let completions = completions(&fx, &waiter, &Dispatcher::new(Wake::Delivered));
    let released = || {
        fx.run(async {
            tokio::select! {
                biased;
                result = timeout(LIMIT / 3, host.wait(request(id, None))) => result,
                () = async {
                    completions
                        .notify_completion(id, "failed", NAME, None, Some("synthetic"))
                        .await;
                    pending().await
                } => unreachable!("the delivery branch never ends"),
            }
        })
    };

    refuse_notices(&fx, FIRST, "synthetic refusal");
    assert_eq!(released(), Ok(Ok(failed("synthetic"))), "refused");
    assert!(notices(&fx, FIRST).is_empty());
    assert_eq!(subscribers(&fx, id), [FIRST]);

    fx.sql(&format!(
        "DROP TRIGGER refuse_notice ON inter_session_messages;
         BEGIN; SELECT id FROM sessions WHERE id = '{FIRST}' FOR UPDATE;"
    ));
    assert_eq!(released(), Ok(Ok(failed("synthetic"))), "blocked");
    fx.sql("ROLLBACK");
}

/// A waiter can be answered by the row or by the delivery, whichever is first.
#[test]
fn row_and_notification_give_the_same_result() {
    let Some(fx) = Fixture::new() else { return };
    let failed_steps = "Pipeline has failed steps: broken";
    for prompt in [None, Some("then continue")] {
        for (status, row, outputs, error, mut expected) in [
            (
                "completed",
                json!({"n": 1}),
                Some(json!({"n": 1})),
                None,
                completed(json!({"n": 1})),
            ),
            (
                "failed",
                json!({"error": "synthetic"}),
                None,
                Some("synthetic"),
                failed("synthetic"),
            ),
            (
                "failed",
                json!({"partial": true}),
                None,
                Some(failed_steps),
                failed(failed_steps),
            ),
        ] {
            let id = fx.execution(status, Some(row), prompt);
            // A failed step writes its row with the run's error, so both kinds have one.
            if status == "failed" {
                fx.step(id, "broken", "failed");
            }
            if let Some(prompt) = prompt {
                expected["continuation_prompt"] = json!(prompt);
            }
            let waiter = Arc::default();
            let host = host(&waiter, Reads(Ok(DurableCompletion::Pending)));
            let completions = completions(&fx, &waiter, &Dispatcher::new(Wake::Delivered));
            let outputs = outputs.map(object);
            let (notified, ()) = fx.run(async {
                tokio::join!(
                    host.wait(request(id, None)),
                    completions.notify_completion(id, status, NAME, outputs.as_ref(), error),
                )
            });
            assert_eq!(notified, Ok(expected.clone()));
            assert_eq!(fx.read(id), Ok(DurableCompletion::Settled(expected)));
        }
    }
}

#[test]
fn each_subscriber_gets_one_notice_and_its_row_is_removed() {
    let Some(fx) = Fixture::new() else { return };
    let outputs = json!({"n": [1, 2]});
    let id = fx.execution("completed", Some(outputs.clone()), None);
    subscribe(&fx, id, &[FIRST, SECOND]);
    subscribe(&fx, DONE, &[FIRST]);
    let wake = Dispatcher::new(Wake::Delivered);
    fx.run(completions(&fx, &Arc::default(), &wake).notify_completion(
        id,
        "completed",
        NAME,
        Some(&object(outputs.clone())),
        None,
    ));
    let expected = [notice(id, completed(outputs))];
    assert_eq!(notices(&fx, FIRST), expected);
    assert_eq!(notices(&fx, SECOND), expected);
    assert!(subscribers(&fx, id).is_empty());
    assert_eq!(subscribers(&fx, DONE), [FIRST]);
    assert_eq!(wake.batches(), [[FIRST, SECOND]]);
}

/// The stored notice is the delivery. A live wake only makes the session read it sooner.
#[test]
fn a_declined_or_failed_wake_still_removes_the_row() {
    let Some(fx) = Fixture::new() else { return };
    for reply in [Wake::Declined, Wake::Failed] {
        let id = fx.execution("completed", None, None);
        subscribe(&fx, id, &[FIRST]);
        let wake = Dispatcher::new(reply);
        let result = object(completed(json!({})));
        fx.run(completions(&fx, &Arc::default(), &wake).deliver(id, &result, ""));
        assert_eq!(wake.batches(), [[FIRST]], "{reply:?}");
        assert_eq!(
            notices(&fx, FIRST).last(),
            Some(&notice(id, completed(json!({})))),
            "{reply:?}"
        );
        assert!(subscribers(&fx, id).is_empty(), "{reply:?}");
    }
}

#[test]
fn a_missing_session_is_removed_and_the_others_are_served() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.execution("failed", None, None);
    // Its id sorts first, so a delivery in id order meets it before the live session.
    subscribe(&fx, id, &[Uuid::from_u128(1), FIRST]);
    fx.run(plain(&fx).deliver(id, &object(failed("synthetic")), ""));
    assert_eq!(notices(&fx, FIRST), [notice(id, failed("synthetic"))]);
    assert!(subscribers(&fx, id).is_empty());
}

#[test]
fn a_notice_that_cannot_be_written_keeps_its_row() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.execution("failed", None, None);
    subscribe(&fx, id, &[FIRST, SECOND]);
    let result = object(failed("synthetic"));
    let expected = [notice(id, failed("synthetic"))];
    let wake = Dispatcher::new(Wake::Delivered);
    let completions = completions(&fx, &Arc::default(), &wake);

    refuse_notices(&fx, FIRST, "synthetic refusal");
    fx.run(completions.deliver(id, &result, ""));
    assert_eq!(notices(&fx, SECOND), expected);
    assert!(notices(&fx, FIRST).is_empty());
    assert_eq!(subscribers(&fx, id), [FIRST]);
    assert_eq!(wake.batches(), [[SECOND]]);

    fx.sql("DROP TRIGGER refuse_notice ON inter_session_messages");
    fx.run(completions.deliver(id, &result, ""));
    assert_eq!(notices(&fx, FIRST), expected);
    assert_eq!(notices(&fx, SECOND), expected);
    assert!(subscribers(&fx, id).is_empty());
    assert_eq!(wake.batches(), [[SECOND], [FIRST]]);
}

/// A delivery that stopped between the notice and the removal is made again.
#[test]
fn repeated_delivery_writes_one_notice() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.execution("failed", None, None);
    let completions = plain(&fx);
    for _ in 0..2 {
        subscribe(&fx, id, &[FIRST]);
        fx.run(completions.deliver(id, &object(failed("synthetic")), ""));
        assert_eq!(notices(&fx, FIRST), [notice(id, failed("synthetic"))]);
        assert!(subscribers(&fx, id).is_empty());
    }
}

/// Python matches the completion id alone, so it drops the second ending
/// (`src/gobby/storage/inter_session_messages.py:262-287`). The first delivery removed the
/// row, so the resume subscribes its caller again.
#[test]
fn a_resumed_run_notifies_its_second_ending() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.execution("failed", None, None);
    let completions = plain(&fx);
    let outputs = object(json!({"n": 1}));
    subscribe(&fx, id, &[FIRST]);
    fx.run(completions.notify_completion(id, "failed", NAME, None, Some("first")));
    subscribe(&fx, id, &[FIRST]);
    fx.run(completions.notify_completion(id, "completed", NAME, Some(&outputs), None));
    assert_eq!(
        notices(&fx, FIRST),
        [
            notice(id, failed("first")),
            notice(id, completed(json!({"n": 1}))),
        ]
    );
}

/// Forwards a run's ending to the completions. The webhooks belong to a later adapter.
pub(crate) struct Forward(pub(crate) ExecutionCompletions);

impl CompletionDelivery for Forward {
    fn webhook_approval_pending<'a>(
        &'a self,
        _: &'a PipelineExecution,
        _: &'a Value,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn webhook_completed<'a>(
        &'a self,
        _: &'a PipelineExecution,
        _: &'a Value,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn webhook_failed<'a>(
        &'a self,
        _: &'a PipelineExecution,
        _: &'a Value,
        _: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn notify_completion<'a>(
        &'a self,
        execution_id: Uuid,
        status: &'a str,
        pipeline_name: &'a str,
        outputs: Option<&'a Map<String, Value>>,
        error: Option<&'a str>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(
            self.0
                .notify_completion(execution_id, status, pipeline_name, outputs, error),
        )
    }
}

/// A row that stays pending, so only a delivery can answer. It reports each read.
struct Unsettled(Arc<Notify>);

impl CompletionRead for Unsettled {
    fn read(&self, _: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        self.0.notify_one();
        Box::pin(async { Ok(DurableCompletion::Pending) })
    }
}

/// A command that exits with `code` once the other run waits.
struct Command {
    waiting: Arc<Notify>,
    code: i32,
}

impl CommandRunner for Command {
    fn run(&self, _: ExecRequest) -> BoxFuture<'_, ExecOutcome> {
        Box::pin(async {
            self.waiting.notified().await;
            ExecOutcome::Exited {
                code: self.code,
                stdout: b"hello".to_vec(),
                stderr: Vec::new(),
            }
        })
    }
}

/// Two real executors share one waiter. The first run ends and releases the second.
#[test]
fn an_executor_run_wakes_a_waiting_run() {
    let Some(fx) = Fixture::new() else { return };
    let pipeline = |value| model::normalize(value).expect("a synthetic pipeline");
    for (code, status) in [(0, "completed"), (1, "failed")] {
        let waiter = Arc::default();
        let waiting = Arc::new(Notify::new());
        let executor = || {
            Executor::new(
                fx.store(),
                StepRenderer::new(Some(Arc::new(Templates::new()))).with_env(Vec::new()),
                Arc::new(ApprovalManager::new(fx.store())),
                Arc::new(Command {
                    waiting: Arc::clone(&waiting),
                    code,
                }),
                FIRST,
            )
        };
        let target = fx
            .run(fx.store().create_execution(CreateExecution {
                pipeline_name: NAME.to_owned(),
                inputs_json: Some("{}".to_owned()),
                project_id: Some(PROJECT),
                ..CreateExecution::default()
            }))
            .expect("create the target run")
            .id;
        let mut run = ExecuteRequest::new(
            pipeline(json!({
                "name": NAME,
                "steps": [{"id": "say", "exec": "synthetic-tool"}],
                "outputs": {"said": "${{ steps.say.output.stdout }}"},
            })),
            Map::new(),
            PROJECT,
            gobby_core::mcp::LauncherScope::unbound(),
        );
        run.execution_id = Some(target);
        let wait = ExecuteRequest::new(
            pipeline(json!({
                "name": "synthetic-waiter",
                "steps": [{"id": "hold", "wait": {"completion_id": target}}],
            })),
            Map::new(),
            PROJECT,
            gobby_core::mcp::LauncherScope::unbound(),
        );

        let wakes = Dispatcher::new(Wake::Delivered);
        let running =
            executor().with_delivery(Arc::new(Forward(completions(&fx, &waiter, &wakes))));
        let holding =
            executor().with_wait_host(Arc::new(host(&waiter, Unsettled(Arc::clone(&waiting)))));
        let (held, ran) = fx.run(async {
            tokio::join!(
                async {
                    let ended = holding.execute(wait).await;
                    // Lets the target end when the wait never read its row.
                    waiting.notify_one();
                    ended
                },
                running.execute(run),
            )
        });

        // The target ran as the landed executor runs it.
        assert_eq!(ran.is_ok(), code == 0, "the target run");
        let row = fx
            .run(fx.store().get_execution(target))
            .expect("read the target");
        assert_eq!(row.map(|row| row.status.as_str()), Some(status));

        let ended = fx.read(target);
        let Ok(DurableCompletion::Settled(result)) = ended else {
            panic!("the target run ended as {ended:?}");
        };
        assert_eq!(result["status"], status);
        let hold = fx.query(
            "SELECT step.status, step.output_json, step.error
             FROM step_executions step JOIN pipeline_executions run ON run.id = step.execution_id
             WHERE run.pipeline_name = 'synthetic-waiter' ORDER BY step.id DESC LIMIT 1",
            &[],
        );
        assert_eq!(hold[0].get::<_, &str>(0), status);
        assert_eq!(held.is_ok(), code == 0, "the waiting run");
        if code == 0 {
            assert_eq!(result["outputs"], json!({"said": "hello"}));
            assert_eq!(hold[0].get::<_, Option<Value>>(1), Some(result));
        } else {
            let error: Option<&str> = hold[0].get(2);
            assert!(error.is_some_and(|error| !error.is_empty()), "{error:?}");
        }
    }
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// No type of the module implements `Debug`, so the log is the only way out.
#[test]
fn logs_never_contain_results_errors_or_prompts() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.execution("failed", None, Some("secret-prompt"));
    subscribe(&fx, id, &[FIRST, SECOND]);
    refuse_notices(&fx, FIRST, "secret-database-text");
    let logs = Logs::default();
    let writer = logs.clone();
    // Only the workspace's own lines: another test may route the database driver's `log`
    // lines, which carry bound parameters, into this capture.
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish()
        .with(filter_fn(|line| line.target().starts_with("gobby")));
    let completions = completions(&fx, &Arc::default(), &Dispatcher::new(Wake::Failed));
    let outputs = object(json!({"secret-key": "secret-output"}));
    // tracing caches whether each log line is enabled for the whole process. While one
    // dispatcher is registered, a line first reached by a parallel test without a subscriber
    // is cached as off, and this capture would miss it. A second live dispatcher makes every
    // cache rebuild ask each registered dispatcher, this capture included.
    let _rebuild_all = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    {
        let _subscriber = tracing::subscriber::set_default(subscriber);
        fx.run(async {
            completions
                .notify_completion(id, "failed", NAME, Some(&outputs), Some("secret-error"))
                .await;
            completions.deliver(id, &outputs, "secret-message").await;
        });
    }
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).expect("UTF-8 logs");
    // Each line the test reaches is present, so none of the absences below is vacuous: the
    // refused notice by its ids, and the failed wake by its count and class.
    let refused = format!("execution_id={id} session_id={FIRST}");
    assert_eq!(logs.matches(&refused).count(), 2, "{logs}");
    assert!(
        logs.contains("notices=1 error_class=\"unavailable\""),
        "{logs}"
    );
    assert!(!logs.contains("secret-"), "{logs}");
    assert!(!logs.contains("synthetic-wake-text"), "{logs}");
}
