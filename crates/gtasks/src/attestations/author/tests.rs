use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Result, anyhow};
use gobby_core::postgres_pool::{Pool, PoolSettings, Transaction};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::admission::{AdmissionPolicy, Declaration, Evidence, PolicyError};
use crate::attestations::tests::{at, submission, task_updated_at};
use crate::attestations::{AppendError, append_attestation};
use crate::commits::test_support::{FOREIGN_PROJECT, PROJECT, ROOT, with_database_url};

pub(in crate::attestations) const AUTHOR_SESSION: &str = "40000000-0000-4000-8000-000000000011";
pub(in crate::attestations) const OTHER_SESSION: &str = "40000000-0000-4000-8000-000000000012";
const UNREGISTERED_SESSION: &str = "40000000-0000-4000-8000-0000000000ee";
pub(in crate::attestations) const MACHINE: &str = "30000000-0000-4000-8000-000000000011";
const REGISTERED: &str = "attestation author must be a registered session in this project";
const NO_DEFINITION: &str = "attestation author requires an enabled installed definition";
const AUTHORSHIP: &str = "synthetic-closure rule: this session already recorded review on \
    this task, so it cannot record 'implementation-kind'. Route the implementation to a \
    seat that did not review it.";
/// What an append that the definition model could not evaluate reports, before its reason.
const POLICY: &str = "attestation admission could not be evaluated: ";
/// sha256 of Python's `json.dumps(sort_keys=True, separators=(",", ":"))` of `vector_body`.
const VECTOR_DIGEST: &str = "b20b5957c7903c4e5657e921b798d2b65a2301e41b45529ae44e8f871eb8212d";
/// The same digest of `hydrated_body()`.
const HYDRATED_DIGEST: &str = "c9b70eca291b97b11282fad362411df19d0ce920f709f3e2b81636701e435b1d";
/// The same digest of `{"fixture_grants": ["grant-l"]}`.
const LEGACY_DIGEST: &str = "02c9c32c27da225cf4c8ca651276bda5dd45f3c3f2be0bac1048198f7c77c224";
/// Parent fields a stored body may still carry from before step workflows had their own row.
const RETIRED: [&str; 4] = ["skills", "steps", "step_variables", "exit_condition"];

/// A synthetic definition model: a definition is valid when `fixture_grants` is a string
/// list, which become its capabilities, and it carries none of the retired parent fields.
/// Each judged body and each authorship request is recorded.
#[derive(Default)]
pub(in crate::attestations) struct FixturePolicy {
    pub(in crate::attestations) waived: bool,
    pub(in crate::attestations) declares: bool,
    pub(in crate::attestations) erring: bool,
    /// The task scope every evidence grant declares; null declares none.
    pub(in crate::attestations) scope: Value,
    pub(in crate::attestations) claim_recipient: Option<&'static str>,
    pub(in crate::attestations) requests: Mutex<Vec<(Value, Vec<Value>)>>,
    pub(in crate::attestations) judged: Mutex<Vec<Value>>,
}

impl FixturePolicy {
    pub(in crate::attestations) fn requested(&self) -> Vec<(Value, Vec<Value>)> {
        self.requests.lock().expect("fixture requests").clone()
    }
}

impl AdmissionPolicy for FixturePolicy {
    fn claim_handoff(
        &self,
        _definition: &Value,
        _rules: &[Value],
        _task: &Value,
        _evidence: &Evidence<'_>,
    ) -> Result<Option<String>, PolicyError> {
        Ok(self.claim_recipient.map(str::to_owned))
    }

    fn definition_capabilities(&self, definition: &Value) -> Option<Vec<String>> {
        self.judged
            .lock()
            .expect("fixture judged")
            .push(definition.clone());
        if RETIRED.iter().any(|field| definition.get(field).is_some()) {
            return None;
        }
        definition["fixture_grants"]
            .as_array()?
            .iter()
            .map(|grant| grant.as_str().map(str::to_owned))
            .collect()
    }

    fn authorship(
        &self,
        definition: &Value,
        rules: &[Value],
    ) -> Result<(bool, Vec<Declaration>), PolicyError> {
        self.requests
            .lock()
            .expect("fixture requests")
            .push((definition.clone(), rules.to_vec()));
        if self.erring {
            return Err(PolicyError(
                "synthetic-closure rule body is invalid".to_owned(),
            ));
        }
        let declarations = self.declares.then(|| Declaration {
            rule: "synthetic-closure".to_owned(),
            implementation_kind: "implementation-kind".to_owned(),
            maker_kinds: vec!["maker-kind".to_owned()],
        });
        Ok((self.waived, declarations.into_iter().collect()))
    }

    fn evidence_grant(
        &self,
        _definition: &Value,
        _kind: &str,
        _result: &str,
    ) -> Result<Value, String> {
        Ok(self.scope.clone())
    }

    fn shape_refusal(
        &self,
        _definition: &Value,
        _rules: &[Value],
        _task: &Value,
        _evidence: &Evidence<'_>,
    ) -> Option<String> {
        None
    }
}

/// A small pool on the test database, for the transactions an append runs in.
pub(in crate::attestations) fn test_pool(url: &str) -> Result<Pool> {
    Ok(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-attestation-test".into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )?)
}

/// Run `body` in one pool transaction and commit it.
pub(in crate::attestations) async fn committed<T>(
    pool: &Pool,
    body: impl AsyncFnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    pool.transaction(None, async |tx| body(tx).await).await
}

/// What a test transaction returns to roll back on purpose.
const ROLLBACK: &str = "fixture rollback";

/// Run `body` in one pool transaction, then roll it back and return what `body` returned.
pub(in crate::attestations) async fn rolled_back<T>(
    pool: &Pool,
    body: impl AsyncFnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    let mut kept = None;
    let outcome: Result<()> = pool
        .transaction(None, async |tx| {
            kept = Some(body(tx).await?);
            Err(anyhow!(ROLLBACK))
        })
        .await;
    match (outcome, kept) {
        (Err(error), Some(value)) if error.to_string() == ROLLBACK => Ok(value),
        (Err(error), _) => Err(error),
        (Ok(()), _) => Err(anyhow!("the rolled-back transaction committed")),
    }
}

/// Register both fixture sessions in the seed project under one enabled global definition.
async fn seed_authors(client: &Client) -> Result<()> {
    client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'attestation-author@example.invalid', 'author', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}'::uuid, owner.id FROM owner;
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ('{AUTHOR_SESSION}', 'author', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
                    ('{OTHER_SESSION}', 'other', '{MACHINE}', 'claude', '{PROJECT}', 2, 'active');
             INSERT INTO session_variables (session_id, variables)
             VALUES ('{AUTHOR_SESSION}', '{{\"_agent_type\": \"fixture-author\"}}'),
                    ('{OTHER_SESSION}', '{{\"_agent_type\": \"fixture-author\"}}');
             INSERT INTO agent_definitions (id, name, definition_json)
             VALUES (gen_random_uuid(), 'fixture-author', '{{\"fixture_grants\": []}}');"
        ))
        .await?;
    Ok(())
}

pub(in crate::attestations) fn with_authors(
    test: impl AsyncFnOnce(Client, Pool) -> Result<()>,
) -> Result<()> {
    with_database_url(async move |client, url| {
        seed_authors(&client).await?;
        let pool = test_pool(&url)?;
        test(client, pool).await
    })
}

fn kinded(kind: &str, key: Option<&str>) -> Result<serde_json::Map<String, Value>> {
    let mut fields = submission(json!({"checked": true}), key)?;
    fields.insert("kind".to_owned(), json!(kind));
    Ok(fields)
}

fn vector_body() -> Value {
    json!({
        "zeta": {"b": 2, "a": "caf\u{e9}"},
        "alpha": [3, {"y": true, "x": null}],
        "fixture_grants": ["grant-b", "grant-a"],
        "capabilities": ["raw-capability"],
        "name": "body-name",
    })
}

#[test]
fn unregistered_and_foreign_authors_are_refused_before_replay() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        let policy = FixturePolicy::default();
        let keyed = || submission(json!({"checked": true}), Some("author-key"));
        let (original, _) = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                keyed()?,
                at("2026-02-01T12:00:00Z")?,
                &policy,
            )
            .await?)
        })
        .await?;
        let before = task_updated_at(&client, task).await?;

        let unregistered = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                UNREGISTERED_SESSION,
                keyed()?,
                at("2026-02-01T13:00:00Z")?,
                &policy,
            )
            .await)
        })
        .await?;
        assert_eq!(
            unregistered.map_err(|error| error.to_string()),
            Err(REGISTERED.to_owned())
        );

        client
            .execute(
                "UPDATE sessions SET project_id = $1::text::uuid WHERE id = $2::text::uuid",
                &[&FOREIGN_PROJECT, &AUTHOR_SESSION],
            )
            .await?;
        // The key would replay, but a session outside the task's project is no author.
        let foreign = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                keyed()?,
                at("2026-02-01T13:00:00Z")?,
                &policy,
            )
            .await)
        })
        .await?;
        assert_eq!(
            foreign.map_err(|error| error.to_string()),
            Err(REGISTERED.to_owned())
        );
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            vec![original]
        );
        assert_eq!(task_updated_at(&client, task).await?, before);
        Ok(())
    })
}

#[test]
fn authors_without_an_enabled_valid_definition_are_refused_before_replay() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        let policy = FixturePolicy::default();
        let keyed = || submission(json!({"checked": true}), Some("definition-key"));
        let (original, _) = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                keyed()?,
                at("2026-02-01T12:00:00Z")?,
                &policy,
            )
            .await?)
        })
        .await?;

        let author = format!("'{AUTHOR_SESSION}'::uuid");
        let cases = [
            ("no session variables", format!("DELETE FROM session_variables WHERE session_id = {author}")),
            (
                "a non-string definition name",
                format!("UPDATE session_variables SET variables = '{{\"_agent_type\": 7}}' WHERE session_id = {author}"),
            ),
            (
                "an empty definition name",
                format!("UPDATE session_variables SET variables = '{{\"_agent_type\": \"\"}}' WHERE session_id = {author}"),
            ),
            ("a disabled definition", "UPDATE agent_definitions SET enabled = false".to_owned()),
            (
                "a disabled project row over an enabled global row",
                format!(
                    "INSERT INTO agent_definitions (id, project_id, name, enabled, definition_json, source)
                     VALUES (gen_random_uuid(), '{PROJECT}', 'fixture-author', false, '{{\"fixture_grants\": []}}', 'project')"
                ),
            ),
            (
                "a body the definition model rejects",
                "UPDATE agent_definitions SET definition_json = '{\"fixture_grants\": \"all\"}'".to_owned(),
            ),
        ];
        for (case, setup) in cases {
            let refused = rolled_back(&pool, async |tx| {
                tx.execute(&setup, &[]).await?;
                Ok(append_attestation(
                    tx,
                    task,
                    AUTHOR_SESSION,
                    keyed()?,
                    at("2026-02-01T13:00:00Z")?,
                    &policy,
                )
                .await)
            })
            .await?;
            assert_eq!(
                refused.map_err(|error| error.to_string()),
                Err(NO_DEFINITION.to_owned()),
                "{case}"
            );
        }
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            vec![original]
        );
        Ok(())
    })
}

#[test]
fn records_name_the_resolved_definition_its_stored_digest_and_model_capabilities() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        client
            .execute(
                "UPDATE agent_definitions SET definition_json = $1",
                &[&vector_body()],
            )
            .await?;
        // A deleted project row is no candidate, so the global row resolves.
        client
            .execute(
                "INSERT INTO agent_definitions
                    (id, project_id, name, enabled, definition_json, source, deleted_at)
                 VALUES (gen_random_uuid(), $1::text::uuid, 'fixture-author', false,
                    '{\"fixture_grants\": \"all\"}', 'project', now())",
                &[&PROJECT],
            )
            .await?;
        let policy = FixturePolicy::default();
        let (record, created) = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
                &policy,
            )
            .await?)
        })
        .await?;
        assert!(created);
        assert_eq!(
            (
                &record["agent_definition"],
                &record["agent_definition_hash"],
                &record["agent_capabilities"],
            ),
            (
                &json!("fixture-author"),
                &json!(VECTOR_DIGEST),
                &json!(["grant-b", "grant-a"]),
            )
        );
        let mut body = vector_body();
        body["name"] = json!("fixture-author");
        assert_eq!(
            policy.requested().first().map(|(definition, _)| definition),
            Some(&body),
            "the model judges the stored body under its row name"
        );
        Ok(())
    })
}

#[test]
fn fresh_admission_reads_the_effective_rules_in_order() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        let ids: Vec<String> = (1..=6)
            .map(|n| format!("50000000-0000-4000-8000-00000000000{n}"))
            .collect();
        let rows = [
            // id, project, name, source, enabled, priority, tags, deleted
            (
                &ids[0],
                None,
                "rule-shadowed",
                "installed",
                true,
                10,
                Some(json!(["global"])),
                false,
            ),
            (
                &ids[1],
                Some(PROJECT),
                "rule-shadowed",
                "project",
                false,
                30,
                None,
                false,
            ),
            (&ids[2], None, "rule-a", "installed", true, 20, None, false),
            (
                &ids[3],
                Some(PROJECT),
                "Rule-z",
                "custom",
                true,
                20,
                Some(json!([])),
                false,
            ),
            (
                &ids[4],
                None,
                "rule-deleted",
                "installed",
                true,
                1,
                None,
                true,
            ),
            (
                &ids[5],
                Some(FOREIGN_PROJECT),
                "rule-foreign",
                "project",
                true,
                1,
                None,
                false,
            ),
        ];
        for (id, project, name, source, enabled, priority, tags, deleted) in &rows {
            client
                .execute(
                    "INSERT INTO rule_definitions
                        (id, project_id, name, source, enabled, priority, tags,
                         definition_json, deleted_at)
                     VALUES ($1::text::uuid, $2::text::uuid, $3, $4, $5, $6, $7, $8,
                        CASE WHEN $9 THEN now() END)",
                    &[
                        id,
                        project,
                        name,
                        source,
                        enabled,
                        priority,
                        tags,
                        &json!({"event": name}),
                        deleted,
                    ],
                )
                .await?;
        }
        let effective = |index: usize| {
            let (id, project, name, source, enabled, priority, tags, _) = &rows[index];
            json!({
                "id": id,
                "project_id": project,
                "name": name,
                "source": source,
                "enabled": enabled,
                "priority": priority,
                "tags": tags,
                "definition": {"event": name},
            })
        };
        let policy = FixturePolicy::default();
        committed(&pool, async |tx| {
            append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
                &policy,
            )
            .await?;
            Ok(())
        })
        .await?;
        // The project row displaces the global one before any enabled filter; ties order
        // by name in code points, where `R` precedes `r`.
        assert_eq!(
            policy
                .requested()
                .into_iter()
                .map(|(_, rules)| rules)
                .collect::<Vec<_>>(),
            vec![vec![effective(3), effective(2), effective(1)]]
        );
        Ok(())
    })
}

#[test]
fn fresh_admission_refuses_authorship_before_correction() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        let declaring = FixturePolicy {
            declares: true,
            ..FixturePolicy::default()
        };
        let waived = FixturePolicy {
            declares: true,
            waived: true,
            ..FixturePolicy::default()
        };
        let (review, _) = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                kinded("review-kind", None)?,
                at("2026-02-01T12:00:00Z")?,
                &declaring,
            )
            .await?)
        })
        .await?;

        let mut correction = kinded("implementation-kind", None)?;
        correction.insert("supersedes_id".to_owned(), json!(Uuid::nil().to_string()));
        let mut refusals = Vec::new();
        for policy in [&declaring, &waived] {
            let refused = committed(&pool, async |tx| {
                Ok(append_attestation(
                    tx,
                    task,
                    AUTHOR_SESSION,
                    correction.clone(),
                    at("2026-02-01T13:00:00Z")?,
                    policy,
                )
                .await)
            })
            .await?;
            refusals.push(refused.map_err(|error| error.to_string()));
        }
        assert_eq!(
            refusals,
            vec![
                Err(AUTHORSHIP.to_owned()),
                Err("correction must name the same task and attestation kind".to_owned()),
            ]
        );
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            vec![review]
        );

        let (_, created) = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                kinded("implementation-kind", None)?,
                at("2026-02-01T14:00:00Z")?,
                &waived,
            )
            .await?)
        })
        .await?;
        assert!(
            created,
            "a waived definition records implementation after review"
        );
        Ok(())
    })
}

#[test]
fn a_policy_that_cannot_evaluate_writes_nothing_and_is_no_refusal() -> Result<()> {
    with_authors(async |client, pool| {
        let task: Uuid = ROOT.parse()?;
        let erring = FixturePolicy {
            erring: true,
            ..FixturePolicy::default()
        };
        let before = task_updated_at(&client, task).await?;
        let failed = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                kinded("implementation-kind", None)?,
                at("2026-02-01T12:00:00Z")?,
                &erring,
            )
            .await)
        })
        .await?;
        assert_eq!(
            crate::detail::attestations(&client, ROOT).await?,
            Vec::<Value>::new()
        );
        assert_eq!(task_updated_at(&client, task).await?, before);
        assert_eq!(erring.requested().len(), 1, "rules were requested once");
        assert!(
            matches!(
                &failed,
                Err(AppendError::Policy(text)) if text == "synthetic-closure rule body is invalid"
            ),
            "{failed:?}"
        );
        Ok(())
    })
}

#[test]
fn a_policy_failure_reads_as_its_controlled_message() {
    let failure = AppendError::Policy("synthetic reason".to_owned());
    assert_eq!(failure.to_string(), format!("{POLICY}synthetic reason"));
    assert!(std::error::Error::source(&failure).is_none());
}

#[test]
fn keyed_replay_returns_the_original_without_requesting_rules() -> Result<()> {
    with_authors(async |_client, pool| {
        let task: Uuid = ROOT.parse()?;
        let quiet = FixturePolicy::default();
        let (review, _) = committed(&pool, async |tx| {
            let review = append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                kinded("review-kind", Some("review-key"))?,
                at("2026-02-01T12:00:00Z")?,
                &quiet,
            )
            .await?;
            append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                kinded("implementation-kind", None)?,
                at("2026-02-01T12:00:01Z")?,
                &quiet,
            )
            .await?;
            Ok(review)
        })
        .await?;

        // Judged fresh, this review would now be refused: its author implemented.
        let declaring = FixturePolicy {
            declares: true,
            ..FixturePolicy::default()
        };
        let (replayed, created) = committed(&pool, async |tx| {
            Ok(append_attestation(
                tx,
                task,
                AUTHOR_SESSION,
                kinded("review-kind", Some("review-key"))?,
                at("2026-02-01T13:00:00Z")?,
                &declaring,
            )
            .await?)
        })
        .await?;
        assert_eq!((replayed, created), (review, false));
        assert!(
            declaring.requested().is_empty(),
            "a replay requests no rules"
        );
        Ok(())
    })
}

fn hydrated_body() -> Value {
    json!({
        "fixture_grants": ["grant-h"],
        "mode": "fixture",
        "step_workflow": {"variables": {"limit": 3}, "exit_condition": "done", "steps": [{"id": "step-one"}]},
    })
}

/// Store `parent` as the author's definition, with an optional step-workflow child row of
/// steps, variables and exit condition, then record one fresh attestation.
async fn record_hydrated(
    client: &Client,
    pool: &Pool,
    parent: Value,
    child: Option<(Value, Value, Option<&str>)>,
    policy: &FixturePolicy,
) -> Result<std::result::Result<Value, String>> {
    client
        .execute(
            "UPDATE agent_definitions SET definition_json = $1",
            &[&parent],
        )
        .await?;
    if let Some((steps, variables, exit_condition)) = child {
        client
            .execute(
                "INSERT INTO agent_step_workflows
                    (id, agent_definition_id, steps_json, variables_json, exit_condition)
                 SELECT gen_random_uuid(), id, $1, $2, $3 FROM agent_definitions",
                &[&steps, &variables, &exit_condition],
            )
            .await?;
    }
    let recorded = committed(pool, async |tx| {
        Ok(append_attestation(
            tx,
            ROOT.parse()?,
            AUTHOR_SESSION,
            submission(json!({"checked": true}), None)?,
            at("2026-02-01T12:00:00Z")?,
            policy,
        )
        .await)
    })
    .await?;
    Ok(recorded
        .map(|(record, _)| record)
        .map_err(|error| error.to_string()))
}

fn hydrated_child() -> Option<(Value, Value, Option<&'static str>)> {
    Some((
        json!([{"id": "step-one"}]),
        json!({"limit": 3}),
        Some("done"),
    ))
}

#[test]
fn the_definition_digest_covers_the_parent_with_its_step_workflow_row() -> Result<()> {
    with_authors(async |client, pool| {
        let parent = json!({"fixture_grants": ["grant-h"], "mode": "fixture"});
        let policy = FixturePolicy::default();
        let record = record_hydrated(&client, &pool, parent, hydrated_child(), &policy).await?;
        assert_eq!(
            record.map(|record| record["agent_definition_hash"].clone()),
            Ok(json!(HYDRATED_DIGEST)),
            "the digest is Python's over the hydrated body, without the row name"
        );
        Ok(())
    })
}

#[test]
fn the_model_judges_the_hydrated_body_under_its_row_name() -> Result<()> {
    let unreadable = Some((json!({"not": "steps"}), json!(["not", "variables"]), None));
    let cases = [
        ("a readable child", hydrated_child(), hydrated_body()),
        (
            "unreadable child columns take their defaults",
            unreadable,
            json!({
                "fixture_grants": ["grant-h"],
                "mode": "fixture",
                "step_workflow": {"variables": {}, "exit_condition": null, "steps": []},
            }),
        ),
    ];
    for (case, child, mut expected) in cases {
        with_authors(async move |client, pool| {
            let parent = json!({"fixture_grants": ["grant-h"], "mode": "fixture"});
            let policy = FixturePolicy::default();
            let recorded = record_hydrated(&client, &pool, parent, child, &policy).await?;
            assert_eq!(
                recorded.map(|_| ()),
                Ok(()),
                "{case}: the author is admitted"
            );
            expected["name"] = json!("fixture-author");
            let judged = policy.judged.lock().expect("fixture judged").clone();
            assert_eq!(judged, vec![expected], "{case}");
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn a_legacy_parent_without_a_child_is_admitted_once_its_retired_fields_drop() -> Result<()> {
    with_authors(async |client, pool| {
        let parent = json!({
            "fixture_grants": ["grant-l"],
            "skills": {},
            "steps": [{"id": "legacy"}],
            "step_variables": {"limit": 1},
            "exit_condition": "legacy",
            "step_workflow": {"steps": []},
        });
        let policy = FixturePolicy::default();
        let record = record_hydrated(&client, &pool, parent, None, &policy).await?;
        assert_eq!(
            record.map(|record| {
                (
                    record["agent_definition_hash"].clone(),
                    record["agent_capabilities"].clone(),
                )
            }),
            Ok((json!(LEGACY_DIGEST), json!(["grant-l"]))),
            "an absent child adds no step workflow and the empty skills map drops"
        );
        Ok(())
    })
}
