//! The local hub reader for the Tasks backup command.

use std::path::PathBuf;

use clap::Args;
use gobby_core::postgres_pool::Pool;
use gobby_tasks::write::backup::backup_to_path;
use uuid::Uuid;

use super::Caller;
use super::content_sync::{database_url, open_hub};
use crate::logging::raw_stderr;

#[derive(Debug, Args)]
pub struct Options {
    #[arg(long)]
    output: PathBuf,
    #[arg(long)]
    project_id: Option<Uuid>,
}

pub fn run(options: Options, _caller: Caller) -> i32 {
    if !options.output.is_absolute() {
        raw_stderr("Error: --output must be an absolute path.");
        return 2;
    }
    match backup(options) {
        Ok(count) => {
            println!("{count}");
            0
        }
        Err(reason) => {
            raw_stderr(&format!("Error: {reason}"));
            1
        }
    }
}

fn backup(options: Options) -> Result<u64, String> {
    let home = gobby_core::gobby_home().map_err(|_| "the Gobby home cannot be found")?;
    let url = database_url(&home)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "the runtime could not start")?;
    runtime.block_on(async {
        let pool = open_hub(&url).await?;
        if tasks_disabled(&pool).await {
            return Err("gobby-tasks is disabled in configuration".into());
        }
        backup_to_path(&pool, options.project_id, &options.output)
            .await
            .map_err(|_| "could not write the task backup".into())
    })
}

async fn tasks_disabled(pool: &Pool) -> bool {
    // The CLI checks desired config even with the daemon stopped. An unreadable
    // override leaves the command available, as the Python group does.
    let Ok(client) = pool.get().await else {
        return false;
    };
    let row = client
        .query_opt(
            "SELECT value FROM config_store WHERE key = 'gobby-tasks.enabled' AND NOT is_secret",
            &[],
        )
        .await
        .ok()
        .flatten();
    let enabled = row
        .and_then(|row| row.try_get::<_, String>(0).ok())
        .and_then(|value| serde_json::from_str::<bool>(&value).ok());
    enabled == Some(false)
}
