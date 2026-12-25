//! The dormant `gobby-tasks-ops` `land_commit` (`mcp_proxy/tools/tasks/_landing.py:172-233`).

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Arguments, Fragment, OPS_DESCRIPTION, OPS_SERVER, Slot, raised, recorded, tool};
use crate::commits::{CommitError, MACHINE_MISMATCH, Verified, session_provenance, verified};
use crate::landing::{LandCandidateServices, LandRequest, land_commit, unavailable};

const TOOL: &str = "land_commit";

recorded!(LandCommit, LAND_COMMIT_SCHEMA);

const LAND_COMMIT_DESCRIPTION: &str = "Land a linked full commit SHA with the land_tasks capability and declared task scope. Selected task_land rules decide required attestations and review. Each attempt records its admission snapshot; later policy or evidence changes apply to later attempts. A landing freeze refuses new landings; an already-landed candidate still reports landed. Disjoint integration changes land as a merge; paths the integration tip also changed and merge conflicts escalate the task to its escalation route. Unlanded candidates never block.";
const LAND_COMMIT_BRIEF: &str = "Land a linked full commit SHA with the land_tasks capability and declared task scope. Requires: t...";
const LAND_COMMIT_SCHEMA: &str = r#"{"type":"object","properties":{"task_id":{"type":"string","description":"Task reference, <project>#N, or UUID; foreign tasks require authority"},"commit_sha":{"type":"string","description":"Full 40-character candidate SHA"}},"required":["task_id","commit_sha"]}"#;

pub(super) fn fragment(pool: Arc<Pool>, services: LandCandidateServices) -> Fragment {
    Fragment {
        slot: Slot::OpsLanding,
        family: Box::new(Candidate {
            pool,
            services: Arc::new(services),
        }),
    }
}

struct Candidate {
    pool: Arc<Pool>,
    services: Arc<LandCandidateServices>,
}

impl ToolFamily for Candidate {
    fn server(&self) -> ToolServer {
        let services = Arc::clone(&self.services);
        let land = tool::<LandCommit, _, _>(
            &self.pool,
            TOOL,
            LAND_COMMIT_DESCRIPTION,
            LAND_COMMIT_BRIEF,
            move |pool, context, arguments| land(pool, Arc::clone(&services), context, arguments),
        );
        ToolServer::new(OPS_SERVER, OPS_DESCRIPTION, vec![land])
    }
}

async fn land(
    pool: Arc<Pool>,
    services: Arc<LandCandidateServices>,
    context: ToolContext,
    arguments: Arguments<LandCommit>,
) -> Result<Value, ToolError> {
    let Ok(Verified::Session { session, project }) = verified(&context, TOOL) else {
        return Ok(json!({"landed": false, "error": "session_required"}));
    };
    let client = pool.get().await.map_err(unavailable)?;
    // A session of another machine is the landing's to refuse, as one without authority.
    match session_provenance(&client, &context, session, project, TOOL).await {
        Ok(_)
        | Err(CommitError::Refused {
            code: MACHINE_MISMATCH,
            ..
        }) => {}
        Err(CommitError::Refused { message, .. }) => {
            return Ok(json!({"landed": false, "error": message}));
        }
        Err(error) => return Err(unavailable(error)),
    }
    drop(client);
    let request = LandRequest {
        session: Uuid::parse_str(session).map_err(raised)?,
        project: Uuid::parse_str(project).map_err(raised)?,
        task: arguments.str("task_id").unwrap_or_default().to_owned(),
        commit: arguments.str("commit_sha").unwrap_or_default().to_owned(),
    };
    land_commit(&pool, &services, request).await
}
