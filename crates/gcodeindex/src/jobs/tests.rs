//! The edit trigger's state machine under a fake clock, with no thread or database except
//! the panic row, which drives the registered tick's own thread.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::trigger::{
    Batch, EditTrigger, RETRY_BASE, RETRY_MAX, RunResult, TriggerError, batch_warning,
};

fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent dir")).expect("create parent");
    std::fs::write(path, contents).expect("write file");
}

fn root(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().canonicalize().expect("canonical root")
}

fn paths(names: &[&str]) -> Vec<PathBuf> {
    names.iter().map(PathBuf::from).collect()
}

fn batch(root: &Path, files: &[&str]) -> Batch {
    Batch {
        root: root.to_path_buf(),
        files: paths(files),
    }
}

/// The batches one tick at `now` starts, sorted by root.
fn starts(trigger: &EditTrigger, now: Instant, enabled: bool) -> Vec<Batch> {
    let mut started = Vec::new();
    trigger.tick_at(now, enabled, |batch| started.push(batch));
    started.sort_by(|a, b| a.root.cmp(&b.root));
    started
}

fn failed() -> RunResult {
    Err(TriggerError::Failed("index failed".to_string()))
}

fn refused() -> RunResult {
    Err(TriggerError::Checkout("checkout_required".to_string()))
}

#[test]
fn a_batch_warning_is_one_capped_line() {
    let root = Path::new("/fixture/root");
    for broken in ["\n", "\r\n", "\r"] {
        let error = TriggerError::Failed(format!("first line{broken}WARN forged line"));
        assert_eq!(
            batch_warning(root, &error),
            "Code index edit batch at /fixture/root: index failed: first line",
            "an error's later lines never reach the log"
        );

        let named = PathBuf::from(format!("/fixture/ro{broken}WARN forged root"));
        let warning = batch_warning(&named, &TriggerError::Failed("the cause".to_owned()));
        assert!(
            !warning.contains(['\n', '\r']),
            "a root's name never starts a second line: {warning:?}"
        );
        assert!(
            warning.ends_with("index failed: the cause"),
            "the cause survives an unusual root: {warning:?}"
        );
    }

    let long = batch_warning(root, &TriggerError::Failed("é".repeat(10_000)));
    assert!(
        long.len() < 1_200,
        "a long error is cut: {} bytes",
        long.len()
    );
    assert!(long.ends_with(" [truncated]"), "a cut error says so");
}

/// Cut first, a connection string loses the `@` that marks its password, and the half left
/// would be logged.
#[test]
fn a_cut_error_shows_no_part_of_a_credential() {
    let root = Path::new("/fixture/root");
    for pad in 900..1_050 {
        let error = TriggerError::Failed(format!(
            "{} postgresql://fixture_user:fixture_pw@127.0.0.1:1/fixture_db",
            "x".repeat(pad)
        ));
        let warning = batch_warning(root, &error);
        assert!(!warning.contains("fixture_u"), "pad {pad}: {warning}");
    }
}

#[test]
fn a_rewrite_that_keeps_size_and_mtime_lifts_the_suspension() {
    let dir = tempfile::tempdir().expect("root");
    let r = root(&dir);
    write(&r, "src/a.rs", "pub fn a() {}\n");
    let path = r.join("src/a.rs");
    let modified = std::fs::metadata(&path)
        .and_then(|stat| stat.modified())
        .expect("modification time");
    let trigger = EditTrigger::new();
    let now = Instant::now();
    let a_only = batch(&r, &["src/a.rs"]);
    trigger.notify_file_changed(&r, Path::new("src/a.rs"));
    assert_eq!(starts(&trigger, now, true), vec![a_only.clone()]);
    trigger.finish_at(now, a_only.clone(), refused());

    write(&r, "src/a.rs", "pub fn b() {}\n");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|file| file.set_modified(modified))
        .expect("restore the modification time");
    trigger.notify_file_changed(&r, Path::new("src/a.rs"));
    assert_eq!(
        starts(&trigger, now, true),
        vec![a_only],
        "the change time alone shows the rewrite"
    );
}

#[test]
fn a_replacement_that_keeps_size_and_mtime_resumes_the_pending_batch() {
    let dir = tempfile::tempdir().expect("root");
    let r = root(&dir);
    write(&r, "src/a.rs", "pub fn a() {}\n");
    write(&r, "src/b.rs", "pub fn b() {}\n");
    let path = r.join("src/a.rs");
    let original = std::fs::metadata(&path).expect("original metadata");
    let modified = original.modified().expect("original modification time");
    let trigger = EditTrigger::new();
    let now = Instant::now();
    let both = batch(&r, &["src/a.rs", "src/b.rs"]);
    trigger.notify_file_changed(&r, Path::new("src/a.rs"));
    trigger.notify_file_changed(&r, Path::new("src/b.rs"));
    assert_eq!(starts(&trigger, now, true), vec![both.clone()]);
    trigger.finish_at(now, both.clone(), refused());

    let later = now + Duration::from_secs(3600);
    // Both checkout markers are absent in this temporary root.
    trigger.notify_file_changed(&r, Path::new("src/a.rs"));
    assert!(
        starts(&trigger, later, true).is_empty(),
        "an unchanged notice with stable missing markers keeps the suspension"
    );

    // Create the replacement while the original still occupies its file identity.
    let replacement = r.join("src/replacement.rs");
    write(&r, "src/replacement.rs", "pub fn c() {}\n");
    std::fs::File::options()
        .write(true)
        .open(&replacement)
        .and_then(|file| file.set_modified(modified))
        .expect("set the replacement modification time");
    let replacement_metadata = std::fs::metadata(&replacement).expect("replacement metadata");
    assert_eq!(replacement_metadata.len(), original.len());
    assert_eq!(replacement_metadata.modified().expect("mtime"), modified);
    std::fs::remove_file(&path).expect("remove original");
    std::fs::rename(replacement, &path).expect("move replacement into place");
    let final_metadata = std::fs::metadata(&path).expect("metadata at the original path");
    assert_eq!(final_metadata.len(), original.len());
    assert_eq!(final_metadata.modified().expect("final mtime"), modified);

    assert!(
        starts(&trigger, later, true).is_empty(),
        "a tick alone does not lift the suspension after a replacement"
    );
    trigger.notify_file_changed(&r, Path::new("src/a.rs"));
    assert_eq!(
        starts(&trigger, later, true),
        vec![both],
        "an explicit notice of replacement resumes all pending files"
    );
}

#[cfg(unix)]
#[test]
fn a_link_inside_the_root_is_batched_as_its_target() {
    let dir = tempfile::tempdir().expect("root");
    let r = root(&dir);
    write(&r, "src/target.rs", "pub fn target() {}\n");
    std::os::unix::fs::symlink(r.join("src/target.rs"), r.join("src/link.rs"))
        .expect("link inside");
    let trigger = EditTrigger::new();
    trigger.notify_file_changed(&r, Path::new("src/link.rs"));
    trigger.notify_file_changed(&r, Path::new("src/target.rs"));
    assert_eq!(
        starts(&trigger, Instant::now(), true),
        vec![batch(&r, &["src/target.rs"])]
    );
}

#[test]
fn trigger_batches_each_root_once() {
    let first = tempfile::tempdir().expect("first root");
    let second = tempfile::tempdir().expect("second root");
    let outside = tempfile::tempdir().expect("outside root");
    let (a, b, o) = (root(&first), root(&second), root(&outside));
    write(&a, "src/a.rs", "pub fn a() {}\n");
    write(&a, "src/b.rs", "pub fn b() {}\n");
    write(&b, "x.rs", "pub fn x() {}\n");
    write(&o, "o.rs", "pub fn o() {}\n");
    let trigger = EditTrigger::new();
    let t0 = Instant::now();
    #[cfg(unix)]
    {
        let alias = o.join("alias");
        std::os::unix::fs::symlink(&a, &alias).expect("root alias");
        std::os::unix::fs::symlink(o.join("o.rs"), a.join("src/leak.rs")).expect("file link out");
        std::os::unix::fs::symlink(&o, a.join("link")).expect("dir link out");
        trigger.notify_file_changed(&alias, Path::new("src/a.rs"));
        trigger.notify_file_changed(&a, Path::new("src/leak.rs"));
        trigger.notify_file_changed(&a, Path::new("link/o.rs"));
    }
    trigger.notify_file_changed(&a, &a.join("src/b.rs"));
    trigger.notify_file_changed(&a, Path::new("src/a.rs"));
    trigger.notify_file_changed(&a, Path::new("."));
    trigger.notify_file_changed(&a, Path::new("src"));
    trigger.notify_file_changed(&a, &o.join("o.rs"));
    trigger.notify_file_changed(&a, Path::new("../outside.rs"));
    trigger.notify_file_changed(&b, Path::new("x.rs"));

    let mut expected = vec![batch(&a, &["src/a.rs", "src/b.rs"]), batch(&b, &["x.rs"])];
    expected.sort_by(|x, y| x.root.cmp(&y.root));
    assert_eq!(
        starts(&trigger, t0, true),
        expected,
        "one run per root, keyed by the canonical root, files relative to it, the root itself, \
         a directory, paths outside the root and links resolving outside it dropped"
    );

    trigger.notify_file_changed(&a, Path::new("src/a.rs"));
    assert_eq!(
        starts(&trigger, t0 + Duration::from_secs(1), true),
        Vec::<Batch>::new(),
        "a root whose run is in flight starts nothing"
    );
    trigger.finish_at(
        t0 + Duration::from_secs(1),
        batch(&a, &["src/a.rs", "src/b.rs"]),
        Ok(Vec::new()),
    );
    assert_eq!(
        starts(&trigger, t0 + Duration::from_secs(1), true),
        vec![batch(&a, &["src/a.rs"])],
        "a file notified during a run starts at the first tick after the run ends"
    );

    trigger.finish_at(t0, batch(&b, &["x.rs"]), Ok(Vec::new()));
    trigger.notify_file_changed(&b, Path::new("x.rs"));
    assert_eq!(
        starts(&trigger, t0 + Duration::from_secs(2), false),
        Vec::<Batch>::new(),
        "a disabled tick starts nothing"
    );
    assert_eq!(
        starts(&trigger, t0 + Duration::from_secs(3), true),
        Vec::<Batch>::new(),
        "a disabled tick drops the pending files"
    );
}

#[test]
fn trigger_backs_off_and_suspends_like_python() {
    let dir = tempfile::tempdir().expect("root");
    let r = root(&dir);
    write(&r, ".gobby/project.json", "{\"id\": \"one\"}");
    write(&r, "src/a.rs", "pub fn a() {}\n");
    write(&r, "src/b.rs", "pub fn b() {}\n");
    let trigger = EditTrigger::new();
    let mut now = Instant::now();
    let ms = Duration::from_millis;

    trigger.notify_file_changed(&r, Path::new("src/a.rs"));
    trigger.notify_file_changed(&r, Path::new("src/b.rs"));
    let both = batch(&r, &["src/a.rs", "src/b.rs"]);
    assert_eq!(starts(&trigger, now, true), vec![both.clone()]);
    for delay in [1, 2, 4, 8, 16, 30, 30] {
        trigger.finish_at(now, both.clone(), failed());
        let delay = Duration::from_secs(delay);
        assert_eq!(
            starts(&trigger, now + delay - ms(1), true),
            Vec::<Batch>::new(),
            "a failed run waits {delay:?} before its retry"
        );
        now += delay;
        assert_eq!(
            starts(&trigger, now, true),
            vec![both.clone()],
            "a failed run's files retry after {delay:?}"
        );
    }
    assert_eq!(RETRY_BASE, Duration::from_secs(1));
    assert_eq!(RETRY_MAX, Duration::from_secs(30));

    trigger.finish_at(now, both.clone(), Ok(paths(&["src/b.rs"])));
    assert_eq!(
        starts(&trigger, now + ms(999), true),
        Vec::<Batch>::new(),
        "busy files wait for the base delay"
    );
    now += RETRY_BASE;
    let b_only = batch(&r, &["src/b.rs"]);
    assert_eq!(
        starts(&trigger, now, true),
        vec![b_only.clone()],
        "a run that indexed a file clears the backoff, and its busy files retry after 1 s"
    );
    trigger.finish_at(now, b_only.clone(), Ok(paths(&["src/b.rs"])));
    assert_eq!(
        starts(&trigger, now + ms(1999), true),
        Vec::<Batch>::new(),
        "an all-busy run keeps backing off"
    );
    now += Duration::from_secs(2);
    assert_eq!(starts(&trigger, now, true), vec![b_only.clone()]);
    trigger.finish_at(now, b_only, Ok(Vec::new()));

    // A checkout refusal with nothing notified during the run suspends the root.
    let a_only = batch(&r, &["src/a.rs"]);
    let suspend = |now: Instant, files: &Batch| {
        trigger.notify_file_changed(&r, Path::new("src/a.rs"));
        assert_eq!(starts(&trigger, now, true), vec![files.clone()]);
        trigger.finish_at(now, files.clone(), refused());
        assert_eq!(
            starts(&trigger, now + Duration::from_secs(3600), true),
            Vec::<Batch>::new(),
            "a refused root is suspended, not retried"
        );
    };
    suspend(now, &a_only);
    trigger.notify_file_changed(&r, Path::new("src/a.rs"));
    assert_eq!(
        starts(&trigger, now + Duration::from_secs(3600), true),
        Vec::<Batch>::new(),
        "a second notice of an unchanged file starts nothing"
    );

    write(&r, ".gobby/project.json", "{\"id\": \"rebound\"}");
    trigger.notify_file_changed(&r, Path::new("src/a.rs"));
    assert_eq!(
        starts(&trigger, now, true),
        vec![a_only.clone()],
        "a changed marker lifts the suspension"
    );
    trigger.finish_at(now, a_only.clone(), refused());

    write(&r, "src/a.rs", "pub fn a_changed() {}\n");
    trigger.notify_file_changed(&r, Path::new("src/a.rs"));
    assert_eq!(
        starts(&trigger, now, true),
        vec![a_only.clone()],
        "a changed file lifts the suspension"
    );
    trigger.finish_at(now, a_only.clone(), refused());

    write(&r, "src/c.rs", "pub fn c() {}\n");
    trigger.notify_file_changed(&r, Path::new("src/c.rs"));
    let a_and_c = batch(&r, &["src/a.rs", "src/c.rs"]);
    assert_eq!(
        starts(&trigger, now, true),
        vec![a_and_c.clone()],
        "a new file lifts the suspension"
    );

    trigger.notify_file_changed(&r, Path::new("src/b.rs"));
    trigger.finish_at(now, a_and_c, refused());
    assert_eq!(
        starts(&trigger, now, true),
        vec![batch(&r, &["src/a.rs", "src/b.rs", "src/c.rs"])],
        "a refusal for a batch during which a file arrived does not suspend"
    );
}

#[test]
fn a_panicking_run_returns_its_files_to_pending() {
    let dir = tempfile::tempdir().expect("root");
    let r = root(&dir);
    write(&r, "src/a.rs", "pub fn a() {}\n");
    let trigger = Arc::new(EditTrigger::new());
    trigger.notify_file_changed(&r, Path::new("src/a.rs"));

    let threads = trigger.tick(
        true,
        Arc::new(|_: &Batch| -> RunResult { panic!("index run panicked") }),
    );
    assert_eq!(threads.len(), 1, "the tick starts one run for the root");
    for thread in threads {
        assert!(thread.join().is_err(), "the run's thread panicked");
    }

    let after = Instant::now();
    write(&r, "src/b.rs", "pub fn b() {}\n");
    trigger.notify_file_changed(&r, Path::new("src/b.rs"));
    assert_eq!(
        starts(&trigger, after, true),
        Vec::<Batch>::new(),
        "a panicked run backs off as a failed run does"
    );
    assert_eq!(
        starts(&trigger, after + RETRY_BASE, true),
        vec![batch(&r, &["src/a.rs", "src/b.rs"])],
        "a panicked run clears the in-flight flag, keeps its files pending beside the next \
         notified one, and retries them after the base delay"
    );
}
