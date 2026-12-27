//! The observation lane through its own slots: the ports write the reported model (MO1, M4),
//! typed usage reaches the WebSocket feed as one `session_usage_updated` frame (M6), and the
//! response observers copy session identity into the response (H29, record 9656).

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use gobby_core::family::{FramePublisher, PublishRefused};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::*;
use crate::front_door::hook_execution::lanes::preparation::tests::{HUB, handles};
use crate::hook_handlers::observation::{after_model, post_model_switch};
use crate::hook_handlers::session_start::materialize::LifecycleRow;
use crate::hook_handlers::session_start::response::StartEffect;

const PROJECT: Uuid = Uuid::from_u128(0x26901000_0000_4000_8000_0000000000a1);
const SESSION: Uuid = Uuid::from_u128(0x26901000_0000_4000_8000_0000000000b1);
const UNNUMBERED: Uuid = Uuid::from_u128(0x26901000_0000_4000_8000_0000000000b2);
const ZERO_SEQ: Uuid = Uuid::from_u128(0x26901000_0000_4000_8000_0000000000b3);
const BLANK_PROJECT: Uuid = Uuid::from_u128(0x26901000_0000_4000_8000_0000000000a2);
const BLANK_NAMED: Uuid = Uuid::from_u128(0x26901000_0000_4000_8000_0000000000b4);
const EXTERNAL: &str = "l9-external";

/// Every frame the lane hands the WebSocket feed.
#[derive(Default)]
struct Frames(Mutex<Vec<Value>>);

impl Frames {
    fn taken(&self) -> Vec<Value> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl FramePublisher for Frames {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        let mut seen = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(frames.len(), 1, "one frame per publish");
        let frame: Value = serde_json::from_str(&frames[0]).expect("a JSON frame");
        assert_eq!(&frame, filter, "the filter is the frame");
        seen.push(frame);
        Ok(())
    }
}

/// No canonical model names: a reported name with a dash is stored as given.
struct NoCatalog;

impl SessionStartRuntime for NoCatalog {
    fn schedule_compact_continuation<'a>(&'a self, _: &'a LifecycleRow) -> StartEffect<'a> {
        panic!("observation schedules no continuation")
    }

    fn resolve_model<'a>(&'a self, _: SessionSource, _: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async { None })
    }
}

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

fn pool(url: &str) -> anyhow::Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-l9-observation-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

async fn seed(pool: &Pool) -> anyhow::Result<()> {
    let client = pool.get().await?;
    let user = Uuid::from_u128(0x26901);
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'observation@example.invalid', 'Fixture', 'unused')",
            &[&user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&HUB, &user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'l9-fixture')",
            &[&PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions
                 (id, external_id, machine_id, source, project_id, status, seq_num, model,
                  context_window, usage_input_tokens, usage_output_tokens,
                  usage_cache_creation_tokens, usage_cache_read_tokens)
             VALUES ($1, $2, $3, 'claude', $4, 'active', 7, 'seeded-model', 200000, 10, 20, 0, 5)",
            &[&SESSION, &EXTERNAL, &HUB, &PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ($1, 'l9-unnumbered', $2, 'claude', $3, 'active')",
            &[&UNNUMBERED, &HUB, &PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions
                 (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES ($1, 'l9-zero-seq', $2, 'claude', $3, 'active', 0)",
            &[&ZERO_SEQ, &HUB, &PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, '   ')",
            &[&BLANK_PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions
                 (id, external_id, machine_id, source, project_id, status, seq_num)
             VALUES ($1, 'l9-blank-named', $2, 'claude', $3, 'active', 3)",
            &[&BLANK_NAMED, &HUB, &BLANK_PROJECT],
        )
        .await?;
    Ok(())
}

fn hook(kind: HookEventType, source: SessionSource, data: Value) -> HookEvent {
    let mut metadata = Map::new();
    metadata.insert("_platform_session_id".into(), json!(SESSION.to_string()));
    HookEvent {
        event_type: kind,
        session_id: EXTERNAL.to_owned(),
        source,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: data.as_object().cloned().unwrap_or_default(),
        machine_id: Some(HUB.to_string()),
        cwd: None,
        user_id: None,
        project_id: Some(PROJECT.to_string()),
        task_id: None,
        workflow_id: None,
        metadata,
        lifecycle: Default::default(),
    }
}

fn binding(source: &str) -> WakeBinding<'_> {
    WakeBinding {
        session: SESSION,
        scope: HookMutationScope {
            machine_id: HUB,
            project_id: PROJECT,
        },
        source,
        external_id: EXTERNAL,
    }
}

async fn model(pool: &Pool, session: Uuid) -> anyhow::Result<Option<String>> {
    Ok(pool
        .get()
        .await?
        .query_one("SELECT model FROM sessions WHERE id = $1", &[&session])
        .await?
        .get(0))
}

fn run(body: impl AsyncFnOnce(Arc<Pool>) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = pool(database.url())?;
            seed(&pool).await?;
            body(pool).await
        })
}

#[test]
fn a_model_switch_writes_the_switched_model() -> anyhow::Result<()> {
    run(async |pool| {
        let lane = bind(&handles(Arc::clone(&pool), Arc::new(Frames::default())));
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, HUB);
        let ports = lane.ports(&rows, &status, Some(binding("claude")), &NoCatalog);
        let mut event = hook(
            HookEventType::PostModelSwitch,
            SessionSource::Claude,
            json!({"from_model": "seeded-model", "to_model": " switched-model "}),
        );

        post_model_switch(&mut event, &ports).await?;

        assert_eq!(
            model(&pool, SESSION).await?.as_deref(),
            Some("switched-model")
        );
        Ok(())
    })
}

#[test]
fn a_codex_model_report_writes_the_reported_model_and_publishes_nothing() -> anyhow::Result<()> {
    run(async |pool| {
        let frames = Arc::new(Frames::default());
        let publisher: Arc<dyn FramePublisher> = Arc::clone(&frames) as _;
        let lane = bind(&handles(Arc::clone(&pool), publisher));
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, HUB);
        let ports = lane.ports(&rows, &status, Some(binding("claude")), &NoCatalog);
        let mut event = hook(
            HookEventType::AfterModel,
            SessionSource::Codex,
            json!({"model": "codex-reported-model",
                   "response": {"usageMetadata": {"promptTokenCount": 9}}}),
        );

        after_model(&mut event, &ports).await?;

        assert_eq!(
            model(&pool, SESSION).await?.as_deref(),
            Some("codex-reported-model")
        );
        assert!(
            frames.taken().is_empty(),
            "the transcript ledger owns Codex totals"
        );
        Ok(())
    })
}

#[test]
fn another_sessions_binding_writes_no_model() -> anyhow::Result<()> {
    run(async |pool| {
        let lane = bind(&handles(Arc::clone(&pool), Arc::new(Frames::default())));
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, HUB);
        let foreign = WakeBinding {
            session: UNNUMBERED,
            external_id: "l9-unnumbered",
            ..binding("claude")
        };
        let ports = lane.ports(&rows, &status, Some(foreign), &NoCatalog);
        let mut event = hook(
            HookEventType::PostModelSwitch,
            SessionSource::Claude,
            json!({"to_model": "switched-model"}),
        );

        post_model_switch(&mut event, &ports).await?;

        assert_eq!(
            model(&pool, SESSION).await?.as_deref(),
            Some("seeded-model")
        );
        Ok(())
    })
}

#[test]
fn typed_usage_updates_totals_and_publishes_one_usage_frame() -> anyhow::Result<()> {
    run(async |pool| {
        for source in [SessionSource::Claude, SessionSource::Grok] {
            let frames = Arc::new(Frames::default());
            let publisher: Arc<dyn FramePublisher> = Arc::clone(&frames) as _;
            let lane = bind(&handles(Arc::clone(&pool), publisher));
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let ports = lane.ports(&rows, &status, Some(binding("claude")), &NoCatalog);
            let mut event = hook(
                HookEventType::AfterModel,
                source,
                json!({"model_name": "usage-model",
                       "response": {"usageMetadata": {
                           "promptTokenCount": 100, "cachedContentTokenCount": 40,
                           "candidatesTokenCount": 7, "thoughtsTokenCount": 3}}}),
            );

            after_model(&mut event, &ports).await?;

            let frames = frames.taken();
            assert_eq!(frames.len(), 1, "{source:?}: one usage frame: {frames:?}");
            let frame = &frames[0];
            let totals = pool
                .get()
                .await?
                .query_one(
                    "SELECT usage_input_tokens, usage_output_tokens,
                            usage_cache_creation_tokens, usage_cache_read_tokens
                     FROM sessions WHERE id = $1",
                    &[&SESSION],
                )
                .await?;
            assert_eq!(frame["type"], "session_usage_updated");
            assert_eq!(frame["session_id"], SESSION.to_string());
            assert_eq!(frame["project_id"], PROJECT.to_string());
            assert_eq!(frame["model"], "usage-model", "the reported model wins");
            assert_eq!(frame["context_window"], 200000);
            for (index, key) in [
                "usage_input_tokens",
                "usage_output_tokens",
                "usage_cache_creation_tokens",
                "usage_cache_read_tokens",
            ]
            .into_iter()
            .enumerate()
            {
                let stored: i64 = totals.get(index);
                assert_eq!(frame[key], stored, "{key} is the stored total");
            }
            for key in [
                "context_used_tokens",
                "context_usage_ratio",
                "context_usage_source",
                "context_usage_confidence",
                "last_prompt_input_tokens",
                "last_prompt_uncached_input_tokens",
                "last_prompt_cache_read_tokens",
                "last_prompt_cache_creation_tokens",
                "last_completion_output_tokens",
            ] {
                assert_eq!(
                    frame.get(key),
                    Some(&Value::Null),
                    "{key} is present and null"
                );
            }
            for key in ["updated_at", "timestamp"] {
                assert!(frame[key].is_string(), "{key} is a timestamp");
            }
        }
        Ok(())
    })
}

#[test]
fn usage_without_a_live_binding_publishes_nothing() -> anyhow::Result<()> {
    run(async |pool| {
        let frames = Arc::new(Frames::default());
        let publisher: Arc<dyn FramePublisher> = Arc::clone(&frames) as _;
        let lane = bind(&handles(Arc::clone(&pool), publisher));
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, HUB);
        let ports = lane.ports(&rows, &status, None, &NoCatalog);
        let mut event = hook(
            HookEventType::AfterModel,
            SessionSource::Claude,
            json!({"response": {"usageMetadata": {"promptTokenCount": 3}}}),
        );

        after_model(&mut event, &ports).await?;

        assert!(frames.taken().is_empty());
        Ok(())
    })
}

#[test]
fn observers_copy_session_identity_into_the_response() -> anyhow::Result<()> {
    run(async |pool| {
        let frames = Arc::new(Frames::default());
        let publisher: Arc<dyn FramePublisher> = Arc::clone(&frames) as _;
        let lane = bind(&handles(Arc::clone(&pool), publisher));
        let observers = lane.observers();
        let mut start = hook(
            HookEventType::SessionStart,
            SessionSource::Claude,
            json!({}),
        );
        start
            .metadata
            .insert("terminal_tty".into(), json!("/dev/ttys009"));
        start
            .metadata
            .insert("terminal_parent_pid".into(), json!(""));

        let mut first = HookResponse::default();
        observers.enrich(&start, &mut first, &[]).await?;

        let metadata = &first.metadata;
        for (key, value) in [
            ("session_id", json!(SESSION.to_string())),
            ("session_ref", json!("l9-fixture#7")),
            ("external_id", json!(EXTERNAL)),
            ("machine_id", json!(HUB.to_string())),
            ("project_id", json!(PROJECT.to_string())),
            ("terminal_tty", json!("/dev/ttys009")),
            ("_first_hook_for_session", json!(true)),
        ] {
            assert_eq!(metadata.get(key), Some(&value), "{key}");
        }
        assert_eq!(
            metadata.get("terminal_parent_pid"),
            None,
            "falsy is left out"
        );

        let mut again = HookResponse::default();
        observers.enrich(&start, &mut again, &[]).await?;
        assert_eq!(
            again.metadata.get("_first_hook_for_session"),
            Some(&json!(false)),
            "once per source"
        );

        let other = hook(HookEventType::BeforeAgent, SessionSource::Droid, json!({}));
        let mut elsewhere = HookResponse::default();
        observers.enrich(&other, &mut elsewhere, &[]).await?;
        assert_eq!(
            elsewhere.metadata.get("_first_hook_for_session"),
            Some(&json!(true)),
            "per source"
        );

        observers.broadcast(&start, &first).await?;
        assert!(
            frames.taken().is_empty(),
            "the broadcast lane owns the feed"
        );
        Ok(())
    })
}

#[test]
fn a_session_without_a_number_gets_no_reference() -> anyhow::Result<()> {
    run(async |pool| {
        let lane = bind(&handles(Arc::clone(&pool), Arc::new(Frames::default())));
        let mut start = hook(
            HookEventType::SessionStart,
            SessionSource::Claude,
            json!({}),
        );
        start
            .metadata
            .insert("_platform_session_id".into(), json!(UNNUMBERED.to_string()));

        let mut response = HookResponse::default();
        lane.observers().enrich(&start, &mut response, &[]).await?;

        assert_eq!(
            response.metadata.get("session_id"),
            Some(&json!(UNNUMBERED.to_string()))
        );
        assert_eq!(response.metadata.get("session_ref"), None);
        Ok(())
    })
}

/// The reference for `session`'s SessionStart, through the lane's observers.
async fn reference(pool: &Arc<Pool>, session: Uuid) -> anyhow::Result<Option<Value>> {
    let lane = bind(&handles(Arc::clone(pool), Arc::new(Frames::default())));
    let mut start = hook(
        HookEventType::SessionStart,
        SessionSource::Claude,
        json!({}),
    );
    start
        .metadata
        .insert("_platform_session_id".into(), json!(session.to_string()));
    let mut response = HookResponse::default();
    lane.observers().enrich(&start, &mut response, &[]).await?;
    Ok(response.metadata.get("session_ref").cloned())
}

#[test]
fn a_zero_sequence_number_gets_no_reference() -> anyhow::Result<()> {
    run(async |pool| {
        assert_eq!(reference(&pool, ZERO_SEQ).await?, None, "zero is no number");
        Ok(())
    })
}

#[test]
fn a_blank_project_name_falls_back_to_the_project_id() -> anyhow::Result<()> {
    run(async |pool| {
        assert_eq!(
            reference(&pool, BLANK_NAMED).await?,
            Some(json!(format!("{BLANK_PROJECT}#3")))
        );
        Ok(())
    })
}

#[test]
fn serial_db_binding_reads_report_database_failures_without_binding() -> anyhow::Result<()> {
    use std::io::{Read, Seek};

    use gobby_core::hook_ledger::EpochScope;
    use gobby_ingress::project::HookProjectReads;

    use crate::front_door::hook_execution::binding_reads::{
        BindingReads, bound_session, proven_row, trusted_row,
    };

    run(async |pool| {
        let admin = pool.get().await?;
        admin
            .execute(
                "UPDATE sessions SET session_type = 'terminal' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, HUB);
        let reads = BindingReads::new(&rows, &pool);
        let mut captured = tempfile::tempfile()?;
        let writer = captured.try_clone()?;
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.try_clone().expect("clone fixture log writer"))
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        let read_paths = async |id: Uuid, external: &str| {
            let id_text = id.to_string();
            [
                trusted_row(&rows, EpochScope::Local, id, HUB, SessionSource::Claude)
                    .await
                    .is_some(),
                bound_session(&rows, Some(&id_text), HUB, external, SessionSource::Claude)
                    .await
                    .is_ok_and(|row| row.is_some()),
                proven_row(&rows, Some(&id_text), HUB)
                    .await
                    .is_ok_and(|row| row.is_some()),
                reads.session(&id_text).await.is_some(),
                reads.active_session(external, "claude").await.is_some(),
                reads.recover_session(external, "claude").await.is_some(),
            ]
        };
        assert_eq!(read_paths(SESSION, EXTERNAL).await, [true; 6]);
        assert_eq!(read_paths(Uuid::nil(), "absent-external").await, [false; 6]);
        assert_eq!(
            captured.metadata()?.len(),
            0,
            "ordinary reads emit no diagnostic"
        );

        // The test owns the migrated run database. Reset to its login role for DDL.
        admin.batch_execute("RESET ROLE; ALTER TABLE sessions RENAME TO unavailable_sessions; SET ROLE gobby_daemon_runtime").await?;
        let fault = rows.get(SESSION).await;
        let bound = read_paths(SESSION, EXTERNAL).await;
        admin.batch_execute("RESET ROLE; ALTER TABLE unavailable_sessions RENAME TO sessions; SET ROLE gobby_daemon_runtime").await?;
        drop(guard);

        let Err(raw_error) = fault else {
            anyhow::bail!("the isolated fixture did not fail its session read");
        };
        assert_eq!(bound, [false; 6], "failed reads bind no session");
        captured.rewind()?;
        let mut logs = String::new();
        captured.read_to_string(&mut logs)?;
        for private in [
            raw_error.to_string(),
            "sessions".to_owned(),
            "does not exist".to_owned(),
            "SELECT".to_owned(),
            "postgresql://".to_owned(),
            SESSION.to_string(),
            HUB.to_string(),
            EXTERNAL.to_owned(),
        ] {
            assert!(
                !logs.contains(&private),
                "binding diagnostics must omit private context"
            );
        }

        let observations: Vec<_> = logs
            .lines()
            .filter_map(|line| {
                let line = line.trim_start();
                let (_, message) = line.strip_prefix("WARN ")?.split_once(": ")?;
                Some(message)
            })
            .collect();
        let expected = [
            "hook binding read failed: trusted_row",
            "hook binding read failed: bound_session",
            "hook binding read failed: proven_row",
            "hook binding read failed: session",
            "hook binding read failed: active_session",
            "hook binding read failed: recover_session",
        ];
        let counts = expected.map(|message| {
            observations
                .iter()
                .filter(|observed| **observed == message)
                .count()
        });
        assert_eq!(
            counts, [1; 6],
            "one fixed WARN per path, in this order: {expected:?}"
        );
        assert_eq!(observations.len(), expected.len(), "no additional warnings");
        Ok(())
    })
}

#[test]
fn serial_db_legacy_hook_rows_debug_carries_no_raw_error() -> anyhow::Result<()> {
    use std::io::{Read, Seek};
    use std::panic::{AssertUnwindSafe, resume_unwind};

    use futures_util::FutureExt;
    use gobby_sessions::hook_rows::HookExternalSession;
    use tracing_subscriber::filter::filter_fn;
    use tracing_subscriber::prelude::*;

    run(async |pool| {
        let admin = pool.get().await?;
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, HUB);
        let query = HookExternalSession {
            external_id: "legacy-debug-uncached-fixture",
            source: "claude",
            project_id: Some(PROJECT),
            session_type: Some("terminal"),
        };
        let mut captured = tempfile::tempfile()?;
        let writer = captured.try_clone()?;
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.try_clone().expect("clone fixture log writer"))
                .with_filter(filter_fn(|metadata| {
                    metadata.target() == "gobby_sessions::hook_rows"
                        && *metadata.level() == tracing::Level::DEBUG
                })),
        );
        // Keep another dispatcher registered so parallel tests cannot cache these sites as off.
        let _rebuild_all = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let guard = tracing::subscriber::set_default(subscriber);

        // Restore the fixture relation even if the rename or a faulted read fails or panics.
        let outcome = AssertUnwindSafe(async {
            admin
                .batch_execute(
                    "RESET ROLE; ALTER TABLE sessions RENAME TO unavailable_sessions; \
                     SET ROLE gobby_daemon_runtime",
                )
                .await?;
            let fault = rows.get(SESSION).await;
            let lookup = rows.lookup_session_id(query).await;
            let recovered = rows.recover_session(query).await;
            Ok::<_, anyhow::Error>((fault, lookup, recovered))
        })
        .catch_unwind()
        .await;
        let restore = admin
            .batch_execute(
                "RESET ROLE; ALTER TABLE IF EXISTS unavailable_sessions RENAME TO sessions; \
                 SET ROLE gobby_daemon_runtime",
            )
            .await;
        drop(guard);
        restore?;
        let (fault, lookup, recovered) = match outcome {
            Ok(result) => result?,
            Err(panic) => resume_unwind(panic),
        };

        let Err(raw_error) = fault else {
            anyhow::bail!("the isolated fixture did not fail its session read");
        };
        assert!(matches!(lookup, Ok(None)), "failed lookup returns Ok(None)");
        assert!(
            matches!(recovered, Ok(None)),
            "failed recovery returns Ok(None)"
        );
        captured.rewind()?;
        let mut logs = String::new();
        captured.read_to_string(&mut logs)?;
        let payloads: Vec<_> = logs
            .lines()
            .map(|line| {
                line.trim_start()
                    .strip_prefix("DEBUG gobby_sessions::hook_rows: ")
                    .unwrap_or_default()
            })
            .collect();
        assert!(
            payloads.iter().all(|payload| !payload.contains("error=")),
            "legacy hook row DEBUG diagnostics must omit the error field"
        );
        let raw_display = raw_error.to_string();
        for private in [raw_display.as_str(), "sessions", "does not exist", "SELECT"] {
            assert!(
                payloads.iter().all(|payload| !payload.contains(private)),
                "legacy hook row DEBUG diagnostics must omit database details"
            );
        }
        assert!(
            payloads
                == [
                    "Failed to look up hook session ID",
                    "Failed to recover hook session ID across sources",
                ],
            "both legacy hook row DEBUG diagnostics must carry only the fixed messages"
        );
        Ok(())
    })
}
