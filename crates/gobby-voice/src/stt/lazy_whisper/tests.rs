use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use gobby_core::child::{Captured, Cleanup, RunOutcome};
use tempfile::TempDir;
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
