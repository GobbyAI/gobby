//! Dormant client for the supervised local speech engine.

use std::num::NonZeroUsize;
use std::time::Duration;

use gobby_core::child::{ChildSpec, OwnedChild, OwnerLoss, StdioSpec, StopLadder};
use gobby_voice_wire::{Command, Event, FailureClass, read_event, write_command};
use thiserror::Error;
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

/// Caller-owned budgets and delivery capacity for the child.
#[derive(Clone, Copy)]
pub struct EngineLimits {
    /// Time allowed for launch and readiness.
    pub startup: Duration,
    /// Time allowed to send one request and deliver its reply.
    pub reply: Duration,
    /// Time allowed for a clean shutdown.
    pub shutdown: Duration,
    /// S13 force-stop and reap budget.
    pub reap: Duration,
    /// Maximum queued PCM chunks.
    pub queue_capacity: NonZeroUsize,
}

/// An admitted request ready to send over the pipe.
pub struct SpeakRequest {
    /// Correlation identifier.
    pub id: u64,
    /// Text to synthesize.
    pub text: String,
    /// Admitted reference WAV path.
    pub reference_wav: String,
    /// Admitted reference transcript.
    pub reference_text: String,
}

/// Local child or protocol failure with a fixed diagnostic.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum LocalEngineError {
    /// The child or its pipes are unavailable.
    #[error("local speech engine unavailable")]
    Unavailable,
    /// Launch or readiness exceeded its budget.
    #[error("local speech engine startup timed out")]
    StartupTimeout,
    /// The reply exceeded its budget.
    #[error("local speech engine reply timed out")]
    ReplyTimeout,
    /// The child violated the wire contract.
    #[error("invalid local speech engine protocol")]
    Protocol,
    /// The child reported a failure for the active reply.
    #[error("local speech engine synthesis failed")]
    Failed(FailureClass),
}

/// A supervised local child. Use [`Self::shutdown`] to observe teardown.
pub struct LocalEngine {
    requests: mpsc::Sender<Exchange>,
    worker: JoinHandle<Result<(), LocalEngineError>>,
    limits: EngineLimits,
    sample_rate: u32,
    last_id: u64,
}

/// The active reply. Dropping an unfinished reply cancels the child exchange.
pub struct LocalReply<'engine> {
    _engine: &'engine mut LocalEngine,
    samples: mpsc::Receiver<Vec<u8>>,
    completion: Option<oneshot::Receiver<Result<(), LocalEngineError>>>,
}

struct Exchange {
    command: Command,
    id: u64,
    deadline: Instant,
    samples: mpsc::Sender<Vec<u8>>,
    completion: oneshot::Sender<Result<(), LocalEngineError>>,
}

struct ChildPipes {
    input: ChildStdin,
    output: ChildStdout,
}

impl LocalEngine {
    /// Start a trusted child using S13 and await readiness. The caller provides
    /// the executable, fixed arguments, environment policy and working directory.
    pub async fn start(
        spec: ChildSpec<'_>,
        owner_loss: OwnerLoss,
        limits: EngineLimits,
    ) -> Result<Self, LocalEngineError> {
        Self::start_until(spec, owner_loss, limits, std::future::pending()).await
    }

    pub(crate) async fn start_until(
        spec: ChildSpec<'_>,
        owner_loss: OwnerLoss,
        limits: EngineLimits,
        cancel: impl Future<Output = ()>,
    ) -> Result<Self, LocalEngineError> {
        if limits.queue_capacity.get() > Semaphore::MAX_PERMITS {
            return Err(LocalEngineError::Unavailable);
        }
        let deadline = Instant::now()
            .checked_add(limits.startup)
            .ok_or(LocalEngineError::StartupTimeout)?;
        let spec = spec
            .stdin(StdioSpec::Piped)
            .stdout(StdioSpec::Piped)
            .stderr(StdioSpec::Null)
            .stop(StopLadder::immediate_force(limits.reap));
        let mut child = timeout_at(deadline, OwnedChild::spawn(spec, owner_loss))
            .await
            .map_err(|_| LocalEngineError::StartupTimeout)?
            .map_err(|_| LocalEngineError::Unavailable)?;
        let (Some(input), Some(output)) = (child.take_stdin(), child.take_stdout()) else {
            stop(&mut child, limits.reap).await?;
            return Err(LocalEngineError::Unavailable);
        };
        let mut pipes = ChildPipes { input, output };
        let sample_rate = tokio::select! {
            biased;
            _ = cancel => Err(LocalEngineError::Unavailable),
            ready = timeout_at(deadline, read_event(&mut pipes.output)) => match ready {
                Ok(Ok(Some(Event::Ready { sample_rate, .. }))) if sample_rate != 0 => Ok(sample_rate),
                Ok(_) => Err(LocalEngineError::Protocol),
                Err(_) => Err(LocalEngineError::StartupTimeout),
            },
        };
        let sample_rate = match sample_rate {
            Ok(rate) => rate,
            Err(error) => {
                drop(pipes);
                stop(&mut child, limits.reap).await?;
                return Err(error);
            }
        };
        // The exclusive reply borrow admits one exchange at a time. A single
        // mailbox slot hands it to the child owner without an unbounded queue.
        let (requests, mailbox) = mpsc::channel(1);
        let worker = tokio::spawn(supervise(child, pipes, mailbox, limits));
        Ok(Self {
            requests,
            worker,
            limits,
            sample_rate,
            last_id: 0,
        })
    }

    /// The sample rate advertised at readiness.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// A request ID this child has not been sent, for callers sharing it.
    pub fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    /// Submit one admitted request. Use a fresh ID for each request to this child.
    pub async fn speak(
        &mut self,
        request: SpeakRequest,
    ) -> Result<LocalReply<'_>, LocalEngineError> {
        let deadline = Instant::now()
            .checked_add(self.limits.reply)
            .ok_or(LocalEngineError::ReplyTimeout)?;
        let (sample_tx, samples) = mpsc::channel(self.limits.queue_capacity.get());
        let (completion_tx, completion) = oneshot::channel();
        let exchange = Exchange {
            command: Command::Speak {
                id: request.id,
                text: request.text,
                reference_wav: request.reference_wav,
                reference_text: request.reference_text,
            },
            id: request.id,
            deadline,
            samples: sample_tx,
            completion: completion_tx,
        };
        timeout_at(deadline, self.requests.send(exchange))
            .await
            .map_err(|_| LocalEngineError::ReplyTimeout)?
            .map_err(|_| LocalEngineError::Unavailable)?;
        Ok(LocalReply {
            _engine: self,
            samples,
            completion: Some(completion),
        })
    }

    /// Shut down and join the child supervisor. An error means teardown could
    /// not be confirmed.
    pub async fn shutdown(self) -> Result<(), LocalEngineError> {
        drop(self.requests);
        self.worker
            .await
            .map_err(|_| LocalEngineError::Unavailable)?
    }
}

impl LocalReply<'_> {
    /// Read a PCM chunk, the reply failure, or the end of the stream.
    pub async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, LocalEngineError>> {
        if let Some(samples) = self.samples.recv().await {
            return Some(Ok(samples));
        }
        let result = self.completion.as_mut()?.await;
        self.completion = None;
        result
            .unwrap_or(Err(LocalEngineError::Unavailable))
            .err()
            .map(Err)
    }
}

async fn supervise(
    mut child: OwnedChild,
    mut pipes: ChildPipes,
    mut mailbox: mpsc::Receiver<Exchange>,
    limits: EngineLimits,
) -> Result<(), LocalEngineError> {
    loop {
        let exchange = tokio::select! {
            _ = child.wait() => {
                drop(pipes);
                return stop(&mut child, limits.reap).await;
            }
            exchange = mailbox.recv() => exchange,
        };
        let Some(exchange) = exchange else {
            let deadline = Instant::now().checked_add(limits.shutdown);
            let sent = if let Some(deadline) = deadline {
                matches!(
                    timeout_at(
                        deadline,
                        write_command(&mut pipes.input, &Command::Shutdown)
                    )
                    .await,
                    Ok(Ok(()))
                )
            } else {
                false
            };
            drop(pipes);
            if sent && let Some(deadline) = deadline {
                let _ = timeout_at(deadline, child.wait()).await;
            }
            return stop(&mut child, limits.reap).await;
        };
        let Exchange {
            command,
            id,
            deadline,
            samples,
            completion,
        } = exchange;
        let result = tokio::select! {
            biased;
            _ = samples.closed() => Err(LocalEngineError::Unavailable),
            result = timeout_at(deadline, pipes.reply(command, id, &samples)) => {
                result.unwrap_or(Err(LocalEngineError::ReplyTimeout))
            }
        };
        drop(samples);
        if result.is_err() {
            drop(pipes);
            let cleanup = stop(&mut child, limits.reap).await;
            let _ = completion.send(if cleanup.is_ok() {
                result
            } else {
                Err(LocalEngineError::Unavailable)
            });
            return cleanup;
        }
        let _ = completion.send(result);
    }
}

impl ChildPipes {
    async fn reply(
        &mut self,
        command: Command,
        id: u64,
        samples: &mpsc::Sender<Vec<u8>>,
    ) -> Result<(), LocalEngineError> {
        write_command(&mut self.input, &command)
            .await
            .map_err(|_| LocalEngineError::Protocol)?;
        drop(command);
        loop {
            match read_event(&mut self.output).await {
                Ok(Some(Event::Pcm {
                    id: actual,
                    samples: pcm,
                })) if actual == id => {
                    samples
                        .send(pcm)
                        .await
                        .map_err(|_| LocalEngineError::Unavailable)?;
                }
                Ok(Some(Event::Done { id: actual })) if actual == id => return Ok(()),
                Ok(Some(Event::Failed { id: actual, class })) if actual == id => {
                    return Err(LocalEngineError::Failed(class));
                }
                _ => return Err(LocalEngineError::Protocol),
            }
        }
    }
}

async fn stop(child: &mut OwnedChild, reap: Duration) -> Result<(), LocalEngineError> {
    match timeout(reap, child.stop(StopLadder::immediate_force(reap))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(LocalEngineError::Unavailable),
    }
}

#[cfg(all(test, unix))]
#[path = "local_engine/tests.rs"]
mod tests;
