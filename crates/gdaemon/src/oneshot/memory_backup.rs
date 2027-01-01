//! Read the local hub and write the caller's memory backup.

use std::path::PathBuf;

use clap::Args;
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

fn backup(options: Options) -> Result<usize, String> {
    let home = gobby_core::gobby_home().map_err(|_| "the Gobby home cannot be found")?;
    let url = database_url(&home)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "the runtime could not start")?;
    runtime.block_on(async {
        let pool = open_hub(&url).await?;
        gobby_memory::backup_to_path(&pool, &options.output, options.project_id)
            .await
            .map_err(|error| error.to_string())
    })
}
