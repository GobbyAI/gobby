//! Restore a validated local backup through the hub's write fence.

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use clap::Args;
use gobby_core::{
    bootstrap::{RunMode, read_hub_database_bootstrap_file, runtime_bootstrap_path},
    deployment::deployment_token,
    machine::read_machine_id_from_home,
    postgres_pool::{Pool, PoolSettings},
    write_fence::WriteFence,
};
use gobby_memory::PreparedMemoryRestore;
use tokio::time::timeout;

use super::Caller;
use crate::{
    lease::{APPLICATION_PREFIX, ActiveDaemonLease},
    logging::raw_stderr,
};

const PROBE_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, Args)]
pub struct Options {
    #[arg(long)]
    input: PathBuf,
}

pub fn run(options: Options, _caller: Caller) -> i32 {
    match restore(options) {
        Ok(count) => {
            println!("{count}");
            0
        }
        Err(error) => {
            raw_stderr(&format!("Error: {error}"));
            1
        }
    }
}

fn restore(options: Options) -> Result<usize> {
    ensure!(
        options.input.is_absolute() && options.input.is_file(),
        "Memory restore requires an absolute path to a backup file"
    );
    let backup = PreparedMemoryRestore::read(&options.input)?;
    let home = gobby_core::gobby_home().context("the Gobby home cannot be found")?;
    let bootstrap = read_hub_database_bootstrap_file(&runtime_bootstrap_path(&home))
        .ok()
        .flatten()
        .context("the local hub bootstrap could not be read")?;
    ensure!(
        bootstrap.mode != RunMode::Node,
        "memory restore requires the local hub"
    );
    let url = bootstrap
        .database_url
        .context("bootstrap.yaml has no database_url")?;
    let machine =
        read_machine_id_from_home(&home).context("the machine identity could not be read")?;
    let deployment = deployment_token(&home);
    let pool = Arc::new(
        Pool::build(
            &url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-memory-restore".into(),
                acquire_timeout: PROBE_LIMIT,
            },
        )
        .map_err(|_| anyhow::anyhow!("the local hub pool could not be opened"))?,
    );
    let mut lease =
        ActiveDaemonLease::new(Arc::clone(&pool), &machine, &deployment, bootstrap.mode)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            let fence = if lease.owner().await?.is_none() && lease.try_acquire().await? {
                lease
                    .write_fence()
                    .context("the restore lease has no write fence")?
            } else {
                observe_fence(&lease, &pool, &machine, &deployment).await?
            };
            pool.rebind_fence(fence);
            let result = backup.apply(pool).await;
            // The dedicated session closes even if PostgreSQL refuses explicit unlock.
            let _ = lease.release().await;
            Ok(result?)
        })
}

async fn observe_fence(
    lease: &ActiveDaemonLease,
    pool: &Pool,
    machine: &str,
    deployment: &str,
) -> Result<WriteFence> {
    let prefix = format!("{APPLICATION_PREFIX}{machine}:");
    let owner = lease
        .owner()
        .await?
        .filter(|owner| owner.application_name.starts_with(&prefix))
        .context("the hub lease has no active local owner")?;
    let epoch: i64 = timeout(PROBE_LIMIT, async {
        let connection = pool.get().await?;
        let row = connection
            .query_opt(
                "SELECT fencing_epoch FROM deployment_runtime WHERE deployment_token = $1",
                &[&deployment],
            )
            .await?
            .context("the active hub lease has no deployment epoch")?;
        anyhow::Ok(row.try_get(0)?)
    })
    .await??;
    ensure!(
        lease.owner().await?.is_some_and(|current| {
            current.pid == owner.pid && current.application_name == owner.application_name
        }),
        "the local hub lease changed while preparing memory restore"
    );
    Ok(WriteFence::new(deployment, epoch))
}
