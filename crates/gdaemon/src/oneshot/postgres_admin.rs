//! `gdaemon postgres-admin`: index repair, scoped roles and forced revocation.

use super::{Caller, not_ported};

#[derive(Debug, clap::Args)]
pub struct Options {
    #[command(subcommand)]
    operation: Option<Operation>,
}

#[derive(Debug, clap::Subcommand)]
enum Operation {
    RepairCodeIndex,
    ScopedRoles,
    ForceRevokeRun {
        execution_id: uuid::Uuid,
        #[arg(long)]
        release: bool,
    },
}

pub fn run(options: Options, caller: Caller) -> i32 {
    let _ = options.operation;
    not_ported("postgres-admin", caller)
}

#[cfg(test)]
struct AdminConnection {
    home: std::path::PathBuf,
    url: String,
}

#[cfg(test)]
#[derive(Debug)]
enum Failure {
    Refused,
    NotPorted,
    HubUnavailable,
}

#[cfg(test)]
impl Failure {
    fn class(&self) -> &'static str {
        match self {
            Self::Refused => "spawned_agent_refused",
            Self::NotPorted => "not_ported",
            Self::HubUnavailable => "postgres_unavailable",
        }
    }
}

#[cfg(test)]
fn write_outcome(
    _outcome: Result<serde_json::Value, Failure>,
    _stdout: &mut impl std::io::Write,
    _stderr: &mut impl std::io::Write,
) -> i32 {
    1
}

#[cfg(test)]
fn dispatch(
    options: Options,
    refusal: impl FnOnce() -> Option<&'static str>,
    open: impl FnOnce() -> Result<AdminConnection, Failure>,
) -> Result<serde_json::Value, Failure> {
    if refusal().is_some() {
        return Err(Failure::Refused);
    }
    let AdminConnection { home, url } = open()?;
    let _ = (options.operation, home, url);
    Err(Failure::NotPorted)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;

    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_test_support::database::start_extension_free_run_database;
    use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

    use super::{AdminConnection, Failure, Operation, Options, dispatch, write_outcome};

    #[test]
    fn an_unmarked_caller_without_a_credential_cannot_open_the_hub() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let result = dispatch(
            Options {
                operation: Some(Operation::ScopedRoles),
            },
            || gobby_core::activation::refusal_for_test("postgres-admin", home.path()),
            || panic!("a caller without an operator credential reached hub setup"),
        );
        let failure = result.expect_err("an unmarked caller without a credential must be refused");
        assert_eq!(failure.class(), "spawned_agent_refused");
        Ok(())
    }

    #[test]
    fn failed_hub_connection_has_fixed_diagnostics() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        prepare_operator(home.path());
        let result = dispatch(
            Options {
                operation: Some(Operation::ScopedRoles),
            },
            || gobby_core::activation::refusal_for_test("postgres-admin", home.path()),
            || {
                connect_readwrite_without_grant(
                    "host=127.0.0.1 port=0 user=fixture-user connect_timeout=1",
                )
                .map_err(|_| Failure::HubUnavailable)?;
                panic!("an invalid fixture hub endpoint accepted a connection");
            },
        );
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let exit = write_outcome(result, &mut stdout, &mut stderr);
        assert_ne!(exit, 0);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&stdout).ok(),
            Some(serde_json::json!({"error": "postgres_unavailable"}))
        );
        assert_eq!(
            stderr,
            b"PostgreSQL administration could not connect to the hub\n"
        );
        Ok(())
    }

    #[test]
    fn repair_holds_one_lock() -> anyhow::Result<()> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let database = start_extension_free_run_database(&guard)?;
        let mut connection = connect_readwrite_without_grant(database.url())
            .map_err(|_| io::Error::other("could not connect to the isolated repair fixture"))?;
        connection.batch_execute(
            "CREATE SCHEMA pdb;
             CREATE TABLE repair_fixture (id bigint);
             CREATE INDEX code_symbols_search_bm25 ON repair_fixture (id);
             CREATE INDEX code_content_search_bm25 ON repair_fixture (id);
             CREATE TABLE repair_observation (index_oid oid, owns_lock boolean);
             CREATE TABLE repair_initial_node AS
             SELECT pg_relation_filenode('code_symbols_search_bm25'::regclass) AS node;
             CREATE FUNCTION pdb.verify_index(index_name regclass, on_error_stop boolean)
             RETURNS TABLE(check_name text, passed boolean, details text)
             LANGUAGE SQL VOLATILE AS $$
               INSERT INTO repair_observation
               SELECT index_name::oid, EXISTS (
                 SELECT 1 FROM pg_locks WHERE pid = pg_backend_pid()
                   AND locktype = 'advisory' AND granted
                   AND classid::bigint = ((hashtextextended('gobby:code-index-bm25-repair', 0) >> 32) & 4294967295)
                   AND objid::bigint = (hashtextextended('gobby:code-index-bm25-repair', 0) & 4294967295)
               );
               SELECT 'fixture-health'::text,
                    index_name <> 'code_symbols_search_bm25'::regclass
                    OR pg_relation_filenode(index_name) <> (SELECT node FROM repair_initial_node),
                    NULL::text;
             $$;",
        )?;
        let home = tempfile::tempdir()?;
        let result = run_as_operator(home.path(), database.url(), Operation::RepairCodeIndex);
        let observed = connection.query_one(
            "SELECT count(*), count(DISTINCT index_oid), bool_and(owns_lock)
             FROM repair_observation",
            &[],
        );
        drop(connection);
        database.teardown()?;
        let observed = observed?;
        let report = result.expect("repair must produce a status report");
        assert_eq!(report["healthy"], true);
        let indexes = report["indexes"]
            .as_array()
            .expect("repair index status list");
        let repaired: Vec<_> = indexes
            .iter()
            .filter(|index| index["repaired"] == true)
            .filter_map(|index| index["name"].as_str())
            .collect();
        assert_eq!(repaired, ["public.code_symbols_search_bm25"]);
        assert_eq!(observed.get::<_, i64>(0), 4, "two checks before and after");
        assert_eq!(
            observed.get::<_, i64>(1),
            2,
            "both required indexes checked"
        );
        assert!(
            observed.get::<_, bool>(2),
            "every check held the repair lock"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn force_revoke_touches_one_execution() -> anyhow::Result<()> {
        use std::sync::Arc;
        use std::time::{Duration, SystemTime};

        use gobby_core::postgres_pool::{Pool, PoolSettings};
        use gobby_core::schema::{SchemaRunner, schema_identity};
        use gobby_runtime::managed::{
            CredentialError, IssueRequest, ManagedCredentials, OwnerKind,
        };
        use gobby_test_support::database::start_migrated_run_database;
        use uuid::Uuid;

        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let identity = schema_identity();
        let database = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut connection = connect_readwrite_without_grant(url)
                    .map_err(|_| io::Error::other("could not connect to the role fixture"))?;
                SchemaRunner::new(&mut connection, "public")?.apply()?;
                Ok(())
            },
        )?;
        let home = tempfile::tempdir()?;
        let machine = Uuid::new_v4();
        let owner = Uuid::new_v4();
        let project = Uuid::new_v4();
        let runs = [Uuid::new_v4(), Uuid::new_v4()];
        let sessions = [Uuid::new_v4(), Uuid::new_v4()];
        std::fs::write(home.path().join("machine_id"), machine.to_string())?;
        let mut connection = connect_readwrite_without_grant(database.url())
            .map_err(|_| io::Error::other("could not connect to the isolated role fixture"))?;
        connection.execute(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1, 'postgres-admin-fixture@example.invalid', 'fixture', 'unused')",
            &[&owner],
        )?;
        connection.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &owner],
        )?;
        connection.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'postgres-admin-fixture')",
            &[&project],
        )?;
        for (run, session) in runs.iter().zip(&sessions) {
            connection.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id) \
                 VALUES ($1, $2, $3, 'postgres-admin-fixture', $4)",
                &[session, &session.to_string(), &machine, &project],
            )?;
            connection.execute(
                "INSERT INTO agent_runs (id, parent_session_id, machine_id, provider, prompt) \
                 VALUES ($1, $2, $3, 'postgres-admin-fixture', 'fixture')",
                &[run, session, &machine],
            )?;
            connection.execute(
                "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                &[run, session],
            )?;
        }

        let manager = ManagedCredentials::new(
            Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-postgres-admin-fixture".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?),
            database.url().to_owned(),
            machine,
            home.path().join("runtime/managed-executions"),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let issue = |index: usize| {
            runtime.block_on(manager.issue(IssueRequest {
                managed_execution_id: runs[index],
                owner_kind: OwnerKind::AgentRun,
                session_id: sessions[index],
                agent_run_id: Some(runs[index]),
                expires_at: SystemTime::now() + Duration::from_secs(60),
                requested_project_path: None,
            }))
        };
        let mut issued = Vec::new();
        let observation = (|| -> anyhow::Result<_> {
            let named = issue(0)?;
            issued.push(runs[0]);
            let sibling = issue(1)?;
            issued.push(runs[1]);
            let role_names = [named.role_name, sibling.role_name];
            let listed = run_as_operator(home.path(), database.url(), Operation::ScopedRoles);

            let result = run_as_operator(
                home.path(),
                database.url(),
                Operation::ForceRevokeRun {
                    execution_id: runs[0],
                    release: false,
                },
            );
            let named_retired = !named.bootstrap_path.exists();
            let sibling_kept = sibling.bootstrap_path.exists();
            let live = |run| {
                runtime
                    .block_on(manager.live_binding_generation(run))
                    .map_err(|_| io::Error::other("could not read the fixture binding generation"))
            };
            let generations = (live(runs[0])?, live(runs[1])?);
            let blocked = matches!(issue(0), Err(CredentialError::Authorization));
            let released = run_as_operator(
                home.path(),
                database.url(),
                Operation::ForceRevokeRun {
                    execution_id: runs[0],
                    release: true,
                },
            );
            let reissued = issue(0).is_ok();
            // The execution is already tracked for cleanup, including a reissued generation.
            Ok((
                listed,
                result,
                (named_retired, sibling_kept, generations),
                (blocked, released, reissued),
                role_names,
            ))
        })();
        let cleanup_failures = issued
            .into_iter()
            .filter(|run| {
                !runtime
                    .block_on(manager.revoke(*run, None, "test-cleanup"))
                    .is_ok_and(|outcome| outcome.completed)
            })
            .count();
        drop(manager);
        drop(runtime);
        drop(connection);
        let teardown = database.teardown();
        if cleanup_failures != 0 {
            let message = format!("could not revoke {cleanup_failures} isolated fixture roles");
            return Err(match observation {
                Ok(_) => anyhow::anyhow!(message),
                Err(error) => error.context(message),
            });
        }
        teardown?;

        let (listed, result, (named_retired, sibling_kept, generations), release, role_names) =
            observation?;
        let output =
            result.map_err(|_| io::Error::other("force-revoke did not return a status"))?;
        assert_eq!(output["revoked_count"], 1);
        assert!(named_retired && sibling_kept);
        assert_eq!(generations, (None, Some(1)));
        let (blocked, released, reissued) = release;
        assert!(blocked, "operator revocation must block role issuance");
        let released = released.map_err(|_| io::Error::other("release returned no status"))?;
        assert_eq!(released["released"], true);
        assert!(
            reissued,
            "release must allow the named execution to re-handshake"
        );
        let listed = listed.map_err(|_| io::Error::other("scoped roles returned no status"))?;
        let rows = listed.as_array().expect("scoped role metadata list");
        assert_eq!(rows.len(), 2);
        for ((execution, session), role_name) in runs.iter().zip(sessions).zip(role_names) {
            let execution = execution.to_string();
            let row = rows
                .iter()
                .find(|row| row["managed_execution_id"] == execution)
                .expect("missing scoped execution");
            let keys = [
                "active_sessions",
                "agent_run_id",
                "expires_at",
                "login_capable",
                "managed_execution_id",
                "owner_kind",
                "project_id",
                "role_name",
                "session_id",
            ];
            assert_eq!(
                row.as_object().expect("role metadata object").len(),
                keys.len()
            );
            assert!(keys.into_iter().all(|key| row.get(key).is_some()));
            assert_eq!(row["agent_run_id"], execution);
            assert_eq!(row["session_id"], session.to_string());
            assert_eq!(row["project_id"], project.to_string());
            assert!(row["role_name"] == role_name, "wrong scoped role name");
            assert_eq!(row["login_capable"], true);
            assert_eq!(row["active_sessions"], 0);
            assert!(row["expires_at"].as_str().is_some());
        }
        Ok(())
    }

    fn run_as_operator(
        home: &Path,
        url: &str,
        operation: Operation,
    ) -> Result<serde_json::Value, super::Failure> {
        prepare_operator(home);
        dispatch(
            Options {
                operation: Some(operation),
            },
            || gobby_core::activation::refusal_for_test("postgres-admin", home),
            || {
                Ok(AdminConnection {
                    home: home.to_path_buf(),
                    url: url.into(),
                })
            },
        )
    }

    fn prepare_operator(home: &Path) {
        let bootstrap = home.join(".gobby");
        std::fs::create_dir_all(&bootstrap).expect("create the fixture account directory");
        std::fs::write(bootstrap.join("bootstrap.yaml"), "mode: standalone\n")
            .expect("write the fixture operator credential");
    }
}
