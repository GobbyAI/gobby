use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use tokio::{sync::oneshot, time::timeout};
use uuid::Uuid;

use super::{DreamStore, publish_to_root};

const LIMIT: Duration = Duration::from_secs(15);
const DEPLOYMENT: &str = "report-fence-fixture";
const FIRST: Uuid = Uuid::from_u128(0x451f0000_0000_4000_8000_000000000001);
const NEXT: Uuid = Uuid::from_u128(0x451f0000_0000_4000_8000_000000000002);
const SEED: &str = "
INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
VALUES ('report-fence-fixture', 1, 'fixture');
INSERT INTO projects (id, name) VALUES ('451f0000-0000-4000-8000-000000000000', 'report fixture');
INSERT INTO memory_dream_runs (id, project_id, status, summary, created_at) VALUES
  ('451f0000-0000-4000-8000-000000000001', '451f0000-0000-4000-8000-000000000000',
   'completed', '{\"narrative\":\"old publication\"}', '2026-01-01 12:00:00+00'),
  ('451f0000-0000-4000-8000-000000000002', '451f0000-0000-4000-8000-000000000000',
   'completed', '{\"narrative\":\"successor publication\"}', '2026-01-01 12:00:01+00');";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Point {
    Staged,
    Renaming,
}

struct Pause {
    root: PathBuf,
    point: Point,
    reached: oneshot::Sender<PathBuf>,
    release: mpsc::Receiver<()>,
    finished: oneshot::Sender<()>,
}

static PAUSES: Mutex<Vec<Pause>> = Mutex::new(Vec::new());

/// Only the first writer for the private root waits. The worker owns the completion
/// signal until cleanup, even when its caller is cancelled.
pub(super) fn pause(target: &Path, point: Point) -> Option<oneshot::Sender<()>> {
    let pause = {
        let mut slots = PAUSES.lock().expect("pause slots");
        let index = slots
            .iter()
            .position(|pause| pause.point == point && target.starts_with(&pause.root))?;
        slots.swap_remove(index)
    };
    pause
        .reached
        .send(target.to_owned())
        .expect("signal staged report");
    pause
        .release
        .recv_timeout(LIMIT)
        .expect("release staged report");
    Some(pause.finished)
}

struct Root(PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove the private report root");
    }
}

async fn fixture() -> (RunDatabase, Arc<Pool>, Root) {
    let db = tokio::task::spawn_blocking(|| {
        let url = database_url_for_tests().expect("set the isolated test hub");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("verify the isolated hub");
        let identity = schema_identity();
        let db = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut connection = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut connection, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("clone migrated database");
        connect_readwrite_without_grant(db.url())
            .expect("open private database")
            .batch_execute(SEED)
            .expect("seed report runs");
        db
    })
    .await
    .expect("prepare the private database");
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-memory-report-test".into(),
            acquire_timeout: LIMIT,
        },
    )
    .expect("build the private pool")
    .with_fence(WriteFence::new(DEPLOYMENT, 1));
    let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
    fs::create_dir(&root).expect("create the private report root");
    (
        db,
        Arc::new(pool),
        Root(root.canonicalize().expect("canonical root")),
    )
}

#[derive(Debug, Clone, Copy)]
enum Loss {
    Superseded,
    Revoked,
    Rebound,
    Cancelled,
}

#[tokio::test]
async fn late_report_writer_cannot_overwrite_successor() {
    for loss in [
        Loss::Cancelled,
        Loss::Superseded,
        Loss::Revoked,
        Loss::Rebound,
    ] {
        let (db, pool, root) = fixture().await;
        let store = DreamStore::new(Arc::clone(&pool));
        let mut first = store.get(FIRST).await.unwrap().unwrap();
        let (reached, staged) = oneshot::channel();
        let (release, resume) = mpsc::channel();
        let (finished, done) = oneshot::channel();
        PAUSES.lock().expect("pause slots").push(Pause {
            root: root.0.clone(),
            point: Point::Staged,
            reached,
            release: resume,
            finished,
        });
        let old_root = root.0.clone();
        let capture = pool.capture_fence();
        let old = tokio::spawn(
            capture
                .clone()
                .scope(async move { publish_to_root(&store, &mut first, &old_root).await }),
        );
        let target = timeout(LIMIT, staged)
            .await
            .expect("writer staged")
            .expect("pause reached");
        assert!(!target.exists(), "publication is still pending");
        if matches!(loss, Loss::Cancelled) {
            old.abort();
        }
        if matches!(loss, Loss::Revoked) {
            pool.revoke_fence();
        } else {
            pool.get()
                .await
                .unwrap()
                .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
                .await
                .expect("rotate the private epoch");
            if !matches!(loss, Loss::Superseded) {
                pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
            }
        }
        let successor = Pool::build(
            db.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-memory-successor-test".into(),
                acquire_timeout: LIMIT,
            },
        )
        .expect("build successor pool");
        let epoch = if matches!(loss, Loss::Revoked) { 1 } else { 2 };
        let successor = DreamStore::new(Arc::new(
            successor.with_fence(WriteFence::new(DEPLOYMENT, epoch)),
        ));
        let mut next = successor.get(NEXT).await.unwrap().unwrap();
        publish_to_root(&successor, &mut next, &root.0)
            .await
            .expect("publish the successor");
        let bytes = fs::read(&target).expect("read successor report");
        assert!(String::from_utf8_lossy(&bytes).contains("successor publication"));
        release.send(()).expect("release old writer");
        assert!(
            timeout(LIMIT, done)
                .await
                .expect("writer finished")
                .is_err()
        );
        let outcome = old.await;
        assert!(
            fs::read(&target).unwrap() == bytes,
            "{loss:?}: the successor must win"
        );
        if matches!(loss, Loss::Cancelled) {
            assert!(outcome.expect_err("caller cancelled").is_cancelled());
        } else {
            assert!(
                outcome.expect("join publisher").is_err(),
                "{loss:?}: stale publication"
            );
        }
        assert_eq!(
            fs::read_dir(target.parent().unwrap()).unwrap().count(),
            1,
            "{loss:?}: no temp file"
        );
        assert!(capture.refused(), "{loss:?}: the old authority must refuse");
        assert!(
            successor
                .get(FIRST)
                .await
                .unwrap()
                .unwrap()
                .summary
                .unwrap()
                .get("report_path")
                .is_none()
        );
    }
}

#[tokio::test]
async fn report_refuses_a_capture_from_another_pool() {
    let (_db, pool, root) = fixture().await;
    let (_other_db, other, _other_root) = fixture().await;
    let store = DreamStore::new(pool);
    let mut first = store.get(FIRST).await.unwrap().unwrap();
    let result = other
        .capture_fence()
        .scope(publish_to_root(&store, &mut first, &root.0))
        .await;
    assert!(
        result.is_err(),
        "the other pool's capture cannot authorize publication"
    );
    assert!(!root.0.join(".gobby/reports/dream").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn replacing_the_staged_parent_during_fence_wait_refuses_publication() {
    let (_db, pool, root) = fixture().await;
    let store = DreamStore::new(Arc::clone(&pool));
    let mut first = store.get(FIRST).await.unwrap().unwrap();
    let (reached, staged) = oneshot::channel();
    let (release, resume) = mpsc::channel();
    let (finished, _done) = oneshot::channel();
    PAUSES.lock().expect("pause slots").push(Pause {
        root: root.0.clone(),
        point: Point::Staged,
        reached,
        release: resume,
        finished,
    });
    let path = root.0.clone();
    let publish = tokio::spawn(async move {
        let result = publish_to_root(&store, &mut first, &path).await;
        (result, first.summary)
    });
    let target = timeout(LIMIT, staged).await.unwrap().unwrap();
    let mut db = pool.get().await.unwrap();
    let lock = db.transaction().await.unwrap();
    lock.query_one(
        "SELECT pg_advisory_xact_lock($1)",
        &[&WriteFence::new(DEPLOYMENT, 1).key()],
    )
    .await
    .unwrap();
    let blocker: i32 = lock
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let observer = pool.get().await.unwrap();
    release.send(()).unwrap();
    timeout(LIMIT, async {
        loop {
            let waiting: bool = observer
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE $1::int = ANY(pg_blocking_pids(pid)))",
                    &[&blocker],
                )
                .await
                .unwrap()
                .get(0);
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("publication waits on the deployment fence");
    let parent = target.parent().unwrap();
    let moved = root.0.join("moved-report-parent");
    fs::rename(parent, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, parent).unwrap();
    lock.commit().await.unwrap();
    let (result, summary) = timeout(LIMIT, publish).await.unwrap().unwrap();
    assert!(
        !target.exists(),
        "report was published through the replacement path"
    );
    assert_eq!(
        fs::read_dir(moved).unwrap().count(),
        0,
        "staging was cleaned up"
    );
    result.expect("record the publication failure in run metadata");
    assert!(summary.unwrap().get("summary_file_error").is_some());
}

#[tokio::test]
async fn rebind_waits_for_the_rename_only() {
    let (_db, pool, root) = fixture().await;
    let store = DreamStore::new(Arc::clone(&pool));
    let mut first = store.get(FIRST).await.unwrap().unwrap();
    let (reached, renaming) = oneshot::channel();
    let (release, resume) = mpsc::channel();
    let (finished, done) = oneshot::channel();
    PAUSES.lock().expect("pause slots").push(Pause {
        root: root.0.clone(),
        point: Point::Renaming,
        reached,
        release: resume,
        finished,
    });
    let path = root.0.clone();
    let publish = tokio::spawn(
        pool.capture_fence()
            .scope(async move { publish_to_root(&store, &mut first, &path).await }),
    );
    let target = timeout(LIMIT, renaming)
        .await
        .expect("rename reached")
        .expect("rename signal");
    let (started, entered) = oneshot::channel();
    let mut rebind = tokio::task::spawn_blocking(move || {
        started.send(()).expect("start rebind");
        pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
        target.exists()
    });
    timeout(LIMIT, entered)
        .await
        .expect("rebind started")
        .expect("rebind signal");
    let blocked = timeout(Duration::from_millis(100), &mut rebind)
        .await
        .is_err();
    release.send(()).expect("release rename");
    assert!(
        timeout(LIMIT, done)
            .await
            .expect("rename finished")
            .is_err()
    );
    assert!(blocked, "rebind returned before the rename");
    assert!(
        timeout(LIMIT, rebind)
            .await
            .expect("rebind finished")
            .expect("join rebind")
    );
    publish
        .await
        .expect("join publisher")
        .expect("publish report");
}

#[tokio::test]
async fn metadata_commit_failure_keeps_the_published_file() {
    let (db, pool, root) = fixture().await;
    let store = DreamStore::new(pool);
    let mut first = store.get(FIRST).await.unwrap().unwrap();
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("open the fixture as its owner")
            .batch_execute(
                "CREATE FUNCTION reject_report_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'fixture rejects report metadata'; END; $$;
         CREATE CONSTRAINT TRIGGER reject_report_commit AFTER UPDATE ON memory_dream_runs
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_report_commit()",
            )
            .expect("reject the metadata transaction at commit");
    })
    .await
    .expect("install the fixture trigger");
    let result = publish_to_root(&store, &mut first, &root.0).await;
    assert!(result.is_err(), "the metadata commit must fail");
    let directory = root.0.join(".gobby/reports/dream");
    let files: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    assert!(
        fs::read_to_string(&files[0])
            .unwrap()
            .contains("old publication")
    );
    assert!(
        store
            .get(FIRST)
            .await
            .unwrap()
            .unwrap()
            .summary
            .unwrap()
            .get("report_path")
            .is_none()
    );
}

#[tokio::test]
async fn report_with_authority_is_published_and_recorded() {
    let (_db, pool, root) = fixture().await;
    let store = DreamStore::new(pool);
    let mut first = store.get(FIRST).await.unwrap().unwrap();
    publish_to_root(&store, &mut first, &root.0)
        .await
        .expect("publish report");
    let summary = store.get(FIRST).await.unwrap().unwrap().summary.unwrap();
    let path = summary["report_path"]
        .as_str()
        .expect("recorded report path");
    assert!(
        fs::read_to_string(path)
            .unwrap()
            .contains("old publication")
    );
}
