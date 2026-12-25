#![cfg(unix)]

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    process::Command,
    time::Duration,
};

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_plans::{
    completed_sections::{CompletedSectionsError, LandingRoots, completed_plan_sections},
    completion::{CoverageOwner, classify_section_completion},
    document::{PlanKind, PlanSectionDetails, collect_section_details},
};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use tokio_postgres::NoTls;
use uuid::{Uuid, uuid};

const PRIMARY: Uuid = uuid!("10000000-0000-0000-0000-000000000001");

/// Commits of the fixture checkouts that the seeded tasks record.
struct Commits {
    recorded: String,
    shared_only: String,
}

#[test]
fn awaiting_proof_names_each_sole_undelivered_owner() {
    let details = details();
    let a1 = ["covers:7:A1:A1.1", "covers:7:A1:A1.2"];
    let a2 = ["covers:7:A2:A2.1"];
    let a3 = ["covers:7:A3:A3.1"];
    let a4 = ["covers:7:A4:A4.1"];
    let a5 = ["covers:7:A5:A5.1"];
    let a6 = ["covers:7:A6:A6.1"];
    let owners = [
        owner("t1", &a1, None),
        owner("t2", &a2, None),
        owner("t3", &a3, Some("done")),
        owner("t5a", &a5, None),
        owner("t5b", &a5, None),
        owner("t6", &a6, Some("wont_do")),
        owner("t4", &a4, Some("failed")),
    ];
    let result = classify_section_completion("project", "7", &details, &owners)
        .expect("project and plan identified");
    assert_eq!(result.completed, BTreeSet::from(["A3"]));
    assert_eq!(
        result.awaiting_proof,
        BTreeMap::from([
            ("A1", "t1".to_owned()),
            ("A2", "t2".to_owned()),
            ("A4", "t4".to_owned()),
        ])
    );
}

#[test]
fn a_sole_owner_completes_by_delivery_recorded_commit_or_marked_commit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let shared = root.join("shared");
    let validated = root.join("validated");
    let commits = checkouts(&shared, &validated);
    with_tasks(&seed(&commits), async |pool| {
        let details = details();
        let roots = landing_roots(&shared, &validated).expect("owned common directory");
        let proven = completed_plan_sections(&pool, PRIMARY, "7", &details, Some(roots))
            .await
            .expect("owners read");
        assert_eq!(proven.completed, BTreeSet::from(["A1", "A3", "A4"]));
        assert_eq!(proven.executed, BTreeSet::from(["A3"]));
        assert!(
            proven.awaiting_proof.is_empty(),
            "every awaiting owner proven or not"
        );

        let unproven = completed_plan_sections(&pool, PRIMARY, "7", &details, None)
            .await
            .expect("owners read");
        assert_eq!(unproven.completed, BTreeSet::from(["A3"]));
        assert_eq!(unproven.executed, BTreeSet::from(["A3"]));
        assert!(
            unproven.awaiting_proof.is_empty(),
            "no roots proves nothing"
        );

        let missing = root.join("missing");
        let empty = Path::new("");
        for (name, shared, validated) in [
            (
                "a missing shared root",
                missing.as_path(),
                validated.as_path(),
            ),
            ("an empty shared root", empty, validated.as_path()),
            ("an empty validated root", shared.as_path(), empty),
        ] {
            let roots = landing_roots(shared, validated);
            assert!(roots.is_none(), "{name} supplies no roots");
            let failed = completed_plan_sections(&pool, PRIMARY, "7", &details, roots)
                .await
                .expect("owners read");
            assert_eq!(
                failed.completed,
                BTreeSet::from(["A3"]),
                "{name} proves nothing"
            );
        }
        Ok(())
    })
}

fn landing_roots(shared: &Path, validated: &Path) -> Option<LandingRoots> {
    let checkout = gobby_core::git_checkout::CheckoutIdentity::at_path(validated).ok()?;
    LandingRoots::verify(shared, checkout)
}

#[test]
fn changed_identity_between_read_and_proof_cannot_complete() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let shared = root.join("shared");
    let validated = root.join("validated");
    let commits = checkouts(&shared, &validated);
    let replacement = root.join("replacement");
    git(
        &root,
        &[
            "clone",
            "--quiet",
            "--no-local",
            shared.to_str().expect("fixture path"),
            replacement.to_str().expect("fixture path"),
        ],
    );
    std::fs::write(shared.join("plan.md"), b"plan bytes")?;
    let read = gobby_plans::plan_file::read_plan_file(&shared, Path::new("plan.md"), 10)
        .expect("sealed plan read");
    assert_eq!(read.bytes, b"plan bytes");
    let observed = read.checkout.expect("read captured checkout identity");
    let roots = LandingRoots::verify(&shared, observed.clone()).expect("owned before swap");

    std::fs::rename(shared.join(".git"), root.join("original-metadata"))?;
    std::fs::rename(replacement.join(".git"), shared.join(".git"))?;
    assert!(LandingRoots::verify(&shared, observed).is_none());
    assert!(
        landing_roots(&shared, &shared).is_some(),
        "new metadata is a real checkout"
    );

    with_tasks(&seed(&commits), async |pool| {
        let details = details();
        let completion = completed_plan_sections(&pool, PRIMARY, "7", &details, Some(roots))
            .await
            .expect("owners read");
        assert_eq!(completion.completed, BTreeSet::from(["A3"]));
        Ok(())
    })
}

#[test]
fn a_failed_lookup_or_missing_plan_is_an_error() -> Result<()> {
    let commits = Commits {
        recorded: "1".repeat(40),
        shared_only: "2".repeat(40),
    };
    let hide = format!(
        "{}ALTER TABLE tasks RENAME TO hidden_tasks;",
        seed(&commits)
    );
    with_tasks(&hide, async |pool| {
        let details = details();
        assert!(matches!(
            completed_plan_sections(&pool, PRIMARY, "7", &details, None).await,
            Err(CompletedSectionsError::OwnersUnavailable(_))
        ));
        assert!(matches!(
            completed_plan_sections(&pool, PRIMARY, "", &details, None).await,
            Err(CompletedSectionsError::Identity(_))
        ));
        Ok(())
    })
}

fn details() -> PlanSectionDetails<'static> {
    let mut lines = Vec::new();
    for (heading, items) in [
        (
            "## A1 Deliver one",
            &["- A1.1 - file: one.rs", "- A1.2 - file: two.rs"][..],
        ),
        ("## A2 Deliver two", &["- A2.1 - file: three.rs"][..]),
        ("## A3 Deliver three", &["- A3.1 - file: four.rs"][..]),
        ("## A4 Deliver four", &["- A4.1 - file: five.rs"][..]),
        ("## A5 Deliver five", &["- A5.1 - file: six.rs"][..]),
        ("## A6 Deliver six", &["- A6.1 - file: seven.rs"][..]),
        ("## A7 Deliver seven", &["- A7.1 - file: eight.rs"][..]),
    ] {
        lines.extend([heading, "kind: deliverable", "**Acceptance:**"]);
        lines.extend(items);
    }
    collect_section_details(&lines, PlanKind::Implementation)
}

fn owner<'a>(
    task_id: &'a str,
    labels: &'a [&'a str],
    closed_reason: Option<&'a str>,
) -> CoverageOwner<'a> {
    CoverageOwner {
        task_id,
        project_id: "project",
        labels,
        is_epic: false,
        is_closed: closed_reason.is_some(),
        closed_reason,
        has_landed_commit: false,
    }
}

/// A shared checkout and a linked validated worktree at the shared HEAD, then one commit
/// that only the shared checkout reaches.
fn checkouts(shared: &Path, validated: &Path) -> Commits {
    std::fs::create_dir(shared).expect("checkout directory");
    git(
        shared,
        &["init", "--quiet", "--template=", "--initial-branch=main"],
    );
    let recorded = commit(shared, "Recorded landing");
    commit(shared, "[sample-#901] feat: marked landing");
    let validated = validated.to_str().expect("fixture path");
    git(shared, &["worktree", "add", "--detach", validated, "HEAD"]);
    let shared_only = commit(shared, "Shared only");
    Commits {
        recorded,
        shared_only,
    }
}

/// A1 recorded landing, A2 commit only on the shared side, A3 delivered, A4 marked landing by
/// sequence number, A5 two owners, A6 a won't-do owner, A7 owned only in another project.
fn seed(commits: &Commits) -> String {
    let Commits {
        recorded,
        shared_only,
    } = commits;
    format!(
        "
    INSERT INTO projects (id, name) VALUES
      ('10000000-0000-0000-0000-000000000001', 'sample-one'),
      ('10000000-0000-0000-0000-000000000002', 'sample-two');
    INSERT INTO tasks (id, project_id, title, validation_criteria, labels, commits, seq_num,
                       closed_at, closed_reason)
    SELECT task_key::uuid, project_key::uuid, 'Owner ' || task_key, 'Criteria',
           labels::jsonb, commits::jsonb, seq_num,
           CASE WHEN reason IS NOT NULL THEN TIMESTAMPTZ '2026-02-01 00:00:00Z' END, reason
      FROM (VALUES
        ('30000000-0000-0000-0000-000000000001', '10000000-0000-0000-0000-000000000001',
         '[\"covers:7:A1:A1.1\", \"covers:7:A1:A1.2\"]', '[\"{recorded}\"]', 1, NULL),
        ('30000000-0000-0000-0000-000000000002', '10000000-0000-0000-0000-000000000001',
         '[\"covers:7:A2:A2.1\"]', '[\"{shared_only}\"]', 2, NULL),
        ('30000000-0000-0000-0000-000000000003', '10000000-0000-0000-0000-000000000001',
         '[\"covers:7:A3:A3.1\"]', NULL, 3, 'done'),
        ('30000000-0000-0000-0000-000000000004', '10000000-0000-0000-0000-000000000001',
         '[\"covers:7:A4:A4.1\"]', '[]', 901, NULL),
        ('30000000-0000-0000-0000-000000000005', '10000000-0000-0000-0000-000000000001',
         '[\"covers:7:A5:A5.1\"]', '[\"{recorded}\"]', 5, NULL),
        ('30000000-0000-0000-0000-000000000006', '10000000-0000-0000-0000-000000000001',
         '[\"covers:7:A5:A5.1\"]', '[\"{recorded}\"]', 6, NULL),
        ('30000000-0000-0000-0000-000000000007', '10000000-0000-0000-0000-000000000001',
         '[\"covers:7:A6:A6.1\"]', '[\"{recorded}\"]', 7, 'wont_do'),
        ('30000000-0000-0000-0000-000000000008', '10000000-0000-0000-0000-000000000002',
         '[\"covers:7:A7:A7.1\"]', '[\"{recorded}\"]', 8, NULL)
      ) AS seed(task_key, project_key, labels, commits, seq_num, reason);"
    )
}

fn with_tasks(seed: &str, test: impl AsyncFnOnce(Pool) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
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
            let seeded = client.batch_execute(seed).await;
            drop(client);
            connection.await??;
            seeded?;
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-plans-completed-section-tests".to_owned(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            test(pool).await
        });
    database.teardown()?;
    result
}

fn commit(path: &Path, subject: &str) -> String {
    git(path, &["commit", "--quiet", "--allow-empty", "-m", subject]);
    git(path, &["rev-parse", "HEAD"])
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("fixture Git path"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .current_dir(path)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()
        .expect("run Git in fixture checkout");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8 fixture output")
        .trim()
        .to_owned()
}
