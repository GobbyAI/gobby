//! TPL retention registration and isolated database behavior.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::{StaleAuthority, WriteFence};
use gobby_daemon::periodic::natives::{NATIVE_STEPS, NativeContext, NativeEntry};
use gobby_daemon::periodic::{NativeOutcome, NativeStop, SegmentSpec, steps};
use tokio::sync::watch;
use tokio_postgres::{Client, NoTls};

use crate::fixture_database;

const GROUP: &str = "session-expire";
const PURGE: &str = "soft-deleted-definition-purge";
const SURVIVORS: &[&str] = &["synth-live", "synth-young"];
const ALL_ROWS: &[&str] = &[
    "synth-live",
    "synth-old",
    "synth-project-old",
    "synth-young",
];
const DEPLOYMENT: &str = "retention-fixture-deployment";
const EPOCH: i64 = 2;
const DOMAINS: [&str; 5] = [
    "rules",
    "agents",
    "agent_step_workflows",
    "variables",
    "pipelines",
];

fn entry() -> &'static NativeEntry {
    let mut entries = NATIVE_STEPS.iter().filter(|entry| entry.step == PURGE);
    let entry = entries
        .next()
        .expect("TPL retention must have a native entry");
    assert!(
        entries.next().is_none(),
        "exactly one native entry owns the purge"
    );
    entry
}

#[test]
fn tpl_retention_binds_once_on_native_hub_and_preserves_python_fallback() {
    let entry = entry();
    assert_eq!(entry.family, Some("templates"));
    assert!(entry.hub_only);
    assert_eq!(entry.group, GROUP);

    let group = steps::groups()
        .into_iter()
        .find(|spec| spec.group == GROUP)
        .unwrap();
    assert!(!group.hub_only);
    assert!(group.node_slots.is_some());
    let [
        SegmentSpec::Python { steps: before },
        SegmentSpec::Native {
            step,
            skip_rest_on_error,
            error_scope,
        },
        SegmentSpec::Python { steps: after },
    ] = group.segments.as_slice()
    else {
        panic!("the purge must split the worker steps at its original position");
    };
    assert_eq!(step, PURGE);
    assert!(!skip_rest_on_error);
    assert_eq!(error_scope, "definition-purge");
    assert_eq!(
        before,
        &[
            "idle-inactive-sessions",
            "expire-orphaned-handoffs",
            "compact-workflow-prune",
            "expired-session-state",
            "expire-stale-sessions",
            "retire-hook-effects",
            "prune-startup-marks",
            "prune-thread-hosts",
            "expire-empty-sessions",
            "prune-empty-sessions",
        ]
    );
    assert_eq!(
        after,
        &[
            "dream-hidden-purge",
            "dream-run-history-prune",
            "prompt-file-cleanup"
        ]
    );
}

async fn seed(client: &Client) {
    client
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, $2, 'fixture-signing-placeholder')",
            &[&DEPLOYMENT, &EPOCH],
        )
        .await
        .unwrap();
    client
        .batch_execute(
            "INSERT INTO projects (id, name)
         VALUES ('039b96c9-9301-4e96-b044-5b1f5ced210f', 'retention fixture project');
         CREATE TEMP TABLE synth_retention_seed (name text, project_id uuid, deleted_at timestamptz);
         INSERT INTO synth_retention_seed VALUES
             ('synth-old', NULL, now() - interval '30 days 1 hour'),
             ('synth-project-old', '039b96c9-9301-4e96-b044-5b1f5ced210f', now() - interval '30 days 1 hour'),
             ('synth-young', NULL, now() - interval '29 days 23 hours'),
             ('synth-live', NULL, NULL);
         INSERT INTO agent_definitions (id, name, project_id, definition_json, deleted_at)
         SELECT gen_random_uuid(), name, project_id, '{}', deleted_at FROM synth_retention_seed;
         INSERT INTO agent_step_workflows (id, agent_definition_id, steps_json)
         SELECT gen_random_uuid(), id, '[]' FROM agent_definitions WHERE name LIKE 'synth-%';
         INSERT INTO rule_definitions (id, name, project_id, definition_json, deleted_at)
         SELECT gen_random_uuid(), name, project_id, '{}', deleted_at FROM synth_retention_seed;
         INSERT INTO session_variable_defaults (id, name, project_id, default_value, deleted_at)
         SELECT gen_random_uuid(), name, project_id, 'true', deleted_at FROM synth_retention_seed;
         INSERT INTO pipeline_definitions (id, name, project_id, definition_json, deleted_at)
         SELECT gen_random_uuid(), name, project_id, '{}', deleted_at FROM synth_retention_seed;",
        )
        .await
        .unwrap();
}

async fn revisions(client: &Client) -> Vec<i64> {
    client.query(
        "SELECT coalesce(revision, 0) FROM unnest($1::text[]) WITH ORDINALITY AS keys(domain, ordinal)
         LEFT JOIN definition_revisions USING (domain) ORDER BY ordinal",
        &[&DOMAINS.as_slice()],
    ).await.unwrap().into_iter().map(|row| row.get(0)).collect()
}

async fn assert_remaining(client: &Client, rules: &[&str], other: &[&str]) {
    let row = client.query_one(
        "SELECT ARRAY(SELECT name FROM rule_definitions WHERE name LIKE 'synth-%' ORDER BY name),
                ARRAY(SELECT name FROM agent_definitions WHERE name LIKE 'synth-%' ORDER BY name),
                ARRAY(SELECT a.name FROM agent_step_workflows s JOIN agent_definitions a ON a.id = s.agent_definition_id
                      WHERE a.name LIKE 'synth-%' ORDER BY a.name),
                ARRAY(SELECT name FROM session_variable_defaults WHERE name LIKE 'synth-%' ORDER BY name),
                ARRAY(SELECT name FROM pipeline_definitions WHERE name LIKE 'synth-%' ORDER BY name)",
        &[],
    ).await.unwrap();
    assert_eq!(row.get::<_, Vec<String>>(0), rules, "rules");
    for (index, domain) in DOMAINS.iter().enumerate().skip(1) {
        assert_eq!(row.get::<_, Vec<String>>(index), other, "{domain}");
    }
}

async fn purge(database_url: &str, epoch: i64) -> NativeOutcome {
    let fence = WriteFence::new(DEPLOYMENT, epoch);
    let family = fixture_family(database_url, &fence);
    let context = NativeContext {
        database_url,
        home: family.home(),
        fence: Some(&fence),
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let native =
        (entry().construct)(&context).expect("construct retention against the isolated database");
    let (_stop, receiver) = watch::channel(false);
    native.run(NativeStop(receiver)).await
}

fn fixture_family(database_url: &str, fence: &WriteFence) -> FamilyContext {
    let pool = Pool::build(
        database_url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-tpl-retention-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("construct the fixture's shared pool")
    .with_fence(fence.clone());
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config,
        home: Default::default(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Default::default(),
    })
}

#[tokio::test]
async fn tpl_retention_uses_the_admitted_pool_without_opening_its_own() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
        .await
        .unwrap();
    let task = tokio::spawn(connection);
    seed(&client).await;
    assert_remaining(&client, ALL_ROWS, ALL_ROWS).await;

    let fence = WriteFence::new(DEPLOYMENT, EPOCH);
    let family = fixture_family(database.url(), &fence);
    let context = NativeContext {
        database_url: "invalid database URL",
        home: family.home(),
        fence: Some(&fence),
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let native = (entry().construct)(&context)
        .expect("retention uses the admitted pool and never parses the raw URL");
    let (_stop, receiver) = watch::channel(false);
    let outcome = native.run(NativeStop(receiver)).await;
    assert!(outcome.ok, "{:?}", outcome.error);
    assert_remaining(&client, SURVIVORS, SURVIVORS).await;
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn tpl_retention_purges_only_expired_rows_and_touches_changed_revisions_once() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
        .await
        .unwrap();
    let task = tokio::spawn(connection);
    seed(&client).await;
    let before = revisions(&client).await;
    let old_children: Vec<String> = client.query_one(
        "SELECT ARRAY(SELECT s.id::text FROM agent_step_workflows s JOIN agent_definitions a ON a.id = s.agent_definition_id
         WHERE a.name IN ('synth-old', 'synth-project-old'))", &[],
    ).await.unwrap().get(0);
    assert_eq!(old_children.len(), 2);

    let outcome = purge(database.url(), EPOCH).await;
    assert!(outcome.ok, "{:?}", outcome.error);
    assert_remaining(&client, SURVIVORS, SURVIVORS).await;
    let old_child_exists: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM agent_step_workflows WHERE id::text = ANY($1::text[]))",
            &[&old_children],
        )
        .await
        .unwrap()
        .get(0);
    assert!(!old_child_exists, "the expired agent's child is deleted");
    let after = revisions(&client).await;
    assert_eq!(after, before.into_iter().map(|n| n + 1).collect::<Vec<_>>());

    assert!(purge(database.url(), EPOCH).await.ok);
    assert_eq!(revisions(&client).await, after);
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn tpl_retention_keeps_processing_definitions_after_one_kind_fails() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
        .await
        .unwrap();
    let task = tokio::spawn(connection);
    seed(&client).await;
    client.batch_execute(
        "CREATE TABLE synth_retention_block (rule_id uuid REFERENCES rule_definitions(id));
         INSERT INTO synth_retention_block SELECT id FROM rule_definitions WHERE name = 'synth-old';",
    ).await.unwrap();
    let before = revisions(&client).await;

    let outcome = purge(database.url(), EPOCH).await;
    assert!(!outcome.ok);
    let failures = outcome
        .error
        .as_deref()
        .and_then(|error| error.strip_prefix("soft-deleted definition purge failed: "))
        .expect("the step reports which definition kinds failed to purge");
    let kinds: Vec<_> = failures
        .split("; ")
        .map(|failure| {
            failure
                .split_once(": ")
                .expect("definition kind and error")
                .0
        })
        .collect();
    assert_eq!(kinds, ["rules"]);
    assert_remaining(&client, ALL_ROWS, SURVIVORS).await;
    let after = revisions(&client).await;
    assert_eq!(after[0], before[0]);
    assert_eq!(
        after[1..],
        before[1..].iter().map(|n| n + 1).collect::<Vec<_>>()
    );
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn tpl_retention_leaves_the_step_revision_when_expired_agents_have_no_children() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
        .await
        .unwrap();
    let task = tokio::spawn(connection);
    seed(&client).await;
    let detached = client
        .execute(
            "DELETE FROM agent_step_workflows s USING agent_definitions a
         WHERE s.agent_definition_id = a.id AND a.name IN ('synth-old', 'synth-project-old')",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(detached, 2);
    let before = revisions(&client).await;

    let outcome = purge(database.url(), EPOCH).await;
    assert!(outcome.ok, "{:?}", outcome.error);
    assert_remaining(&client, SURVIVORS, SURVIVORS).await;
    let after = revisions(&client).await;
    assert_eq!(after[1], before[1] + 1, "the agent revision advanced");
    assert_eq!(after[2], before[2], "no child was purged");
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn tpl_retention_stale_lease_leaves_all_kinds_and_revisions_intact() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
        .await
        .unwrap();
    let task = tokio::spawn(connection);
    seed(&client).await;
    let before = revisions(&client).await;

    let stale_fence = WriteFence::new(DEPLOYMENT, EPOCH - 1);
    let family = fixture_family(database.url(), &stale_fence);
    let context = NativeContext {
        database_url: database.url(),
        home: family.home(),
        fence: Some(&stale_fence),
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let native = (entry().construct)(&context).expect("construct the stale retention owner");
    family
        .serve_pool()
        .expect("the fixture has a shared pool")
        .rebind_fence(WriteFence::new(DEPLOYMENT, EPOCH));
    let (_stop, receiver) = watch::channel(false);
    let outcome = native.run(NativeStop(receiver)).await;
    assert!(!outcome.ok, "a fence refusal fails the periodic step");
    assert_eq!(outcome.error, Some(StaleAuthority::revoked().to_string()));
    assert_remaining(&client, ALL_ROWS, ALL_ROWS).await;
    assert_eq!(revisions(&client).await, before);
    drop(client);
    task.await.unwrap().unwrap();
}
