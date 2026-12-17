//! The production purge ports for a hub with no external store to clean.
//!
//! Native purge completes only when code indexing is off, no Qdrant URL or FalkorDB password
//! is configured, and the project owns no memories, project tools or cron jobs. Python cleans
//! each of those through a service this process cannot reach (src/gobby/projects/purge.py,
//! src/gobby/runner_init/project_purge.py). Any other project gets no maintenance authority,
//! so the purge refuses after its not-found and protected checks and before the soft delete.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{PurgeCleanup, PurgeGrants, PurgeLease};

const EXTERNAL_DATA: &str = "Project purge needs cleanup the native hub cannot perform";
const OWNED_MEMORIES: &str = "SELECT EXISTS (SELECT 1 FROM memories WHERE project_id = $1)";
const OWNED_TOOLS: &str = "SELECT EXISTS (SELECT 1 FROM tools \
     JOIN mcp_servers ON mcp_servers.id = tools.mcp_server_id \
     WHERE mcp_servers.project_id = $1)";
const OWNED_JOBS: &str = "SELECT EXISTS (SELECT 1 FROM cron_jobs WHERE project_id = $1)";

/// Whether the published configuration names no store native purge cannot clean. A missing key
/// counts as configured.
fn stores_absent(values: &Map<String, Value>) -> bool {
    let unset = |key: &str| match values.get(key) {
        Some(Value::Null) => true,
        Some(Value::String(value)) => value.is_empty(),
        _ => false,
    };
    values.get("code_index.enabled") == Some(&Value::Bool(false))
        && values.get("databases.qdrant.url") == Some(&Value::Null)
        && unset("databases.falkordb.password")
}

async fn owns(pool: &Pool, project: Uuid, queries: &[&str]) -> Result<bool, TransactionError> {
    pool.transaction(None, async |tx| {
        for query in queries {
            if tx
                .query_one(query, &[&project])
                .await?
                .try_get::<_, bool>(0)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    })
    .await
}

/// Maintenance authority for one project, issued only when nothing outside the hub holds its
/// data. An id that names no project is admitted, so the purge answers its own not-found.
pub(super) async fn admit(
    pool: &Pool,
    values: &Map<String, Value>,
    project: Option<Uuid>,
) -> Option<HubGrants> {
    if !stores_absent(values) {
        return None;
    }
    match project {
        None => Some(HubGrants),
        Some(project) => matches!(
            owns(pool, project, &[OWNED_MEMORIES, OWNED_TOOLS, OWNED_JOBS]).await,
            Ok(false)
        )
        .then_some(HubGrants),
    }
}

/// Cleanup that re-checks, under the purge's own steps, that no external data appeared after
/// admission.
pub(super) struct HubCleanup {
    pub(super) pool: Arc<Pool>,
}

impl HubCleanup {
    async fn refuse_owned(&self, project: Uuid, queries: &[&str]) -> Result<(), &'static str> {
        match owns(&self.pool, project, queries).await {
            Ok(false) => Ok(()),
            Ok(true) => Err(EXTERNAL_DATA),
            Err(_) => Err("Project purge could not read hub state"),
        }
    }
}

impl PurgeCleanup for HubCleanup {
    async fn prepare(&self, project: Uuid) -> Result<(), &'static str> {
        self.refuse_owned(project, &[OWNED_TOOLS]).await
    }

    async fn drain_project_jobs(&self, project: Uuid, _: Duration) -> Result<(), &'static str> {
        self.refuse_owned(project, &[OWNED_JOBS]).await
    }

    async fn clear_vectors(&self, _: Uuid, memory_ids: &[String]) -> Result<(), &'static str> {
        if memory_ids.is_empty() {
            Ok(())
        } else {
            Err(EXTERNAL_DATA)
        }
    }

    async fn clear_graph(&self, _: Uuid) -> Result<(), &'static str> {
        Ok(())
    }
}

/// Grants for a hub whose code index is off: there is no index to invalidate.
pub(super) struct HubGrants;

pub(super) struct HubLease;

impl PurgeGrants for HubGrants {
    type Lease = HubLease;

    async fn issue(&self, _: Uuid) -> Result<HubLease, &'static str> {
        Ok(HubLease)
    }
}

impl PurgeLease for HubLease {
    async fn invalidate_code(&self) -> Result<(), &'static str> {
        Ok(())
    }

    async fn revoke(self) -> Result<(), &'static str> {
        Ok(())
    }
}
