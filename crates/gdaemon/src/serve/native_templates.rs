//! Startup publication of embedded templates by the native owner.

use std::path::Path;
use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_runtime::secrets::SecretStore;
use gobby_templates::sync::startup::{
    StartupIssue, sync_embedded_startup_content_with_extractor,
    sync_no_worker_startup_content_with_extractor,
};
use gobby_workflows::condition::regex_specs::cap_patterns;

use crate::mcp::registry::templates::reconcile_startup;
use crate::startup::sequence::{AfterAdmissionStep, ContentStep, NativeContentSteps};

use super::native_reload::WorkflowReload;

pub(super) fn worker_landed_importer(importer: WorkflowReload) -> ContentStep {
    Box::new(move || {
        let importer = importer.clone();
        Box::pin(async move { importer.import_startup().await })
    })
}

pub(super) fn worker_template_publisher(pool: &Arc<Pool>) -> NativeContentSteps {
    let pool = Arc::clone(pool);
    NativeContentSteps(vec![Box::new(move || {
        let pool = Arc::clone(&pool);
        let shared_root = crate::startup::progress::shared()
            .install_dir()
            .map(|dir| Path::new(&dir).join("shared"));
        Box::pin(async move {
            log_issues(
                sync_embedded_startup_content_with_extractor(
                    &pool,
                    shared_root.as_deref(),
                    cap_patterns,
                )
                .await,
            );
            Ok(())
        })
    })])
}

pub(super) fn no_worker_template_publisher(
    pool: &Arc<Pool>,
    home: &Path,
    published: Option<fn() -> anyhow::Result<()>>,
    landed: Option<WorkflowReload>,
    imported: Option<fn() -> anyhow::Result<()>>,
) -> AfterAdmissionStep {
    let pool = Arc::clone(pool);
    let home = home.to_path_buf();
    AfterAdmissionStep(Arc::new(move |_admitted| {
        // Admission has already rebound this pool to the lifetime's fence.
        let capture = pool.capture_fence();
        let pool = Arc::clone(&pool);
        let home = home.clone();
        let landed = landed.clone();
        Box::pin(async move {
            log_issues(
                sync_no_worker_startup_content_with_extractor(
                    &pool,
                    capture.clone(),
                    &home,
                    cap_patterns,
                )
                .await,
            );
            let secrets = SecretStore::new(Arc::clone(&pool), home);
            capture
                .clone()
                .scope(reconcile_startup(&pool, &secrets))
                .await;
            if let Some(published) = published {
                published()?;
            }
            if let Some(landed) = landed {
                capture.scope(landed.import_startup()).await?;
                if let Some(imported) = imported {
                    imported()?;
                }
            }
            Ok(())
        })
    }))
}

fn log_issues(issues: Vec<StartupIssue>) {
    for issue in issues {
        tracing::warn!(
            target: "gobby.templates",
            kind = issue.kind,
            error = %issue.message,
            "Native startup publication failed"
        );
    }
}
