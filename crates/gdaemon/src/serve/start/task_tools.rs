//! Bind the selected Tasks MCP writes and close tools to the daemon's startup services.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{Extensions, FramePublisher};
use gobby_core::machine::MachineIdError;
use gobby_core::postgres_pool::Pool;
use gobby_tasks::closure::ClosureEvaluatorPort;
use gobby_tasks::mcp::Fragment;
use uuid::Uuid;

use super::entry::{CLOSE_AND_LANDING_TOOLS, TASK_WRITE_TOOLS};
use crate::front_door::registry::{FAMILIES, activation_plan};
use crate::lifecycle::worker_ops::WorkerOps;
use crate::mcp::routing::ToolKey;

pub(super) struct Selection {
    machine: Option<Uuid>,
    writes: bool,
    close_and_landing: bool,
}

impl Selection {
    pub(super) fn new(
        native_tools: &[ToolKey],
        machine_id: Result<&str, &MachineIdError>,
    ) -> Result<Self> {
        let selected = |tools: &[(&str, &str)]| {
            native_tools
                .iter()
                .any(|key| tools.contains(&(key.server.as_str(), key.tool.as_str())))
        };
        let writes = selected(&TASK_WRITE_TOOLS);
        let close_and_landing = selected(&CLOSE_AND_LANDING_TOOLS);
        let machine = if writes || close_and_landing {
            Some(
                machine_id
                    .map_err(|error| anyhow::anyhow!(error.to_string()))?
                    .parse()
                    .context("invalid machine ID")?,
            )
        } else {
            None
        };
        Ok(Self {
            machine,
            writes,
            close_and_landing,
        })
    }

    pub(super) fn fragments(
        self,
        pool: &Arc<Pool>,
        routes: &BTreeMap<String, RouteBackend>,
        extensions: &mut Extensions,
        publisher: &Arc<dyn FramePublisher>,
        worker: &WorkerOps,
    ) -> Result<(Vec<Fragment>, Vec<Fragment>)> {
        let Some(machine) = self.machine else {
            return Ok((Vec::new(), Vec::new()));
        };
        let hooks = activation_plan(FAMILIES, routes)
            .into_iter()
            .find(|entry| entry.family.name() == gobby_ingress::family::HOOKS_FAMILY)
            .context("native task writes require a configured Hooks family")?;
        crate::closure_evaluator::install(extensions, hooks.backend);
        let evaluator = extensions
            .get::<ClosureEvaluatorPort>()
            .context("native task writes require a configured closure evaluator")?;
        let writes = if self.writes {
            crate::task_candidates::production_write_fragments(
                Arc::clone(pool),
                machine,
                extensions,
                Arc::clone(&evaluator.0),
            )
        } else {
            Vec::new()
        };
        let close_and_landing = if self.close_and_landing {
            crate::mcp::task_close_candidate::production_fragments(
                Arc::clone(pool),
                machine,
                crate::family_start::install_config_channel(extensions),
                Arc::clone(&evaluator.0),
                Arc::clone(publisher),
                extensions.get::<EditTrigger>(),
                worker.clone(),
            )
        } else {
            Vec::new()
        };
        Ok((writes, close_and_landing))
    }
}
