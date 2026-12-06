use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use tokio_postgres::{Client, NoTls};

pub const PROJECT: &str = "10000000-0000-0000-0000-000000000001";
pub const FOREIGN_PROJECT: &str = "10000000-0000-0000-0000-000000000002";
pub const ROOT: &str = "20000000-0000-0000-0000-000000000001";
pub const CHILD: &str = "20000000-0000-0000-0000-000000000002";
pub const BLOCKED: &str = "20000000-0000-0000-0000-000000000003";
pub const BLOCKED_CHILD: &str = "20000000-0000-0000-0000-000000000004";
pub const BLOCKER: &str = "20000000-0000-0000-0000-000000000005";
pub const FOREIGN: &str = "20000000-0000-0000-0000-000000000006";

#[allow(dead_code)] // Integration targets compile this module independently.
pub fn with_database(test: impl AsyncFnOnce(Client) -> Result<()>) -> Result<()> {
    with_database_url(async move |client, _url| test(client).await)
}

pub fn with_database_url(test: impl AsyncFnOnce(Client, String) -> Result<()>) -> Result<()> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
            let connection = tokio::spawn(connection);
            seed(&client).await?;
            let result = test(client, database.url().to_owned()).await;
            connection.await??;
            result
        });
    database.teardown()?;
    result
}

async fn seed(client: &Client) -> Result<()> {
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'seed-primary'),
                ($2::text::uuid, 'seed-other')",
            &[&PROJECT, &FOREIGN_PROJECT],
        )
        .await?;
    let rows = [
        (ROOT, PROJECT, None, "fox trail", 2, 1, "1"),
        (CHILD, PROJECT, Some(ROOT), "child", 1, 2, "1.2"),
        (BLOCKED, PROJECT, None, "blocked root", 2, 3, "3"),
        (
            BLOCKED_CHILD,
            PROJECT,
            Some(BLOCKED),
            "blocked descendant",
            1,
            4,
            "3.4",
        ),
        (BLOCKER, PROJECT, None, "waiting prerequisite", 3, 5, "5"),
        (FOREIGN, FOREIGN_PROJECT, None, "fox fox fox", 1, 1, "1"),
    ];
    for (id, project, parent, title, priority, seq, path) in rows {
        client
            .execute(
                "INSERT INTO tasks
                    (id, project_id, parent_task_id, title, priority, seq_num, path_cache,
                     created_at, updated_at)
                 VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4, $5, $6::integer, $7,
                    TIMESTAMPTZ '2026-01-01 00:00:00+00' + $6::integer * INTERVAL '1 second',
                    TIMESTAMPTZ '2026-01-01 00:00:00+00' + $6::integer * INTERVAL '1 second')",
                &[&id, &project, &parent, &title, &priority, &seq, &path],
            )
            .await?;
    }
    add_edge(client, BLOCKED, BLOCKER).await?;
    Ok(())
}

pub async fn add_edge(client: &Client, task: &str, blocker: &str) -> Result<()> {
    client
        .execute(
            "INSERT INTO task_dependencies (task_id, depends_on, dep_type)
             VALUES ($1::text::uuid, $2::text::uuid, 'blocks')",
            &[&task, &blocker],
        )
        .await?;
    Ok(())
}
