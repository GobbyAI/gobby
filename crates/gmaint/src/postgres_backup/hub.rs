//! The database steps of a backup and a restore.
//!
//! Every allowed target is a container on the loopback interface, so there is no TLS.

use std::time::Duration;

use gobby_core::postgres_pool::quote_identifier;
use tokio_postgres::{Client, Config, NoTls};
use uuid::Uuid;

use super::{Database, Inspection};

pub(crate) const CONNECT_LIMIT: Duration = Duration::from_secs(10);
const EPOCH_CONNECT_LIMIT: Duration = Duration::from_secs(5);

/// The database that an allowed target names.
pub struct HubDatabase;

/// Why a database step failed. The driver's own text can hold the address or row values, so only
/// the class goes out.
pub(crate) struct Failure(Option<String>);

impl From<tokio_postgres::Error> for Failure {
    fn from(error: tokio_postgres::Error) -> Self {
        Self(error.code().map(|state| state.code().to_owned()))
    }
}

impl Failure {
    pub(crate) fn during(self, step: &str) -> String {
        match self.0 {
            Some(state) => format!("{step}: SQLSTATE {state}"),
            None => format!("{step}: the database did not answer"),
        }
    }
}

pub(crate) async fn connect(config: &Config, limit: Duration) -> Result<Client, Failure> {
    let (client, connection) = tokio::time::timeout(limit, config.connect(NoTls))
        .await
        .map_err(|_| Failure(None))??;
    // It ends with the client, which reports its errors.
    tokio::spawn(connection);
    Ok(client)
}

pub(crate) fn parse(database_url: &str) -> Result<Config, String> {
    database_url
        .parse()
        .map_err(|_| "The PostgreSQL address is malformed".into())
}

impl Database for HubDatabase {
    async fn inspect(&self, database_url: &str) -> Result<Inspection, String> {
        inspect(&parse(database_url)?)
            .await
            .map_err(|failure| failure.during("Unable to inspect PostgreSQL"))
    }

    async fn reset(&self, database_url: &str) -> Result<(), String> {
        const UNNAMED: &str = "PostgreSQL clean restore requires a named non-postgres target";
        let mut config = parse(database_url)?;
        let (Some(database), Some(owner)) = (config.get_dbname(), config.get_user()) else {
            return Err(UNNAMED.into());
        };
        if database == "postgres" {
            return Err(UNNAMED.into());
        }
        let database = quote_identifier(database).map_err(|_| UNNAMED)?;
        let owner = quote_identifier(owner).map_err(|_| UNNAMED)?;
        config.dbname("postgres");
        recreate(&config, &database, &owner)
            .await
            .map_err(|failure| failure.during("Unable to reset PostgreSQL restore target"))
    }

    async fn release_restored_epoch(&self, database_url: &str) -> Result<Option<Uuid>, String> {
        release(&parse(database_url)?)
            .await
            .map_err(|failure| failure.during("Unable to release the restored maintenance epoch"))
    }
}

async fn inspect(config: &Config) -> Result<Inspection, Failure> {
    let row = connect(config, CONNECT_LIMIT)
        .await?
        .query_one(
            "SELECT current_setting('server_version'), \
             EXISTS (SELECT FROM pg_extension WHERE extname = 'pg_search'), \
             EXISTS (SELECT FROM pg_extension WHERE extname = 'pgaudit'), \
             EXISTS (SELECT FROM pg_extension WHERE extname = 'pgcrypto')",
            &[],
        )
        .await?;
    Ok(Inspection {
        server_version: row.try_get(0)?,
        pg_search: row.try_get(1)?,
        pgaudit: row.try_get(2)?,
        pgcrypto: row.try_get(3)?,
    })
}

/// Two calls, because neither statement runs inside a transaction.
async fn recreate(admin: &Config, database: &str, owner: &str) -> Result<(), Failure> {
    let client = connect(admin, CONNECT_LIMIT).await?;
    client
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"))
        .await?;
    client
        .batch_execute(&format!("CREATE DATABASE {database} OWNER {owner}"))
        .await?;
    Ok(())
}

async fn release(config: &Config) -> Result<Option<Uuid>, Failure> {
    let open = match open_epoch(config).await {
        Ok(open) => open,
        // The restored guard can refuse the login. Only a superuser gets past it.
        Err(refused) => open_epoch(&with_option(config, "-c event_triggers=off"))
            .await
            .map_err(|_| refused)?,
    };
    let Some(epoch) = open else {
        return Ok(None);
    };
    let holder = with_option(config, &format!("-c gobby.maintenance_epoch={epoch}"));
    let released = connect(&holder, EPOCH_CONNECT_LIMIT)
        .await?
        .query_opt(
            "UPDATE maintenance_epochs \
             SET released_at = NOW(), released_by_command = 'restore' \
             WHERE id = $1::text::uuid AND released_at IS NULL RETURNING id::text",
            &[&epoch.to_string()],
        )
        .await?;
    Ok(released.map(|_| epoch))
}

async fn open_epoch(config: &Config) -> Result<Option<Uuid>, Failure> {
    let client = connect(config, EPOCH_CONNECT_LIMIT).await?;
    let present: bool = client
        .query_one(
            "SELECT pg_catalog.to_regclass('maintenance_epochs') IS NOT NULL",
            &[],
        )
        .await?
        .try_get(0)?;
    if !present {
        return Ok(None);
    }
    let rows = client
        .query(
            "SELECT id::text FROM maintenance_epochs WHERE released_at IS NULL",
            &[],
        )
        .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    row.try_get::<_, String>(0)?
        .parse()
        .map(Some)
        .map_err(|_| Failure(None))
}

fn with_option(config: &Config, option: &str) -> Config {
    let options = match config.get_options() {
        Some(existing) => format!("{existing} {option}"),
        None => option.to_owned(),
    };
    let mut config = config.clone();
    config.options(options);
    config
}
