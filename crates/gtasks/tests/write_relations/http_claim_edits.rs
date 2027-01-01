//! `POST /api/tasks/{id}/claim` when the claimant's pending edits change while they are read.
//! Python reads them under its lock and never sees such a change, so the route reads them once
//! more before it refuses.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use axum::http::{Method, StatusCode};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_tasks::CheckoutProbePort;
use gobby_tasks::write::claim_transfer::{
    CheckoutProbe, CheckoutState, Fingerprint, FingerprintRead, HolderEvidence,
};
use serde_json::{Value, json};
use tokio_postgres::Client;

use super::http_validation::{router_with_probe, send};
use super::support::{PROJECT, ROOT};
use super::with_relations;

const MACHINE: &str = "53000000-0000-4000-8000-000000000001";
const SESSION: &str = "53000000-0000-4000-8000-000000000002";
const CHECKOUT: &str = "/synthetic/claim-checkout";

/// Reads every file as `digest-<path>`. Each of its first `changes` reads also records one more
/// pending edit, `later-<read>.rs`, before it answers.
struct Changing {
    client: Arc<Client>,
    changes: usize,
    reads: AtomicUsize,
}

impl CheckoutProbe for Changing {
    fn holder_checkout<'a>(&'a self, _evidence: &'a HolderEvidence) -> BoxFut<'a, CheckoutState> {
        Box::pin(async { CheckoutState::Unresolved })
    }

    fn recipient_checkout<'a>(&'a self, recipient: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async move { (recipient == SESSION).then(|| CHECKOUT.to_owned()) })
    }

    fn recipient_fingerprints<'a>(
        &'a self,
        _root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, FingerprintRead> {
        Box::pin(async move {
            let read = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
            if read <= self.changes {
                record_edit(&self.client, &format!("later-{read}.rs"))
                    .await
                    .expect("record the later edit");
            }
            FingerprintRead::Observed(BTreeMap::from_iter(
                paths
                    .iter()
                    .map(|path| (path.clone(), Fingerprint::Present(format!("digest-{path}")))),
            ))
        })
    }
}

/// Records one pending edit of `path`. It fails rather than waits when a claim holds the row.
async fn record_edit(client: &Client, path: &str) -> Result<()> {
    client.batch_execute("SET lock_timeout = '2s'").await?;
    client
        .execute(
            "UPDATE session_variables SET variables = jsonb_set(
                 jsonb_set(variables, ARRAY['session_unclaimed_edits', $2::text, $3::text], $4),
                 ARRAY['session_dirty_file_checkouts', $2::text],
                 (variables -> 'session_dirty_file_checkouts' -> $2::text) || to_jsonb($3::text))
             WHERE session_id = $1::text::uuid",
            &[
                &SESSION,
                &CHECKOUT,
                &path,
                &json!({"digest": format!("digest-{path}"), "edited_at": 9.5}),
            ],
        )
        .await?;
    Ok(())
}

async fn variables(client: &Client) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )
        .await?
        .get(0))
}

/// A session with one pending edit claims an open task while its ledger changes `changes` times.
async fn claim_while_changing(
    client: Client,
    pool: Pool,
    url: String,
    changes: usize,
) -> Result<(Arc<Client>, Arc<Changing>, StatusCode, Value)> {
    client
        .batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'claim-edits@example.invalid', 'claim edits', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}'::uuid, id FROM owner;
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ('{SESSION}', 'claim-edits', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active');
             INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ('{MACHINE}', '{PROJECT}', '{CHECKOUT}');"
        ))
        .await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
            &[
                &SESSION,
                &json!({
                    "session_unclaimed_edits": {CHECKOUT: {}},
                    "session_dirty_file_checkouts": {CHECKOUT: []},
                }),
            ],
        )
        .await?;
    record_edit(&client, "first.rs").await?;
    let client = Arc::new(client);
    let probe = Arc::new(Changing {
        client: Arc::clone(&client),
        changes,
        reads: AtomicUsize::new(0),
    });
    let mut router = router_with_probe(pool, url, CheckoutProbePort(probe.clone())).await?;
    let (status, body) = send(
        &mut router,
        Method::POST,
        &format!("/api/tasks/{ROOT}/claim"),
        Some(&json!({"session_id": SESSION})),
    )
    .await?;
    Ok((client, probe, status, body))
}

#[test]
fn a_claim_reads_edits_again_after_they_changed_once() -> Result<()> {
    with_relations(async |client, pool, url| {
        let (client, probe, status, body) = claim_while_changing(client, pool, url, 1).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["claimed_by_session_id"], SESSION);
        assert_eq!(probe.reads.load(Ordering::SeqCst), 2);
        let after = variables(&client).await?;
        assert_eq!(after["session_unclaimed_edits"], Value::Null);
        assert_eq!(
            after["task_edited_file_checkouts"][ROOT],
            json!({CHECKOUT: ["first.rs", "later-1.rs"]})
        );
        Ok(())
    })
}

#[test]
fn a_claim_is_refused_when_its_edits_change_again() -> Result<()> {
    with_relations(async |client, pool, url| {
        let (client, probe, status, body) = claim_while_changing(client, pool, url, 2).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["detail"],
            "The session's pending edits changed during the claim. No task or claim changes \
             were saved."
        );
        assert_eq!(probe.reads.load(Ordering::SeqCst), 2);
        let edit = |path: &str| json!({"digest": format!("digest-{path}"), "edited_at": 9.5});
        assert_eq!(
            variables(&client).await?,
            json!({
                "session_unclaimed_edits": {CHECKOUT: {
                    "first.rs": edit("first.rs"),
                    "later-1.rs": edit("later-1.rs"),
                    "later-2.rs": edit("later-2.rs"),
                }},
                "session_dirty_file_checkouts": {
                    CHECKOUT: ["first.rs", "later-1.rs", "later-2.rs"]
                },
            })
        );
        let owner: Option<String> = client
            .query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&ROOT],
            )
            .await?
            .get(0);
        assert_eq!(owner, None);
        Ok(())
    })
}
