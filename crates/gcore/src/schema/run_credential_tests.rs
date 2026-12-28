//! The credential fence of an agent run (#27386): only a live run gets a credential, only under
//! its own ID, and one reader lists every binding of a run that is not proven revoked.

use postgres::{Client, error::SqlState};
use uuid::Uuid;

use super::runner::SchemaRunner;
use super::runner_tests::{DATABASE_TEST_LOCK, scratch_database};

/// A run with a live session of its own.
struct Owner {
    machine: Uuid,
    project: Uuid,
    session: Uuid,
    run: Uuid,
}

impl Owner {
    fn seed(client: &mut Client, status: &str) -> anyhow::Result<Self> {
        let user = Uuid::new_v4();
        let owner = Self {
            machine: Uuid::new_v4(),
            project: Uuid::new_v4(),
            session: Uuid::new_v4(),
            run: Uuid::new_v4(),
        };
        client.execute(
            "INSERT INTO users(id, email, name, password_hash) \
             VALUES ($1, $1::uuid::text || '@example.invalid', 'run credential', 'test-only')",
            &[&user],
        )?;
        client.execute(
            "INSERT INTO machines(id, hostname, owner_user_id) VALUES ($1, 'run-credential', $2)",
            &[&owner.machine, &user],
        )?;
        client.execute(
            "INSERT INTO projects(id, name) VALUES ($1, $1::uuid::text)",
            &[&owner.project],
        )?;
        client.execute(
            "INSERT INTO sessions(id, external_id, machine_id, source, project_id) \
             VALUES ($1, $1::uuid::text, $2, 'test', $3)",
            &[&owner.session, &owner.machine, &owner.project],
        )?;
        client.execute(
            "INSERT INTO agent_runs(id, machine_id, parent_session_id, provider, prompt, status) \
             VALUES ($1, $2, $3, 'test', 'run credential', $4)",
            &[&owner.run, &owner.machine, &owner.session, &status],
        )?;
        client.execute(
            "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
            &[&owner.run, &owner.session],
        )?;
        Ok(owner)
    }

    fn issue(&self, client: &mut Client, execution: Uuid) -> Result<i32, postgres::Error> {
        client
            .query_one(
                "SELECT credential_generation FROM gobby_agent_auth.issue_principal( \
                     $1, 'agent_run', $2, $3, $4, \
                     clock_timestamp() + INTERVAL '10 minutes', 'fixture-password')",
                &[&execution, &self.session, &self.run, &self.machine],
            )
            .map(|row| row.get(0))
    }

    /// A stored binding whose role does not exist. `mark` is the SQL of its revocation times.
    fn stored_binding(
        &self,
        client: &mut Client,
        execution: Uuid,
        machine: Uuid,
        mark: &str,
    ) -> Result<u64, postgres::Error> {
        client.execute(
            &format!(
                "INSERT INTO gobby_agent_auth.principal_bindings( \
                     role_name, owner_kind, managed_execution_id, agent_run_id, session_id, \
                     project_id, issuing_machine_id, expires_at, credential_generation, \
                     revocation_requested_at, revoked_at \
                 ) VALUES ($1::text::name, 'agent_run', $2, $3, $4, $5, $6, \
                     clock_timestamp() + INTERVAL '10 minutes', 1, {mark})"
            ),
            &[
                &format!("fixture_{}", Uuid::new_v4().simple()),
                &execution,
                &self.run,
                &self.session,
                &self.project,
                &machine,
            ],
        )
    }
}

const LIVE: &str = "NULL, NULL";
const REVOCATION_REQUESTED: &str = "clock_timestamp(), NULL";
const REVOKED: &str = "clock_timestamp(), clock_timestamp()";

fn bindings_of(client: &mut Client, run: Uuid) -> Result<i64, postgres::Error> {
    client
        .query_one(
            "SELECT count(*) FROM gobby_agent_auth.principal_bindings WHERE agent_run_id = $1",
            &[&run],
        )
        .map(|row| row.get(0))
}

#[test]
fn only_a_live_run_gets_its_first_credential() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;

    for status in ["queued", "pending", "running"] {
        let owner = Owner::seed(&mut client, status)?;
        assert_eq!(owner.issue(&mut client, owner.run)?, 1, "{status}");
    }
    for status in ["success", "error", "timeout", "cancelled"] {
        let owner = Owner::seed(&mut client, status)?;
        let refused = owner.issue(&mut client, owner.run);
        assert_eq!(
            refused.err().and_then(|error| error.code().cloned()),
            Some(SqlState::INSUFFICIENT_PRIVILEGE),
            "{status}: an ended run gets no first credential"
        );
        assert_eq!(bindings_of(&mut client, owner.run)?, 0, "{status}");
    }
    Ok(())
}

#[test]
fn an_ended_run_rotates_no_credential() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    let rotate = "SELECT credential_generation FROM gobby_agent_auth.rotate_principal( \
                      $1, clock_timestamp() + INTERVAL '10 minutes', 'rotated-password')";

    let live = Owner::seed(&mut client, "running")?;
    live.issue(&mut client, live.run)?;
    let generation: i32 = client.query_one(rotate, &[&live.run])?.get(0);
    assert_eq!(generation, 2, "a live run rotates");

    let ended = Owner::seed(&mut client, "running")?;
    ended.issue(&mut client, ended.run)?;
    client.execute(
        "UPDATE agent_runs SET status = 'error' WHERE id = $1",
        &[&ended.run],
    )?;
    let refused = client.query_one(rotate, &[&ended.run]);
    assert_eq!(
        refused.err().and_then(|error| error.code().cloned()),
        Some(SqlState::INSUFFICIENT_PRIVILEGE)
    );
    assert_eq!(bindings_of(&mut client, ended.run)?, 1);
    Ok(())
}

#[test]
fn a_run_gets_a_credential_only_under_its_own_id() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    let owner = Owner::seed(&mut client, "running")?;

    let first = owner.issue(&mut client, Uuid::new_v4());
    assert_eq!(
        first.err().and_then(|error| error.code().cloned()),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "a first issue under another execution ID"
    );
    assert_eq!(bindings_of(&mut client, owner.run)?, 0);

    // The recovery sweep takes execution and run from stored history, so an old alternate
    // binding is the one way back in.
    let alternate = Uuid::new_v4();
    owner.stored_binding(&mut client, alternate, owner.machine, REVOKED)?;
    let reissue = owner.issue(&mut client, alternate);
    assert_eq!(
        reissue.err().and_then(|error| error.code().cloned()),
        Some(SqlState::INSUFFICIENT_PRIVILEGE),
        "a reissue of an old alternate binding"
    );
    assert_eq!(bindings_of(&mut client, owner.run)?, 1);

    assert_eq!(owner.issue(&mut client, owner.run)?, 1, "its own ID works");
    Ok(())
}

#[test]
fn the_reader_lists_every_binding_not_proven_revoked() -> anyhow::Result<()> {
    let _serial = DATABASE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_database, mut client)) = scratch_database()? else {
        return Ok(());
    };
    SchemaRunner::new(&mut client, "public")?.apply()?;
    let owner = Owner::seed(&mut client, "running")?;
    let neighbour = Owner::seed(&mut client, "running")?;
    neighbour.issue(&mut client, neighbour.run)?;

    owner.issue(&mut client, owner.run)?;
    let [roleless, foreign, requested, revoked] = [(); 4].map(|()| Uuid::new_v4());
    owner.stored_binding(&mut client, roleless, owner.machine, LIVE)?;
    owner.stored_binding(&mut client, foreign, neighbour.machine, LIVE)?;
    owner.stored_binding(&mut client, requested, owner.machine, REVOCATION_REQUESTED)?;
    owner.stored_binding(&mut client, revoked, owner.machine, REVOKED)?;

    client.batch_execute("SET ROLE gobby_daemon_runtime")?;
    let mut listed: Vec<(Uuid, i32, Uuid)> = client
        .query(
            "SELECT managed_execution_id, credential_generation, issuing_machine_id \
             FROM gobby_agent_auth.unrevoked_run_bindings($1)",
            &[&owner.run],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    client.batch_execute("RESET ROLE")?;
    listed.sort_unstable();

    let mut expected = vec![
        (owner.run, 1, owner.machine),
        (roleless, 1, owner.machine),
        (foreign, 1, neighbour.machine),
        (requested, 1, owner.machine),
    ];
    expected.sort_unstable();
    assert_eq!(listed, expected);
    Ok(())
}
