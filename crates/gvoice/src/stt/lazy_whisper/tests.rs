use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::child::{Captured, Cleanup, RunOutcome};

use super::{DownloadLimits, LazyWhisper, PinnedArtifact};
use crate::stt::decode_output;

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

fn unset_loader(_: File, _: File) -> io::Result<()> {
    panic!("the loader must only receive verified descriptors");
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
        .initialize(move |mut model, mut vad| {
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
        .initialize(|_, _| panic!("a second demand must reuse the initialized engine"))
        .await?;
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn missing_or_corrupt_artifacts_never_reach_loader() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let cache = root.path().join("cache");
    let engine = fixture::<()>(&cache);
    DirBuilder::new().mode(0o700).create(&cache)?;
    let missing = engine.initialize(unset_loader).await.unwrap_err();
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);

    fs::write(cache.join(MODEL.filename), b"abc")?;
    fs::write(cache.join(VAD.filename), b"invalid")?;
    let corrupt = engine.initialize(unset_loader).await.unwrap_err();
    assert_eq!(corrupt.kind(), io::ErrorKind::InvalidData);
    Ok(())
}
