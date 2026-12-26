use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use axum::{Router, body::Body, http::StatusCode, routing::get};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use gobby_core::child::{Captured, Cleanup, RunOutcome};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout_at};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::native::{descriptor_path, inference_language, inference_params, load_model, load_vad};
use super::{DownloadLimits, LazyWhisper, PinnedArtifact, WhisperLoadControl};
use crate::stt::decode_output;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::stt::{SttError, TranscriptionTask};

const MODEL: PinnedArtifact = PinnedArtifact {
    repository: "fixture/model",
    revision: "fixture",
    filename: "model.bin",
    sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
};
const VAD: PinnedArtifact = PinnedArtifact {
    repository: "fixture/vad",
    revision: "fixture",
    filename: "vad.bin",
    sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
};

fn fixture<T: Send + Sync + 'static>(cache: &Path) -> LazyWhisper<T> {
    LazyWhisper::from_pins(cache.to_owned(), MODEL, VAD, DownloadLimits::default())
}

fn unset_loader(_: File, _: File, _: WhisperLoadControl) -> io::Result<()> {
    panic!("the loader must only receive verified descriptors");
}

fn fixture_deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

#[tokio::test]
async fn first_decoded_request_initializes_once() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let cache = root.path().join("cache");
    let engine = fixture::<(Vec<u8>, Vec<u8>)>(&cache);
    assert!(!cache.exists());
    DirBuilder::new().mode(0o700).create(&cache)?;
    fs::write(cache.join(MODEL.filename), b"abc")?;
    fs::write(cache.join(VAD.filename), b"hello")?;
    let pcm = decode_output(
        RunOutcome::Exited {
            code: 0,
            capture: Captured {
                stdout: vec![1, 0, 2, 0],
                stdout_total: 4,
                ..Captured::default()
            },
            cleanup: Cleanup::Confirmed,
        },
        4,
    )
    .expect("a complete synthetic PCM capture");
    assert_eq!(pcm, [1, 0, 2, 0]);
    let calls = Arc::new(AtomicUsize::new(0));
    let load_calls = Arc::clone(&calls);
    let first = engine
        .initialize(fixture_deadline(), move |mut model, mut vad, control| {
            control.check()?;
            load_calls.fetch_add(1, Ordering::Relaxed);
            let (mut model_bytes, mut vad_bytes) = (Vec::new(), Vec::new());
            model.read_to_end(&mut model_bytes)?;
            vad.read_to_end(&mut vad_bytes)?;
            Ok((model_bytes, vad_bytes))
        })
        .await?;
    assert_eq!(first.0, b"abc");
    assert_eq!(first.1, b"hello");
    let second = engine
        .initialize(fixture_deadline(), |_, _, _| {
            panic!("a second demand must reuse the initialized engine")
        })
        .await?;
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn concurrent_first_requests_share_the_verified_model() -> io::Result<()> {
    let (_root, cache) = verified_cache()?;
    let engine = fixture::<Vec<u8>>(&cache);
    let loads = Arc::new(AtomicUsize::new(0));
    let load = |loads: Arc<AtomicUsize>| {
        move |mut model: File, _: File, control: WhisperLoadControl| {
            control.check()?;
            loads.fetch_add(1, Ordering::Relaxed);
            let mut bytes = Vec::new();
            model.read_to_end(&mut bytes)?;
            Ok(bytes)
        }
    };
    let deadline = fixture_deadline();
    let (first, second) = tokio::join!(
        engine.initialize(deadline, load(loads.clone())),
        engine.initialize(deadline, load(loads.clone())),
    );
    let (first, second) = (first?, second?);
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.as_slice(), b"abc");
    assert_eq!(loads.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn concurrent_first_loads_fetch_a_missing_model_once() -> io::Result<()> {
    let (_root, cache) = verified_cache()?;
    let model = cache.join(MODEL.filename);
    fs::remove_file(&model)?;
    let engine = fixture::<Vec<u8>>(&cache);
    let server = ModelServer::new(StatusCode::OK, b"abc").await?;
    assert!(!model.exists());
    assert_eq!(server.requests.load(Ordering::Relaxed), 0);

    let load = |mut model: File, _: File, control: WhisperLoadControl| {
        control.check()?;
        let mut bytes = Vec::new();
        model.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let deadline = fixture_deadline();
    let (first, second) = tokio::join!(
        engine.initialize_with_fetch(deadline, server.fetch(), server.fetch(), load),
        engine.initialize_with_fetch(deadline, server.fetch(), server.fetch(), load),
    );
    let (first, second) = (first?, second?);
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.as_slice(), b"abc");
    assert_eq!(fs::read(model)?, b"abc");
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn wrong_model_hash_publishes_nothing() -> io::Result<()> {
    let (kind, requests) = rejected_fetch(StatusCode::OK, b"bad").await?;
    assert_eq!((kind, requests), (io::ErrorKind::InvalidData, 1));
    Ok(())
}

#[tokio::test]
async fn failed_model_fetch_publishes_nothing() -> io::Result<()> {
    let (kind, requests) = rejected_fetch(StatusCode::SERVICE_UNAVAILABLE, b"abc").await?;
    assert_eq!((kind, requests), (io::ErrorKind::Other, 1));
    Ok(())
}

async fn rejected_fetch(
    status: StatusCode,
    body: &'static [u8],
) -> io::Result<(io::ErrorKind, usize)> {
    let (_root, cache) = verified_cache()?;
    fs::remove_file(cache.join(MODEL.filename))?;
    let engine = fixture::<()>(&cache);
    let server = ModelServer::new(status, body).await?;
    let error = engine
        .initialize_with_fetch(
            fixture_deadline(),
            server.fetch(),
            server.fetch(),
            unset_loader,
        )
        .await
        .expect_err("a rejected model must never reach the loader");
    let files = fs::read_dir(&cache)?
        .map(|entry| entry.map(|file| file.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    assert_eq!(files, [VAD.filename]);
    Ok((error.kind(), server.requests.load(Ordering::Relaxed)))
}

#[tokio::test]
async fn request_deadline_does_not_restart_a_shared_fetch() -> io::Result<()> {
    let (_root, cache) = verified_cache()?;
    let path = cache.join(MODEL.filename);
    fs::remove_file(&path)?;
    let engine = fixture::<Vec<u8>>(&cache);
    let (release, body) = oneshot::channel();
    let body = Mutex::new(Some(body));
    let server = ModelServer::with_body(move |_| {
        let gate = body.lock().unwrap().take();
        let chunks = stream::once(async move {
            if let Some(gate) = gate {
                gate.await.map_err(io::Error::other)?;
            }
            Ok::<_, io::Error>(Bytes::from_static(b"abc"))
        });
        (StatusCode::OK, Body::from_stream(chunks))
    })
    .await?;

    let first = engine
        .initialize_with_fetch(
            Instant::now() + Duration::from_secs(1),
            server.fetch(),
            server.fetch(),
            read_model,
        )
        .await
        .expect_err("the requester deadline expires while the body is held");
    assert_eq!(first.kind(), io::ErrorKind::TimedOut);
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    assert!(!path.exists());

    release.send(()).expect("the fetch still owns the body");
    let second = engine
        .initialize_with_fetch(
            fixture_deadline(),
            server.fetch(),
            server.fetch(),
            read_model,
        )
        .await?;
    assert_eq!(second.as_slice(), b"abc");
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn dropping_the_engine_cleans_up_a_stalled_download() -> io::Result<()> {
    let (_root, cache) = verified_cache()?;
    fs::remove_file(cache.join(MODEL.filename))?;
    fs::remove_file(cache.join(VAD.filename))?;
    let engine = fixture::<()>(&cache);
    let server = ModelServer::with_body(|_| {
        let chunks =
            stream::iter([Ok::<_, io::Error>(Bytes::from_static(b"a"))]).chain(stream::pending());
        (StatusCode::OK, Body::from_stream(chunks))
    })
    .await?;
    let (dropped, drop_observed) = oneshot::channel::<()>();
    let body = server.fetch();
    let watched = async move {
        Ok(body.await?.inspect(move |_| {
            let _keep_until_body_drops = &dropped;
        }))
    };
    let error = engine
        .initialize_with_fetch(
            Instant::now() + Duration::from_secs(1),
            watched,
            std::future::pending::<io::Result<stream::Empty<io::Result<Bytes>>>>(),
            unset_loader,
        )
        .await
        .expect_err("the model download is still in progress");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    assert_eq!(fs::read_dir(&cache)?.count(), 1);
    drop(engine);
    let cleanup_deadline = fixture_deadline();
    let cancelled = timeout_at(cleanup_deadline, drop_observed)
        .await
        .expect("engine shutdown drops the model body");
    assert!(cancelled.is_err());
    timeout_at(cleanup_deadline, async {
        let mut observations = tokio::time::interval(Duration::from_millis(10));
        while fs::read_dir(&cache)?.next().is_some() {
            observations.tick().await;
        }
        Ok::<_, io::Error>(())
    })
    .await
    .expect("engine shutdown removes the staged model")?;
    assert_eq!(fs::read_dir(cache)?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn a_failed_fetch_can_retry_after_its_cooldown() -> io::Result<()> {
    let (_root, cache) = verified_cache()?;
    fs::remove_file(cache.join(MODEL.filename))?;
    let engine = fixture::<Vec<u8>>(&cache);
    let server = ModelServer::with_body(|hit| {
        let status = if hit == 0 {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::OK
        };
        (status, Body::from("abc"))
    })
    .await?;
    let request = || {
        engine.initialize_with_fetch(
            fixture_deadline(),
            server.fetch(),
            server.fetch(),
            read_model,
        )
    };

    assert_eq!(request().await.unwrap_err().kind(), io::ErrorKind::Other);
    assert!(request().await.is_err());
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();
    assert_eq!(request().await?.as_slice(), b"abc");
    assert_eq!(server.requests.load(Ordering::Relaxed), 2);
    Ok(())
}

#[tokio::test]
async fn stale_failure_retries_in_the_next_request_after_the_waiter_left() -> io::Result<()> {
    let (_root, cache) = verified_cache()?;
    fs::remove_file(cache.join(MODEL.filename))?;
    let engine = fixture::<Vec<u8>>(&cache);
    let (release, body) = oneshot::channel();
    let body = Mutex::new(Some(body));
    let server = ModelServer::with_body(move |_| {
        let gate = body.lock().unwrap().take();
        let chunks = stream::once(async move {
            if let Some(gate) = gate {
                gate.await.map_err(io::Error::other)?;
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            Ok::<_, io::Error>(Bytes::from_static(b"abc"))
        });
        (StatusCode::OK, Body::from_stream(chunks))
    })
    .await?;

    let first = engine
        .initialize_with_fetch(
            Instant::now() + Duration::from_secs(1),
            server.fetch(),
            server.fetch(),
            read_model,
        )
        .await
        .expect_err("the first waiter expires before the fetch fails");
    assert_eq!(first.kind(), io::ErrorKind::TimedOut);
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);

    release.send(()).expect("the fetch still owns the body");
    timeout_at(fixture_deadline(), async {
        let mut observations = tokio::time::interval(Duration::from_millis(10));
        loop {
            if matches!(&*engine.fetch.lock().await, super::FetchState::Running(worker) if worker.is_finished())
            {
                break;
            }
            observations.tick().await;
        }
    })
    .await
    .expect("the abandoned fetch finishes with a failure");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();

    let second = engine
        .initialize_with_fetch(
            fixture_deadline(),
            server.fetch(),
            server.fetch(),
            read_model,
        )
        .await?;
    assert_eq!(second.as_slice(), b"abc");
    assert_eq!(server.requests.load(Ordering::Relaxed), 2);
    Ok(())
}

#[tokio::test]
async fn missing_vad_uses_the_same_verified_fetch() -> io::Result<()> {
    let (_root, cache) = verified_cache()?;
    fs::remove_file(cache.join(VAD.filename))?;
    let engine = fixture::<Vec<u8>>(&cache);
    let server = ModelServer::new(StatusCode::OK, b"hello").await?;
    let loaded = engine
        .initialize_with_fetch(
            fixture_deadline(),
            server.fetch(),
            server.fetch(),
            |_: File, mut vad: File, control: WhisperLoadControl| {
                control.check()?;
                let mut bytes = Vec::new();
                vad.read_to_end(&mut bytes)?;
                Ok(bytes)
            },
        )
        .await?;
    assert_eq!(loaded.as_slice(), b"hello");
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    Ok(())
}

fn read_model(mut model: File, _: File, control: WhisperLoadControl) -> io::Result<Vec<u8>> {
    control.check()?;
    let mut bytes = Vec::new();
    model.read_to_end(&mut bytes)?;
    Ok(bytes)
}

struct ModelServer {
    url: String,
    client: reqwest::Client,
    requests: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<io::Result<()>>,
}

type ModelBody = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

impl ModelServer {
    async fn new(status: StatusCode, body: &'static [u8]) -> io::Result<Self> {
        Self::with_body(move |_| (status, Body::from(body))).await
    }

    async fn with_body(
        response: impl Fn(usize) -> (StatusCode, Body) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/model", listener.local_addr()?);
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(io::Error::other)?;
        let requests = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&requests);
        let response = Arc::new(response);
        let router = Router::new().route(
            "/model",
            get(move || async move {
                let hit = hits.fetch_add(1, Ordering::Relaxed);
                response(hit)
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        Ok(Self {
            url,
            client,
            requests,
            server,
        })
    }

    fn fetch(&self) -> impl Future<Output = io::Result<ModelBody>> + Send + use<> {
        let request = self.client.get(&self.url);
        async move {
            let response = request.send().await.map_err(io::Error::other)?;
            let response = response.error_for_status().map_err(io::Error::other)?;
            let body: ModelBody =
                Box::pin(stream::try_unfold(response, |mut response| async move {
                    let chunk = response.chunk().await.map_err(io::Error::other)?;
                    Ok(chunk.map(|chunk| (chunk, response)))
                }));
            Ok(body)
        }
    }
}

impl Drop for ModelServer {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[tokio::test]
async fn missing_or_corrupt_artifacts_never_reach_loader() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let cache = root.path().join("cache");
    let engine = fixture::<()>(&cache);
    DirBuilder::new().mode(0o700).create(&cache)?;
    let missing = engine
        .initialize(fixture_deadline(), unset_loader)
        .await
        .unwrap_err();
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);

    fs::write(cache.join(MODEL.filename), b"abc")?;
    fs::write(cache.join(VAD.filename), b"invalid")?;
    let corrupt = engine
        .initialize(fixture_deadline(), unset_loader)
        .await
        .unwrap_err();
    assert_eq!(corrupt.kind(), io::ErrorKind::InvalidData);
    Ok(())
}

#[tokio::test]
async fn expired_request_refuses_before_cache_access() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let engine = fixture::<()>(&root.path().join("missing-cache"));
    let error = engine
        .initialize(Instant::now(), unset_loader)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    Ok(())
}

#[tokio::test]
async fn timed_out_loader_cannot_publish_or_be_replaced_until_it_exits() -> io::Result<()> {
    let (_root, cache) = verified_cache()?;
    let engine = Arc::new(fixture::<u8>(&cache));
    let first_engine = Arc::clone(&engine);
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let deadline = Instant::now() + Duration::from_secs(2);
    let first = tokio::spawn(async move {
        first_engine
            .initialize(deadline, move |_, _, control| {
                started_tx.send(()).expect("caller observes loader start");
                release_rx.recv().map_err(io::Error::other)?;
                assert_eq!(control.check().unwrap_err().kind(), io::ErrorKind::TimedOut);
                Ok(1)
            })
            .await
    });
    timeout_at(deadline, started_rx)
        .await
        .expect("synthetic loader starts before its deadline")
        .expect("loader signals start");
    // Keep the worker blocked while allowing time for the caller's own timer.
    let result = timeout_at(deadline + Duration::from_secs(1), first)
        .await
        .expect("caller times out before releasing the blocking loader")
        .expect("first task joins");
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);

    let retry = engine.initialize(fixture_deadline(), |_, _, _| Ok(2));
    tokio::pin!(retry);
    assert!(futures_util::poll!(&mut retry).is_pending());
    release_tx.send(()).map_err(io::Error::other)?;
    assert_eq!(*retry.await?, 2);
    Ok(())
}

#[tokio::test]
async fn dropping_the_caller_signals_cancellation_before_deadline() -> io::Result<()> {
    let (_root, cache) = verified_cache()?;
    let engine = fixture::<()>(&cache);
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (checked_tx, checked_rx) = oneshot::channel();
    let deadline = fixture_deadline();
    let caller = tokio::spawn(async move {
        engine
            .initialize(deadline, move |_, _, control| {
                started_tx.send(()).expect("caller observes loader start");
                release_rx.recv().map_err(io::Error::other)?;
                checked_tx
                    .send(control.check())
                    .expect("test observes cancellation");
                Ok(())
            })
            .await
    });
    started_rx.await.expect("loader signals start");
    caller.abort();
    assert!(caller.await.expect_err("caller was aborted").is_cancelled());
    release_tx.send(()).map_err(io::Error::other)?;
    let error = checked_rx
        .await
        .expect("loader checks cancellation")
        .expect_err("loader observes cancellation");
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn native_loader_uses_verified_descriptors() -> io::Result<()> {
    let (_root, cache) = verified_cache()?;
    let engine = fixture(&cache);
    engine
        .initialize(fixture_deadline(), move |model, vad, _| {
            for artifact in [MODEL, VAD] {
                let path = cache.join(artifact.filename);
                fs::remove_file(&path)?;
                fs::write(path, b"replacement")?;
            }
            assert_eq!(fs::read(descriptor_path(&model))?, b"abc");
            assert_eq!(fs::read(descriptor_path(&vad))?, b"hello");
            Ok(())
        })
        .await?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn native_loader_rejects_invalid_model_and_vad() -> io::Result<()> {
    let (_root, cache) = verified_cache()?;
    fs::write(cache.join(MODEL.filename), b"invalid model header")?;
    fs::write(cache.join(VAD.filename), b"invalid VAD header")?;
    let model = File::open(cache.join(MODEL.filename))?;
    let vad = File::open(cache.join(VAD.filename))?;
    let (_verified_root, verified) = verified_cache()?;
    let errors = [
        load_model(&descriptor_path(&model), false).expect_err("invalid model"),
        load_vad(&descriptor_path(&vad), false).expect_err("invalid VAD model"),
        fixture(&verified)
            .initialize_native(fixture_deadline(), false)
            .await
            .expect_err("verified bytes are still an invalid native model"),
    ];
    assert_eq!(
        errors.map(|error| error.kind()),
        [io::ErrorKind::InvalidData; 3]
    );
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn native_inference_parameters_enable_vad_and_keep_translation() {
    let params = inference_params(TranscriptionTask::Translate, Some("fr"), "/dev/fd/1", &[11]);
    let debug = format!("{params:?}");
    assert!(debug.contains("translate: true"));
    assert!(debug.contains("print_realtime: false"));
    assert!(debug.contains("prompt_n_tokens: 1"));
    assert!(debug.contains("vad: true"));
    assert!(debug.contains("min_silence_duration_ms: 500"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn native_inference_language_admits_only_known_hints() {
    assert_eq!(inference_language(None), Ok(None));
    assert_eq!(inference_language(Some("auto")), Ok(None));
    assert_eq!(inference_language(Some("fr")), Ok(Some("fr")));
    assert_eq!(inference_language(Some("french")), Ok(Some("fr")));
    assert_eq!(
        inference_language(Some("fr\0x")),
        Err(SttError::InvalidAudio)
    );
}

fn verified_cache() -> io::Result<(TempDir, PathBuf)> {
    let root = tempfile::tempdir()?;
    let cache = root.path().join("cache");
    DirBuilder::new().mode(0o700).create(&cache)?;
    fs::write(cache.join(MODEL.filename), b"abc")?;
    fs::write(cache.join(VAD.filename), b"hello")?;
    Ok((root, cache))
}

fn open_daemon_cache(path: &Path) -> io::Result<()> {
    super::hold_or_create_cache(path).map(|_| ())
}

#[test]
fn first_request_can_create_the_private_daemon_cache() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    DirBuilder::new().mode(0o700).create(&home)?;
    let cache = home.join("models/whisper");

    open_daemon_cache(&cache)?;

    assert!(
        crate::stt::artifact::hold_artifact_cache(&cache)?
            .names()
            .unwrap()
            .is_empty()
    );
    Ok(())
}

#[test]
fn cache_creation_reuses_an_owner_writable_models_parent() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let models = home.join("models");
    DirBuilder::new().mode(0o700).create(&home)?;
    fs::create_dir(&models)?;
    fs::set_permissions(&models, fs::Permissions::from_mode(0o755))?;
    let cache = models.join("whisper");

    open_daemon_cache(&cache)?;

    assert_eq!(fs::metadata(&models)?.permissions().mode() & 0o777, 0o755);
    assert_eq!(fs::metadata(cache)?.permissions().mode() & 0o777, 0o700);
    Ok(())
}

#[test]
fn cache_creation_refuses_a_shared_writable_models_parent() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let models = home.join("models");
    DirBuilder::new().mode(0o700).create(&home)?;
    fs::create_dir(&models)?;
    fs::set_permissions(&models, fs::Permissions::from_mode(0o777))?;

    assert_eq!(
        open_daemon_cache(&models.join("whisper"))
            .expect_err("shared writable parent must be refused")
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read_dir(models)?.count(), 0);
    Ok(())
}

#[test]
fn cache_creation_refuses_symlinks_in_both_cache_components() -> io::Result<()> {
    use std::os::unix::fs::symlink;

    for linked_component in ["models", "models/whisper"] {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let outside = root.path().join("outside");
        DirBuilder::new().mode(0o700).create(&home)?;
        DirBuilder::new().mode(0o700).create(&outside)?;
        let link = home.join(linked_component);
        if linked_component == "models/whisper" {
            DirBuilder::new().mode(0o700).create(home.join("models"))?;
        }
        symlink(&outside, &link)?;

        assert!(open_daemon_cache(&home.join("models/whisper")).is_err());
        assert_eq!(fs::read_link(link)?, outside);
        assert_eq!(fs::read_dir(outside)?.count(), 0);
    }
    Ok(())
}

#[test]
fn cache_creation_refuses_an_existing_nonprivate_leaf() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let models = home.join("models");
    let cache = models.join("whisper");
    DirBuilder::new().mode(0o700).create(&home)?;
    DirBuilder::new().mode(0o700).create(&models)?;
    fs::create_dir(&cache)?;
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o755))?;

    assert_eq!(
        open_daemon_cache(&cache)
            .expect_err("nonprivate cache must be refused")
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::metadata(cache)?.permissions().mode() & 0o777, 0o755);
    Ok(())
}
