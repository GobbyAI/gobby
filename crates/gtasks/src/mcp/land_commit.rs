//! The dormant `gobby-tasks-ops` `land_commit` (`mcp_proxy/tools/tasks/_landing.py:172-233`).

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Arguments, Fragment, OPS_DESCRIPTION, OPS_SERVER, Slot, raised, recorded, tool};
use crate::commits::{Verified, verified};
use crate::landing::{LandCandidateServices, LandRequest, land_commit};

const TOOL: &str = "land_commit";

recorded!(LandCommit, LAND_COMMIT_SCHEMA);

const LAND_COMMIT_DESCRIPTION: &str = "";
const LAND_COMMIT_BRIEF: &str = "";
const LAND_COMMIT_SCHEMA: &str = r#"{"type":"object","properties":{}}"#;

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
        return Ok(json!({"landed": false, "error": "not_implemented"}));
    };
    let request = LandRequest {
        session: Uuid::parse_str(session).map_err(raised)?,
        project: Uuid::parse_str(project).map_err(raised)?,
        task: arguments.str("task_id").unwrap_or_default().to_owned(),
        commit: arguments.str("commit_sha").unwrap_or_default().to_owned(),
    };
    Ok(land_commit(&pool, &services, request).await)
}
