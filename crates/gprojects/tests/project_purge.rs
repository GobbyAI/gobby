//! Hard purge runs directly against an isolated hub, with downstream ports injected.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use gobby_core::postgres_pool::Pool;
use gobby_projects::projects::purge::{PurgeCleanup, PurgeGrants, PurgeLease, PurgeOutcome, purge};
use serde_json::{Value, json};
use uuid::Uuid;

use super::attachment_upload::{MACHINE, PROJECT, database, json_response};

const PERSONAL: &str = "00000000-0000-0000-0000-000000060887";
const TERMINAL: &str = "cd78ae22-8215-4cf8-8c58-26e99052b3e3";

struct Ports {
    pool: Arc<Pool>,
    calls: Arc<Mutex<Vec<&'static str>>>,
    prepare_fails: bool,
    code_fails: bool,
    late_terminal: bool,
}

impl Ports {
    fn new(pool: Arc<Pool>) -> Self {
        Self {
            pool,
            calls: Arc::new(Mutex::new(Vec::new())),
            prepare_fails: false,
            code_fails: false,
            late_terminal: false,
        }
    }

    fn call(&self, project: Uuid, step: &'static str) {
        assert_eq!(project, PROJECT.parse::<Uuid>().unwrap());
        self.calls.lock().unwrap().push(step);
    }

    async fn request(&self, project: &str, grants: bool) -> (StatusCode, Value) {
        let outcome = purge(&self.pool, project, self, grants.then_some(self)).await;
        json_response(PurgeOutcome::response(Some(outcome))).await
    }
}

impl PurgeCleanup for Ports {
    async fn prepare(&self, project: Uuid) -> Result<(), &'static str> {
        self.call(project, "prepare");
        assert_eq!(project_deleted(&self.pool).await, Some(true));
        if self.prepare_fails {
            return Err("Projection cleanup is unavailable");
        }
        Ok(())
    }

    async fn drain_project_jobs(
        &self,
        project: Uuid,
        _timeout: Duration,
    ) -> Result<(), &'static str> {
        self.call(project, "drain");
        Ok(())
    }

    async fn clear_vectors(
        &self,
        project: Uuid,
        memory_ids: &[String],
    ) -> Result<(), &'static str> {
        self.call(project, "vectors");
        if self.late_terminal {
            assert_eq!(memory_ids.len(), 101);
        }
        Ok(())
    }

    async fn clear_graph(&self, project: Uuid) -> Result<(), &'static str> {
        self.call(project, "graph");
        if self.late_terminal {
            seed_terminal(&self.pool).await;
        }
        Ok(())
    }
}

struct Lease {
    pool: Arc<Pool>,
    code_fails: bool,
    calls: Arc<Mutex<Vec<&'static str>>>,
}

impl PurgeGrants for Ports {
    type Lease = Lease;

    async fn issue(&self, project: Uuid) -> Result<Self::Lease, &'static str> {
        self.call(project, "issue");
        Ok(Lease {
            pool: Arc::clone(&self.pool),
            code_fails: self.code_fails,
            calls: Arc::clone(&self.calls),
        })
    }
}

impl PurgeLease for Lease {
    async fn invalidate_code(&self) -> Result<(), &'static str> {
        assert_eq!(project_deleted(&self.pool).await, Some(true));
        self.calls.lock().unwrap().push("code");
        if self.code_fails {
            return Err("Code invalidation failed");
        }
        Ok(())
    }

    async fn revoke(self) -> Result<(), &'static str> {
        self.calls.lock().unwrap().push("revoke");
        Ok(())
    }
}

async fn project_deleted(pool: &Pool) -> Option<bool> {
    pool.get()
        .await
        .unwrap()
        .query_opt(
            "SELECT deleted_at IS NOT NULL FROM projects WHERE id = $1::text::uuid",
            &[&PROJECT],
        )
        .await
        .unwrap()
        .map(|row| row.get(0))
}

async fn seed_terminal(pool: &Pool) {
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id)
             VALUES ($1::text::uuid, 'native', 'gobby', 'pending', $1::text,
                     $2::text::uuid, $3::text::uuid)",
            &[&TERMINAL, &MACHINE, &PROJECT],
        )
        .await
        .unwrap();
}

async fn execute(pool: &Pool, sql: &str) {
    pool.get().await.unwrap().batch_execute(sql).await.unwrap();
}

async fn count(pool: &Pool, sql: &str) -> i64 {
    pool.get()
        .await
        .unwrap()
        .query_one(sql, &[])
        .await
        .unwrap()
        .get(0)
}

fn failed(message: &str) -> (StatusCode, Value) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"detail":{"project_id":PROJECT,"status":"failed","message":message}}),
    )
}

#[tokio::test]
async fn unavailable_matches_python() {
    assert_eq!(
        json_response(PurgeOutcome::response(None)).await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail":"Project purge service is unavailable"})
        ),
    );
}

#[tokio::test]
async fn lifecycle_guards_hold() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let ports = Ports::new(Arc::clone(&pool));
    let unknown = "11737329-c197-4c82-9fb7-cbaec8425d5e";
    assert_eq!(
        ports.request(unknown, true).await,
        (
            StatusCode::NOT_FOUND,
            json!({"detail":{"project_id":unknown,"status":"not_found","message":"Project not found"}})
        ),
    );
    assert_eq!(
        ports.request(PERSONAL, true).await,
        (
            StatusCode::FORBIDDEN,
            json!({"detail":{"project_id":PERSONAL,"status":"protected","message":"Project '_personal' is protected"}})
        ),
    );
    assert_eq!(
        ports.request(PROJECT, false).await,
        failed("Project purge maintenance authority is unavailable"),
    );
    assert_eq!(project_deleted(&pool).await, Some(false));
    seed_terminal(&pool).await;
    assert_eq!(
        ports.request(PROJECT, true).await,
        failed("Project still has active terminals"),
    );
    assert_eq!(project_deleted(&pool).await, Some(true));
    assert!(ports.calls.lock().unwrap().is_empty());
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM projects WHERE name = '_personal' AND deleted_at IS NULL"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn cleanup_failure_and_code_revoke_preserve_retry() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let mut ports = Ports::new(Arc::clone(&pool));
    ports.prepare_fails = true;
    assert_eq!(
        ports.request(PROJECT, true).await,
        failed("Projection cleanup is unavailable")
    );
    assert_eq!(project_deleted(&pool).await, Some(true));
    assert_eq!(*ports.calls.lock().unwrap(), ["prepare"]);

    ports.calls.lock().unwrap().clear();
    ports.prepare_fails = false;
    ports.code_fails = true;
    assert_eq!(
        ports.request(PROJECT, true).await,
        failed("Code invalidation failed")
    );
    assert_eq!(
        *ports.calls.lock().unwrap(),
        ["prepare", "drain", "issue", "code", "revoke"]
    );
    assert_eq!(project_deleted(&pool).await, Some(true));

    ports.calls.lock().unwrap().clear();
    ports.code_fails = false;
    assert_eq!(
        ports.request(PROJECT, true).await,
        (
            StatusCode::OK,
            json!({"project_id":PROJECT,"status":"purged","message":"Project purge completed"})
        ),
    );
    assert_eq!(
        *ports.calls.lock().unwrap(),
        [
            "prepare", "drain", "issue", "code", "revoke", "vectors", "graph"
        ]
    );
    assert_eq!(project_deleted(&pool).await, None);
}

#[tokio::test]
async fn late_terminal_leaves_committed_batches_and_parent_rows() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    execute(
        &pool,
        &format!(
            "INSERT INTO memories (id, project_id, content)
             SELECT gen_random_uuid(), '{PROJECT}', n::text FROM generate_series(1, 101) AS n;"
        ),
    )
    .await;
    let mut ports = Ports::new(Arc::clone(&pool));
    ports.late_terminal = true;
    assert_eq!(
        ports.request(PROJECT, true).await,
        failed("Project still has active terminals")
    );
    assert_eq!(project_deleted(&pool).await, Some(true));
    assert_eq!(count(&pool, "SELECT count(*) FROM terminals").await, 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM memories").await, 0);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM embedding_projection_changes WHERE source_kind = 'memory' AND is_tombstone").await,
        101,
    );
}
