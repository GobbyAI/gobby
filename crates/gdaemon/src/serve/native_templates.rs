//! Startup publication of embedded templates for the native worker.

use std::path::Path;
use std::sync::Arc;

use crate::startup::sequence::NativeContentSteps;

pub(super) fn worker_template_publisher(
    pool: &Arc<gobby_core::postgres_pool::Pool>,
) -> NativeContentSteps {
    let pool = Arc::clone(pool);
    NativeContentSteps(vec![Box::new(move || {
        let pool = Arc::clone(&pool);
        let shared_root = crate::startup::progress::shared()
            .install_dir()
            .map(|dir| Path::new(&dir).join("shared"));
        Box::pin(async move {
            for issue in gobby_templates::sync::startup::sync_embedded_startup_content(
                &pool,
                shared_root.as_deref(),
            )
            .await
            {
                tracing::warn!(
                    target: "gobby.templates",
                    kind = issue.kind,
                    error = %issue.message,
                    "Native startup publication failed"
                );
            }
            Ok(())
        })
    })])
}
