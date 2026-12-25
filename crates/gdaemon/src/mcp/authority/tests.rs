use gobby_core::admission::LauncherScope;

use super::{
    AuthorizedScope, DaemonOwnedAuthority, DispatchedPair, EffectAuthority, ScopeMismatch,
};

const SESSION: &str = "4e000000-0000-4000-8000-0000000000a1";
const OTHER_SESSION: &str = "4e000000-0000-4000-8000-0000000000a2";
const PROJECT: &str = "4e000000-0000-4000-8000-0000000000b1";
const DISPATCH_PROJECT: &str = "4e000000-0000-4000-8000-0000000000b2";
const OTHER_PROJECT: &str = "4e000000-0000-4000-8000-0000000000b3";

/// A scope whose authorized project and dispatch project differ, so a check against the
/// wrong one shows.
fn scope() -> AuthorizedScope {
    let authority = EffectAuthority::daemon_owned(DaemonOwnedAuthority {
        pipeline_execution_id: None,
        launcher: LauncherScope::unbound(),
    });
    AuthorizedScope::new(
        authority,
        Some(SESSION.to_owned()),
        Some(PROJECT.to_owned()),
        Some(DISPATCH_PROJECT.to_owned()),
    )
}

fn pair<'a>(session: Option<&'a str>, project: Option<&'a str>) -> DispatchedPair<'a> {
    DispatchedPair {
        session_id: session,
        project_id: project,
    }
}

#[test]
fn check_dispatched_accepts_exactly_the_authorized_session_and_dispatch_project() {
    let scope = scope();

    let outcomes = vec![
        (
            "exact pair",
            scope.check_dispatched(&pair(Some(SESSION), Some(DISPATCH_PROJECT))),
        ),
        (
            "another session",
            scope.check_dispatched(&pair(Some(OTHER_SESSION), Some(DISPATCH_PROJECT))),
        ),
        (
            "no session",
            scope.check_dispatched(&pair(None, Some(DISPATCH_PROJECT))),
        ),
        (
            "another project",
            scope.check_dispatched(&pair(Some(SESSION), Some(OTHER_PROJECT))),
        ),
        (
            "the authorized project instead of the dispatch project",
            scope.check_dispatched(&pair(Some(SESSION), Some(PROJECT))),
        ),
        (
            "no project",
            scope.check_dispatched(&pair(Some(SESSION), None)),
        ),
    ];

    assert_eq!(
        outcomes,
        vec![
            ("exact pair", Ok(())),
            ("another session", Err(ScopeMismatch)),
            ("no session", Err(ScopeMismatch)),
            ("another project", Err(ScopeMismatch)),
            (
                "the authorized project instead of the dispatch project",
                Err(ScopeMismatch)
            ),
            ("no project", Err(ScopeMismatch)),
        ]
    );
}

#[test]
fn check_dispatched_treats_an_absent_id_and_an_empty_id_as_equal() {
    let authority = || {
        EffectAuthority::daemon_owned(DaemonOwnedAuthority {
            pipeline_execution_id: None,
            launcher: LauncherScope::unbound(),
        })
    };
    let absent = AuthorizedScope::new(authority(), None, None, None);
    let empty = AuthorizedScope::new(
        authority(),
        Some(String::new()),
        Some(String::new()),
        Some(String::new()),
    );

    let outcomes = vec![
        (
            "absent scope, empty session",
            absent.check_dispatched(&pair(Some(""), None)),
        ),
        (
            "absent scope, empty project",
            absent.check_dispatched(&pair(None, Some(""))),
        ),
        (
            "empty scope, absent pair",
            empty.check_dispatched(&pair(None, None)),
        ),
        (
            "empty scope, empty pair",
            empty.check_dispatched(&pair(Some(""), Some(""))),
        ),
        (
            "absent scope, a session",
            absent.check_dispatched(&pair(Some(SESSION), None)),
        ),
        (
            "empty scope, a project",
            empty.check_dispatched(&pair(None, Some(DISPATCH_PROJECT))),
        ),
    ];

    assert_eq!(
        outcomes,
        vec![
            ("absent scope, empty session", Ok(())),
            ("absent scope, empty project", Ok(())),
            ("empty scope, absent pair", Ok(())),
            ("empty scope, empty pair", Ok(())),
            ("absent scope, a session", Err(ScopeMismatch)),
            ("empty scope, a project", Err(ScopeMismatch)),
        ]
    );
}

#[test]
fn a_scope_reads_back_the_pair_it_was_built_with() {
    let scope = scope();

    assert_eq!(
        (
            scope.session_id(),
            scope.project_id(),
            scope.dispatch_project_id()
        ),
        (Some(SESSION), Some(PROJECT), Some(DISPATCH_PROJECT))
    );
}

mod run_successor {
    use std::sync::Arc;
    use std::time::Duration;

    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    use gobby_core::schema::{SchemaRunner, schema_identity};
    use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
    use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
    use uuid::Uuid;

    use super::super::{EffectAuthority, Kind};
    use super::*;

    const USER: Uuid = Uuid::from_u128(0x0056_3901);
    const MACHINE: Uuid = Uuid::from_u128(0x0056_3902);
    const OTHER_MACHINE: Uuid = Uuid::from_u128(0x0056_3903);
    const OWN_PROJECT: Uuid = Uuid::from_u128(0x0056_3904);
    const FOREIGN_PROJECT: Uuid = Uuid::from_u128(0x0056_3905);
    const PREDECESSOR: Uuid = Uuid::from_u128(0x0056_3910);
    /// Each run and its child: the live run, then one per broken term.
    const LIVE: (Uuid, Uuid) = (Uuid::from_u128(0x0056_3920), Uuid::from_u128(0x0056_3930));
    const FINISHED: (Uuid, Uuid) = (Uuid::from_u128(0x0056_3921), Uuid::from_u128(0x0056_3931));
    const UNLINKED: (Uuid, Uuid) = (Uuid::from_u128(0x0056_3922), Uuid::from_u128(0x0056_3932));
    const CHILD_ELSEWHERE: (Uuid, Uuid) =
        (Uuid::from_u128(0x0056_3923), Uuid::from_u128(0x0056_3933));
    const CHILD_OFF_MACHINE: (Uuid, Uuid) =
        (Uuid::from_u128(0x0056_3924), Uuid::from_u128(0x0056_3934));
    const RUN_OFF_MACHINE: (Uuid, Uuid) =
        (Uuid::from_u128(0x0056_3925), Uuid::from_u128(0x0056_3935));

    /// An agent authority as a verified token's claims build it.
    fn agent(run: Option<&str>, session_token: bool) -> EffectAuthority {
        EffectAuthority(Kind::Agent {
            session_id: PREDECESSOR.to_string(),
            agent_run_id: run.map(str::to_owned),
            project_id: OWN_PROJECT.to_string(),
            machine_id: MACHINE.to_string(),
            scope_user_id: Some(USER.to_string()),
            session_token,
        })
    }

    fn run_token((run, _): (Uuid, Uuid)) -> EffectAuthority {
        agent(Some(&run.to_string()), false)
    }

    /// A migrated run database holding the predecessor and one run per case.
    async fn database() -> anyhow::Result<(RunDatabase, Arc<Pool>)> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let database = tokio::task::spawn_blocking(move || {
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    Ok(())
                },
            )
        })
        .await??;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-run-successor-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )?);
        pool.transaction(None, async |tx| -> anyhow::Result<()> {
            tx.execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'run-successor@example.test', 'Fixture', 'fixture')",
                &[&USER],
            )
            .await?;
            tx.execute(
                "INSERT INTO machines (id, hostname, owner_user_id)
                 VALUES ($1, 'run-successor-fixture', $3), ($2, 'run-successor-other', $3)",
                &[&MACHINE, &OTHER_MACHINE, &USER],
            )
            .await?;
            tx.execute(
                "INSERT INTO projects (id, name)
                 VALUES ($1, 'run-successor-project'), ($2, 'run-successor-foreign')",
                &[&OWN_PROJECT, &FOREIGN_PROJECT],
            )
            .await?;
            tx.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                       status)
                 VALUES ($1, 'run-successor-predecessor', $2, 'claude', $3, 1, 'expired')",
                &[&PREDECESSOR, &MACHINE, &OWN_PROJECT],
            )
            .await?;
            let cases = [
                (LIVE, "running", MACHINE, OWN_PROJECT, MACHINE, true),
                (FINISHED, "completed", MACHINE, OWN_PROJECT, MACHINE, true),
                (UNLINKED, "running", MACHINE, OWN_PROJECT, MACHINE, false),
                (
                    CHILD_ELSEWHERE,
                    "running",
                    MACHINE,
                    FOREIGN_PROJECT,
                    MACHINE,
                    true,
                ),
                (
                    CHILD_OFF_MACHINE,
                    "running",
                    MACHINE,
                    OWN_PROJECT,
                    OTHER_MACHINE,
                    true,
                ),
                (
                    RUN_OFF_MACHINE,
                    "pending",
                    OTHER_MACHINE,
                    OWN_PROJECT,
                    MACHINE,
                    true,
                ),
            ];
            for (seq, ((run, child), status, run_machine, project, child_machine, linked)) in
                (2_i32..).zip(cases)
            {
                tx.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                           seq_num, status)
                     VALUES ($1, $5, $2, 'claude', $3, $4, 'active')",
                    &[&child, &child_machine, &project, &seq, &child.to_string()],
                )
                .await?;
                tx.execute(
                    "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                             provider, prompt, status, started_at)
                     VALUES ($1, $2, $3, $4, 'claude', 'Fixture prompt', $5, now())",
                    &[&run, &run_machine, &PREDECESSOR, &child, &status],
                )
                .await?;
                if linked {
                    tx.execute(
                        "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                        &[&run, &child],
                    )
                    .await?;
                }
            }
            Ok(())
        })
        .await?;
        Ok((database, pool))
    }

    /// Whether `authority` speaks for `child` as the stored row of `project` and `machine`,
    /// dispatched in `dispatch`.
    async fn speaks(
        pool: &Pool,
        authority: &EffectAuthority,
        child: Uuid,
        (project, machine, dispatch): (Uuid, Uuid, Uuid),
    ) -> bool {
        authority
            .binds_run_successor(pool, (child, project, machine), dispatch)
            .await
    }

    /// The recorded successor of a live, mutually linked run in the token's project and on
    /// its machine is accepted; each term negated once is refused.
    #[tokio::test]
    async fn only_the_live_runs_recorded_successor_is_accepted() -> anyhow::Result<()> {
        let (_database, pool) = database().await?;
        let own = (OWN_PROJECT, MACHINE, OWN_PROJECT);
        let live = run_token(LIVE);
        let mut outcomes = Vec::new();
        for (case, authority, child, stored) in [
            ("the live run's successor", live.clone(), LIVE.1, own),
            (
                "a session that is not the run's child",
                live.clone(),
                FINISHED.1,
                own,
            ),
            ("the predecessor itself", live.clone(), PREDECESSOR, own),
            ("a finished run", run_token(FINISHED), FINISHED.1, own),
            (
                "a child that does not name the run",
                run_token(UNLINKED),
                UNLINKED.1,
                own,
            ),
            (
                "a child in another project",
                run_token(CHILD_ELSEWHERE),
                CHILD_ELSEWHERE.1,
                own,
            ),
            (
                "a child on another machine",
                run_token(CHILD_OFF_MACHINE),
                CHILD_OFF_MACHINE.1,
                own,
            ),
            (
                "a run on another machine",
                run_token(RUN_OFF_MACHINE),
                RUN_OFF_MACHINE.1,
                own,
            ),
            (
                "a stored row in another project",
                live.clone(),
                LIVE.1,
                (FOREIGN_PROJECT, MACHINE, FOREIGN_PROJECT),
            ),
            (
                "a dispatch project other than the token's",
                live.clone(),
                LIVE.1,
                (OWN_PROJECT, MACHINE, FOREIGN_PROJECT),
            ),
            (
                "a stored row on another machine",
                live.clone(),
                LIVE.1,
                (OWN_PROJECT, OTHER_MACHINE, OWN_PROJECT),
            ),
            ("a token with no run", agent(None, false), LIVE.1, own),
            (
                "a token with an empty run",
                agent(Some(""), false),
                LIVE.1,
                own,
            ),
            (
                "a session token naming the run",
                agent(Some(&LIVE.0.to_string()), true),
                LIVE.1,
                own,
            ),
            (
                "a daemon-owned authority",
                EffectAuthority::daemon_owned(DaemonOwnedAuthority {
                    pipeline_execution_id: None,
                    launcher: LauncherScope::unbound(),
                }),
                LIVE.1,
                own,
            ),
        ] {
            outcomes.push((case, speaks(&pool, &authority, child, stored).await));
        }

        let accepted: Vec<&str> = outcomes
            .iter()
            .filter(|(_, speaks)| *speaks)
            .map(|(case, _)| *case)
            .collect();
        assert_eq!(accepted, ["the live run's successor"], "{outcomes:?}");
        Ok(())
    }

    /// #27171 U2. The claim checks refuse before any read: with every pool connection held, a
    /// read would wait out the acquire timeout, yet every refused claim answers at once.
    #[tokio::test]
    async fn refused_claims_answer_before_any_read() -> anyhow::Result<()> {
        let (run_database, _) = database().await?;
        let held = Pool::build(
            run_database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-run-successor-held".into(),
                acquire_timeout: Duration::from_secs(30),
            },
        )?;
        let _first = held.get().await?;
        let _second = held.get().await?;
        let own = (OWN_PROJECT, MACHINE, OWN_PROJECT);
        for (case, authority, stored) in [
            ("a token with no run", agent(None, false), own),
            (
                "a session token naming the run",
                agent(Some(&LIVE.0.to_string()), true),
                own,
            ),
            (
                "a daemon-owned authority",
                EffectAuthority::daemon_owned(DaemonOwnedAuthority {
                    pipeline_execution_id: None,
                    launcher: LauncherScope::unbound(),
                }),
                own,
            ),
            (
                "a stored row in another project",
                run_token(LIVE),
                (FOREIGN_PROJECT, MACHINE, FOREIGN_PROJECT),
            ),
            (
                "a dispatch project other than the token's",
                run_token(LIVE),
                (OWN_PROJECT, MACHINE, FOREIGN_PROJECT),
            ),
            (
                "a stored row on another machine",
                run_token(LIVE),
                (OWN_PROJECT, OTHER_MACHINE, OWN_PROJECT),
            ),
        ] {
            let answered = tokio::time::timeout(
                Duration::from_secs(2),
                speaks(&held, &authority, LIVE.1, stored),
            )
            .await;
            assert_eq!(answered, Ok(false), "{case} answers false with no read");
        }
        Ok(())
    }

    /// A read that fails refuses.
    #[tokio::test]
    async fn a_failed_read_refuses() {
        let unreachable = Pool::build(
            "postgresql://unused@127.0.0.1:1/unused",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-run-successor-unreachable".into(),
                acquire_timeout: Duration::from_millis(200),
            },
        )
        .expect("an unconnected pool");

        assert!(
            !speaks(
                &unreachable,
                &run_token(LIVE),
                LIVE.1,
                (OWN_PROJECT, MACHINE, OWN_PROJECT)
            )
            .await
        );
    }
}
