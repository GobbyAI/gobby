//! Local read-only fallback for the operator pipeline catalog.

use std::io::{self, Write};
use std::time::Duration;

use clap::Args;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_pipelines::http::row_json;
use gobby_pipelines::store::PipelineStore;
use serde_json::{Value, json};
use uuid::Uuid;

const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Debug, Args)]
pub struct Options {
    #[arg(long)]
    project_id: Option<Uuid>,
}

pub fn run(options: Options) -> i32 {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .and_then(|runtime| {
            runtime.block_on(async {
                tokio::time::timeout(DEADLINE, read_catalog(options.project_id))
                    .await
                    .ok()
                    .flatten()
            })
        });
    let Some(definitions) = result else {
        let _ = writeln!(
            io::stderr().lock(),
            "Could not read the installed pipeline catalog."
        );
        return 1;
    };
    let mut stdout = io::stdout().lock();
    i32::from(
        serde_json::to_writer(&mut stdout, &json!({"definitions": definitions})).is_err()
            || stdout
                .write_all(b"\n")
                .and_then(|()| stdout.flush())
                .is_err(),
    )
}

async fn read_catalog(project_id: Option<Uuid>) -> Option<Vec<Value>> {
    let home = gobby_core::gobby_home().ok()?;
    let database_url = super::content_sync::database_url(&home).ok()?;
    let pool = Pool::build(
        &database_url,
        PoolSettings {
            max_size: 1,
            application_name: "gobby-gdaemon-pipeline-catalog".into(),
            acquire_timeout: DEADLINE,
        },
    )
    .ok()?;
    PipelineStore::new(pool)
        .list_local_catalog(project_id)
        .await
        .ok()
        .map(|rows| rows.into_iter().map(row_json).collect())
}
