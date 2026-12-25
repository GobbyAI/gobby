use super::*;
use gobby_core::recovery_step::{BarrierOutcome, DrainFields};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Cases {
    ids: BTreeMap<String, String>,
    sessions: BTreeMap<String, Option<String>>,
    runs: BTreeMap<String, SeedRun>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct SeedRun {
    status: String,
    child_session_id: String,
    metadata: Value,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    drain: DrainFields,
    expected: BarrierOutcome,
    fences: BTreeMap<String, Value>,
    lookup_fault: Option<LookupFault>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LookupFault {
    Session,
    Run,
}

impl Cases {
    fn load() -> Result<Self> {
        Ok(serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/hook_barrier_classification.json"
        )))?)
    }

    fn resolve(&self, ids: &mut [String]) {
        for id in ids {
            *id = self.ids[id].clone();
        }
    }

    async fn seed(&self, pool: &Pool, machine: Uuid) -> Result<()> {
        let user = Uuid::from_u128(21);
        let project = Uuid::from_u128(22);
        pool.transaction(None, async |tx| -> Result<()> {
            tx.execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'classification@example.invalid', 'Fixture', 'unused')",
                &[&user],
            )
            .await?;
            tx.execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&machine, &user],
            )
            .await?;
            tx.execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'classification fixture')",
                &[&project],
            )
            .await?;
            for alias in self.sessions.keys() {
                let id = self.ids[alias].parse::<Uuid>()?;
                tx.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
                     VALUES ($1, $2, $3, 'codex', $4)",
                    &[&id, alias, &machine, &project],
                )
                .await?;
            }
            for (alias, run) in &self.runs {
                let id = self.ids[alias].parse::<Uuid>()?;
                let parent = self.ids["ordinary"].parse::<Uuid>()?;
                let child = self.ids[&run.child_session_id].parse::<Uuid>()?;
                tx.execute(
                    "INSERT INTO agent_runs
                     (id, machine_id, parent_session_id, child_session_id, provider, status, prompt,
                      resume_metadata_json)
                     VALUES ($1, $2, $3, $4, 'codex', $5, 'fixture', $6)",
                    &[&id, &machine, &parent, &child, &run.status, &run.metadata],
                )
                .await?;
            }
            for (alias, run) in &self.sessions {
                if let Some(run) = run {
                    let id = self.ids[alias].parse::<Uuid>()?;
                    let run = self.ids[run].parse::<Uuid>()?;
                    tx.execute(
                        "UPDATE sessions SET agent_run_id = $2 WHERE id = $1",
                        &[&id, &run],
                    )
                    .await?;
                }
            }
            Ok(())
        })
        .await
    }

    async fn verify_and_reset(&self, pool: &Pool, case: &Case) -> Result<()> {
        pool.transaction(None, async |tx| -> Result<()> {
            for (alias, seed) in &self.runs {
                let id = self.ids[alias].parse::<Uuid>()?;
                let row = tx
                    .query_one(
                        "SELECT status, resume_metadata_json FROM agent_runs WHERE id = $1",
                        &[&id],
                    )
                    .await?;
                assert_eq!(
                    row.try_get::<_, String>("status")?,
                    seed.status,
                    "{}: {alias}",
                    case.name
                );
                let expected = case.fences.get(alias).unwrap_or(&seed.metadata);
                assert_eq!(
                    &row.try_get::<_, Value>("resume_metadata_json")?,
                    expected,
                    "{}: {alias}",
                    case.name
                );
                if case.fences.contains_key(alias) {
                    tx.execute(
                        "UPDATE agent_runs SET resume_metadata_json = $2 WHERE id = $1",
                        &[&id, &seed.metadata],
                    )
                    .await?;
                }
            }
            Ok(())
        })
        .await
    }
}

async fn classify(step: &Registration, drain: &DrainFields) -> Result<BarrierOutcome> {
    let output = step
        .step
        .run(
            &FamilyContext::unconfigured(),
            StepInput {
                spawn: SpawnKind::Respawn,
                restart_horizon_ms: 0,
                drain: Some(drain),
                outcome: None,
                barrier: None,
                barrier_complete: None,
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    match output {
        StepOutput::Outcome(outcome) => Ok(outcome),
        _ => anyhow::bail!("classification did not return a barrier outcome"),
    }
}

#[test]
fn native_classifier_matches_shared_barrier_cases() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let inputs = test_inputs_on(home.path(), pool.clone());
        let cases = Cases::load()?;
        cases.seed(&pool, inputs.hub).await?;
        let (served, registry, _, _) =
            inbox_registration_fixture(inputs, RouteBackend::Native).await;
        let registration = registry
            .freeze()
            .into_iter()
            .find(|entry| entry.slot == RecoverySlot::HookBarrierClassification)
            .context("the native classifier must be registered")?;
        for case in &cases.cases {
            let mut drain = case.drain.clone();
            cases.resolve(&mut drain.unresolved_run_ids);
            cases.resolve(&mut drain.unresolved_session_ids);
            let mut expected = case.expected.clone();
            cases.resolve(&mut expected.excluded_session_ids);
            cases.resolve(&mut expected.queued_run_ids);
            cases.resolve(&mut expected.queued_session_ids);
            let ddl = case.lookup_fault.map(|fault| match fault {
                LookupFault::Session => (
                    "ALTER TABLE sessions RENAME TO fixture_lookup_unavailable",
                    "ALTER TABLE fixture_lookup_unavailable RENAME TO sessions",
                ),
                LookupFault::Run => (
                    "ALTER TABLE agent_runs RENAME TO fixture_lookup_unavailable",
                    "ALTER TABLE fixture_lookup_unavailable RENAME TO agent_runs",
                ),
            });
            if let Some((hide, _)) = ddl {
                fixture_ddl(&pool, &[hide]).await?;
            }
            let outcome = classify(&registration, &drain).await;
            if let Some((_, restore)) = ddl {
                fixture_ddl(&pool, &[restore]).await?;
            }
            assert_eq!(outcome?, expected, "{}", case.name);
            cases.verify_and_reset(&pool, case).await?;
        }
        shutdown(Some(served)).await;
        Ok(())
    })
}

async fn fixture_ddl(pool: &Pool, statements: &[&str]) -> Result<()> {
    pool.transaction(None, async |tx| {
        // The test clone's provisioner owns the relations. Keep its role local to fixture DDL.
        tx.execute("SET LOCAL ROLE NONE", &[]).await?;
        for statement in statements {
            tx.execute(statement, &[]).await?;
        }
        Ok(())
    })
    .await
}

#[test]
fn native_classifier_preserves_string_wrapped_resume_metadata() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let inputs = test_inputs_on(home.path(), pool.clone());
        let cases = Cases::load()?;
        cases.seed(&pool, inputs.hub).await?;
        let active = cases.ids["active"].parse::<Uuid>()?;
        let fenced = cases.ids["fenced"].parse::<Uuid>()?;
        pool.transaction(None, async |tx| -> Result<()> {
            for (id, metadata) in [
                (active, json!(r#"{"fixture":"keep"}"#)),
                (fenced, json!(r#"{"reconciliation_pending":true}"#)),
            ] {
                tx.execute(
                    "UPDATE agent_runs SET resume_metadata_json = $2 WHERE id = $1",
                    &[&id, &metadata],
                )
                .await?;
            }
            Ok(())
        })
        .await?;
        let (served, registry, _, _) =
            inbox_registration_fixture(inputs, RouteBackend::Native).await;
        let registration = registry
            .freeze()
            .into_iter()
            .find(|entry| entry.slot == RecoverySlot::HookBarrierClassification)
            .context("the native classifier must be registered")?;
        let outcome = classify(
            &registration,
            &DrainFields {
                timed_out: true,
                unresolved_run_ids: vec![active.to_string(), fenced.to_string()],
                unresolved_session_ids: Vec::new(),
                replayed: 0,
                residue_hook_count: 1,
                live_hook_count: 0,
                receipt_count: 0,
            },
        )
        .await?;
        let row = pool
            .transaction(None, async |tx| {
                tx.query_one(
                    "SELECT status, resume_metadata_json FROM agent_runs WHERE id = $1",
                    &[&active],
                )
                .await
            })
            .await?;
        assert_eq!(row.try_get::<_, String>("status")?, "running");
        assert_eq!(
            row.try_get::<_, Value>("resume_metadata_json")?,
            json!({"fixture": "keep", "reconciliation_pending": true})
        );
        assert!(!outcome.settled);
        assert!(outcome.session_recovery_safe);
        assert!(outcome.queued_run_ids.is_empty());
        assert!(outcome.queued_session_ids.is_empty());
        shutdown(Some(served)).await;
        Ok(())
    })
}

#[test]
fn native_classifier_refuses_fence_and_reread_failures() -> Result<()> {
    with_hook_database(async |pool| {
        let home = tempfile::tempdir()?;
        let inputs = test_inputs_on(home.path(), pool.clone());
        let cases = Cases::load()?;
        cases.seed(&pool, inputs.hub).await?;
        let (served, registry, _, _) =
            inbox_registration_fixture(inputs, RouteBackend::Native).await;
        let registration = registry
            .freeze()
            .into_iter()
            .find(|entry| entry.slot == RecoverySlot::HookBarrierClassification)
            .context("the native classifier must be registered")?;
        let drain = DrainFields {
            timed_out: true,
            unresolved_run_ids: vec![cases.ids["active"].clone()],
            unresolved_session_ids: vec![cases.ids["ordinary"].clone()],
            replayed: 0,
            residue_hook_count: 1,
            live_hook_count: 0,
            receipt_count: 0,
        };
        fixture_ddl(
            &pool,
            &[
                "CREATE FUNCTION fixture_failed_fence() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF TG_ARGV[0] = 'error' THEN
                     RAISE EXCEPTION 'fixture merge refused';
                 END IF;
                 IF TG_ARGV[0] = 'unconfirmed' THEN
                     NEW.resume_metadata_json := OLD.resume_metadata_json;
                     RETURN NEW;
                 END IF;
                 RETURN NULL;
             END $$",
            ],
        )
        .await?;
        for (setup, expected) in [
            (
                "CREATE TRIGGER fixture_fence BEFORE UPDATE ON agent_runs
                 FOR EACH ROW EXECUTE FUNCTION fixture_failed_fence('error')",
                "agent run fence update failed",
            ),
            (
                "CREATE TRIGGER fixture_fence BEFORE UPDATE ON agent_runs
                 FOR EACH ROW EXECUTE FUNCTION fixture_failed_fence('zero')",
                "agent run changed during fence update",
            ),
            (
                "CREATE TRIGGER fixture_fence BEFORE UPDATE ON agent_runs
                 FOR EACH ROW EXECUTE FUNCTION fixture_failed_fence('unconfirmed')",
                "agent run fence was not recorded",
            ),
        ] {
            fixture_ddl(&pool, &[setup]).await?;
            let failure = classify(&registration, &drain).await;
            fixture_ddl(&pool, &["DROP TRIGGER fixture_fence ON agent_runs"]).await?;
            let failure = failure.expect_err("the fence must fail the classification step");
            assert!(failure.to_string().contains(expected), "{failure}");
            cases.verify_and_reset(&pool, &cases.cases[0]).await?;
        }

        // The scan reads sessions before updating active runs. Hide that relation
        // during the fence transaction, so only the committed second read fails.
        fixture_ddl(
            &pool,
            &[
                "CREATE FUNCTION fixture_failed_reread() RETURNS trigger LANGUAGE plpgsql
                 SECURITY DEFINER SET search_path = pg_catalog, public AS $$
             BEGIN
                 ALTER TABLE public.sessions RENAME TO fixture_hidden_sessions;
                 RETURN NEW;
             END $$",
                "CREATE TRIGGER fixture_reread AFTER UPDATE ON agent_runs
                 FOR EACH ROW EXECUTE FUNCTION fixture_failed_reread()",
            ],
        )
        .await?;
        let failure = classify(&registration, &drain).await;
        fixture_ddl(
            &pool,
            &[
                "ALTER TABLE IF EXISTS fixture_hidden_sessions RENAME TO sessions",
                "DROP TRIGGER fixture_reread ON agent_runs",
            ],
        )
        .await?;
        let failure = failure.expect_err("the committed reread must fail the classification step");
        assert!(
            failure.to_string().contains("queued run reread failed"),
            "{failure}"
        );
        let run = cases.ids["active"].parse::<Uuid>()?;
        let row = pool
            .transaction(None, async |tx| {
                tx.query_one(
                    "SELECT status, resume_metadata_json FROM agent_runs WHERE id = $1",
                    &[&run],
                )
                .await
            })
            .await?;
        assert_eq!(row.try_get::<_, String>("status")?, "running");
        assert_eq!(
            row.try_get::<_, Value>("resume_metadata_json")?,
            json!({
                "fixture": "keep",
                "reconciliation_pending": true,
            })
        );
        shutdown(Some(served)).await;
        Ok(())
    })
}
