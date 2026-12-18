use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use candle_core::Device;
use gobby_voice_wire::{Command, Event, FailureClass, PROTOCOL_VERSION, read_command, write_event};
use tokio::io::{self, AsyncWriteExt};
use tokio::runtime::{Builder, Handle};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio_util::sync::CancellationToken;

use crate::engine::{Engine, Progress, Request};
use crate::files::{SAMPLE_RATE, read_regular};
use crate::trace::{Trace, TraceEvent};

const MAX_ACTIVE_REQUESTS: usize = 2;
const ACK_LIMIT: Duration = Duration::from_secs(180);
type Active = Arc<Mutex<HashMap<u64, CancellationToken>>>;

struct Job {
    request: Request,
    cancel: CancellationToken,
}

enum Output {
    Ready,
    /// The engine failed to load; `deliver` returns it without writing an event.
    InitFailed(anyhow::Error),
    Pcm {
        id: u64,
        samples: Vec<u8>,
        cancel: CancellationToken,
    },
    Terminal {
        id: u64,
        result: Result<()>,
        cancel: CancellationToken,
    },
}

pub(crate) fn run(
    model_dir: PathBuf,
    device: Device,
    trace: Trace,
    ack: Option<PathBuf>,
) -> Result<()> {
    let runtime = Builder::new_current_thread().enable_time().build()?;
    let (jobs, queue) = mpsc::channel(MAX_ACTIVE_REQUESTS);
    let (send, output) = mpsc::channel(1);
    let active = Active::default();
    let handle = runtime.handle().clone();
    std::thread::Builder::new()
        .name("gvoice-model".into())
        .spawn(move || {
            let _ = work(
                &model_dir,
                &device,
                trace,
                ack.as_deref(),
                queue,
                send,
                &handle,
            );
        })?;
    let result = runtime.block_on(async {
        tokio::select! {
            result = intake(jobs, &active) => result,
            result = deliver(output, &active) => result,
        }
    });
    // EOF and shutdown end the process even if the model or stdio thread is still blocked.
    runtime.shutdown_background();
    result
}

async fn intake(jobs: mpsc::Sender<Job>, active: &Active) -> Result<()> {
    let mut input = io::stdin();
    while let Some(command) = read_command(&mut input).await? {
        let mut active = active
            .lock()
            .map_err(|_| anyhow::anyhow!("request state unavailable"))?;
        match command {
            Command::Shutdown => break,
            Command::Cancel { id } => {
                if let Some(cancel) = active.get(&id) {
                    cancel.cancel();
                }
            }
            Command::Speak {
                id,
                text,
                reference_wav,
                reference_text,
            } => {
                ensure!(
                    active.len() < MAX_ACTIVE_REQUESTS && !active.contains_key(&id),
                    "request capacity exceeded"
                );
                let cancel = CancellationToken::new();
                active.insert(id, cancel.clone());
                jobs.try_send(Job {
                    request: Request {
                        id,
                        text,
                        reference_wav: reference_wav.into(),
                        reference_text,
                    },
                    cancel,
                })
                .map_err(|_| anyhow::anyhow!("request queue unavailable"))?;
            }
        }
    }
    Ok(())
}

async fn deliver(mut output: mpsc::Receiver<Output>, active: &Active) -> Result<()> {
    let mut writer = io::stdout();
    while let Some(output) = output.recv().await {
        let (event, finished) = match output {
            Output::InitFailed(error) => return Err(error),
            Output::Ready => (
                Event::Ready {
                    protocol: PROTOCOL_VERSION,
                    sample_rate: SAMPLE_RATE,
                },
                None,
            ),
            Output::Pcm {
                id,
                samples,
                cancel,
            } => {
                if cancel.is_cancelled() {
                    continue;
                }
                (Event::Pcm { id, samples }, None)
            }
            Output::Terminal { id, result, cancel } => {
                let event = if cancel.is_cancelled() {
                    Event::Failed {
                        id,
                        class: FailureClass::Cancelled,
                    }
                } else if result.is_err() {
                    Event::Failed {
                        id,
                        class: FailureClass::Synthesis,
                    }
                } else {
                    Event::Done { id }
                };
                (event, Some(id))
            }
        };
        // A frame started before Cancel must finish, even when its pipe write blocks.
        write_event(&mut writer, &event).await?;
        writer.flush().await?;
        if let Some(id) = finished {
            active
                .lock()
                .map_err(|_| anyhow::anyhow!("request state unavailable"))?
                .remove(&id);
        }
    }
    anyhow::bail!("model worker exited")
}

fn work(
    model_dir: &Path,
    device: &Device,
    mut trace: Trace,
    ack: Option<&Path>,
    mut jobs: mpsc::Receiver<Job>,
    send: mpsc::Sender<Output>,
    runtime: &Handle,
) -> Result<()> {
    let mut engine = match Engine::load(model_dir, device) {
        Ok(engine) => engine,
        Err(error) => {
            return send
                .blocking_send(Output::InitFailed(error))
                .map_err(|_| anyhow::anyhow!("output closed"));
        }
    };
    send.blocking_send(Output::Ready)
        .map_err(|_| anyhow::anyhow!("output closed"))?;
    while let Some(Job { request, cancel }) = jobs.blocking_recv() {
        let id = request.id;
        let mut step = 0;
        let mut samples = 0;
        let result = engine.synthesize(&request, &cancel, |progress| {
            match progress {
                Progress::Frame(current) => {
                    step = current;
                    trace.record(id, TraceEvent::Frame { step })?;
                }
                Progress::Pcm(chunk) => {
                    let len = chunk.len();
                    let output = Output::Pcm {
                        id,
                        samples: chunk.into_iter().flat_map(i16::to_le_bytes).collect(),
                        cancel: cancel.clone(),
                    };
                    match send.try_send(output) {
                        Ok(()) => {}
                        Err(TrySendError::Full(output)) => {
                            trace.record(id, TraceEvent::Backpressure)?;
                            runtime.block_on(async {
                                tokio::select! {
                                    biased;
                                    () = cancel.cancelled() => {
                                        trace.record(id, TraceEvent::CancelledDuringBackpressure)?;
                                        anyhow::bail!("speech cancelled");
                                    }
                                    result = send.send(output) => result.map_err(|_| anyhow::anyhow!("output closed")),
                                }
                            })?;
                        }
                        Err(TrySendError::Closed(_)) => anyhow::bail!("output closed"),
                    }
                    trace.record(id, TraceEvent::Pcm { first_sample: samples, samples: len })?;
                    if let Some(path) = ack.filter(|_| samples == 0) {
                        trace.record(id, TraceEvent::AwaitReader { step })?;
                        wait_for_reader(path, id, &cancel)?;
                    }
                    samples += len;
                }
            }
            Ok(())
        });
        if result.is_ok() && !cancel.is_cancelled() {
            trace.record(id, TraceEvent::Done { samples })?;
        }
        send.blocking_send(Output::Terminal { id, result, cancel })
            .map_err(|_| anyhow::anyhow!("output closed"))?;
    }
    Ok(())
}

fn wait_for_reader(path: &Path, id: u64, cancel: &CancellationToken) -> Result<()> {
    let expected = format!("{id}\n");
    let deadline = Instant::now() + ACK_LIMIT;
    while !cancel.is_cancelled() && Instant::now() < deadline {
        match read_regular(path, 32) {
            Ok(data) if data == expected.as_bytes() => return Ok(()),
            Ok(_) => {}
            Err(err)
                if err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound) => {}
            Err(err) => return Err(err).context("invalid acknowledgment file"),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    anyhow::bail!("speech acknowledgement ended")
}
