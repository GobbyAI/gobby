use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_pipelines::executor::{BoxFuture, ProjectContext};
use gobby_sessions::git_views::CheckoutRead;
use uuid::Uuid;

use crate::front_door::sessions::PoolCheckoutRead;

/// Resolves the checkout on the machine that owns this pipeline runtime.
pub struct PipelineProjectContext {
    checkouts: PoolCheckoutRead,
    machine_id: Uuid,
}

impl PipelineProjectContext {
    pub fn new(pool: Arc<Pool>, machine_id: Uuid) -> Self {
        Self {
            checkouts: PoolCheckoutRead::new(pool),
            machine_id,
        }
    }
}

impl ProjectContext for PipelineProjectContext {
    fn project_path(&self, project_id: Uuid) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move {
            self.checkouts
                .primary_checkout(project_id, self.machine_id)
                .await
                .ok()??
                .into_os_string()
                .into_string()
                .ok()
        })
    }

    fn current_branch<'a>(&'a self, _project_path: &'a str) -> BoxFuture<'a, Option<String>> {
        #[cfg(unix)]
        return Box::pin(async move {
            let checkout =
                gobby_core::git_checkout::Checkout::open(std::path::Path::new(_project_path))
                    .await
                    .ok()?;
            Some(checkout.current_branch().to_owned())
        });
        #[cfg(not(unix))]
        Box::pin(async { None })
    }
}
