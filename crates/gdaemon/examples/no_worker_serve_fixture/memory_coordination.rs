use std::{path::Path, time::Duration};

use anyhow::{Context, Result};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use gobby_core::{
    admission::{Admission, Caller},
    family::FamilyContext,
};
use gobby_memory::graph::{GraphQueue, maintenance_fixture};
use serde_json::{Value, json};
use tower_service::Service;

const CHECK_INTERVAL: Duration = Duration::from_millis(20);

pub(super) fn observe(context: FamilyContext) {
    tokio::spawn(async move {
        if let Err(error) = supervise(&context).await {
            let _ = publish("memory-coordination-error", &json!(error.to_string())).await;
        }
    });
}

async fn supervise(context: &FamilyContext) -> Result<()> {
    let queue = GraphQueue::from_context(context).context("start the graph queue fixture")?;
    let pool = context.serve_pool().context("observe the serve pool")?;
    let mut status_router = maintenance_fixture(context);
    let queue_pass = async {
        while !tokio::fs::try_exists("memory-queue-start").await? {
            tokio::time::sleep(CHECK_INTERVAL).await;
        }
        let processed = queue.run_once().await.map_err(anyhow::Error::msg)?;
        publish("memory-queue-result", &json!(processed)).await
    };
    let observe_status = async {
        let mut previous = Value::Null;
        let mut previous_pool = Value::Null;
        while !tokio::fs::try_exists("memory-observer-stop").await? {
            let request = Request::get("/api/memories/graph/rebuild/status")
                .extension(Admission::Admitted(Caller::BreakGlass))
                .body(Body::empty())?;
            let response = status_router.as_service().call(request).await?;
            anyhow::ensure!(
                response.status() == StatusCode::OK,
                "read fixture job status"
            );
            let snapshot: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
            if snapshot != previous {
                publish("memory-job-status", &snapshot).await?;
                previous = snapshot;
            }
            let status = pool.status();
            let checked_out = status.size.saturating_sub(status.available);
            let snapshot = json!({
                "max_size": status.max_size,
                "checked_out": checked_out,
                "spare": status.max_size.saturating_sub(checked_out),
                "waiting": status.waiting,
                "config_revision": context.config_epoch().revision,
            });
            if snapshot != previous_pool {
                publish("memory-pool-status", &snapshot).await?;
                previous_pool = snapshot;
            }
            tokio::time::sleep(CHECK_INTERVAL).await;
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(60), async {
        tokio::try_join!(queue_pass, observe_status).map(|_| ())
    })
    .await?
}

async fn publish(name: &str, value: &Value) -> Result<()> {
    let path = Path::new(name);
    let temporary = path.with_extension("tmp");
    tokio::fs::write(&temporary, serde_json::to_vec(value)?).await?;
    tokio::fs::rename(temporary, path).await?;
    Ok(())
}
