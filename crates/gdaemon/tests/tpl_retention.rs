//! TPL retention registration and isolated database behavior.

use gobby_daemon::periodic::natives::{NATIVE_STEPS, NativeEntry};
use gobby_daemon::periodic::{NativeOutcome, NativeStop, SegmentSpec, steps};
use tokio::sync::watch;
use tokio_postgres::{Client, NoTls};

use crate::fixture_database;

const GROUP: &str = "session-expire";
const PURGE: &str = "soft-deleted-definition-purge";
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
        .batch_execute(
            "INSERT INTO agent_definitions (id, name, definition_json, deleted_at)
         VALUES (gen_random_uuid(), 'synth-old', '{}', now() - interval '30 days 1 hour'),
                (gen_random_uuid(), 'synth-young', '{}', now() - interval '29 days 23 hours'),
                (gen_random_uuid(), 'synth-live', '{}', NULL);
         INSERT INTO agent_step_workflows (id, agent_definition_id, steps_json)
         SELECT gen_random_uuid(), id, '[]' FROM agent_definitions WHERE name LIKE 'synth-%';
         INSERT INTO rule_definitions (id, name, definition_json, deleted_at)
         VALUES (gen_random_uuid(), 'synth-old', '{}', now() - interval '31 days');
         INSERT INTO session_variable_defaults (id, name, default_value, deleted_at)
         VALUES (gen_random_uuid(), 'synth-old', 'true', now() - interval '31 days');
         INSERT INTO pipeline_definitions (id, name, definition_json, deleted_at)
         VALUES (gen_random_uuid(), 'synth-old', '{}', now() - interval '31 days');",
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

async fn remaining(client: &Client) -> (Vec<String>, Vec<String>, Vec<i64>) {
    let agents = client
        .query(
            "SELECT name FROM agent_definitions WHERE name LIKE 'synth-%' ORDER BY name",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let steps = client.query(
        "SELECT a.name FROM agent_step_workflows s JOIN agent_definitions a ON a.id = s.agent_definition_id
         WHERE a.name LIKE 'synth-%' ORDER BY a.name", &[],
    ).await.unwrap().into_iter().map(|row| row.get(0)).collect();
    let other = client
        .query_one(
            "SELECT ARRAY[(SELECT count(*) FROM rule_definitions WHERE name = 'synth-old'),
                      (SELECT count(*) FROM session_variable_defaults WHERE name = 'synth-old'),
                      (SELECT count(*) FROM pipeline_definitions WHERE name = 'synth-old')]",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    (agents, steps, other)
}

async fn purge(database_url: &str) -> NativeOutcome {
    let native = (entry().construct)(database_url)
        .expect("construct retention against the isolated database");
    let (_stop, receiver) = watch::channel(false);
    native.run(NativeStop(receiver)).await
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
    let old_child: String = client.query_one(
        "SELECT s.id::text FROM agent_step_workflows s JOIN agent_definitions a ON a.id = s.agent_definition_id
         WHERE a.name = 'synth-old'", &[],
    ).await.unwrap().get(0);

    let outcome = purge(database.url()).await;
    assert!(outcome.ok, "{:?}", outcome.error);
    let (agents, steps, other) = remaining(&client).await;
    assert_eq!(agents, ["synth-live", "synth-young"]);
    assert_eq!(steps, agents);
    assert_eq!(other, [0, 0, 0]);
    let old_child_exists: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM agent_step_workflows WHERE id = $1::text::uuid)",
            &[&old_child],
        )
        .await
        .unwrap()
        .get(0);
    assert!(!old_child_exists, "the expired agent's child is deleted");
    let after = revisions(&client).await;
    assert_eq!(after, before.into_iter().map(|n| n + 1).collect::<Vec<_>>());

    assert!(purge(database.url()).await.ok);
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

    let outcome = purge(database.url()).await;
    assert!(!outcome.ok, "the failed rule purge must be reported");
    let (agents, steps, other) = remaining(&client).await;
    assert_eq!(agents, ["synth-live", "synth-young"]);
    assert_eq!(steps, agents);
    assert_eq!(other, [1, 0, 0]);
    let after = revisions(&client).await;
    assert_eq!(after[0], before[0]);
    assert_eq!(
        after[1..],
        before[1..].iter().map(|n| n + 1).collect::<Vec<_>>()
    );
    drop(client);
    task.await.unwrap().unwrap();
}
