//! PostgreSQL archive capture.
//!
//! The probes use the database's address and the clients a container's name. Whoever calls this
//! must have proved that both reach the same writable server.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::Path;

use gobby_core::child::CancelSignal;
use gobby_core::schema::auth_schema_for;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio_postgres::{Client, GenericClient};
use uuid::Uuid;

use super::globals::{MANAGED_ROLE, archived};
use super::integrity::{create_artifact, digest_reader, file_digest, open_regular_binary};
use super::manifest::{ArtifactRecord, SourceIdentity};
use crate::postgres_backup::hub::{CONNECT_LIMIT, Failure, connect, parse};
use crate::postgres_backup::target::Target;
use crate::postgres_backup::{PostgresBackup, account};

/// The database archive inside a hub backup.
pub const DUMP_PATH: &str = "postgres/gobby.dump";
/// The cluster globals inside a hub backup.
pub const GLOBALS_PATH: &str = "postgres/globals.sql";

const AUDIT_LOG: &str = "rule-allow-audit.jsonl";
const LOGIN_REMAINS: &str =
    "Hub backup aborted: an ephemeral PostgreSQL login remains after agent-role drain";
const DRAIN: &str = "Unable to drain scoped PostgreSQL roles";
/// The logins whose agent run has ended. `{auth}` is the schema of the bindings.
const ENDED: &str = "FROM {auth}.principal_bindings pb \
     JOIN public.agent_runs run ON run.id = pb.agent_run_id \
     WHERE pb.owner_kind = 'agent_run' \
     AND run.status IN ('success', 'error', 'timeout', 'cancelled')";

/// A role that the restore target must have.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceRole {
    pub rolname: String,
    pub rolsuper: bool,
    pub rolcanlogin: bool,
}

/// What the source database holds, for the comparison after a restore.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Inventory {
    pub identity: SourceIdentity,
    pub schema_head: i64,
    pub row_counts: BTreeMap<String, i64>,
    pub object_counts: BTreeMap<String, i64>,
    pub roles: Vec<SourceRole>,
}

/// The files of a finished capture and the store's manifest details.
#[derive(Clone, Debug, PartialEq)]
pub struct Captured {
    pub artifacts: Vec<ArtifactRecord>,
    pub details: Map<String, Value>,
}

/// Reads what the source database holds.
pub async fn inventory(database_url: &str) -> Result<Inventory, String> {
    const IDENTITY: &str = "Unable to read PostgreSQL source identity";
    let client = connect(&parse(database_url)?, CONNECT_LIMIT)
        .await
        .map_err(|failure| failure.during(IDENTITY))?;
    let (identity, head) = identity(&client)
        .await
        .map_err(|failure| failure.during(IDENTITY))?;
    let schema_head = head.ok_or(
        "schema_migrations has no applied version; refusing to back up an unmigrated database",
    )?;
    Ok(Inventory {
        identity,
        schema_head,
        row_counts: row_counts(&client).await?,
        object_counts: object_counts(&client)
            .await
            .map_err(|failure| failure.during("Could not collect PostgreSQL schema inventory"))?,
        roles: roles(&client)
            .await
            .map_err(|failure| failure.during("Unable to read PostgreSQL roles"))?,
    })
}

async fn identity(client: &Client) -> Result<(SourceIdentity, Option<i64>), Failure> {
    let row = client
        .query_one(
            "SELECT (SELECT system_identifier::text FROM pg_control_system()), \
             datname::text, oid::bigint, \
             (SELECT max(version)::bigint FROM schema_migrations) \
             FROM pg_database WHERE datname = current_database()",
            &[],
        )
        .await?;
    let identity = SourceIdentity {
        pg_system_identifier: row.try_get(0)?,
        database_name: row.try_get(1)?,
        database_oid: row.try_get(2)?,
    };
    Ok((identity, row.try_get(3)?))
}

/// The exact number of rows in every table of the public schema.
async fn row_counts(client: &Client) -> Result<BTreeMap<String, i64>, String> {
    let failed = |failure: Failure| failure.during("Unable to collect row-count probes");
    let tables = client
        .query(
            "SELECT tablename::text, quote_ident(tablename) FROM pg_tables \
             WHERE schemaname = 'public'",
            &[],
        )
        .await
        .map_err(|error| failed(error.into()))?;
    let mut counts = BTreeMap::new();
    for table in tables {
        let quoted: String = table.try_get(1).map_err(|error| failed(error.into()))?;
        let table = table.try_get(0).map_err(|error| failed(error.into()))?;
        let count = client
            .query_one(&format!("SELECT count(*) FROM public.{quoted}"), &[])
            .await
            .and_then(|row| row.try_get(0))
            .map_err(|error| failed(error.into()))?;
        counts.insert(table, count);
    }
    Ok(counts)
}

async fn object_counts(client: &Client) -> Result<BTreeMap<String, i64>, Failure> {
    let rows = client
        .query(
            "SELECT CASE c.relkind \
                 WHEN 'r' THEN 'table' \
                 WHEN 'p' THEN 'partitioned_table' \
                 WHEN 'i' THEN 'index' \
                 WHEN 'I' THEN 'partitioned_index' \
                 WHEN 'S' THEN 'sequence' \
                 WHEN 'v' THEN 'view' \
                 WHEN 'm' THEN 'materialized_view' \
             END AS object_kind, count(*) \
             FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace \
             WHERE n.nspname = 'public' \
             AND c.relkind IN ('r', 'p', 'i', 'I', 'S', 'v', 'm') \
             GROUP BY object_kind",
            &[],
        )
        .await?;
    let counts: Result<_, tokio_postgres::Error> = rows
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect();
    Ok(counts?)
}

/// The roles that are neither built in nor managed.
async fn roles(client: &Client) -> Result<Vec<SourceRole>, Failure> {
    let rows = client
        .query(
            "SELECT rolname::text, rolsuper, rolcanlogin FROM pg_roles \
             WHERE rolname NOT LIKE 'pg\\_%' AND rolname::text !~ $1::text \
             ORDER BY pg_roles.rolname",
            &[&MANAGED_ROLE],
        )
        .await?;
    let roles: Result<_, tokio_postgres::Error> = rows
        .iter()
        .map(|row| {
            Ok(SourceRole {
                rolname: row.try_get(0)?,
                rolsuper: row.try_get(1)?,
                rolcanlogin: row.try_get(2)?,
            })
        })
        .collect();
    Ok(roles?)
}

/// The schema that holds the managed logins of this connection's hub.
async fn auth_schema(client: &impl GenericClient) -> Result<String, Failure> {
    let schema: Option<String> = client
        .query_one("SELECT current_schema()::text", &[])
        .await?
        .try_get(0)?;
    Ok(auth_schema_for(schema.as_deref().unwrap_or("public")).into_owned())
}

/// Revokes every managed login of a restored database, whose seats no longer exist.
pub async fn drain_restored_principals(database_url: &str) -> Result<i64, String> {
    let mut client = connect(&parse(database_url)?, CONNECT_LIMIT)
        .await
        .map_err(|failure| failure.during(DRAIN))?;
    let (drained, login_remains) = drain_restored(&mut client)
        .await
        .map_err(|failure| failure.during(DRAIN))?;
    if drained < 0 || login_remains {
        return Err(LOGIN_REMAINS.into());
    }
    Ok(drained)
}

async fn drain_restored(client: &mut Client) -> Result<(i64, bool), Failure> {
    let transaction = client.transaction().await?;
    let auth = auth_schema(&transaction).await?;
    let drained = transaction
        .query_one(
            &format!("SELECT {auth}.drain_ephemeral_principals()::bigint"),
            &[],
        )
        .await?
        .try_get(0)?;
    let login_remains = transaction
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_roles \
             WHERE rolcanlogin AND rolname::text ~ $1::text)",
            &[&MANAGED_ROLE],
        )
        .await?
        .try_get(0)?;
    transaction.commit().await?;
    Ok((drained, login_remains))
}

/// Whether an ended run can still log in after its login was revoked. `None` says that a
/// revocation was refused, and then nothing has changed.
async fn drain_ended(client: &mut Client) -> Result<Option<bool>, Failure> {
    let transaction = client.transaction().await?;
    let auth = auth_schema(&transaction).await?;
    let ended = ENDED.replace("{auth}", &auth);
    let logins = transaction
        .query(
            &format!(
                "SELECT pb.managed_execution_id, pb.credential_generation {ended} \
                 AND pb.revoked_at IS NULL"
            ),
            &[],
        )
        .await?;
    for login in logins {
        let (execution, generation): (Uuid, i32) = (login.try_get(0)?, login.try_get(1)?);
        let revoked: Option<i32> = transaction
            .query_one(
                &format!("SELECT {auth}.revoke_principal($1, $2)"),
                &[&execution, &generation],
            )
            .await?
            .try_get(0)?;
        if revoked.is_none_or(|count| count < 0) {
            return Ok(None);
        }
    }
    let login_remains = transaction
        .query_one(
            &format!(
                "SELECT EXISTS (SELECT 1 {ended} AND EXISTS (SELECT 1 FROM pg_roles role \
                 WHERE role.rolname = pb.role_name AND role.rolcanlogin))"
            ),
            &[],
        )
        .await?
        .try_get(0)?;
    transaction.commit().await?;
    Ok(Some(login_remains))
}

/// Dumps the database and the cluster globals into the staging directory. Logins of ended runs
/// are revoked first; those of live seats stay.
pub async fn capture(
    runner: &PostgresBackup,
    target: &Target,
    staging: &Path,
    cancel: &CancelSignal,
) -> Result<Captured, String> {
    let limit = runner.dump_limit()?;
    let docker = runner.docker()?;
    let (user, name) = account(target)?;
    let postgres_version = prepare_source(&target.database_url).await?;

    let dump = create_artifact(staging, DUMP_PATH).map_err(unwritten)?;
    // Opened before the first byte, so that the list check and the checksum read this file.
    let archive = open_regular_binary(&staging.join(DUMP_PATH)).map_err(unwritten)?;
    let args = [
        "exec",
        &target.container,
        "pg_dump",
        "-U",
        &user,
        "-d",
        &name,
        "-Fc",
    ];
    let output = dump.try_clone().map_err(unwritten)?;
    runner
        .exec(&docker, &args, limit, cancel, None, Some(output))
        .await
        .map_err(|failure| failure.shown_for_database("Docker pg_dump", &target.database_url))?;
    dump.sync_all().map_err(unwritten)?;

    // The script gets a name only when no credential is left in it.
    let mut printed = tempfile::tempfile_in(staging).map_err(unwritten)?;
    let args = [
        "exec",
        &target.container,
        "pg_dumpall",
        "-U",
        &user,
        "--globals-only",
        "--no-role-passwords",
    ];
    let output = printed.try_clone().map_err(unwritten)?;
    runner
        .exec(&docker, &args, limit, cancel, None, Some(output))
        .await
        .map_err(|failure| {
            failure.shown_for_database(
                "Docker pg_dumpall --globals-only --no-role-passwords",
                &target.database_url,
            )
        })?;
    let mut script = String::new();
    printed
        .rewind()
        .and_then(|()| printed.read_to_string(&mut script))
        .map_err(|_| "PostgreSQL globals cannot be read")?;
    let script = archived(&script)?;
    let mut globals = create_artifact(staging, GLOBALS_PATH).map_err(unwritten)?;
    globals
        .write_all(script.as_bytes())
        .and_then(|()| globals.sync_all())
        .map_err(unwritten)?;

    runner
        .check_archive(&docker, target, &archive, cancel)
        .await?;
    let artifacts = vec![
        dump_record(archive).await?,
        record(
            "postgres-globals",
            GLOBALS_PATH,
            digest_reader(script.as_bytes()),
        )?,
    ];
    let details = Map::from_iter([
        ("postgres_version".to_owned(), json!(postgres_version)),
        ("archive_list_checked".to_owned(), json!(true)),
    ]);
    Ok(Captured { artifacts, details })
}

/// Revokes the logins of ended runs, then reads the server's version.
async fn prepare_source(database_url: &str) -> Result<String, String> {
    let mut client = connect(&parse(database_url)?, CONNECT_LIMIT)
        .await
        .map_err(|failure| failure.during(DRAIN))?;
    match drain_ended(&mut client).await {
        Err(failure) => return Err(failure.during(DRAIN)),
        Ok(None) => return Err("Ended managed-role drain is incomplete".into()),
        Ok(Some(true)) => return Err(LOGIN_REMAINS.into()),
        Ok(Some(false)) => {}
    }
    client
        .query_one("SELECT current_setting('server_version')", &[])
        .await
        .and_then(|row| row.try_get(0))
        .map_err(|error| Failure::from(error).during("Unable to read PostgreSQL server version"))
}

/// Reads the whole dump away from the runtime's own threads.
async fn dump_record(mut archive: File) -> Result<ArtifactRecord, String> {
    let digest = tokio::task::spawn_blocking(move || {
        archive.rewind()?;
        digest_reader(archive)
    })
    .await
    .map_err(|_| "PostgreSQL dump cannot be read")?;
    record("postgres-dump", DUMP_PATH, digest)
}

fn record(
    name: &str,
    path: &str,
    digest: io::Result<(String, u64)>,
) -> Result<ArtifactRecord, String> {
    let (sha256, size_bytes) = digest.map_err(|error| format!("{path} cannot be read: {error}"))?;
    Ok(ArtifactRecord {
        name: name.into(),
        path: path.into(),
        sha256,
        size_bytes,
    })
}

fn unwritten(error: io::Error) -> String {
    format!("PostgreSQL capture cannot be written: {error}")
}

/// Copies the allow-audit log and its numbered rotations into the staging directory.
pub fn archive_allow_audit_logs(
    logs: &Path,
    staging: &Path,
) -> Result<Vec<ArtifactRecord>, String> {
    let failed = |error: io::Error| format!("Allow-audit logs cannot be copied: {error}");
    match logs.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(failed(error)),
        Ok(metadata) if !metadata.is_dir() => {
            return Err("Allow-audit log source is not a directory".into());
        }
        Ok(_) => {}
    }
    let mut names = Vec::new();
    for entry in logs.read_dir().map_err(failed)? {
        let name = entry.map_err(failed)?.file_name();
        names.extend(
            name.to_str()
                .filter(|name| is_audit_log(name))
                .map(str::to_owned),
        );
    }
    names.sort_unstable();

    let mut artifacts = Vec::with_capacity(names.len());
    for name in names {
        let path = format!("logs/{name}");
        // Opened first: a link is refused here, before the copy exists.
        let mut log = open_regular_binary(&logs.join(&name)).map_err(failed)?;
        let mut copy = create_artifact(staging, &path).map_err(failed)?;
        io::copy(&mut log, &mut copy).map_err(failed)?;
        copy.sync_all().map_err(failed)?;
        artifacts.push(record(
            &format!("rule_allow_audit:{name}"),
            &path,
            file_digest(&staging.join(&path)),
        )?);
    }
    Ok(artifacts)
}

fn is_audit_log(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(AUDIT_LOG) else {
        return false;
    };
    rest.is_empty()
        || rest.strip_prefix('.').is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}
