use std::{
    collections::BTreeMap,
    io::{self, Read},
    time::Duration,
};

use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::{Instant, sleep};

use super::{StagedArtifacts, VerifyContext, containers::Container, field, invalid};
use crate::hub_backup::{globals, integrity::open_regular_binary};

const REPLAY_LIMIT: Duration = Duration::from_secs(600);
const PROBE_LIMIT: Duration = Duration::from_secs(30);
const GLOBALS_LIMIT: u64 = 16 * 1024 * 1024;
const SOCKET: &str = "/var/run/postgresql";
const ROLE_QUERY: &str =
    "SELECT rolname, rolsuper, rolcanlogin FROM pg_roles WHERE rolname NOT LIKE 'pg\\_%'";
const SCHEMA_QUERY: &str = "SELECT CASE c.relkind WHEN 'r' THEN 'table' WHEN 'p' THEN 'partitioned_table' \
    WHEN 'i' THEN 'index' WHEN 'I' THEN 'partitioned_index' WHEN 'S' THEN 'sequence' \
    WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized_view' END AS object_kind, count(*) \
    FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace \
    WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p', 'i', 'I', 'S', 'v', 'm') \
    GROUP BY object_kind ORDER BY object_kind";

#[derive(Deserialize)]
struct Role {
    rolname: String,
    rolsuper: bool,
    rolcanlogin: bool,
}

pub(super) async fn verify(
    context: &VerifyContext<'_>,
    artifacts: &StagedArtifacts,
    details: &Map<String, Value>,
    rows: &BTreeMap<String, i64>,
) -> io::Result<Map<String, Value>> {
    use crate::hub_backup::postgres::{DUMP_PATH, GLOBALS_PATH};

    let script = artifacts.get(GLOBALS_PATH)?.to_owned();
    let dump = artifacts.get(DUMP_PATH)?;
    let roles: Vec<Role> = serde_json::from_value(field(details, "roles")?.clone())
        .map_err(|_| invalid("invalid PostgreSQL role inventory"))?;
    let objects: BTreeMap<String, i64> =
        serde_json::from_value(field(details, "schema_object_counts")?.clone())
            .map_err(|_| invalid("invalid PostgreSQL schema inventory"))?;
    tokio::task::spawn_blocking(move || {
        let mut text = String::new();
        open_regular_binary(&script)?
            .take(GLOBALS_LIMIT + 1)
            .read_to_string(&mut text)?;
        if text.len() as u64 > GLOBALS_LIMIT {
            return Err(invalid("PostgreSQL globals script exceeded its byte limit"));
        }
        let canonical = globals::archived(&text).map_err(invalid)?;
        if canonical != text {
            return Err(invalid(
                "PostgreSQL globals contain a managed role or role password",
            ));
        }
        Ok(())
    })
    .await
    .map_err(|_| io::Error::other("could not check scratch PostgreSQL globals"))??;
    let container = Container::start(
        context,
        "postgres",
        &[
            "--env",
            "POSTGRES_HOST_AUTH_METHOD=trust",
            "--env",
            "POSTGRES_USER=postgres",
            "--env",
            "POSTGRES_DB=postgres",
        ],
        &[
            "postgres",
            "-c",
            "shared_preload_libraries=pg_search,pgaudit",
            "-c",
            "listen_addresses=127.0.0.1",
        ],
    )
    .await?;
    let result = async {
        ready(&container).await?;
        container
            .copy(
                artifacts.get(GLOBALS_PATH)?,
                "/tmp/gobby-verify-globals.sql",
                REPLAY_LIMIT,
            )
            .await?;
        container
            .copy(dump, "/tmp/gobby-verify.dump", REPLAY_LIMIT)
            .await?;
        // pg_dumpall creates the existing bootstrap role. Check the role inventory after replay.
        command(
            &container,
            &[
                "psql",
                "-X",
                "-h",
                SOCKET,
                "-U",
                "postgres",
                "-d",
                "postgres",
                "-f",
                "/tmp/gobby-verify-globals.sql",
            ],
            REPLAY_LIMIT,
            "Scratch PostgreSQL globals replay",
        )
        .await?;
        check_roles(&container, &roles).await?;
        command(
            &container,
            &["createdb", "-h", SOCKET, "-U", "postgres", "gobby"],
            REPLAY_LIMIT,
            "Scratch createdb",
        )
        .await?;
        command(
            &container,
            &[
                "pg_restore",
                "--exit-on-error",
                "-h",
                SOCKET,
                "-U",
                "postgres",
                "-d",
                "gobby",
                "/tmp/gobby-verify.dump",
            ],
            REPLAY_LIMIT,
            "Scratch pg_restore",
        )
        .await?;
        check_rows(&container, rows).await?;
        check_objects(&container, &objects).await?;
        Ok(Map::from_iter([
            ("roles_checked".into(), json!(roles.len())),
            ("tables_checked".into(), json!(rows.len())),
            ("schema_objects_checked".into(), json!(objects.len())),
        ]))
    }
    .await;
    container.finish(result).await
}

async fn ready(container: &Container<'_>) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        let output = container
            .exec(
                &[
                    "pg_isready",
                    "-h",
                    "127.0.0.1",
                    "-U",
                    "postgres",
                    "-d",
                    "postgres",
                ],
                PROBE_LIMIT,
            )
            .await?;
        if output.code == 0 {
            return Ok(());
        }
        sleep(Duration::from_millis(250)).await;
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "scratch PostgreSQL did not start",
    ))
}

async fn command(
    container: &Container<'_>,
    args: &[&str],
    limit: Duration,
    action: &str,
) -> io::Result<String> {
    let output = container.exec(args, limit).await?;
    if output.code != 0 || output.stdout_cut {
        return Err(io::Error::other(format!("{action} failed")));
    }
    String::from_utf8(output.stdout).map_err(|_| invalid(format!("invalid response from {action}")))
}

async fn query(container: &Container<'_>, database: &str, sql: &str) -> io::Result<String> {
    let mut args = Vec::new();
    if database == "gobby" {
        // Restored login triggers must not prevent the verifier from probing the scratch database.
        args.extend(["env", "PGOPTIONS=-c event_triggers=off"]);
    }
    args.extend([
        "psql",
        "-X",
        "-At",
        "-F",
        "\t",
        "-v",
        "ON_ERROR_STOP=1",
        "-h",
        SOCKET,
        "-U",
        "postgres",
        "-d",
        database,
        "-c",
        sql,
    ]);
    command(container, &args, PROBE_LIMIT, "scratch PostgreSQL query").await
}

async fn check_roles(container: &Container<'_>, expected: &[Role]) -> io::Result<()> {
    let output = query(container, "postgres", ROLE_QUERY).await?;
    let flag = |value| match value {
        "t" => Ok(true),
        "f" => Ok(false),
        _ => Err(invalid("invalid scratch PostgreSQL role flag")),
    };
    let mut actual = BTreeMap::new();
    for line in output.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let [name, superuser, login] = fields.as_slice() else {
            return Err(invalid("invalid scratch PostgreSQL role row"));
        };
        if actual
            .insert(*name, (flag(superuser)?, flag(login)?))
            .is_some()
        {
            return Err(invalid("duplicate scratch PostgreSQL role row"));
        }
    }
    let boolean = |value| if value { "True" } else { "False" };
    for role in expected {
        let Some(&(superuser, login)) = actual.get(role.rolname.as_str()) else {
            return Err(invalid(format!(
                "Scratch restore role/ACL verification failed: {} (missing)",
                role.rolname
            )));
        };
        for (flag, expected, actual) in [
            ("rolsuper", role.rolsuper, superuser),
            ("rolcanlogin", role.rolcanlogin, login),
        ] {
            if actual != expected {
                return Err(invalid(format!(
                    "Scratch restore role/ACL verification failed: {} ({flag}: expected {}, got {})",
                    role.rolname,
                    boolean(expected),
                    boolean(actual)
                )));
            }
        }
    }
    Ok(())
}

async fn check_rows(container: &Container<'_>, expected: &BTreeMap<String, i64>) -> io::Result<()> {
    for (table, count) in expected {
        if !super::stores::safe_name(table) {
            return Err(invalid("invalid PostgreSQL row probe table"));
        }
        let sql = format!("SELECT count(*) FROM public.\"{table}\"");
        let output = query(container, "gobby", &sql).await?;
        let actual: i64 = output
            .trim()
            .parse()
            .map_err(|_| invalid("invalid scratch PostgreSQL row count"))?;
        if actual != *count {
            return Err(invalid(format!(
                "Scratch restore row-count verification failed: {table} (expected {count}, got {actual})"
            )));
        }
    }
    Ok(())
}

async fn check_objects(
    container: &Container<'_>,
    expected: &BTreeMap<String, i64>,
) -> io::Result<()> {
    let output = query(container, "gobby", SCHEMA_QUERY).await?;
    let mut actual = BTreeMap::new();
    for line in output.lines() {
        let (object, count) = line
            .split_once('\t')
            .ok_or_else(|| invalid("invalid scratch PostgreSQL schema row"))?;
        let count = count
            .parse()
            .map_err(|_| invalid("invalid scratch PostgreSQL schema count"))?;
        if actual.insert(object.to_owned(), count).is_some() {
            return Err(invalid("duplicate scratch PostgreSQL schema row"));
        }
    }
    for (object, count) in expected {
        let got = actual.remove(object).unwrap_or(0);
        if got != *count {
            return Err(invalid(format!(
                "Scratch restore schema object verification failed: {object} (expected {count}, got {got})"
            )));
        }
    }
    if !actual.is_empty() {
        return Err(invalid(
            "Scratch restore schema object verification failed: unexpected object counts",
        ));
    }
    Ok(())
}
