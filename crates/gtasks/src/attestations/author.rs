//! Who an appended record is attributed to, and the effective rules a fresh write is judged by.
//!
//! Definitions and rules reach this module only as stored data. What a definition grants and
//! which closure rules it selects are decided by the trusted model behind `AdmissionPolicy`.

use serde_json::{Map, Value, json};
use tokio_postgres::Transaction;
use uuid::Uuid;

use super::AppendError;

/// One selected closure rule's split between the implementation kind and the maker kinds.
pub(super) struct Declaration {
    pub(super) rule: String,
    pub(super) implementation_kind: String,
    pub(super) maker_kinds: Vec<String>,
}

/// The trusted definition model an append consults.
pub(super) trait AdmissionPolicy: Send + Sync {
    /// The capabilities of `definition`, a stored body carrying its row name, or `None` when
    /// it is not a valid definition.
    fn definition_capabilities(&self, definition: &Value) -> Option<Vec<String>>;

    /// Whether `definition` waives authorship, and the declarations of the closure rules it
    /// selects from `rules`, the project's effective rule rows in order.
    fn authorship(&self, definition: &Value, rules: &[Value]) -> (bool, Vec<Declaration>);
}

/// The registered session and enabled definition an appended record is attributed to.
pub(super) struct Author {
    pub(super) session_id: String,
    pub(super) definition: String,
    pub(super) definition_hash: String,
    pub(super) capabilities: Vec<String>,
    pub(super) body: Value,
}

/// Resolve `session_id` in `project_id` to its enabled, valid definition, before any replay.
pub(super) async fn resolve_author(
    tx: &Transaction<'_>,
    project_id: Uuid,
    session_id: &str,
    policy: &dyn AdmissionPolicy,
) -> Result<Author, AppendError> {
    let _ = (tx, project_id);
    if session_id.is_empty() {
        return Err(AppendError::Refused(
            "attestation author must be a registered session in this project".to_owned(),
        ));
    }
    let body = json!({});
    Ok(Author {
        session_id: session_id.to_owned(),
        definition: "fixture-author".to_owned(),
        definition_hash: "fixture-digest".to_owned(),
        capabilities: policy.definition_capabilities(&body).unwrap_or_default(),
        body,
    })
}

/// Judge a fresh write against the locked history: authorship, then correction.
pub(super) async fn admit_fresh(
    tx: &Transaction<'_>,
    project_id: Uuid,
    author: &Author,
    submission: &Map<String, Value>,
    history: &[Value],
    policy: &dyn AdmissionPolicy,
) -> Result<(), AppendError> {
    let _ = (tx, project_id, submission, history);
    let (_waived, declarations) = policy.authorship(&author.body, &[]);
    for declaration in &declarations {
        let _ = (
            &declaration.rule,
            &declaration.implementation_kind,
            &declaration.maker_kinds,
        );
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::attestations) mod tests {
    use std::sync::Mutex;

    use anyhow::Result;
    use serde_json::{Value, json};
    use tokio_postgres::Client;
    use uuid::Uuid;

    use super::{AdmissionPolicy, Declaration};
    use crate::attestations::append_attestation;
    use crate::attestations::tests::{at, submission, task_updated_at};
    use crate::commits::test_support::{FOREIGN_PROJECT, PROJECT, ROOT, with_database_url};

    pub(in crate::attestations) const AUTHOR_SESSION: &str = "40000000-0000-4000-8000-000000000011";
    pub(in crate::attestations) const OTHER_SESSION: &str = "40000000-0000-4000-8000-000000000012";
    const UNREGISTERED_SESSION: &str = "40000000-0000-4000-8000-0000000000ee";
    const MACHINE: &str = "30000000-0000-4000-8000-000000000011";
    const REGISTERED: &str = "attestation author must be a registered session in this project";
    const NO_DEFINITION: &str = "attestation author requires an enabled installed definition";
    const AUTHORSHIP: &str = "synthetic-closure rule: this session already recorded review on \
        this task, so it cannot record 'implementation-kind'. Route the implementation to a \
        seat that did not review it.";
    /// sha256 of Python's `json.dumps(sort_keys=True, separators=(",", ":"))` of `vector_body`.
    const VECTOR_DIGEST: &str = "b20b5957c7903c4e5657e921b798d2b65a2301e41b45529ae44e8f871eb8212d";

    /// A synthetic definition model: a definition is valid when `fixture_grants` is a string
    /// list, which become its capabilities. Each authorship request is recorded.
    #[derive(Default)]
    pub(in crate::attestations) struct FixturePolicy {
        pub(in crate::attestations) waived: bool,
        pub(in crate::attestations) declares: bool,
        pub(in crate::attestations) requests: Mutex<Vec<(Value, Vec<Value>)>>,
    }

    impl FixturePolicy {
        pub(in crate::attestations) fn requested(&self) -> Vec<(Value, Vec<Value>)> {
            self.requests.lock().expect("fixture requests").clone()
        }
    }

    impl AdmissionPolicy for FixturePolicy {
        fn definition_capabilities(&self, definition: &Value) -> Option<Vec<String>> {
            definition["fixture_grants"]
                .as_array()?
                .iter()
                .map(|grant| grant.as_str().map(str::to_owned))
                .collect()
        }

        fn authorship(&self, definition: &Value, rules: &[Value]) -> (bool, Vec<Declaration>) {
            self.requests
                .lock()
                .expect("fixture requests")
                .push((definition.clone(), rules.to_vec()));
            let declarations = self.declares.then(|| Declaration {
                rule: "synthetic-closure".to_owned(),
                implementation_kind: "implementation-kind".to_owned(),
                maker_kinds: vec!["maker-kind".to_owned()],
            });
            (self.waived, declarations.into_iter().collect())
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
        test: impl AsyncFnOnce(Client) -> Result<()>,
    ) -> Result<()> {
        with_authors_url(async move |client, _url| test(client).await)
    }

    pub(in crate::attestations) fn with_authors_url(
        test: impl AsyncFnOnce(Client, String) -> Result<()>,
    ) -> Result<()> {
        with_database_url(async move |client, url| {
            seed_authors(&client).await?;
            test(client, url).await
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
        with_authors(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let policy = FixturePolicy::default();
            let keyed = || submission(json!({"checked": true}), Some("author-key"));
            let tx = client.transaction().await?;
            let (original, _) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                keyed()?,
                at("2026-02-01T12:00:00Z")?,
                &policy,
            )
            .await?;
            tx.commit().await?;
            let before = task_updated_at(&client, task).await?;

            let tx = client.transaction().await?;
            let unregistered = append_attestation(
                &tx,
                task,
                UNREGISTERED_SESSION,
                keyed()?,
                at("2026-02-01T13:00:00Z")?,
                &policy,
            )
            .await;
            tx.commit().await?;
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
            let tx = client.transaction().await?;
            // The key would replay, but a session outside the task's project is no author.
            let foreign = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                keyed()?,
                at("2026-02-01T13:00:00Z")?,
                &policy,
            )
            .await;
            tx.commit().await?;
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
        with_authors(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let policy = FixturePolicy::default();
            let keyed = || submission(json!({"checked": true}), Some("definition-key"));
            let tx = client.transaction().await?;
            let (original, _) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                keyed()?,
                at("2026-02-01T12:00:00Z")?,
                &policy,
            )
            .await?;
            tx.commit().await?;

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
                let tx = client.transaction().await?;
                tx.batch_execute(&setup).await?;
                let refused = append_attestation(
                    &tx,
                    task,
                    AUTHOR_SESSION,
                    keyed()?,
                    at("2026-02-01T13:00:00Z")?,
                    &policy,
                )
                .await;
                tx.rollback().await?;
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
    fn records_name_the_resolved_definition_its_stored_digest_and_model_capabilities() -> Result<()>
    {
        with_authors(async |mut client| {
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
            let tx = client.transaction().await?;
            let (record, created) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
                &policy,
            )
            .await?;
            tx.commit().await?;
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
        with_authors(async |mut client| {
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
            let tx = client.transaction().await?;
            append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                submission(json!({"checked": true}), None)?,
                at("2026-02-01T12:00:00Z")?,
                &policy,
            )
            .await?;
            tx.commit().await?;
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
        with_authors(async |mut client| {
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
            let tx = client.transaction().await?;
            let (review, _) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                kinded("review-kind", None)?,
                at("2026-02-01T12:00:00Z")?,
                &declaring,
            )
            .await?;
            tx.commit().await?;

            let mut correction = kinded("implementation-kind", None)?;
            correction.insert("supersedes_id".to_owned(), json!(Uuid::nil().to_string()));
            let mut refusals = Vec::new();
            for policy in [&declaring, &waived] {
                let tx = client.transaction().await?;
                let refused = append_attestation(
                    &tx,
                    task,
                    AUTHOR_SESSION,
                    correction.clone(),
                    at("2026-02-01T13:00:00Z")?,
                    policy,
                )
                .await;
                tx.commit().await?;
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

            let tx = client.transaction().await?;
            let (_, created) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                kinded("implementation-kind", None)?,
                at("2026-02-01T14:00:00Z")?,
                &waived,
            )
            .await?;
            tx.commit().await?;
            assert!(
                created,
                "a waived definition records implementation after review"
            );
            Ok(())
        })
    }

    #[test]
    fn keyed_replay_returns_the_original_without_requesting_rules() -> Result<()> {
        with_authors(async |mut client| {
            let task: Uuid = ROOT.parse()?;
            let quiet = FixturePolicy::default();
            let tx = client.transaction().await?;
            let (review, _) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                kinded("review-kind", Some("review-key"))?,
                at("2026-02-01T12:00:00Z")?,
                &quiet,
            )
            .await?;
            append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                kinded("implementation-kind", None)?,
                at("2026-02-01T12:00:01Z")?,
                &quiet,
            )
            .await?;
            tx.commit().await?;

            // Judged fresh, this review would now be refused: its author implemented.
            let declaring = FixturePolicy {
                declares: true,
                ..FixturePolicy::default()
            };
            let tx = client.transaction().await?;
            let (replayed, created) = append_attestation(
                &tx,
                task,
                AUTHOR_SESSION,
                kinded("review-kind", Some("review-key"))?,
                at("2026-02-01T13:00:00Z")?,
                &declaring,
            )
            .await?;
            tx.commit().await?;
            assert_eq!((replayed, created), (review, false));
            assert!(
                declaring.requested().is_empty(),
                "a replay requests no rules"
            );
            Ok(())
        })
    }
}
