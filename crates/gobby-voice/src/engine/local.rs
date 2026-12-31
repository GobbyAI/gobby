use std::ffi::OsStr;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as GenerationSlot, PoisonError};
use std::time::Duration;

use futures_util::stream;
use gobby_core::child::{ChildSpec, OwnerLoss, Watchdog};
use gobby_core::route_family::BoxFut;
use tokio::sync::{Mutex, mpsc};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{EngineError, LocalSpeechPaths, SpeechChunk, SpeechEngine, SpeechStream};
use crate::local_engine::{EngineLimits, LocalEngine, LocalEngineError, SpeakRequest};
use crate::stt::artifact_resolver::FetchState;

pub(super) struct LocalSpeech {
    invocation: Arc<Invocation>,
    generation: GenerationSlot<Arc<Generation>>,
}

struct Invocation {
    paths: LocalSpeechPaths,
    reference_wav: PathBuf,
    reference_text: String,
}

#[derive(Default)]
struct Generation {
    child: Mutex<Option<LocalEngine>>,
    fetch: Mutex<FetchState<()>>,
    started: AtomicBool,
    cancel: CancellationToken,
}

type Chunks = mpsc::Sender<Result<SpeechChunk, EngineError>>;
const REPLY_STALL_LIMIT: Duration = Duration::from_secs(120);

impl LocalSpeech {
    pub(super) fn new(
        paths: LocalSpeechPaths,
        reference_wav: PathBuf,
        reference_text: String,
    ) -> Self {
        Self {
            invocation: Arc::new(Invocation {
                paths,
                reference_wav,
                reference_text,
            }),
            generation: GenerationSlot::default(),
        }
    }

    fn generation(&self) -> Arc<Generation> {
        self.generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl SpeechEngine for LocalSpeech {
    fn started_on_demand(&self) -> bool {
        let generation = self.generation();
        generation.started.load(Ordering::Relaxed) && !generation.cancel.is_cancelled()
    }

    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        Box::pin(async {
            let generation = self.generation();
            let invocation = Arc::clone(&self.invocation);
            tokio::spawn(async move {
                if generation.cancel.is_cancelled() {
                    return Err(EngineError::Unavailable);
                }
                let Ok(mut child) = generation.child.try_lock() else {
                    return if generation.started.load(Ordering::Relaxed) {
                        Ok(())
                    } else {
                        Err(EngineError::LocalModelPending)
                    };
                };
                if child.as_ref().is_none_or(LocalEngine::is_closed) {
                    generation.started.store(false, Ordering::Relaxed);
                    let present = tokio::select! {
                        biased;
                        _ = generation.cancel.cancelled() => return Err(EngineError::Unavailable),
                        present = invocation.paths.prepare_model(false) => present,
                    }
                    .map_err(|_| EngineError::LocalModelUnavailable)?;
                    if !present {
                        return Err(EngineError::LocalModelPending);
                    }
                }
                invocation
                    .start_if_needed(&mut child, generation.cancel.cancelled())
                    .await?;
                Ok(())
            })
            .await
            .map_err(|_| EngineError::Unavailable)?
        })
    }

    fn synthesize<'a>(&'a self, text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        Box::pin(async {
            let generation = self.generation();
            if generation.cancel.is_cancelled() {
                return Err(EngineError::Unavailable);
            }
            let invocation = Arc::clone(&self.invocation);
            let text = text.to_owned();
            let cancel = generation.cancel.clone();
            let (tx, rx) = mpsc::channel(1);
            tokio::spawn(async move {
                if let Err(error) = generation.speak(&invocation, text, &tx).await {
                    let _ = tx.send(Err(error)).await;
                }
            });
            let samples: SpeechStream = Box::pin(stream::unfold(
                (rx, cancel),
                |(mut rx, cancel)| async move {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        item = rx.recv() => item.map(|item| (item, (rx, cancel))),
                    }
                },
            ));
            Ok(samples)
        })
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        Box::pin(async { self.generation().stop().await })
    }

    fn retire_idle(&self) -> BoxFut<'_, ()> {
        Box::pin(async {
            let retired = std::mem::take(
                &mut *self
                    .generation
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            );
            retired.stop().await;
        })
    }
}

impl Invocation {
    async fn start_if_needed<'a>(
        &self,
        child: &'a mut Option<LocalEngine>,
        cancel: impl Future<Output = ()>,
    ) -> Result<&'a mut LocalEngine, EngineError> {
        if child.as_ref().is_some_and(LocalEngine::is_closed) {
            stop(child).await;
        }
        if child.is_none() {
            if !self.paths.provisioned() {
                return Err(EngineError::LocalUnprovisioned);
            }
            // ChildSpec starts with an empty environment. The executable and model
            // paths are supplied by the host, and never come from request data.
            let spec = ChildSpec::new(self.paths.executable.as_os_str(), &self.paths.model_dir)
                .args([
                    OsStr::new("tts"),
                    OsStr::new("--wire"),
                    OsStr::new("--model-dir"),
                    self.paths.model_dir.as_os_str(),
                ]);
            let limits = EngineLimits {
                startup: Duration::from_secs(120),
                reply: REPLY_STALL_LIMIT,
                shutdown: Duration::from_secs(2),
                reap: Duration::from_secs(5),
                queue_capacity: NonZeroUsize::MIN,
            };
            let owner_loss = self
                .paths
                .watchdog
                .as_ref()
                .map_or(OwnerLoss::Survive, |path| OwnerLoss::ReapTree {
                    watchdog: Watchdog::new(path),
                });
            *child = Some(
                LocalEngine::start_until(spec, owner_loss, limits, cancel)
                    .await
                    .map_err(classify)?,
            );
        }
        child.as_mut().ok_or(EngineError::Unavailable)
    }
}

impl Generation {
    async fn stop(&self) {
        self.cancel.cancel();
        let mut child = self.child.lock().await;
        stop(&mut child).await;
        self.fetch.lock().await.cancel().await;
    }

    async fn speak(
        &self,
        voice: &Invocation,
        text: String,
        tx: &Chunks,
    ) -> Result<(), EngineError> {
        let mut child = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Ok(()),
            _ = tx.closed() => return Ok(()),
            child = self.child.lock() => child,
        };
        if child.as_ref().is_none_or(LocalEngine::is_closed) {
            self.started.store(false, Ordering::Relaxed);
            let paths = voice.paths.clone();
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Ok(()),
                _ = tx.closed() => return Ok(()),
                acquired = async {
                    self.fetch.lock().await.get_or_fetch(async move {
                        paths.prepare_model(true).await.map(|_| ())
                    }).await
                } => acquired.map_err(|_| EngineError::LocalModelUnavailable)?,
            }
        }
        let engine = voice
            .start_if_needed(&mut child, async {
                tokio::select! {
                    _ = self.cancel.cancelled() => (),
                    _ = tx.closed() => (),
                }
            })
            .await?;
        self.started.store(true, Ordering::Relaxed);
        let sample_rate = engine.sample_rate();
        let id = engine.next_id();
        let mut reply = engine
            .speak(SpeakRequest {
                id,
                text,
                reference_wav: voice.reference_wav.to_string_lossy().into_owned(),
                reference_text: voice.reference_text.clone(),
            })
            .await
            .map_err(classify)?;
        let result = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Ok(()),
            _ = tx.closed() => Ok(()),
            result = async {
                while let Some(chunk) = reply.next_chunk().await {
                    let pcm = chunk.map_err(classify)?.into();
                    timeout(REPLY_STALL_LIMIT, tx.send(Ok(SpeechChunk { pcm, sample_rate })))
                        .await.map_err(|_| EngineError::Upstream)?
                        .map_err(|_| EngineError::Unavailable)?;
                }
                Ok(())
            } => result,
        };
        reply.cancel().await;
        result
    }
}

async fn stop(child: &mut Option<LocalEngine>) {
    if let Some(child) = child.take() {
        let _ = child.shutdown().await;
    }
}

fn classify(error: LocalEngineError) -> EngineError {
    match error {
        LocalEngineError::Protocol => EngineError::InvalidStream,
        _ => EngineError::Upstream,
    }
}
