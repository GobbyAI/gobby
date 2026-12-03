use std::future::Future;
use std::io::{self, Write};
use std::pin::{Pin, pin};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicI64};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use gobby_workflows::definitions::{
    DefinitionsUnavailable, RuleDefinitionSource, RuleDefinitionsCache, RuleRepository,
    RuleTriggerEvent, StoredRule,
};
use serde_json::{Value, json};
use tracing::subscriber::DefaultGuard;
use uuid::Uuid;

use RuleTriggerEvent::{AfterTool, BeforeTool};

fn rule_body(trigger: RuleTriggerEvent) -> Value {
    json!({"event": trigger.as_str(), "effects": [{"type": "block", "reason": "fixture"}]})
}

/// A disposable migrated database on the isolated test hub, or `None` when DATABASE_URL is unset.
fn migrated_database() -> Option<RunDatabase> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let identity = schema_identity();
    let run = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )
    .expect("create a disposable migrated database");
    Some(run)
}

fn fixture_pool(url: &str) -> Pool {
    Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-test-rule-definitions".into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )
    .expect("build the fixture pool")
}

fn fixture_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build the fixture runtime")
}

#[test]
fn lists_global_and_same_project_rows_in_order() {
    let Some(run) = migrated_database() else {
        return;
    };
    let project = Uuid::from_u128(100);
    let other = Uuid::from_u128(101);
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect to fixture");
    client
        .batch_execute(
            "ALTER TABLE rule_definitions ALTER COLUMN priority DROP NOT NULL;
             INSERT INTO definition_revisions (domain, revision) VALUES ('rules', 12), ('agents', 81)
             ON CONFLICT (domain) DO UPDATE SET revision = EXCLUDED.revision;",
        )
        .expect("seed revision and allow a legacy null priority in this run database");
    for (id, name) in [
        (project, "fixture-project"),
        (other, "fixture-other-project"),
    ] {
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, $2)",
                &[&id, &name],
            )
            .expect("seed project");
    }
    for (id, scope, name, priority, trigger, enabled, deleted) in [
        (1, None, "global-z", Some(40_i32), BeforeTool, true, false),
        (
            2,
            Some(project),
            "project-a",
            Some(40),
            BeforeTool,
            true,
            false,
        ),
        (3, None, "global-a-later", Some(40), AfterTool, true, false),
        (
            4,
            Some(project),
            "project-first",
            Some(10),
            AfterTool,
            true,
            false,
        ),
        (
            5,
            None,
            "global-null-priority",
            None,
            BeforeTool,
            true,
            false,
        ),
        (
            6,
            Some(other),
            "other-project",
            Some(10),
            BeforeTool,
            true,
            false,
        ),
        (7, None, "disabled", Some(10), BeforeTool, false, false),
        (
            8,
            Some(project),
            "deleted",
            Some(10),
            BeforeTool,
            true,
            true,
        ),
        (
            9,
            None,
            "unrequested",
            Some(10),
            RuleTriggerEvent::AfterAgent,
            true,
            false,
        ),
        (10, None, "same-name", Some(40), BeforeTool, true, false),
        (
            11,
            Some(project),
            "same-name",
            Some(40),
            BeforeTool,
            true,
            false,
        ),
        (12, None, "global-a", Some(40), BeforeTool, true, false),
    ] {
        let id = Uuid::from_u128(id);
        let definition = rule_body(trigger).to_string();
        client.execute(
            "INSERT INTO rule_definitions (id, project_id, name, priority, definition_json, enabled, deleted_at)
             VALUES ($1, $2, $3, $4, $5::text::jsonb, $6, CASE WHEN $7 THEN now() END)",
            &[&id, &scope, &name, &priority, &definition, &enabled, &deleted],
        ).expect("seed rule row");
    }
    drop(client);
    let pool = fixture_pool(run.url());
    fixture_runtime().block_on(async {
        let repo = RuleRepository::new(pool);
        let triggers = [BeforeTool, AfterTool, BeforeTool];
        let rows = repo
            .load(&triggers, Some(project))
            .await
            .expect("project scope");
        let ids: Vec<_> = rows.iter().map(|row| row.id.as_u128()).collect();
        assert_eq!(ids.len(), 8, "distinct visible rows: {ids:?}");
        assert_eq!(ids[..4], [4, 12, 1, 2]);
        assert_eq!(ids[6..], [3, 5]);
        assert!(ids[4..6] == [10, 11] || ids[4..6] == [11, 10]);
        assert_eq!(rows[0].project_id, Some(project));
        assert_eq!(rows[7].priority, 100);
        let global = repo.load(&triggers, None).await.expect("global-only scope");
        assert_eq!(
            global
                .iter()
                .map(|row| row.id.as_u128())
                .collect::<Vec<_>>(),
            [12, 1, 10, 3, 5]
        );
        assert!(global.iter().all(|row| row.project_id.is_none()));
        assert_eq!(repo.revision().await, Ok(12));
    });
}

#[derive(Clone)]
struct Source(Arc<Mutex<SourceState>>);

struct SourceState {
    revision: Result<i64, DefinitionsUnavailable>,
    rows: Result<Vec<StoredRule>, DefinitionsUnavailable>,
    revision_reads: usize,
    loads: Vec<(Vec<RuleTriggerEvent>, Option<Uuid>)>,
    advance_during_load: Option<i64>,
}

impl Source {
    fn new(rows: Vec<StoredRule>) -> Self {
        Self(Arc::new(Mutex::new(SourceState {
            revision: Ok(1),
            rows: Ok(rows),
            revision_reads: 0,
            loads: Vec::new(),
            advance_during_load: None,
        })))
    }
}

impl RuleDefinitionSource for Source {
    async fn revision(&self) -> Result<i64, DefinitionsUnavailable> {
        let mut state = self.0.lock().unwrap();
        state.revision_reads += 1;
        state.revision
    }

    async fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> Result<Vec<StoredRule>, DefinitionsUnavailable> {
        let mut state = self.0.lock().unwrap();
        state.loads.push((triggers.to_vec(), project_id));
        if let Some(revision) = state.advance_during_load.take() {
            state.revision = Ok(revision);
        }
        state.rows.clone()
    }
}

fn rule(id: u128) -> StoredRule {
    StoredRule {
        id: Uuid::from_u128(id),
        project_id: None,
        name: format!("fixture-{id}"),
        priority: 100,
        definition: Some(rule_body(BeforeTool)),
    }
}

#[tokio::test]
async fn cache_reloads_on_revision_and_fails_closed() {
    let source = Source::new(vec![rule(1)]);
    let cache = RuleDefinitionsCache::new(source.clone());
    let triggers = [BeforeTool, AfterTool];
    let project = Some(Uuid::from_u128(100));
    let snapshot = cache.get(&triggers, project).await.unwrap();
    assert_eq!(
        snapshot
            .rules
            .iter()
            .map(|row| row.id.as_u128())
            .collect::<Vec<_>>(),
        [1]
    );
    assert_eq!(snapshot.revision, 1);

    let warm = cache.get(&triggers, project).await.unwrap();
    assert!(Arc::ptr_eq(&snapshot, &warm));
    {
        let mut state = source.0.lock().unwrap();
        assert_eq!(state.revision_reads, 2);
        assert_eq!(state.loads, [(triggers.to_vec(), project)]);
        state.revision = Err(DefinitionsUnavailable);
    }
    assert_eq!(
        cache.get(&triggers, project).await,
        Err(DefinitionsUnavailable)
    );
    {
        let mut state = source.0.lock().unwrap();
        assert_eq!(
            state.loads.len(),
            1,
            "a failed revision read must stop the lookup"
        );
        state.revision = Ok(2);
        state.rows = Err(DefinitionsUnavailable);
    }
    assert_eq!(
        cache.get(&triggers, project).await,
        Err(DefinitionsUnavailable)
    );
    {
        let mut state = source.0.lock().unwrap();
        state.rows = Ok(vec![rule(2)]);
        state.advance_during_load = Some(3);
    }
    let concurrent = cache.get(&triggers, project).await.unwrap();
    assert_eq!(
        concurrent.revision, 2,
        "stamp the revision read before loading"
    );
    assert_eq!(concurrent.rules[0].id, Uuid::from_u128(2));
    source.0.lock().unwrap().rows = Ok(vec![rule(3)]);
    let reloaded = cache.get(&triggers, project).await.unwrap();
    assert_eq!(reloaded.revision, 3);
    assert_eq!(reloaded.rules[0].id, Uuid::from_u128(3));
}

#[derive(Clone, Default)]
struct WarningLog(Arc<Mutex<Vec<u8>>>);

impl Write for WarningLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn invalid_body_is_skipped_counted_and_warned_once_per_revision() {
    let log = WarningLog::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _callback = tracing::subscriber::set_default(subscriber);
    let mut invalid = rule(2);
    invalid.name = "fixture-private-row-name".into();
    invalid.definition = Some(json!({"event": "before_tool", "effects": "fixture-private-body"}));
    let source = Source::new(vec![rule(1), invalid.clone()]);
    let cache = RuleDefinitionsCache::new(source.clone());
    let project = Some(Uuid::from_u128(100));
    let triggers = [BeforeTool, AfterTool];
    let reversed = [AfterTool, BeforeTool];
    for (key, scope) in [
        (&triggers, project),
        (&reversed, project),
        (&triggers, None),
    ] {
        let snapshot = cache.get(key, scope).await.unwrap();
        assert_eq!(snapshot.invalid_count, 1);
        assert_eq!(
            snapshot
                .rules
                .iter()
                .map(|row| row.id.as_u128())
                .collect::<Vec<_>>(),
            [1]
        );
    }
    {
        let mut state = source.0.lock().unwrap();
        assert_eq!(
            state.loads,
            [
                (triggers.to_vec(), project),
                (reversed.to_vec(), project),
                (triggers.to_vec(), None)
            ]
        );
        state.revision = Ok(2);
    }
    let row_id = invalid.id.to_string();
    let output = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        output
            .lines()
            .filter(|line| line.contains(&row_id) && line.contains("WARN"))
            .count(),
        1,
        "{output}"
    );
    let snapshot = cache.get(&triggers, project).await.unwrap();
    assert_eq!(snapshot.invalid_count, 1);
    let output = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        output
            .lines()
            .filter(|line| line.contains(&row_id) && line.contains("WARN"))
            .count(),
        2,
        "{output}"
    );
    assert!(
        !output.contains("fixture-private-"),
        "diagnostics reveal row content: {output}"
    );
}

fn capture_warnings() -> (WarningLog, DefaultGuard) {
    let log = WarningLog::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    (log, tracing::subscriber::set_default(subscriber))
}

fn warning_lines(log: &WarningLog, row_id: &str) -> Vec<String> {
    String::from_utf8(log.0.lock().unwrap().clone())
        .unwrap()
        .lines()
        .filter(|line| line.contains(row_id) && line.contains("WARN"))
        .map(str::to_owned)
        .collect()
}

#[test]
fn undecodable_bodies_are_skipped_and_their_siblings_kept() {
    let Some(run) = migrated_database() else {
        return;
    };
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect to fixture");
    // PostgreSQL stores this integer exactly; serde_json has no type that holds it.
    let huge = format!("1{}", "0".repeat(400));
    let undecodable = format!(
        r#"{{"event": "before_tool", "effects": "fixture-private-body", "match": {{"n": {huge}}}}}"#
    );
    // Nesting `total` deep: the body object, `match`, then arrays. Python loads both depths;
    // serde_json reads 127 levels and refuses 128, an open difference with Josh.
    let nested = |total: usize| {
        let arrays = total - 2;
        format!(
            r#"{{"event": "before_tool", "effects": [{{"type": "block", "reason": "r"}}], "match": {{"n": {}{}}}}}"#,
            "[".repeat(arrays),
            "]".repeat(arrays)
        )
    };
    for (id, name, definition) in [
        (1_u128, "fixture-a-valid", rule_body(BeforeTool).to_string()),
        (2, "fixture-private-name", undecodable),
        (3, "fixture-c-depth-127", nested(127)),
        (4, "fixture-d-depth-128", nested(128)),
    ] {
        client
            .execute(
                "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled)
                 VALUES ($1, $2, 10, $3::text::jsonb, true)",
                &[&Uuid::from_u128(id), &name, &definition],
            )
            .expect("seed rule row");
    }
    drop(client);
    let (log, _subscriber) = capture_warnings();
    fixture_runtime().block_on(async {
        let repo = RuleRepository::new(fixture_pool(run.url()));
        let rows = repo
            .load(&[BeforeTool], None)
            .await
            .expect("one undecodable body leaves the lookup available");
        assert_eq!(
            rows.iter()
                .map(|row| (row.id.as_u128(), row.definition.is_some()))
                .collect::<Vec<_>>(),
            [(1, true), (3, true), (4, false), (2, false)]
        );
        let cache = RuleDefinitionsCache::new(repo);
        let snapshot = cache.get(&[BeforeTool], None).await.expect("lookup");
        assert_eq!(
            snapshot
                .rules
                .iter()
                .map(|row| row.id.as_u128())
                .collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!(snapshot.invalid_count, 2);
    });
    let lines = warning_lines(&log, &Uuid::from_u128(2).to_string());
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("Undecodable"), "{lines:?}");
    assert!(
        !lines[0].contains("fixture-private-"),
        "diagnostics reveal row content: {lines:?}"
    );
}

/// Serves fixed rows at a settable revision. A load for exactly `gated` waits until `open`.
struct GatedSource {
    revision: Arc<AtomicI64>,
    open: Arc<AtomicBool>,
    gated: RuleTriggerEvent,
    rows: Vec<StoredRule>,
}

/// Pending until the flag is set. The test polls by hand, so no waker is needed.
struct Gate<'a>(&'a AtomicBool);

impl Future for Gate<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        if self.0.load(SeqCst) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl RuleDefinitionSource for GatedSource {
    async fn revision(&self) -> Result<i64, DefinitionsUnavailable> {
        Ok(self.revision.load(SeqCst))
    }

    async fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        _project_id: Option<Uuid>,
    ) -> Result<Vec<StoredRule>, DefinitionsUnavailable> {
        if triggers == [self.gated] {
            Gate(&self.open).await;
        }
        Ok(self.rows.clone())
    }
}

#[tokio::test]
async fn a_late_load_at_an_older_revision_does_not_warn_again() {
    let (log, _subscriber) = capture_warnings();
    let mut invalid = rule(2);
    invalid.definition = Some(json!({"event": "before_tool", "effects": "fixture-private-body"}));
    let row_id = invalid.id.to_string();
    let revision = Arc::new(AtomicI64::new(1));
    let open = Arc::new(AtomicBool::new(false));
    let cache = RuleDefinitionsCache::new(GatedSource {
        revision: Arc::clone(&revision),
        open: Arc::clone(&open),
        gated: AfterTool,
        rows: vec![rule(1), invalid],
    });
    cache.get(&[BeforeTool], None).await.unwrap();
    assert_eq!(warning_lines(&log, &row_id).len(), 1);

    let mut late = pin!(cache.get(&[AfterTool], None));
    let mut context = Context::from_waker(Waker::noop());
    assert!(
        late.as_mut().poll(&mut context).is_pending(),
        "the late lookup has read revision 1 and waits in its load"
    );
    revision.store(2, SeqCst);
    cache.get(&[BeforeTool, AfterTool], None).await.unwrap();
    assert_eq!(warning_lines(&log, &row_id).len(), 2);

    open.store(true, SeqCst);
    let Poll::Ready(snapshot) = late.as_mut().poll(&mut context) else {
        panic!("the released load finishes");
    };
    let snapshot = snapshot.unwrap();
    assert_eq!(snapshot.revision, 1);
    assert_eq!(snapshot.invalid_count, 1);
    let lines = warning_lines(&log, &row_id);
    assert_eq!(
        lines.len(),
        2,
        "revision 1 was already warned for this row: {lines:?}"
    );
}
