//! `POST /api/sessions/restore-transcripts`, the daemon half of `gobby sessions restore --all`
//! (#26880, RED 4783). Python's command is `src/gobby/cli/sessions.py` `restore_transcript`.
//!
//! Each archive in the archive folder whose name ends in `.jsonl.gz` is restored to the
//! recorded transcript path of this machine's newest row for that external id. Items keep
//! Python's shapes and reasons. The named differences are listed in the #26880 plan: name order,
//! this machine's rows only, the newest row, a trailing-suffix strip, a reason for paths outside
//! the transcript folders, a machine proof first, non-UTF-8 names unlisted, linked archives
//! refused, and an archive folder that is never created. Every row, file and folder here is
//! synthetic.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::postgres_pool::TransactionError;
use gobby_sessions::transcript_restore_all::{
    RestoreAllError, RestoreItem, owned_row_by_external_id, restore_all,
};

use super::*;

const BATCH: &str = "/api/sessions/restore-transcripts";
const MARKER: &str = "x-gobby-restore-batch";
const FOREIGN: &str = "Session belongs to another machine";

/// The batch route's status, headers and body; `authorized` sends the fixture's API key.
async fn batch(
    door: &FrontDoor,
    method: &str,
    authorized: bool,
) -> Result<(u16, HeaderMap, Vec<u8>)> {
    let mut builder = Request::builder()
        .method(method)
        .uri(BATCH)
        .header("host", "localhost");
    if authorized {
        builder = builder.header(
            "authorization",
            "Bearer gobby_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hP",
        );
    }
    let response = door
        .handle(
            builder.body(Body::empty())?,
            "127.0.0.1:4000".parse()?,
            false,
        )
        .await;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await?.to_bytes().to_vec();
    Ok((status, headers, bytes))
}

/// A marked 200 with a JSON list: the list.
async fn restored_list(door: &FrontDoor) -> Result<Value> {
    let (status, headers, body) = batch(door, "POST", true).await?;
    let body: Value = serde_json::from_slice(&body)
        .with_context(|| format!("{status}: {}", String::from_utf8_lossy(&body)))?;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        headers.get(MARKER).and_then(|value| value.to_str().ok()),
        Some("native")
    );
    assert_eq!(
        headers
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    Ok(body)
}

fn archives(home: &Path) -> PathBuf {
    home.join("session_transcripts")
}

/// Archive `text` under the file name `name` in the archive folder.
fn archive_named(home: &Path, name: &str, text: &str) -> Result<()> {
    fs::create_dir_all(archives(home))?;
    write_blocked_gzip(
        &mut Cursor::new(text.as_bytes()),
        &archives(home).join(name),
        65536,
    )?;
    Ok(())
}

/// A session row of `machine` for `external_id`; `age_hours` sets `updated_at` that far back.
async fn add_row(
    pool: &Pool,
    seq: i32,
    external_id: &str,
    machine: Uuid,
    path: Option<&Path>,
    age_hours: i32,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    let path = path
        .map(|path| path.to_str().context("row path"))
        .transpose()?;
    pool.get()
        .await?
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, transcript_path, updated_at)
             VALUES ($1, $2, $3, 'claude', $4, $5, 'active', $6, now() - make_interval(hours => $7))",
            &[&id, &external_id, &machine, &PROJECT, &seq, &path, &age_hours],
        )
        .await?;
    Ok(id)
}

async fn row_snapshot(pool: &Pool, id: Uuid) -> Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT to_jsonb(sessions) FROM sessions WHERE id = $1",
            &[&id],
        )
        .await?
        .get(0))
}

fn restored(id: Uuid, path: &Path) -> Value {
    json!({"session_id": id, "path": path, "status": "restored"})
}

fn no_session(external_id: &str) -> Value {
    json!({"external_id": external_id, "status": "skipped", "reason": "no session/path"})
}

fn original_exists(id: Uuid) -> Value {
    json!({"session_id": id, "status": "skipped", "reason": "original exists"})
}

fn outside(id: Uuid) -> Value {
    json!({"session_id": id, "status": "skipped", "reason": "outside transcript folders"})
}

/// Each item's keys, in the order the body lists them.
fn key_orders(list: &Value) -> Vec<Vec<String>> {
    list.as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    item.as_object()
                        .map(|object| object.keys().cloned().collect())
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The configuration the fixture door runs with: the Claude transcript folder is `work`.
fn fixture_config(home: &Path) -> ConfigEpoch {
    let mut config = ConfigEpoch::unpublished();
    Arc::make_mut(&mut config.active_values).insert(
        "session_lifecycle.claude_transcript_dir".into(),
        json!(home.join("work")),
    );
    config
}

/// R1: two owned archives restore in name order, byte for byte, in Python's item shape and key
/// order, under the marker, and no processing state changes.
#[test]
fn restore_all_restores_owned_archives_in_name_order() -> Result<()> {
    let (first, second) = (
        one_message("Synthetic first."),
        one_message("Synthetic second."),
    );
    let (list, files, before, after, expected) =
        row_fixture("", async |home, pool, primary, _| {
            let root = primary.parent().context("fixture root")?;
            let (a_path, b_path) = (root.join("a.jsonl"), root.join("b.jsonl"));
            let a = add_row(&pool, 10, "ext-a", MACHINE, Some(&a_path), 0).await?;
            let b = add_row(&pool, 11, "ext-b", MACHINE, Some(&b_path), 0).await?;
            archive_named(home, "ext-b.jsonl.gz", &second)?;
            archive_named(home, "ext-a.jsonl.gz", &first)?;
            let before = (row_snapshot(&pool, a).await?, row_snapshot(&pool, b).await?);
            let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
            let list = restored_list(&door).await?;
            let after = (row_snapshot(&pool, a).await?, row_snapshot(&pool, b).await?);
            let files = (fs::read_to_string(&a_path)?, fs::read_to_string(&b_path)?);
            Ok((
                list,
                files,
                before,
                after,
                json!([restored(a, &a_path), restored(b, &b_path)]),
            ))
        })?;
    assert_eq!(list, expected);
    assert_eq!(
        key_orders(&list),
        vec![vec!["session_id", "path", "status"]; 2]
    );
    assert_eq!(files, (first, second));
    assert_eq!(before, after);
    Ok(())
}

/// R2: no row, a NULL or empty recorded path, and another machine's row are all Python's
/// `no session/path`, and nothing is written.
#[test]
fn restore_all_skips_archives_without_an_owned_row_and_path() -> Result<()> {
    let text = one_message("Synthetic archived.");
    let (list, remote_written) = row_fixture("", async |home, pool, primary, _| {
        let root = primary.parent().context("fixture root")?;
        add_row(&pool, 10, "ext-null", MACHINE, None, 0).await?;
        let empty = add_row(&pool, 11, "ext-empty", MACHINE, None, 0).await?;
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET transcript_path = '' WHERE id = $1",
                &[&empty],
            )
            .await?;
        for name in ["ext-empty", "ext-none", "ext-null", "synthetic-remote"] {
            archive_named(home, &format!("{name}.jsonl.gz"), &text)?;
        }
        let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
        let list = restored_list(&door).await?;
        Ok((list, root.join("unavailable.jsonl").try_exists()?))
    })?;
    assert_eq!(
        list,
        json!([
            no_session("ext-empty"),
            no_session("ext-none"),
            no_session("ext-null"),
            no_session("synthetic-remote"),
        ])
    );
    assert_eq!(key_orders(&list)[0], ["external_id", "status", "reason"]);
    assert!(!remote_written);
    Ok(())
}

/// R3: an existing destination and a corrupt archive are both Python's `original exists`; the
/// existing file keeps its bytes and the corrupt archive leaves no file behind.
#[test]
fn restore_all_keeps_existing_files_and_leaves_nothing_for_a_corrupt_archive() -> Result<()> {
    let live = one_message("Synthetic live.");
    let (list, kept, entries, expected) = row_fixture(&live, async |home, pool, primary, _| {
        let root = primary.parent().context("fixture root")?;
        let corrupt = add_row(
            &pool,
            10,
            "ext-corrupt",
            MACHINE,
            Some(&root.join("corrupt.jsonl")),
            0,
        )
        .await?;
        archive_named(
            home,
            "synthetic-session.jsonl.gz",
            &one_message("Archived."),
        )?;
        fs::write(
            archives(home).join("ext-corrupt.jsonl.gz"),
            b"not a gzip stream",
        )?;
        let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
        let list = restored_list(&door).await?;
        let mut entries = fs::read_dir(root)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort();
        Ok((
            list,
            fs::read_to_string(primary)?,
            entries,
            json!([original_exists(corrupt), original_exists(SESSION)]),
        ))
    })?;
    assert_eq!(list, expected);
    assert_eq!(kept, live);
    assert_eq!(entries, [std::ffi::OsString::from("long.jsonl")]);
    Ok(())
}

/// R4: a recorded path outside the transcript folders, and a destination that is a link, are
/// skipped with their own reason and nothing is written through either.
#[test]
fn restore_all_refuses_destinations_outside_the_transcript_folders() -> Result<()> {
    let text = one_message("Synthetic archived.");
    let (list, outside_entries, expected) = row_fixture("", async |home, pool, primary, _| {
        let root = primary.parent().context("fixture root")?;
        let away = home.join("outside");
        fs::create_dir(&away)?;
        let far = add_row(
            &pool,
            10,
            "ext-far",
            MACHINE,
            Some(&away.join("far.jsonl")),
            0,
        )
        .await?;
        std::os::unix::fs::symlink(away.join("target.jsonl"), root.join("link.jsonl"))?;
        let link = add_row(
            &pool,
            11,
            "ext-link",
            MACHINE,
            Some(&root.join("link.jsonl")),
            0,
        )
        .await?;
        archive_named(home, "ext-far.jsonl.gz", &text)?;
        archive_named(home, "ext-link.jsonl.gz", &text)?;
        let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
        let list = restored_list(&door).await?;
        Ok((
            list,
            fs::read_dir(&away)?.count(),
            json!([outside(far), outside(link)]),
        ))
    })?;
    assert_eq!(list, expected);
    assert_eq!(outside_entries, 0);
    Ok(())
}

/// R5: without an archive folder the batch is empty and the folder is not created.
#[test]
fn restore_all_without_an_archive_folder_is_empty_and_creates_nothing() -> Result<()> {
    let (list, created) = row_fixture("", async |home, pool, _, _| {
        let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
        let list = restored_list(&door).await?;
        Ok((list, archives(home).try_exists()?))
    })?;
    assert_eq!(list, json!([]));
    assert!(!created);
    Ok(())
}

/// R5b (security): the archive folder disappears after it was listed. The restore that follows
/// finds no archive and does not recreate the folder.
#[test]
fn restore_all_never_recreates_an_archive_folder_removed_after_listing() -> Result<()> {
    let text = one_message("Synthetic archived.");
    let (items, created, written, expected) = row_fixture("", async |home, pool, primary, _| {
        let path = primary.with_file_name("a.jsonl");
        let a = add_row(&pool, 10, "ext-a", MACHINE, Some(&path), 0).await?;
        archive_named(home, "ext-a.jsonl.gz", &text)?;
        let host = TranscriptHost::new(Arc::clone(&pool), home.to_path_buf());
        let config = fixture_config(home);
        let folder = archives(home);
        let items = restore_all(&host, Some(&config), MACHINE, async |external_id: &str| {
            let _ = fs::remove_dir_all(&folder);
            owned_row_by_external_id(&pool, external_id, MACHINE).await
        })
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok((
            items,
            folder.try_exists()?,
            path.try_exists()?,
            vec![RestoreItem::OriginalExists { session_id: a }],
        ))
    })?;
    assert_eq!(items, expected);
    assert!(!created);
    assert!(!written);
    Ok(())
}

/// R6: of two owned rows for one external id, the most recently updated one's path is used.
#[test]
fn restore_all_uses_the_newest_owned_row() -> Result<()> {
    let text = one_message("Synthetic archived.");
    let (list, old_written, expected) = row_fixture("", async |home, pool, primary, _| {
        let (old_path, new_path) = (
            primary.with_file_name("old.jsonl"),
            primary.with_file_name("new.jsonl"),
        );
        let old = add_row(&pool, 10, "ext-twin", MACHINE, Some(&old_path), 2).await?;
        // Rows are unique by (external_id, source, project_id, session_type), so the older
        // twin is another source's.
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET source = 'codex' WHERE id = $1",
                &[&old],
            )
            .await?;
        let new = add_row(&pool, 11, "ext-twin", MACHINE, Some(&new_path), 0).await?;
        archive_named(home, "ext-twin.jsonl.gz", &text)?;
        let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
        let list = restored_list(&door).await?;
        Ok((
            list,
            old_path.try_exists()?,
            json!([restored(new, &new_path)]),
        ))
    })?;
    assert_eq!(list, expected);
    assert!(!old_written);
    Ok(())
}

/// R7: without a verified, non-nil machine the batch answers 403 before it lists or reads
/// anything; an unauthenticated POST is refused; a GET is not the batch. Nothing is restored.
#[test]
fn restore_all_proves_the_caller_and_the_machine_first() -> Result<()> {
    let text = one_message("Synthetic archived.");
    let (answers, written) = row_fixture("", async |home, pool, primary, _| {
        let path = primary.with_file_name("a.jsonl");
        add_row(&pool, 10, "ext-a", MACHINE, Some(&path), 0).await?;
        archive_named(home, "ext-a.jsonl.gz", &text)?;
        let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
        let unauthenticated = batch(&door, "POST", false).await?.0;
        let get = batch(&door, "GET", true).await?.0;
        let machine_file = home.join("machine_id");
        fs::remove_file(&machine_file)?;
        let (missing, _, missing_body) = batch(&door, "POST", true).await?;
        fs::write(&machine_file, Uuid::nil().to_string())?;
        let (nil, _, nil_body) = batch(&door, "POST", true).await?;
        Ok((
            (
                unauthenticated,
                get != 200,
                (missing, serde_json::from_slice::<Value>(&missing_body).ok()),
                (nil, serde_json::from_slice::<Value>(&nil_body).ok()),
            ),
            path.try_exists()?,
        ))
    })?;
    let foreign = Some(json!({"detail": FOREIGN}));
    assert_eq!(answers, (401, true, (403, foreign.clone()), (403, foreign)));
    assert!(!written);
    Ok(())
}

/// R8: which names are archives, and the external id each names.
#[test]
fn restore_all_reads_each_archive_name_as_python_lists_it() -> Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let text = one_message("Synthetic archived.");
    let (list, unlisted_written, odd_written, expected, non_utf8) =
        row_fixture("", async |home, pool, primary, _| {
            let root = primary.parent().context("fixture root")?;
            let at = |name: &str| root.join(name);
            // Not archives: a row that would restore shows that none of them was listed.
            add_row(&pool, 10, "x", MACHINE, Some(&at("x.jsonl")), 0).await?;
            for name in ["x.jsonl", "x.gz", "x.jsonl.gz.tmp"] {
                archive_named(home, name, &text)?;
            }
            // Ids the archive name check refuses are never looked up, so these rows stay unused.
            add_row(&pool, 11, "", MACHINE, Some(&at("empty.jsonl")), 0).await?;
            add_row(&pool, 12, ".", MACHINE, Some(&at("dot.jsonl")), 0).await?;
            archive_named(home, ".jsonl.gz", &text)?;
            archive_named(home, "..jsonl.gz", &text)?;
            let hidden =
                add_row(&pool, 13, ".hidden", MACHINE, Some(&at("hidden.jsonl")), 0).await?;
            archive_named(home, ".hidden.jsonl.gz", &text)?;
            let inner =
                add_row(&pool, 14, "a.jsonl.b", MACHINE, Some(&at("inner.jsonl")), 0).await?;
            add_row(&pool, 15, "a.b", MACHINE, Some(&at("replaced.jsonl")), 0).await?;
            archive_named(home, "a.jsonl.b.jsonl.gz", &text)?;
            let dir = add_row(&pool, 16, "dir", MACHINE, Some(&at("dir.jsonl")), 0).await?;
            fs::create_dir(archives(home).join("dir.jsonl.gz"))?;
            let linked = add_row(&pool, 17, "sym", MACHINE, Some(&at("sym.jsonl")), 0).await?;
            archive_named(home, "elsewhere.gz.bak", &text)?;
            std::os::unix::fs::symlink(
                archives(home).join("elsewhere.gz.bak"),
                archives(home).join("sym.jsonl.gz"),
            )?;
            // APFS refuses a name that is not UTF-8 (EILSEQ); there the case is left to a host
            // whose file system stores one, and the run forecast names it as pending.
            let odd = std::ffi::OsStr::from_bytes(b"odd\xff.jsonl.gz");
            add_row(&pool, 18, "odd\u{FFFD}", MACHINE, Some(&at("odd.jsonl")), 0).await?;
            let non_utf8 = match fs::write(archives(home).join(odd), b"") {
                Ok(()) => true,
                Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => false,
                Err(error) => return Err(error.into()),
            };
            let door = front_door(home, Arc::clone(&pool), RouteBackend::Native)?;
            let list = restored_list(&door).await?;
            let read = |name: &str| fs::read_to_string(at(name)).ok();
            Ok((
                list,
                [read("x.jsonl"), read("empty.jsonl"), read("dot.jsonl")],
                [
                    read("replaced.jsonl"),
                    read("dir.jsonl"),
                    read("sym.jsonl"),
                    read("odd.jsonl"),
                ],
                json!([
                    no_session("."),
                    restored(hidden, &at("hidden.jsonl")),
                    no_session(""),
                    restored(inner, &at("inner.jsonl")),
                    original_exists(dir),
                    original_exists(linked),
                ]),
                non_utf8,
            ))
        })?;
    if !non_utf8 {
        eprintln!("restore_all: this file system refuses a non-UTF-8 name; that case is pending");
    }
    assert_eq!(list, expected);
    assert_eq!(unlisted_written, [None, None, None]);
    assert_eq!(odd_written, [None, None, None, None]);
    Ok(())
}

/// R9: a row read that fails mid-batch ends it with an error; the archive restored before it
/// stays, and a rerun reports it as Python's `original exists` and goes on. At the door a failed
/// read answers 500 with no path or database text.
#[test]
fn restore_all_stops_at_a_failed_row_read_and_a_rerun_goes_on() -> Result<()> {
    let text = one_message("Synthetic archived.");
    let (stopped, first_written, rerun, door_answer, expected) =
        row_fixture("", async |home, pool, primary, _| {
            let (a_path, b_path) = (
                primary.with_file_name("a.jsonl"),
                primary.with_file_name("b.jsonl"),
            );
            let a = add_row(&pool, 10, "ext-a", MACHINE, Some(&a_path), 0).await?;
            let b = add_row(&pool, 11, "ext-b", MACHINE, Some(&b_path), 0).await?;
            archive_named(home, "ext-a.jsonl.gz", &text)?;
            archive_named(home, "ext-b.jsonl.gz", &text)?;
            let host = TranscriptHost::new(Arc::clone(&pool), home.to_path_buf());
            let config = fixture_config(home);
            let calls = AtomicUsize::new(0);
            let stopped = restore_all(&host, Some(&config), MACHINE, async |external_id: &str| {
                if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                    return Err(TransactionError::Aborted);
                }
                owned_row_by_external_id(&pool, external_id, MACHINE).await
            })
            .await;
            let stopped = matches!(stopped, Err(RestoreAllError::Lookup(_)));
            let first_written = fs::read_to_string(&a_path).ok();
            let rerun = restore_all(&host, Some(&config), MACHINE, async |external_id: &str| {
                owned_row_by_external_id(&pool, external_id, MACHINE).await
            })
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
            // A pool whose server never answers: every row read fails.
            let unreachable = Arc::new(Pool::build(
                "postgresql://gobby_test:gobby_test@127.0.0.1:9/gobby_test",
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-sessions-restore-all-test".into(),
                    acquire_timeout: Duration::from_secs(2),
                },
            )?);
            anyhow::ensure!(
                fs::read_to_string(&b_path).ok().as_deref() == Some(text.as_str()),
                "the rerun did not write b's archived bytes"
            );
            // The rerun restored b; a batch that restored nothing leaves no file to remove.
            match fs::remove_file(&b_path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                removed => removed?,
            }
            let door = front_door(home, unreachable, RouteBackend::Native)?;
            let (status, _, body) = batch(&door, "POST", true).await?;
            Ok((
                stopped,
                first_written,
                rerun,
                (status, serde_json::from_slice::<Value>(&body).ok()),
                vec![
                    RestoreItem::OriginalExists { session_id: a },
                    RestoreItem::Restored {
                        session_id: b,
                        path: b_path.to_str().context("b path")?.to_owned(),
                    },
                ],
            ))
        })?;
    assert!(stopped);
    assert_eq!(first_written, Some(text));
    assert_eq!(rerun, expected);
    assert_eq!(
        door_answer,
        (500, Some(json!({"detail": "Internal server error"})))
    );
    Ok(())
}
