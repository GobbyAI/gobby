//! The read-only transcript check (#26898 P3): which rows of this hub store a transcript path
//! that the Rust readers would refuse where Python reads it.
//!
//! Every row runs on a fresh database of the isolated test hub and a temporary home that holds
//! the hub id; none reads the user's home or daemon. Without the test database setting every
//! row returns an error.
#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres::{connect_readonly, connect_readwrite_without_grant};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::transcript_check::{CheckError, Count, Outcome, Report, StaleRow, check};
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

const USER: Uuid = Uuid::from_u128(0x52100000000040008000000000000001);
const PROJECT: Uuid = Uuid::from_u128(0x52100000000040008000000000000002);
const HUB: Uuid = Uuid::from_u128(0x52100000000040008000000000000003);
const OTHER_MACHINE: Uuid = Uuid::from_u128(0x52100000000040008000000000000004);

/// A session row to seed.
struct Seed {
    name: &'static str,
    machine: Uuid,
    source: &'static str,
    status: &'static str,
    path: Option<String>,
}

impl Seed {
    fn hub(name: &'static str, source: &'static str, status: &'static str, path: &Path) -> Self {
        Self {
            name,
            machine: HUB,
            source,
            status,
            path: Some(path.display().to_string()),
        }
    }
}

/// The session id seeded for `name`.
fn id(name: &str) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, name.as_bytes())
}

/// A temporary user home and Gobby home. The Gobby home holds the hub id; the user home holds
/// the default transcript folders.
struct Home {
    dir: TempDir,
    user: PathBuf,
    gobby: PathBuf,
}

impl Home {
    fn new(machine_id: Option<&str>) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let user = dir.path().join("home");
        let gobby = dir.path().join("gobby-home");
        fs::create_dir_all(&user)?;
        fs::create_dir_all(&gobby)?;
        if let Some(machine_id) = machine_id {
            fs::write(gobby.join("machine_id"), machine_id)?;
        }
        Ok(Self { dir, user, gobby })
    }

    fn hub() -> Result<Self> {
        Self::new(Some(&HUB.to_string()))
    }

    /// The folders with Claude's set to `claude`; every other source keeps its default.
    fn folders(&self, claude: Option<&Path>) -> TranscriptFolders {
        let mut config = ConfigEpoch::unpublished();
        if let Some(claude) = claude {
            Arc::make_mut(&mut config.active_values).insert(
                "session_lifecycle.claude_transcript_dir".to_owned(),
                json!(claude),
            );
        }
        TranscriptFolders::new(&self.user, Some(&config))
    }

    /// Writes `path` with a line of text, creating its folders.
    fn file(&self, path: &Path) -> Result<()> {
        fs::create_dir_all(path.parent().context("file has a folder")?)?;
        fs::write(path, "{\"type\":\"user\"}\n")?;
        Ok(())
    }
}

/// A fresh migrated database on the test hub with the hub machine, another machine, and the
/// `seeds` rows. `test` gets its URL. The database is dropped afterwards.
fn with_hub<T>(seeds: &[Seed], test: impl FnOnce(&str) -> Result<T>) -> Result<T> {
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
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(&format!(
        r#"INSERT INTO users (id, email, name, password_hash)
         VALUES ('{USER}', 'transcripts@example.test', 'Synthetic', 'synthetic');
         INSERT INTO machines (id, hostname, owner_user_id)
         VALUES ('{HUB}', 'hub', '{USER}'), ('{OTHER_MACHINE}', 'node', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture-project');"#
    ))?;
    for seed in seeds {
        let session = id(seed.name);
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
             transcript_path) VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &[
                &session,
                &seed.name,
                &seed.machine,
                &seed.source,
                &PROJECT,
                &seed.status,
                &seed.path,
            ],
        )?;
    }
    drop(client);
    let result = test(database.url());
    database.teardown()?;
    result
}

/// Every session row as text, to show the check changed none.
fn sessions(url: &str) -> Result<Vec<String>> {
    let mut client = connect_readwrite_without_grant(url)?;
    Ok(client
        .query(
            "SELECT id::text || '|' || status || '|' || coalesce(transcript_path, '<null>') \
             || '|' || updated_at::text FROM sessions ORDER BY id",
            &[],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// The stale rows as (session id, outcome).
fn stale(report: &Report) -> BTreeMap<Uuid, Outcome> {
    report
        .stale
        .iter()
        .map(|row| (row.session_id, row.outcome))
        .collect()
}

/// The count for `source` and `outcome`, or zero counts when none is reported.
fn count(report: &Report, source: &str, outcome: Outcome) -> (u64, u64) {
    report
        .counts
        .iter()
        .find(|count| count.source == source && count.outcome == outcome)
        .map_or((0, 0), |count| (count.live, count.other))
}

/// The layout every outcome needs, under one home. Claude's folder is set to `claude-now`,
/// so the default `.claude/projects` is a folder Claude used before the setting changed.
struct Outcomes {
    home: Home,
    folders: TranscriptFolders,
    seeds: Vec<Seed>,
    expected: BTreeMap<Uuid, Outcome>,
    /// Names of every folder and file the layout made, none of which a report may print.
    names: Vec<String>,
}

fn outcomes() -> Result<Outcomes> {
    let home = Home::hub()?;
    let user = home.user.clone();
    let now = user.join("claude-now");
    let before = user.join(".claude/projects");
    fs::create_dir_all(user.join(".codex/sessions"))?;

    // ok: a plain file, and one whose project folder became a link that still leads inside.
    let plain = now.join("proj-plain/plain.jsonl");
    home.file(&plain)?;
    home.file(&now.join("proj-real/inside.jsonl"))?;
    symlink(now.join("proj-real"), now.join("proj-linked-in"))?;
    let linked_in = now.join("proj-linked-in/inside.jsonl");

    // missing: the name resolves inside the folder, but no file is there.
    let gone = now.join("proj-plain/gone.jsonl");

    // outside_root: stored before the folder setting changed; under another provider's folder;
    // a project folder that became a link leading out of the folder.
    let changed = before.join("proj-old/changed.jsonl");
    home.file(&changed)?;
    home.file(&user.join("elsewhere/escaped.jsonl"))?;
    symlink(user.join("elsewhere"), now.join("proj-linked-out"))?;
    let linked_out = now.join("proj-linked-out/escaped.jsonl");

    // no_root: an unknown source; Grok's folder missing; Droid's folder itself a link.
    let droid_real = user.join("droid-real");
    home.file(&droid_real.join("proj-droid/droid.jsonl"))?;
    fs::create_dir_all(user.join(".factory"))?;
    symlink(&droid_real, user.join(".factory/sessions"))?;
    let droid = user.join(".factory/sessions/proj-droid/droid.jsonl");
    let grok = user.join(".grok/sessions/proj-grok/thread/updates.jsonl");

    // refused_file: a linked file inside the folder; a file with a second hard link.
    let link_file = now.join("proj-plain/link-file.jsonl");
    symlink(&plain, &link_file)?;
    let hard = now.join("proj-plain/hard-one.jsonl");
    home.file(&hard)?;
    fs::hard_link(&hard, now.join("proj-plain/hard-two.jsonl"))?;

    // unreadable: a file inside the folder that its owner may not read.
    let locked = now.join("proj-plain/locked.jsonl");
    home.file(&locked)?;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;

    let rows = [
        ("ok-plain", "claude", &plain, Outcome::Ok),
        ("ok-linked-in", "claude", &linked_in, Outcome::Ok),
        ("missing", "claude", &gone, Outcome::Missing),
        ("outside-changed", "claude", &changed, Outcome::OutsideRoot),
        ("outside-provider", "codex", &plain, Outcome::OutsideRoot),
        (
            "outside-linked-out",
            "claude",
            &linked_out,
            Outcome::OutsideRoot,
        ),
        ("no-root-unknown", "mystery", &plain, Outcome::NoRoot),
        ("no-root-grok", "grok", &grok, Outcome::NoRoot),
        ("no-root-droid", "droid", &droid, Outcome::NoRoot),
        ("refused-link", "claude", &link_file, Outcome::RefusedFile),
        ("refused-hard", "claude", &hard, Outcome::RefusedFile),
        ("unreadable", "claude", &locked, Outcome::Unreadable),
    ];
    let seeds = rows
        .iter()
        .map(|(name, source, path, _)| Seed::hub(name, source, "active", path))
        .collect();
    let expected = rows
        .iter()
        .map(|(name, _, _, outcome)| (id(name), *outcome))
        .collect();
    let names = [
        "home",
        "gobby-home",
        "claude-now",
        ".claude",
        "proj-plain",
        "plain.jsonl",
        "proj-real",
        "proj-linked-in",
        "inside.jsonl",
        "gone.jsonl",
        "proj-old",
        "changed.jsonl",
        "elsewhere",
        "escaped.jsonl",
        "proj-linked-out",
        "droid-real",
        "proj-droid",
        "droid.jsonl",
        ".factory",
        ".grok",
        "proj-grok",
        "updates.jsonl",
        "link-file.jsonl",
        "hard-one.jsonl",
        "hard-two.jsonl",
        "locked.jsonl",
    ]
    .map(str::to_owned)
    .into_iter()
    .chain([
        home.dir.path().display().to_string(),
        home.dir.path().canonicalize()?.display().to_string(),
    ])
    .collect();
    let folders = home.folders(Some(&now));
    Ok(Outcomes {
        home,
        folders,
        seeds,
        expected,
        names,
    })
}

/// Row 1: each row gets the outcome its stored path gives, and exactly the stale ones are
/// listed. The check changes no session row and no file.
#[test]
fn each_outcome_is_named_and_only_stale_rows_are_listed() -> Result<()> {
    let layout = outcomes()?;
    let plain = layout.home.user.join("claude-now/proj-plain/plain.jsonl");
    let before_file = fs::read(&plain)?;
    with_hub(&layout.seeds, |url| {
        let before = sessions(url)?;
        let report = check(url, &layout.home.gobby, &layout.folders)?;
        let wanted: BTreeMap<Uuid, Outcome> = layout
            .expected
            .iter()
            .filter(|(_, outcome)| outcome.is_stale())
            .map(|(session, outcome)| (*session, *outcome))
            .collect();
        ensure!(stale(&report) == wanted, "stale rows: {:?}", report.stale);
        ensure!(wanted.len() == 9, "the layout has nine stale rows");
        ensure!(count(&report, "claude", Outcome::Ok) == (2, 0));
        ensure!(count(&report, "claude", Outcome::Missing) == (1, 0));
        ensure!(count(&report, "claude", Outcome::OutsideRoot) == (2, 0));
        ensure!(count(&report, "codex", Outcome::OutsideRoot) == (1, 0));
        ensure!(count(&report, "mystery", Outcome::NoRoot) == (1, 0));
        ensure!(count(&report, "grok", Outcome::NoRoot) == (1, 0));
        ensure!(count(&report, "droid", Outcome::NoRoot) == (1, 0));
        ensure!(count(&report, "claude", Outcome::RefusedFile) == (2, 0));
        ensure!(count(&report, "claude", Outcome::Unreadable) == (1, 0));
        let total: u64 = report.counts.iter().map(|c| c.live + c.other).sum();
        ensure!(total == 12, "every checked row is counted once: {total}");
        ensure!(report.exit_code() == 1);
        ensure!(sessions(url)? == before, "the check changed a session row");
        Ok(())
    })?;
    ensure!(fs::read(&plain)? == before_file, "the check changed a file");
    Ok(())
}

/// Row 2: another machine's row, expired and deleted rows, and rows with no usable stored
/// path are not checked. Each of those stores a path that would be stale.
#[test]
fn rows_no_reader_opens_are_not_checked() -> Result<()> {
    let home = Home::hub()?;
    let now = home.user.join("claude-now");
    let outside = home.user.join("elsewhere/escaped.jsonl");
    home.file(&outside)?;
    fs::create_dir_all(&now)?;
    let seeds = vec![
        Seed::hub("checked", "claude", "active", &outside),
        Seed {
            machine: OTHER_MACHINE,
            ..Seed::hub("other-machine", "claude", "active", &outside)
        },
        Seed::hub("expired", "claude", "expired", &outside),
        Seed::hub("deleted", "claude", "deleted", &outside),
        Seed {
            path: Some(String::new()),
            ..Seed::hub("empty-path", "claude", "active", &outside)
        },
        Seed {
            path: Some("missing_transcript".to_owned()),
            ..Seed::hub("sentinel-path", "claude", "active", &outside)
        },
        Seed {
            path: None,
            ..Seed::hub("null-path", "claude", "active", &outside)
        },
    ];
    let folders = home.folders(Some(&now));
    with_hub(&seeds, |url| {
        let report = check(url, &home.gobby, &folders)?;
        let expected = BTreeMap::from([(id("checked"), Outcome::OutsideRoot)]);
        ensure!(stale(&report) == expected, "stale rows: {:?}", report.stale);
        let total: u64 = report.counts.iter().map(|c| c.live + c.other).sum();
        ensure!(total == 1, "only the hub's live row is checked: {total}");
        Ok(())
    })
}

/// Row 3: a completed row with a stale path is reported under other and still makes the
/// check fail.
#[test]
fn a_stale_row_that_is_not_live_counts_as_other_and_fails_the_check() -> Result<()> {
    let home = Home::hub()?;
    let now = home.user.join("claude-now");
    let outside = home.user.join("elsewhere/escaped.jsonl");
    home.file(&outside)?;
    fs::create_dir_all(&now)?;
    let seeds = vec![Seed::hub("completed", "claude", "completed", &outside)];
    let folders = home.folders(Some(&now));
    with_hub(&seeds, |url| {
        let report = check(url, &home.gobby, &folders)?;
        let expected = vec![StaleRow {
            session_id: id("completed"),
            source: "claude".to_owned(),
            status: "completed".to_owned(),
            outcome: Outcome::OutsideRoot,
        }];
        ensure!(report.stale == expected, "stale rows: {:?}", report.stale);
        let counted = Count {
            source: "claude".to_owned(),
            outcome: Outcome::OutsideRoot,
            live: 0,
            other: 1,
        };
        ensure!(
            report.counts == vec![counted],
            "counts: {:?}",
            report.counts
        );
        ensure!(report.exit_code() == 1);
        Ok(())
    })
}

/// Row 4: the text and the JSON name each stale row by its session id and print no path or
/// folder; the JSON keeps its fixed field set. The error classes print no cause.
#[test]
fn the_report_names_no_path_and_keeps_its_fields() -> Result<()> {
    let layout = outcomes()?;
    with_hub(&layout.seeds, |url| {
        let report = check(url, &layout.home.gobby, &layout.folders)?;
        let text = report.render_text();
        let json = serde_json::to_value(&report)?;
        let rendered = serde_json::to_string(&json)?;
        for (session, outcome) in layout.expected.iter().filter(|(_, o)| o.is_stale()) {
            let line = format!("{session}");
            ensure!(text.contains(&line), "text lacks stale row {line}");
            ensure!(rendered.contains(&line), "json lacks stale row {line}");
            ensure!(text.contains(outcome.as_str()));
        }
        for name in &layout.names {
            ensure!(!text.contains(name.as_str()), "text names {name}");
            ensure!(!rendered.contains(name.as_str()), "json names {name}");
        }
        ensure!(!text.contains(url) && !rendered.contains(url));
        let keys = |value: &Value| -> Result<BTreeSet<String>> {
            Ok(value
                .as_object()
                .context("an object")?
                .keys()
                .cloned()
                .collect())
        };
        ensure!(keys(&json)? == BTreeSet::from(["counts".into(), "stale".into()]));
        let stale_rows = json["stale"].as_array().context("stale rows")?;
        ensure!(
            stale_rows.len() == 9,
            "nine stale rows: {}",
            stale_rows.len()
        );
        let row_keys = BTreeSet::from([
            "session_id".to_owned(),
            "source".to_owned(),
            "status".to_owned(),
            "outcome".to_owned(),
        ]);
        for row in stale_rows {
            ensure!(keys(row)? == row_keys, "stale row fields: {row}");
        }
        let count_keys = BTreeSet::from([
            "source".to_owned(),
            "outcome".to_owned(),
            "live".to_owned(),
            "other".to_owned(),
        ]);
        for count in json["counts"].as_array().context("counts")? {
            ensure!(keys(count)? == count_keys, "count fields: {count}");
        }
        Ok(())
    })?;
    for (error, class) in [
        (CheckError::NoHubId, "no hub id"),
        (CheckError::ConfigUnreadable, "config unreadable"),
        (CheckError::DatabaseUnreachable, "database unreachable"),
    ] {
        ensure!(error.to_string() == class, "{error:?} prints {error}");
        ensure!(error.exit_code() == 2);
    }
    Ok(())
}

/// Row 5: exit 0 with no stale row, 1 with one, and 2 when the check cannot run: no usable
/// hub id, or a database that cannot be reached. Exit 2 prints its class only.
#[test]
fn the_exit_code_is_the_activation_condition() -> Result<()> {
    let home = Home::hub()?;
    let now = home.user.join("claude-now");
    let plain = now.join("proj-plain/plain.jsonl");
    home.file(&plain)?;
    let outside = home.user.join("elsewhere/escaped.jsonl");
    home.file(&outside)?;
    let folders = home.folders(Some(&now));

    with_hub(&[Seed::hub("clean", "claude", "active", &plain)], |url| {
        let report = check(url, &home.gobby, &folders)?;
        ensure!(count(&report, "claude", Outcome::Ok) == (1, 0));
        ensure!(report.exit_code() == 0, "no stale row exits 0");
        Ok(())
    })?;

    with_hub(&[Seed::hub("stale", "claude", "active", &outside)], |url| {
        let report = check(url, &home.gobby, &folders)?;
        ensure!(report.stale.len() == 1, "stale rows: {:?}", report.stale);
        ensure!(report.exit_code() == 1, "one stale row exits 1");

        let nil = Uuid::nil().to_string();
        for machine_id in [
            None,
            Some(""),
            Some("   \n"),
            Some(nil.as_str()),
            Some("hub"),
        ] {
            let unnamed = Home::new(machine_id)?;
            match check(url, &unnamed.gobby, &folders) {
                Err(CheckError::NoHubId) => {}
                other => bail!("machine id {machine_id:?} gave {other:?}"),
            }
        }

        let (server, _) = url.rsplit_once('/').context("the URL names a database")?;
        let absent = format!("{server}/absent_{}", Uuid::new_v4().simple());
        match check(&absent, &home.gobby, &folders) {
            Err(error) => {
                ensure!(error == CheckError::DatabaseUnreachable, "gave {error:?}");
                ensure!(error.exit_code() == 2);
                let printed = error.to_string();
                ensure!(!printed.contains(server) && !printed.contains("absent_"));
            }
            Ok(report) => bail!("an unreachable database gave {report:?}"),
        }
        Ok(())
    })
}

/// S1: the connection the check reads through refuses a write.
#[test]
fn the_read_only_connection_refuses_a_write() -> Result<()> {
    with_hub(&[], |url| {
        let mut client = connect_readonly(url)?;
        let refused = client.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'written')",
            &[&Uuid::new_v4()],
        );
        let Err(error) = refused else {
            bail!("a write through the read-only connection succeeded");
        };
        // 25006: read_only_sql_transaction.
        ensure!(
            error.code().map(|code| code.code()) == Some("25006"),
            "the write failed for another reason: {error}"
        );
        Ok(())
    })
}
