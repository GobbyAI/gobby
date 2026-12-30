//! A hand-off recipient adopts its pre-claim edits (`adopt_unclaimed_edits`,
//! src/gobby/workflows/task_claim_state.py:824-870 at fa7fa2a83f). Fingerprints come from the
//! injected probe before any lock; a refusal leaves every row unchanged.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_tasks::write::WriteError;
use gobby_tasks::write::claim_transfer::{
    ActingAuthority, CheckoutProbe, CheckoutState, ClaimHandOff, ClaimRelease, ClaimScope,
    Fingerprint, FingerprintRead, HolderEvidence, TransferError, TransferRefusal, Transferred,
    hand_off_claim, release_claim,
};
use serde_json::{Value, json};
use tokio_postgres::Client;

use support::{CHILD, FOREIGN_PROJECT, PROJECT, ROOT, with_database_url};

const MACHINE: &str = "30000000-0000-4000-8000-000000000001";
const FIRST: &str = "40000000-0000-4000-8000-000000000001";
const SECOND: &str = "40000000-0000-4000-8000-000000000002";
const ACTOR: &str = "40000000-0000-4000-8000-000000000004";
const FENCE: &str = "task-claim-adoption-test";
const REASON: &str = "synthetic reason";
const CHECKOUT: &str = "/synthetic/checkout";

fn with_hand_offs(test: impl AsyncFnOnce(Arc<Client>, Pool) -> Result<()>) -> Result<()> {
    with_database_url(async move |client, url| {
        client
            .execute(
                "INSERT INTO deployment_runtime(deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture')",
                &[&FENCE],
            )
            .await?;
        client
            .batch_execute(&format!(
                "WITH owner AS (
                    INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'claim-adoption@example.invalid', 'claim adoption', 'unused')
                    RETURNING id
                 )
                 INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}'::uuid, id FROM owner;
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ('{FIRST}', 'first', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
                        ('{SECOND}', 'second', '{MACHINE}', 'claude', '{PROJECT}', 2, 'active'),
                        ('{ACTOR}', 'actor', '{MACHINE}', 'claude', '{PROJECT}', 4, 'active');
                 UPDATE tasks SET claimed_by_session_id = '{FIRST}' WHERE id = '{ROOT}';
                 INSERT INTO session_tasks (session_id, task_id, action)
                 VALUES ('{FIRST}', '{ROOT}', 'claimed');
                 INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ('{MACHINE}', '{PROJECT}', '{CHECKOUT}');"
            ))
            .await?;
        let pool = Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-claim-adoption-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(FENCE, 1));
        test(Arc::new(client), pool).await
    })
}

/// A clean holder checkout whose recipient read is left to the default: the seam is unbound.
struct Unbound;

impl CheckoutProbe for Unbound {
    fn holder_checkout<'a>(&'a self, _evidence: &'a HolderEvidence) -> BoxFut<'a, CheckoutState> {
        Box::pin(async { CheckoutState::Clean })
    }
}

/// One write to the recipient's variables while the probe answers: `jsonb_set` at `path`.
struct Drift {
    client: Arc<Client>,
    path: Vec<String>,
    value: Value,
}

/// A clean holder checkout and a scripted recipient read that records every question. The
/// recipient session SECOND is bound to `checkout`. A root in `unavailable` gets no
/// observation. With `drift`, it writes to the recipient while it answers and keeps the
/// database snapshot taken right after. With `interference`, it runs those statements instead.
struct Scripted {
    checkout: Option<String>,
    answers: BTreeMap<String, Fingerprint>,
    unavailable: Vec<String>,
    drift: Option<Drift>,
    interference: Option<(Arc<Client>, String)>,
    interference_root: Option<&'static str>,
    asked: Mutex<Vec<(String, Vec<String>)>>,
    after_drift: Mutex<Option<Value>>,
}

fn scripted(answers: &[(&str, Fingerprint)]) -> Scripted {
    Scripted {
        checkout: Some(CHECKOUT.to_owned()),
        answers: answers
            .iter()
            .map(|(path, answer)| ((*path).to_owned(), answer.clone()))
            .collect(),
        unavailable: Vec::new(),
        drift: None,
        interference: None,
        interference_root: None,
        asked: Mutex::new(Vec::new()),
        after_drift: Mutex::new(None),
    }
}

impl Scripted {
    fn asked(&self) -> Vec<(String, Vec<String>)> {
        self.asked
            .lock()
            .map(|asked| asked.clone())
            .unwrap_or_default()
    }

    fn after_drift(&self) -> Option<Value> {
        self.after_drift.lock().ok().and_then(|after| after.clone())
    }
}

impl CheckoutProbe for Scripted {
    fn holder_checkout<'a>(&'a self, _evidence: &'a HolderEvidence) -> BoxFut<'a, CheckoutState> {
        Box::pin(async { CheckoutState::Clean })
    }

    fn recipient_checkout<'a>(&'a self, recipient: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async move { self.checkout.clone().filter(|_| recipient == SECOND) })
    }

    fn recipient_fingerprints<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, FingerprintRead> {
        Box::pin(async move {
            if let Ok(mut asked) = self.asked.lock() {
                asked.push((root.to_owned(), paths.iter().cloned().collect()));
            }
            if let Some(drift) = &self.drift {
                let written = write_drift(drift).await;
                assert!(
                    matches!(written, Ok(1)),
                    "drift update did not apply within the lock timeout: the read ran under a lock"
                );
                let after = snapshot(&drift.client).await.ok();
                if let Ok(mut slot) = self.after_drift.lock() {
                    *slot = after;
                }
            }
            if let Some((client, statements)) = &self.interference
                && self
                    .interference_root
                    .is_none_or(|expected| expected == root)
            {
                let applied = client
                    .batch_execute(&format!("SET lock_timeout = '2s'; {statements}"))
                    .await;
                assert!(applied.is_ok(), "the interference failed: {applied:?}");
            }
            if self
                .unavailable
                .iter()
                .any(|unavailable| unavailable == root)
            {
                return FingerprintRead::Unavailable;
            }
            FingerprintRead::Observed(
                paths
                    .iter()
                    .filter_map(|path| {
                        self.answers
                            .get(path)
                            .map(|answer| (path.clone(), answer.clone()))
                    })
                    .collect(),
            )
        })
    }
}

async fn write_drift(drift: &Drift) -> Result<u64> {
    drift
        .client
        .batch_execute("SET lock_timeout = '2s'")
        .await?;
    Ok(drift
        .client
        .execute(
            "UPDATE session_variables SET variables = jsonb_set(variables, $2::text[], $3::jsonb)
             WHERE session_id = $1::text::uuid",
            &[&SECOND, &drift.path, &drift.value],
        )
        .await?)
}

async fn seed_recipient(client: &Client, variables: Value) -> Result<()> {
    client
        .execute(
            "INSERT INTO session_variables(session_id, variables) VALUES ($1::text::uuid, $2)",
            &[&SECOND, &variables],
        )
        .await?;
    Ok(())
}

async fn snapshot(client: &Client) -> Result<Value> {
    Ok(client.query_one(
        "SELECT jsonb_build_object(
          'tasks', (SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY id), '[]'::jsonb) FROM tasks t),
          'links', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY session_id, task_id, action), '[]'::jsonb) FROM session_tasks s),
          'variables', (SELECT COALESCE(jsonb_agg(to_jsonb(v) ORDER BY session_id), '[]'::jsonb) FROM session_variables v),
          'events', (SELECT COALESCE(jsonb_agg(to_jsonb(e) ORDER BY id), '[]'::jsonb) FROM task_lifecycle_events e))",
        &[],
    ).await?.get(0))
}

async fn variables(client: &Client, session: &str) -> Result<Value> {
    Ok(client
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id=$1::text::uuid",
            &[&session],
        )
        .await?
        .map_or(Value::Null, |row| row.get(0)))
}

async fn owner(client: &Client) -> Result<Option<String>> {
    Ok(client
        .query_one(
            "SELECT claimed_by_session_id::text FROM tasks WHERE id=$1::text::uuid",
            &[&ROOT],
        )
        .await?
        .get(0))
}

async fn hand_off(pool: &Pool, probe: &dyn CheckoutProbe) -> Result<Transferred, TransferError> {
    let scope = ClaimScope::default();
    let acting = ActingAuthority {
        session_id: ACTOR,
        local_machine_id: MACHINE,
        manage_task_claims: true,
        release_own_claim: false,
        scope: &scope,
    };
    let request = ClaimHandOff {
        task_id: ROOT,
        holder: FIRST,
        recipient: SECOND,
        reason: REASON,
    };
    hand_off_claim(pool, &acting, &request, Some(probe)).await
}

/// The recipient now holds ROOT as its active claim and its pending ledger is settled.
async fn assert_handed(
    client: &Client,
    result: &Result<Transferred, TransferError>,
) -> Result<Value> {
    ensure!(result.is_ok(), "hand-off refused: {result:?}");
    assert_eq!(owner(client).await?.as_deref(), Some(SECOND));
    let recipient = variables(client, SECOND).await?;
    assert_eq!(recipient["active_task_id"], ROOT);
    ensure!(
        recipient["claimed_tasks"].get(ROOT).is_some(),
        "recipient projection lacks the handed task: {}",
        recipient["claimed_tasks"]
    );
    assert_eq!(recipient["session_unclaimed_edits"], Value::Null);
    Ok(recipient)
}

fn record(digest: Option<&str>, edited_at: f64) -> Value {
    json!({"digest": digest, "edited_at": edited_at})
}

#[test]
fn hand_off_adopts_a_deletion_record_whose_path_is_still_absent() -> Result<()> {
    with_hand_offs(async |client, pool| {
        seed_recipient(
            &client,
            json!({
                "session_unclaimed_edits": {CHECKOUT: {"gone.rs": record(None, 7.5)}},
                "session_dirty_file_checkouts": {CHECKOUT: ["gone.rs"]},
            }),
        )
        .await?;
        let probe = scripted(&[("gone.rs", Fingerprint::Absent)]);
        let result = hand_off(&pool, &probe).await;
        let recipient = assert_handed(&client, &result).await?;
        assert_eq!(
            probe.asked(),
            vec![(CHECKOUT.to_owned(), vec!["gone.rs".to_owned()])]
        );
        assert_eq!(recipient["task_edited_files"], json!({ROOT: ["gone.rs"]}));
        assert_eq!(
            recipient["task_edited_file_times"],
            json!({ROOT: {"gone.rs": 7.5}})
        );
        assert_eq!(
            recipient["task_edited_checkout_times"],
            json!({ROOT: {CHECKOUT: {"gone.rs": 7.5}}})
        );
        assert_eq!(
            recipient["task_edited_checkout_hashes"],
            json!({ROOT: {CHECKOUT: {"gone.rs": null}}})
        );
        assert_eq!(
            recipient["task_live_edit_starts"],
            json!({ROOT: {CHECKOUT: {"gone.rs": 7.5}}})
        );
        assert_eq!(
            recipient["task_edited_file_checkouts"],
            json!({ROOT: {CHECKOUT: ["gone.rs"]}})
        );
        assert_eq!(
            recipient["task_edited_file_checkouts_history"],
            json!({ROOT: {CHECKOUT: ["gone.rs"]}})
        );
        ensure!(
            recipient["task_edited_file_checkouts_history_started_at"].is_number(),
            "history start not recorded: {}",
            recipient["task_edited_file_checkouts_history_started_at"]
        );
        Ok(())
    })
}

#[test]
fn hand_off_adopts_unchanged_content_and_drops_changed_content() -> Result<()> {
    with_hand_offs(async |client, pool| {
        seed_recipient(
            &client,
            json!({
                "session_unclaimed_edits": {CHECKOUT: {
                    "a.rs": record(Some("aa"), 3.0),
                    "b.rs": record(Some("bb"), 9.0),
                }},
                "session_dirty_file_checkouts": {CHECKOUT: ["a.rs", "b.rs"]},
                "task_edited_file_checkouts": {CHILD: {CHECKOUT: ["b.rs", "keep.rs"]}},
                "task_live_edit_starts": {CHILD: {"/synthetic/other": {"x.rs": 1.0}}},
            }),
        )
        .await?;
        let probe = scripted(&[
            ("a.rs", Fingerprint::Present("ab".into())),
            ("b.rs", Fingerprint::Present("bb".into())),
        ]);
        let result = hand_off(&pool, &probe).await;
        let recipient = assert_handed(&client, &result).await?;
        assert_eq!(
            probe.asked(),
            vec![(
                CHECKOUT.to_owned(),
                vec!["a.rs".to_owned(), "b.rs".to_owned()]
            )]
        );
        assert_eq!(recipient["task_edited_files"], json!({ROOT: ["b.rs"]}));
        assert_eq!(
            recipient["task_edited_file_times"],
            json!({ROOT: {"b.rs": 9.0}})
        );
        assert_eq!(
            recipient["task_edited_checkout_hashes"],
            json!({ROOT: {CHECKOUT: {"b.rs": "bb"}}})
        );
        // The adopted path leaves the other task's live checkout ledger; history is untouched.
        assert_eq!(
            recipient["task_edited_file_checkouts"],
            json!({CHILD: {CHECKOUT: ["keep.rs"]}, ROOT: {CHECKOUT: ["b.rs"]}})
        );
        assert_eq!(
            recipient["task_edited_file_checkouts_history"],
            json!({ROOT: {CHECKOUT: ["b.rs"]}})
        );
        assert_eq!(
            recipient["task_live_edit_starts"],
            json!({
                CHILD: {"/synthetic/other": {"x.rs": 1.0}},
                ROOT: {CHECKOUT: {"b.rs": 9.0}},
            })
        );
        Ok(())
    })
}

#[test]
fn an_unreadable_path_is_omitted_as_python_omits_it() -> Result<()> {
    with_hand_offs(async |client, pool| {
        seed_recipient(
            &client,
            json!({
                "session_unclaimed_edits": {CHECKOUT: {
                    "n.rs": record(None, 2.0),
                    "h.rs": record(Some("cc"), 4.0),
                    "m.rs": record(None, 3.0),
                }},
                "session_dirty_file_checkouts": {CHECKOUT: ["n.rs", "h.rs", "m.rs"]},
            }),
        )
        .await?;
        // m.rs gets no answer at all, which Python's omitted path also means.
        let probe = scripted(&[
            ("n.rs", Fingerprint::Unreadable),
            ("h.rs", Fingerprint::Unreadable),
        ]);
        let result = hand_off(&pool, &probe).await;
        let recipient = assert_handed(&client, &result).await?;
        assert_eq!(
            recipient["task_edited_files"],
            json!({ROOT: ["m.rs", "n.rs"]})
        );
        assert_eq!(
            recipient["task_edited_checkout_hashes"],
            json!({ROOT: {CHECKOUT: {"m.rs": null, "n.rs": null}}})
        );
        assert_eq!(
            recipient["task_edited_file_times"],
            json!({ROOT: {"m.rs": 3.0, "n.rs": 3.0}})
        );
        Ok(())
    })
}

#[test]
fn a_path_held_by_another_tasks_live_attribution_is_not_a_candidate() -> Result<()> {
    with_hand_offs(async |client, pool| {
        seed_recipient(
            &client,
            json!({
                "session_unclaimed_edits": {CHECKOUT: {
                    "held.rs": record(None, 6.0),
                    "mine.rs": record(None, 4.0),
                    "clean.rs": record(None, 8.0),
                }},
                "session_dirty_file_checkouts": {CHECKOUT: ["held.rs", "mine.rs"]},
                "task_live_edit_starts": {
                    CHILD: {CHECKOUT: {"held.rs": 5.0}},
                    ROOT: {CHECKOUT: {"mine.rs": 2.0}},
                },
            }),
        )
        .await?;
        let probe = scripted(&[("mine.rs", Fingerprint::Absent)]);
        let result = hand_off(&pool, &probe).await;
        let recipient = assert_handed(&client, &result).await?;
        // held.rs is another task's live path and clean.rs is no longer dirty.
        assert_eq!(
            probe.asked(),
            vec![(CHECKOUT.to_owned(), vec!["mine.rs".to_owned()])]
        );
        assert_eq!(recipient["task_edited_files"], json!({ROOT: ["mine.rs"]}));
        assert_eq!(
            recipient["task_live_edit_starts"],
            json!({
                CHILD: {CHECKOUT: {"held.rs": 5.0}},
                ROOT: {CHECKOUT: {"mine.rs": 2.0}},
            })
        );
        Ok(())
    })
}

#[test]
fn records_with_no_candidate_settle_without_asking_the_probe() -> Result<()> {
    with_hand_offs(async |client, pool| {
        seed_recipient(
            &client,
            json!({
                "session_unclaimed_edits": {CHECKOUT: {"clean.rs": record(None, 8.0)}},
                "session_dirty_file_checkouts": {CHECKOUT: []},
            }),
        )
        .await?;
        let result = hand_off(&pool, &Unbound).await;
        let recipient = assert_handed(&client, &result).await?;
        assert_eq!(recipient.get("task_edited_files"), None);
        Ok(())
    })
}

/// The recipient's candidate inputs change while the probe answers: a typed conflict, and
/// the database stays exactly as the drift left it.
async fn refused_after_drift(
    client: Arc<Client>,
    pool: &Pool,
    path: &[&str],
    value: Value,
) -> Result<()> {
    seed_recipient(
        &client,
        json!({
            "session_unclaimed_edits": {CHECKOUT: {"a.rs": record(None, 1.0)}},
            "session_dirty_file_checkouts": {CHECKOUT: ["a.rs"]},
        }),
    )
    .await?;
    let mut probe = scripted(&[("a.rs", Fingerprint::Absent)]);
    probe.drift = Some(Drift {
        client: client.clone(),
        path: path.iter().map(|part| (*part).to_owned()).collect(),
        value,
    });
    let result = hand_off(pool, &probe).await;
    ensure!(
        matches!(
            result,
            Err(TransferError::Refused(
                TransferRefusal::RecipientEditsChanged
            ))
        ),
        "expected a recipient-edits conflict: {result:?}"
    );
    let after = probe
        .after_drift()
        .context("the probe never saw the drift applied")?;
    assert_eq!(snapshot(&client).await?, after);
    assert_eq!(owner(&client).await?.as_deref(), Some(FIRST));
    Ok(())
}

#[test]
fn a_ledger_changed_during_the_fingerprint_read_refuses_without_writes() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let late = record(None, 11.0);
        refused_after_drift(
            client.clone(),
            &pool,
            &["session_unclaimed_edits", CHECKOUT, "late.rs"],
            late.clone(),
        )
        .await?;
        assert_eq!(
            variables(&client, SECOND).await?["session_unclaimed_edits"][CHECKOUT]["late.rs"],
            late
        );
        Ok(())
    })
}

#[test]
fn a_path_cleaned_during_the_fingerprint_read_refuses_without_writes() -> Result<()> {
    with_hand_offs(async |client, pool| {
        refused_after_drift(
            client,
            &pool,
            &["session_dirty_file_checkouts", CHECKOUT],
            json!([]),
        )
        .await
    })
}

#[test]
fn a_path_taken_live_during_the_fingerprint_read_refuses_without_writes() -> Result<()> {
    with_hand_offs(async |client, pool| {
        refused_after_drift(
            client,
            &pool,
            &["task_live_edit_starts"],
            json!({CHILD: {CHECKOUT: {"a.rs": 0.5}}}),
        )
        .await
    })
}

const CLONE: &str = "/synthetic/clone";

/// The recipient works in a registered clone rather than at the project's root.
async fn bind_to_clone(client: &Client) -> Result<()> {
    Ok(client
        .batch_execute(&format!(
            "INSERT INTO clones (id, project_id, machine_id, clone_path)
             VALUES (gen_random_uuid(), '{PROJECT}', '{MACHINE}', '{CLONE}');
             UPDATE sessions SET workspace_path = '{CLONE}', workspace_generation = 1
             WHERE id = '{SECOND}';"
        ))
        .await?)
}

const WORKTREE: &str = "/synthetic/worktree";

/// The recipient works in a registered worktree rather than at the project's root.
async fn bind_to_worktree(client: &Client) -> Result<()> {
    Ok(client
        .batch_execute(&format!(
            "INSERT INTO worktrees (id, project_id, machine_id, worktree_path)
             VALUES (gen_random_uuid(), '{PROJECT}', '{MACHINE}', '{WORKTREE}');
             UPDATE sessions SET workspace_path = '{WORKTREE}', workspace_generation = 1
             WHERE id = '{SECOND}';"
        ))
        .await?)
}

/// Hand off to a recipient with one unchanged edit in `checkout` while `statements` run during
/// the fingerprint read. The transfer must refuse in bounded time and change no row.
async fn refused_when_the_binding_moves(
    client: Arc<Client>,
    pool: &Pool,
    checkout: &str,
    statements: &str,
) -> Result<()> {
    seed_recipient(
        &client,
        json!({
            "session_unclaimed_edits": {checkout: {"a.rs": record(None, 1.0)}},
            "session_dirty_file_checkouts": {checkout: ["a.rs"]},
        }),
    )
    .await?;
    let before = snapshot(&client).await?;
    let mut probe = scripted(&[("a.rs", Fingerprint::Absent)]);
    probe.checkout = Some(checkout.to_owned());
    probe.interference = Some((client.clone(), statements.to_owned()));
    let result = tokio::time::timeout(Duration::from_secs(10), hand_off(pool, &probe))
        .await
        .context("the hand-off waited on the binding's rows")?;
    assert_eq!(
        probe.asked(),
        vec![(checkout.to_owned(), vec!["a.rs".to_owned()])]
    );
    ensure!(
        matches!(
            result,
            Err(TransferError::Refused(
                TransferRefusal::RecipientEditsChanged
            ))
        ),
        "expected a recipient-edits conflict: {result:?}"
    );
    assert_eq!(snapshot(&client).await?, before);
    Ok(())
}

#[test]
fn a_workspace_changed_during_the_fingerprint_read_refuses_without_writes() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let moved = format!(
            "UPDATE sessions SET workspace_path = '/synthetic/other',
                    workspace_generation = workspace_generation + 1 WHERE id = '{SECOND}'"
        );
        refused_when_the_binding_moves(client, &pool, CHECKOUT, &moved).await
    })
}

/// The path is the same again by the time the locks are held; only the generation tells.
#[test]
fn a_workspace_moved_away_and_back_refuses_without_writes() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let returned = format!(
            "UPDATE sessions SET workspace_generation = workspace_generation + 2
             WHERE id = '{SECOND}'"
        );
        refused_when_the_binding_moves(client, &pool, CHECKOUT, &returned).await
    })
}

#[test]
fn a_project_root_changed_during_the_fingerprint_read_refuses_without_writes() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let moved = format!(
            "UPDATE project_checkouts SET root_path = '/synthetic/other', updated_at = now()
             WHERE machine_id = '{MACHINE}' AND project_id = '{PROJECT}'"
        );
        refused_when_the_binding_moves(client, &pool, CHECKOUT, &moved).await
    })
}

/// Every writer that changes a root advances `updated_at`, which tells when the path returns.
#[test]
fn a_project_root_moved_away_and_back_refuses_without_writes() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let key = format!("machine_id = '{MACHINE}' AND project_id = '{PROJECT}'");
        let returned = format!(
            "BEGIN;
             UPDATE project_checkouts SET root_path = '/synthetic/other', updated_at = now()
             WHERE {key};
             COMMIT;
             BEGIN;
             UPDATE project_checkouts SET root_path = '{CHECKOUT}', updated_at = now()
             WHERE {key};
             COMMIT;"
        );
        refused_when_the_binding_moves(client, &pool, CHECKOUT, &returned).await
    })
}

/// Python's clone deletion leaves the session row alone, so only the clone's own row tells.
#[test]
fn a_clone_removed_during_the_fingerprint_read_refuses_without_writes() -> Result<()> {
    with_hand_offs(async |client, pool| {
        bind_to_clone(&client).await?;
        let removed = format!("DELETE FROM clones WHERE clone_path = '{CLONE}'");
        refused_when_the_binding_moves(client, &pool, CLONE, &removed).await
    })
}

/// `cleanup` is a clone's terminal status (`CloneStatus`, src/gobby/storage/clones.py:40-48).
#[test]
fn a_clone_cleaned_up_during_the_fingerprint_read_refuses_without_writes() -> Result<()> {
    with_hand_offs(async |client, pool| {
        bind_to_clone(&client).await?;
        refused_when_the_binding_moves(client, &pool, CLONE, "UPDATE clones SET status = 'cleanup'")
            .await
    })
}

#[test]
fn a_cleaned_up_clone_binds_nothing() -> Result<()> {
    with_hand_offs(async |client, pool| {
        bind_to_clone(&client).await?;
        client
            .batch_execute("UPDATE clones SET status = 'cleanup'")
            .await?;
        let mut probe = scripted(&[("a.rs", Fingerprint::Absent)]);
        probe.checkout = Some(CLONE.to_owned());
        let seeded = json!({
            "session_unclaimed_edits": {CLONE: {"a.rs": record(None, 1.0)}},
            "session_dirty_file_checkouts": {CLONE: ["a.rs"]},
        });
        settles_unobserved(&client, &pool, &probe, seeded).await?;
        assert_eq!(probe.asked(), Vec::<(String, Vec<String>)>::new());
        Ok(())
    })
}

#[test]
fn a_worktree_deleted_during_the_fingerprint_read_refuses_without_writes() -> Result<()> {
    for change in [
        "DELETE FROM worktrees",
        "UPDATE worktrees SET status = 'deleting'",
        "UPDATE worktrees SET worktree_path = '/synthetic/other'",
    ] {
        with_hand_offs(async |client, pool| {
            bind_to_worktree(&client).await?;
            refused_when_the_binding_moves(client, &pool, WORKTREE, change)
                .await
                .context(change)
        })?;
    }
    Ok(())
}

/// A binding row another writer holds is no proof, and never reads as an absent one: the
/// transfer refuses instead of waiting or falling back to another checkout.
#[test]
fn a_contended_binding_row_refuses_without_waiting() -> Result<()> {
    for (checkout, table, column) in [
        (CHECKOUT, "project_checkouts", "root_path"),
        (CLONE, "clones", "clone_path"),
        (WORKTREE, "worktrees", "worktree_path"),
    ] {
        with_hand_offs(async |client, pool| {
            match checkout {
                CLONE => bind_to_clone(&client).await?,
                WORKTREE => bind_to_worktree(&client).await?,
                _ => {}
            }
            let held =
                format!("BEGIN; SELECT 1 FROM {table} WHERE {column} = '{checkout}' FOR UPDATE");
            let refused =
                refused_when_the_binding_moves(client.clone(), &pool, checkout, &held).await;
            client.batch_execute("ROLLBACK").await?;
            refused.context(table)
        })?;
    }
    Ok(())
}

#[test]
fn an_unchanged_clone_binding_adopts_its_edits() -> Result<()> {
    with_hand_offs(async |client, pool| {
        bind_to_clone(&client).await?;
        seed_recipient(
            &client,
            json!({
                "session_unclaimed_edits": {CLONE: {"a.rs": record(None, 1.0)}},
                "session_dirty_file_checkouts": {CLONE: ["a.rs"]},
            }),
        )
        .await?;
        let mut probe = scripted(&[("a.rs", Fingerprint::Absent)]);
        probe.checkout = Some(CLONE.to_owned());
        let result = hand_off(&pool, &probe).await;
        let recipient = assert_handed(&client, &result).await?;
        assert_eq!(
            recipient["task_edited_file_checkouts"][ROOT][CLONE],
            json!(["a.rs"])
        );
        Ok(())
    })
}

#[test]
fn an_unchanged_worktree_binding_adopts_its_edits() -> Result<()> {
    with_hand_offs(async |client, pool| {
        bind_to_worktree(&client).await?;
        seed_recipient(
            &client,
            json!({
                "session_unclaimed_edits": {WORKTREE: {"a.rs": record(None, 1.0)}},
                "session_dirty_file_checkouts": {WORKTREE: ["a.rs"]},
            }),
        )
        .await?;
        let mut probe = scripted(&[("a.rs", Fingerprint::Absent)]);
        probe.checkout = Some(WORKTREE.to_owned());
        let result = hand_off(&pool, &probe).await;
        let recipient = assert_handed(&client, &result).await?;
        assert_eq!(
            recipient["task_edited_file_checkouts"][ROOT][WORKTREE],
            json!(["a.rs"])
        );
        Ok(())
    })
}

#[test]
fn hand_off_adopts_only_the_trusted_root() -> Result<()> {
    with_hand_offs(async |client, pool| {
        const OTHER: &str = "/synthetic/other";
        seed_recipient(
            &client,
            json!({
                "session_unclaimed_edits": {
                    CHECKOUT: {"a.rs": record(None, 1.0)},
                    OTHER: {
                        "committed.rs": record(Some("committed-digest"), 2.0),
                        "vanished.rs": record(Some("last-digest"), 3.0),
                    },
                },
                "session_dirty_file_checkouts": {
                    CHECKOUT: ["a.rs"], OTHER: ["committed.rs", "vanished.rs"],
                },
            }),
        )
        .await?;
        let before = variables(&client, SECOND).await?;
        let mut probe = scripted(&[("a.rs", Fingerprint::Absent)]);
        probe.unavailable = vec![OTHER.to_owned()];
        let result = hand_off(&pool, &probe).await;
        let recipient = assert_handed(&client, &result).await?;
        assert_eq!(
            probe.asked(),
            vec![(CHECKOUT.to_owned(), vec!["a.rs".to_owned()])]
        );
        assert_eq!(
            recipient["task_edited_file_checkouts"],
            json!({ROOT: {CHECKOUT: ["a.rs"]}})
        );
        assert_eq!(
            recipient["session_dirty_file_checkouts"],
            before["session_dirty_file_checkouts"]
        );
        Ok(())
    })
}

#[test]
fn hand_off_adopts_registered_sibling_checkouts() -> Result<()> {
    with_hand_offs(async |client, pool| {
        register_sibling_worktree(&client).await?;
        client
            .execute(
                "INSERT INTO clones (id, project_id, machine_id, clone_path)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3)",
                &[&PROJECT, &MACHINE, &CLONE],
            )
            .await?;
        seed_recipient(
            &client,
            json!({
                "session_unclaimed_edits": {
                    CHECKOUT: {"main.rs": record(Some("main-digest"), 1.0)},
                    WORKTREE: {
                        "sibling.rs": record(Some("sibling-digest"), 2.0),
                        "held.rs": record(None, 3.0),
                        "changed.rs": record(Some("old-digest"), 4.0),
                    },
                    CLONE: {"clone.rs": record(Some("clone-digest"), 5.0)},
                },
                "session_dirty_file_checkouts": {
                    CHECKOUT: ["main.rs"], WORKTREE: ["sibling.rs", "held.rs", "changed.rs"],
                    CLONE: ["clone.rs"],
                },
                "task_live_edit_starts": {CHILD: {WORKTREE: {"held.rs": 3.0}}},
            }),
        )
        .await?;
        let probe = scripted(&[
            ("main.rs", Fingerprint::Present("main-digest".into())),
            ("sibling.rs", Fingerprint::Present("sibling-digest".into())),
            ("held.rs", Fingerprint::Absent),
            ("changed.rs", Fingerprint::Present("new-digest".into())),
            ("clone.rs", Fingerprint::Present("clone-digest".into())),
        ]);
        let result = hand_off(&pool, &probe).await;
        let recipient = assert_handed(&client, &result).await?;
        assert_eq!(
            recipient["task_edited_file_checkouts"][ROOT],
            json!({CHECKOUT: ["main.rs"], WORKTREE: ["sibling.rs"], CLONE: ["clone.rs"]})
        );
        let mut asked = probe.asked();
        asked.sort();
        assert_eq!(
            asked,
            vec![
                (CHECKOUT.to_owned(), vec!["main.rs".to_owned()]),
                (CLONE.to_owned(), vec!["clone.rs".to_owned()]),
                (
                    WORKTREE.to_owned(),
                    vec!["changed.rs".to_owned(), "sibling.rs".to_owned()],
                ),
            ]
        );
        assert_eq!(
            recipient["task_live_edit_starts"][CHILD][WORKTREE],
            json!({"held.rs": 3.0})
        );
        Ok(())
    })
}

#[test]
fn hand_off_skips_foreign_and_deleted_checkouts() -> Result<()> {
    with_hand_offs(async |client, pool| {
        const FOREIGN_ROOT: &str = "/synthetic/foreign-project";
        const REMOTE_ROOT: &str = "/synthetic/remote-machine";
        register_sibling_worktree(&client).await?;
        client
            .batch_execute(&format!(
                "DELETE FROM worktrees WHERE worktree_path = '{WORKTREE}';
                 WITH remote_machine AS (
                     INSERT INTO machines (id, owner_user_id)
                     SELECT gen_random_uuid(), owner_user_id FROM machines WHERE id = '{MACHINE}'
                     RETURNING id
                 )
                 INSERT INTO worktrees (id, project_id, machine_id, worktree_path)
                 SELECT gen_random_uuid(), '{PROJECT}'::uuid, id, '{REMOTE_ROOT}' FROM remote_machine
                 UNION ALL SELECT gen_random_uuid(), '{FOREIGN_PROJECT}'::uuid, '{MACHINE}'::uuid, '{FOREIGN_ROOT}';"
            ))
            .await?;
        let probe = scripted(&[("stale.rs", Fingerprint::Present("same-digest".into()))]);
        let seeded = json!({
            "session_unclaimed_edits": {
                FOREIGN_ROOT: {"stale.rs": record(Some("same-digest"), 1.0)},
                REMOTE_ROOT: {"stale.rs": record(Some("same-digest"), 2.0)},
                WORKTREE: {"stale.rs": record(Some("same-digest"), 3.0)},
            },
            "session_dirty_file_checkouts": {
                FOREIGN_ROOT: ["stale.rs"], REMOTE_ROOT: ["stale.rs"], WORKTREE: ["stale.rs"],
            },
        });
        settles_unobserved(&client, &pool, &probe, seeded).await?;
        assert!(probe.asked().is_empty());
        Ok(())
    })
}

#[test]
fn a_sibling_worktree_deleted_during_the_read_refuses_without_writes() -> Result<()> {
    with_hand_offs(async |client, pool| {
        register_sibling_worktree(&client).await?;
        seed_recipient(
            &client,
            json!({
                "session_unclaimed_edits": {WORKTREE: {"sibling.rs": record(None, 1.0)}},
                "session_dirty_file_checkouts": {WORKTREE: ["sibling.rs"]},
            }),
        )
        .await?;
        let before = snapshot(&client).await?;
        let mut probe = scripted(&[("sibling.rs", Fingerprint::Absent)]);
        probe.interference = Some((
            client.clone(),
            format!("DELETE FROM worktrees WHERE worktree_path = '{WORKTREE}'"),
        ));
        probe.interference_root = Some(WORKTREE);
        let result = hand_off(&pool, &probe).await;
        ensure!(
            matches!(
                result,
                Err(TransferError::Refused(
                    TransferRefusal::RecipientEditsChanged
                ))
            ),
            "expected a recipient-edits conflict after deleting the sibling: {result:?}"
        );
        assert_eq!(
            probe.asked(),
            vec![(WORKTREE.to_owned(), vec!["sibling.rs".to_owned()])]
        );
        assert_eq!(snapshot(&client).await?, before);
        Ok(())
    })
}

async fn register_sibling_worktree(client: &Client) -> Result<()> {
    client
        .execute(
            "INSERT INTO worktrees (id, project_id, machine_id, worktree_path)
             VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3)",
            &[&PROJECT, &MACHINE, &WORKTREE],
        )
        .await?;
    Ok(())
}

/// A missing observation settles pending records and preserves dirty ownership.
async fn settles_unobserved(
    client: &Client,
    pool: &Pool,
    probe: &dyn CheckoutProbe,
    seeded: Value,
) -> Result<()> {
    seed_recipient(client, seeded).await?;
    let before = variables(client, SECOND).await?;
    let result = hand_off(pool, probe).await;
    let recipient = assert_handed(client, &result).await?;
    assert!(recipient["task_edited_file_checkouts"][ROOT].is_null());
    assert_eq!(
        recipient["session_dirty_file_checkouts"],
        before["session_dirty_file_checkouts"]
    );
    Ok(())
}

#[test]
fn an_unbound_fingerprint_seam_settles_without_attribution() -> Result<()> {
    with_hand_offs(async |client, pool| {
        settles_unobserved(&client, &pool, &Unbound, pending("a.rs", record(None, 1.0))).await
    })
}

#[test]
fn an_unavailable_read_settles_without_attribution() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let mut probe = scripted(&[]);
        probe.unavailable = vec![CHECKOUT.to_owned()];
        settles_unobserved(&client, &pool, &probe, pending("a.rs", record(None, 1.0))).await?;
        assert_eq!(
            probe.asked(),
            vec![(CHECKOUT.to_owned(), vec!["a.rs".to_owned()])]
        );
        Ok(())
    })
}

#[test]
fn a_recipient_with_no_pending_record_needs_no_observation() -> Result<()> {
    with_hand_offs(async |client, pool| {
        seed_recipient(&client, json!({"session_unclaimed_edits": {}})).await?;
        let result = hand_off(&pool, &Unbound).await;
        assert_handed(&client, &result).await?;
        Ok(())
    })
}

#[test]
fn release_never_adopts_the_holders_pending_edits() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let pending = json!({CHECKOUT: {"a.rs": record(None, 1.0)}});
        client
            .execute(
                "INSERT INTO session_variables(session_id, variables) VALUES ($1::text::uuid, $2)",
                &[
                    &FIRST,
                    &json!({
                        "session_unclaimed_edits": pending,
                        "session_dirty_file_checkouts": {CHECKOUT: ["a.rs"]},
                    }),
                ],
            )
            .await?;
        let scope = ClaimScope::default();
        let acting = ActingAuthority {
            session_id: ACTOR,
            local_machine_id: MACHINE,
            manage_task_claims: true,
            release_own_claim: false,
            scope: &scope,
        };
        let request = ClaimRelease {
            task_id: ROOT,
            holder: FIRST,
            reason: REASON,
        };
        let probe = scripted(&[("a.rs", Fingerprint::Absent)]);
        let result = release_claim(&pool, &acting, &request, Some(&probe)).await;
        ensure!(result.is_ok(), "release refused: {result:?}");
        assert_eq!(owner(&client).await?, None);
        let holder = variables(&client, FIRST).await?;
        assert_eq!(holder["session_unclaimed_edits"], pending);
        assert_eq!(holder.get("task_edited_files"), None);
        assert_eq!(probe.asked(), Vec::<(String, Vec<String>)>::new());
        Ok(())
    })
}

/// One pending record for `path`, still dirty in CHECKOUT.
fn pending(path: &str, record: Value) -> Value {
    json!({
        "session_unclaimed_edits": {CHECKOUT: {path: record}},
        "session_dirty_file_checkouts": {CHECKOUT: [path]},
    })
}

/// `base` with the keys of `extra` added.
fn merged(mut base: Value, extra: Value) -> Value {
    if let (Some(base), Value::Object(extra)) = (base.as_object_mut(), extra) {
        base.extend(extra);
    }
    base
}

/// The hand-off refuses the recipient's unadopted edits and changes no row.
async fn refuses_unadopted(
    client: &Client,
    pool: &Pool,
    probe: &Scripted,
    seeded: Value,
) -> Result<()> {
    seed_recipient(client, seeded).await?;
    let before = snapshot(client).await?;
    let result = hand_off(pool, probe).await;
    ensure!(
        matches!(
            &result,
            Err(TransferError::Write(WriteError::UnadoptedEdits { session_id })) if session_id == SECOND
        ),
        "expected the unadopted-edits refusal: {result:?}"
    );
    assert_eq!(snapshot(client).await?, before);
    Ok(())
}

/// A candidate path that does not stay inside its checkout is refused before any fingerprint
/// read.
fn refuses_unconfined(path: &'static str) -> Result<()> {
    with_hand_offs(async move |client, pool| {
        let probe = scripted(&[(path, Fingerprint::Absent)]);
        refuses_unadopted(&client, &pool, &probe, pending(path, record(None, 1.0))).await?;
        assert_eq!(probe.asked(), Vec::<(String, Vec<String>)>::new());
        Ok(())
    })
}

/// Candidates recorded under `root` while trusted code binds the recipient to `checkout` are
/// refused before any fingerprint read unless the two are the same absolute root.
fn refuses_binding(checkout: Option<&'static str>, root: &'static str) -> Result<()> {
    with_hand_offs(async move |client, pool| {
        let mut probe = scripted(&[("a.rs", Fingerprint::Absent)]);
        probe.checkout = checkout.map(str::to_owned);
        let seeded = json!({
            "session_unclaimed_edits": {root: {"a.rs": record(None, 1.0)}},
            "session_dirty_file_checkouts": {root: ["a.rs"]},
        });
        refuses_unadopted(&client, &pool, &probe, seeded).await?;
        assert_eq!(probe.asked(), Vec::<(String, Vec<String>)>::new());
        Ok(())
    })
}

#[test]
fn an_unbound_recipient_settles_without_asking() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let probe = Scripted {
            checkout: None,
            ..scripted(&[])
        };
        settles_unobserved(&client, &pool, &probe, pending("a.rs", record(None, 1.0))).await?;
        assert!(probe.asked().is_empty());
        Ok(())
    })
}

#[test]
fn a_root_other_than_the_bound_checkout_settles_without_asking() -> Result<()> {
    with_hand_offs(async |client, pool| {
        const OTHER: &str = "/synthetic/other";
        let probe = scripted(&[]);
        let seeded = json!({
            "session_unclaimed_edits": {OTHER: {
                "committed.rs": record(Some("digest"), 1.0),
                "vanished.rs": record(None, 2.0),
            }},
            "session_dirty_file_checkouts": {OTHER: ["committed.rs", "vanished.rs"]},
        });
        settles_unobserved(&client, &pool, &probe, seeded).await?;
        assert!(probe.asked().is_empty());
        Ok(())
    })
}

#[test]
fn a_relative_binding_refuses_without_asking() -> Result<()> {
    refuses_binding(Some("synthetic/checkout"), "synthetic/checkout")
}

/// Hand off with one adoptable `a.rs` record and return the recipient's variables.
async fn adopted(client: &Client, pool: &Pool, seeded: Value) -> Result<Value> {
    seed_recipient(client, seeded).await?;
    let probe = scripted(&[("a.rs", Fingerprint::Absent)]);
    let result = hand_off(pool, &probe).await;
    assert_handed(client, &result).await
}

/// `float(record.get("edited_at", 0.0))` gives `stamp`, and attribution records it.
fn adopts_stamp(edited_at: Option<Value>, stamp: f64) -> Result<()> {
    with_hand_offs(async move |client, pool| {
        let mut record = json!({"digest": null});
        if let Some(edited_at) = edited_at {
            record["edited_at"] = edited_at;
        }
        let recipient = adopted(&client, &pool, pending("a.rs", record)).await?;
        assert_eq!(
            recipient["task_edited_file_times"],
            json!({ROOT: {"a.rs": stamp}})
        );
        assert_eq!(
            recipient["task_live_edit_starts"],
            json!({ROOT: {CHECKOUT: {"a.rs": stamp}}})
        );
        Ok(())
    })
}

/// An adopted record whose `edited_at` Python cannot convert, or whose stamp it cannot
/// persist (`json.dumps` writes `NaN` and `Infinity`, which jsonb rejects), settles nothing.
fn refuses_stamp(edited_at: Value) -> Result<()> {
    with_hand_offs(async move |client, pool| {
        let probe = scripted(&[("a.rs", Fingerprint::Absent)]);
        let record = json!({"digest": null, "edited_at": edited_at});
        refuses_unadopted(&client, &pool, &probe, pending("a.rs", record)).await
    })
}

#[test]
fn a_path_leaving_the_checkout_refuses_without_asking() -> Result<()> {
    refuses_unconfined("../escape.rs")
}

#[test]
fn an_absolute_path_refuses_without_asking() -> Result<()> {
    refuses_unconfined("/synthetic/escape.rs")
}

#[test]
fn a_parent_segment_inside_a_path_refuses_without_asking() -> Result<()> {
    refuses_unconfined("src/../../escape.rs")
}

#[test]
fn a_current_segment_refuses_without_asking() -> Result<()> {
    refuses_unconfined("./a.rs")
}

#[test]
fn an_empty_segment_refuses_without_asking() -> Result<()> {
    refuses_unconfined("src//a.rs")
}

#[test]
fn one_unconfined_path_refuses_the_confined_ones_too() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let probe = scripted(&[
            ("a.rs", Fingerprint::Absent),
            ("../escape.rs", Fingerprint::Absent),
        ]);
        let seeded = json!({
            "session_unclaimed_edits": {
                CHECKOUT: {"a.rs": record(None, 1.0), "../escape.rs": record(None, 2.0)},
            },
            "session_dirty_file_checkouts": {CHECKOUT: ["a.rs", "../escape.rs"]},
        });
        refuses_unadopted(&client, &pool, &probe, seeded).await?;
        assert_eq!(probe.asked(), Vec::<(String, Vec<String>)>::new());
        Ok(())
    })
}

#[test]
fn a_missing_edited_at_adopts_at_zero_as_python_defaults() -> Result<()> {
    adopts_stamp(None, 0.0)
}

#[test]
fn a_numeric_string_edited_at_adopts_its_value() -> Result<()> {
    adopts_stamp(Some(json!("1700.5")), 1700.5)
}

#[test]
fn python_float_text_edited_at_adopts_its_value() -> Result<()> {
    adopts_stamp(Some(json!(" 1_700.25 ")), 1700.25)
}

#[test]
fn a_boolean_edited_at_adopts_as_python_converts_it() -> Result<()> {
    adopts_stamp(Some(json!(true)), 1.0)
}

#[test]
fn a_null_edited_at_refuses_without_settling() -> Result<()> {
    refuses_stamp(Value::Null)
}

#[test]
fn a_non_numeric_edited_at_refuses_without_settling() -> Result<()> {
    refuses_stamp(json!("soon"))
}

/// A deliberate difference, like every non-finite refusal: Python's `float()` reads non-ASCII
/// decimal digits (here Arabic-Indic "1700"), but only ASCII decimal text is adopted.
#[test]
fn a_non_ascii_decimal_edited_at_refuses_without_settling() -> Result<()> {
    refuses_stamp(json!("\u{661}\u{667}\u{660}\u{660}"))
}

#[test]
fn an_infinite_edited_at_refuses_without_settling() -> Result<()> {
    refuses_stamp(json!("inf"))
}

#[test]
fn a_nan_edited_at_refuses_without_settling() -> Result<()> {
    refuses_stamp(json!("nan"))
}

#[test]
fn a_list_edited_at_refuses_without_settling() -> Result<()> {
    refuses_stamp(json!([]))
}

#[test]
fn a_malformed_stamp_on_a_changed_record_still_settles() -> Result<()> {
    with_hand_offs(async |client, pool| {
        seed_recipient(
            &client,
            json!({
                "session_unclaimed_edits": {CHECKOUT: {
                    "a.rs": record(None, 3.0),
                    "b.rs": {"digest": "old", "edited_at": null},
                }},
                "session_dirty_file_checkouts": {CHECKOUT: ["a.rs", "b.rs"]},
            }),
        )
        .await?;
        let probe = scripted(&[
            ("a.rs", Fingerprint::Absent),
            ("b.rs", Fingerprint::Present("new".to_owned())),
        ]);
        let result = hand_off(&pool, &probe).await;
        let recipient = assert_handed(&client, &result).await?;
        assert_eq!(recipient["task_edited_files"], json!({ROOT: ["a.rs"]}));
        assert_eq!(
            recipient["task_edited_file_times"],
            json!({ROOT: {"a.rs": 3.0}})
        );
        Ok(())
    })
}

#[test]
fn a_boolean_live_start_is_kept_as_python_keeps_it() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let seeded = merged(
            pending("a.rs", record(None, 5.0)),
            json!({"task_live_edit_starts": {ROOT: {CHECKOUT: {"a.rs": true}}}}),
        );
        let recipient = adopted(&client, &pool, seeded).await?;
        assert_eq!(
            recipient["task_live_edit_starts"],
            json!({ROOT: {CHECKOUT: {"a.rs": true}}})
        );
        Ok(())
    })
}

#[test]
fn a_boolean_prior_time_counts_as_a_number_only_where_python_admits_it() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let seeded = merged(
            pending("a.rs", record(None, 0.5)),
            json!({
                "task_edited_file_times": {ROOT: {"a.rs": true}},
                "task_edited_checkout_times": {ROOT: {CHECKOUT: {"a.rs": true}}},
            }),
        );
        let recipient = adopted(&client, &pool, seeded).await?;
        assert_eq!(
            recipient["task_edited_file_times"],
            json!({ROOT: {"a.rs": 1.0}})
        );
        assert_eq!(
            recipient["task_edited_checkout_times"],
            json!({ROOT: {CHECKOUT: {"a.rs": 0.5}}})
        );
        Ok(())
    })
}

#[test]
fn a_string_dirty_entry_counts_its_characters_as_python_does() -> Result<()> {
    with_hand_offs(async |client, pool| {
        seed_recipient(
            &client,
            json!({
                "session_unclaimed_edits": {CHECKOUT: {"a": record(None, 1.0)}},
                "session_dirty_file_checkouts": {CHECKOUT: "a"},
            }),
        )
        .await?;
        let probe = scripted(&[("a", Fingerprint::Absent)]);
        let result = hand_off(&pool, &probe).await;
        let recipient = assert_handed(&client, &result).await?;
        assert_eq!(recipient["task_edited_files"], json!({ROOT: ["a"]}));
        Ok(())
    })
}

#[test]
fn a_truthy_scalar_dirty_entry_refuses_without_settling() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let probe = scripted(&[("a.rs", Fingerprint::Absent)]);
        let seeded = merged(
            pending("a.rs", record(None, 1.0)),
            json!({"session_dirty_file_checkouts": {CHECKOUT: 1}}),
        );
        refuses_unadopted(&client, &pool, &probe, seeded).await
    })
}

#[test]
fn an_unhashable_dirty_member_refuses_without_settling() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let probe = scripted(&[("a.rs", Fingerprint::Absent)]);
        let seeded = merged(
            pending("a.rs", record(None, 1.0)),
            json!({"session_dirty_file_checkouts": {CHECKOUT: ["a.rs", {"x.rs": 1}]}}),
        );
        refuses_unadopted(&client, &pool, &probe, seeded).await
    })
}

#[test]
fn another_tasks_listed_root_starts_refuse_without_settling() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let probe = scripted(&[("a.rs", Fingerprint::Absent)]);
        let seeded = merged(
            pending("a.rs", record(None, 1.0)),
            json!({"task_live_edit_starts": {CHILD: {CHECKOUT: ["x.rs"]}}}),
        );
        refuses_unadopted(&client, &pool, &probe, seeded).await
    })
}

#[test]
fn another_tasks_empty_listable_starts_are_dropped() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let seeded = merged(
            pending("a.rs", record(None, 1.0)),
            json!({"task_live_edit_starts": {CHILD: []}}),
        );
        let recipient = adopted(&client, &pool, seeded).await?;
        assert_eq!(
            recipient["task_live_edit_starts"],
            json!({ROOT: {CHECKOUT: {"a.rs": 1.0}}})
        );
        Ok(())
    })
}

#[test]
fn a_null_own_live_start_entry_refuses_without_settling() -> Result<()> {
    with_hand_offs(async |client, pool| {
        let probe = scripted(&[("a.rs", Fingerprint::Absent)]);
        let seeded = merged(
            pending("a.rs", record(None, 1.0)),
            json!({"task_live_edit_starts": {ROOT: null}}),
        );
        refuses_unadopted(&client, &pool, &probe, seeded).await
    })
}

/// An adoptable `a.rs` beside `extra`, a stored ledger shape Python's attribution raises on or
/// rewrites as `str()` text, is refused and changes no row. Refusing where Python stringifies
/// is a deliberate difference: it keeps the attribution without imitating Python's repr.
fn refuses_ledger(extra: Value) -> Result<()> {
    with_hand_offs(async move |client, pool| {
        let probe = scripted(&[("a.rs", Fingerprint::Absent)]);
        let seeded = merged(pending("a.rs", record(None, 1.0)), extra);
        refuses_unadopted(&client, &pool, &probe, seeded).await
    })
}

#[test]
fn another_tasks_live_checkout_array_member_refuses_without_settling() -> Result<()> {
    refuses_ledger(json!({"task_edited_file_checkouts": {CHILD: {CHECKOUT: ["x.rs", ["y.rs"]]}}}))
}

#[test]
fn another_tasks_live_checkout_object_member_refuses_without_settling() -> Result<()> {
    refuses_ledger(
        json!({"task_edited_file_checkouts": {CHILD: {CHECKOUT: ["x.rs", {"y.rs": 1}]}}}),
    )
}

#[test]
fn a_non_string_edited_file_member_refuses_without_settling() -> Result<()> {
    refuses_ledger(json!({"task_edited_files": {ROOT: ["k.rs", 5]}}))
}

#[test]
fn a_scalar_edited_files_entry_refuses_without_settling() -> Result<()> {
    refuses_ledger(json!({"task_edited_files": {ROOT: 5}}))
}

#[test]
fn a_non_string_live_checkout_member_refuses_without_settling() -> Result<()> {
    refuses_ledger(json!({"task_edited_file_checkouts": {ROOT: {CHECKOUT: ["k.rs", 5]}}}))
}

#[test]
fn a_non_string_checkout_history_member_refuses_without_settling() -> Result<()> {
    refuses_ledger(json!({"task_edited_file_checkouts_history": {ROOT: {CHECKOUT: [{"y.rs": 1}]}}}))
}
