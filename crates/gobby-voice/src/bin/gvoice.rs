use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use tokio_util::sync::CancellationToken;

#[path = "gvoice/vendor/crane/mod.rs"]
mod crane;
#[path = "gvoice/engine.rs"]
mod engine;
#[path = "gvoice/files.rs"]
mod files;
#[path = "gvoice/tokenizer.rs"]
mod tokenizer;
#[path = "gvoice/trace.rs"]
mod trace;
#[path = "gvoice/wire.rs"]
mod wire;

use engine::{Engine, LoadStage, Progress, Request};
use files::{SAMPLE_RATE, private_output, read_reference_text};
use trace::{Trace, TraceEvent};

#[derive(Default)]
struct Arguments {
    wire: bool,
    model_dir: Option<PathBuf>,
    events: Option<PathBuf>,
    proof_ack: Option<PathBuf>,
    device: Option<String>,
    say: Option<String>,
    wav: Option<PathBuf>,
    reference_wav: Option<PathBuf>,
    reference_transcript: Option<PathBuf>,
}

impl Arguments {
    fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self> {
        ensure!(
            args.next().as_deref().is_some_and(|arg| arg == "tts"),
            "expected tts"
        );
        let mut parsed = Self::default();
        while let Some(flag) = args.next() {
            if flag == "--wire" {
                ensure!(!parsed.wire, "duplicate wire mode");
                parsed.wire = true;
                continue;
            }
            let value = args.next().context("missing option value")?;
            ensure!(!value.is_empty(), "empty option value");
            match flag.to_str() {
                Some("--model-dir") => set_once(&mut parsed.model_dir, value.into())?,
                Some("--events") => set_once(&mut parsed.events, value.into())?,
                Some("--proof-ack") => set_once(&mut parsed.proof_ack, value.into())?,
                Some("--device") => set_once(&mut parsed.device, utf8(value)?)?,
                Some("--say") => set_once(&mut parsed.say, utf8(value)?)?,
                Some("--wav") => set_once(&mut parsed.wav, value.into())?,
                Some("--reference-wav") => set_once(&mut parsed.reference_wav, value.into())?,
                Some("--reference-transcript-file") => {
                    set_once(&mut parsed.reference_transcript, value.into())?;
                }
                _ => anyhow::bail!("unknown option"),
            }
        }
        Ok(parsed)
    }

    fn run(self) -> Result<()> {
        let model_dir = self.model_dir.context("model directory required")?;
        let device_name = match self.device {
            Some(device) => device,
            None => std::env::var("GVOICE_DEVICE").unwrap_or_else(|_| "cpu".into()),
        };
        let device = engine::device(&device_name).context(LoadStage::Device)?;
        if self.wire {
            ensure!(
                self.say.is_none()
                    && self.wav.is_none()
                    && self.reference_wav.is_none()
                    && self.reference_transcript.is_none(),
                "wire mode takes reference inputs on stdin"
            );
            ensure!(
                self.proof_ack.is_none() || self.events.is_some(),
                "acknowledgment requires tracing"
            );
            return wire::run(
                model_dir,
                device,
                Trace::open(self.events.as_deref())?,
                self.proof_ack,
            );
        }
        ensure!(
            self.proof_ack.is_none(),
            "acknowledgment requires wire mode"
        );
        let output = self.wav.context("WAV output required")?;
        let request = Request {
            id: 1,
            text: self.say.context("speech text required")?,
            reference_wav: self.reference_wav.context("reference WAV required")?,
            reference_text: read_reference_text(
                &self
                    .reference_transcript
                    .context("reference transcript required")?,
            )?,
        };
        let mut trace = Trace::open(self.events.as_deref())?;
        let mut samples = Vec::new();
        let mut engine = Engine::load(&model_dir, &device)?;
        engine.synthesize(&request, &CancellationToken::new(), |progress| {
            match progress {
                Progress::Frame(step) => trace.record(request.id, TraceEvent::Frame { step })?,
                Progress::Pcm(chunk) => {
                    trace.record(
                        request.id,
                        TraceEvent::Pcm {
                            first_sample: samples.len(),
                            samples: chunk.len(),
                        },
                    )?;
                    samples.extend(chunk);
                }
            }
            Ok(())
        })?;
        let mut wav = hound::WavWriter::new(
            private_output(&output)?,
            hound::WavSpec {
                channels: 1,
                sample_rate: SAMPLE_RATE,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )?;
        for &sample in &samples {
            wav.write_sample(sample)?;
        }
        wav.finalize()?;
        trace.record(
            request.id,
            TraceEvent::Done {
                samples: samples.len(),
            },
        )
    }
}

fn set_once<T>(slot: &mut Option<T>, value: T) -> Result<()> {
    ensure!(slot.is_none(), "duplicate option");
    *slot = Some(value);
    Ok(())
}

fn utf8(value: OsString) -> Result<String> {
    value
        .into_string()
        .map_err(|_| anyhow::anyhow!("invalid UTF-8 option"))
}

fn main() -> ExitCode {
    let Err(error) = Arguments::parse(std::env::args_os().skip(1)).and_then(Arguments::run) else {
        return ExitCode::SUCCESS;
    };
    // Only the stage reaches stderr; the underlying error can carry paths or input text.
    match error.downcast_ref::<LoadStage>() {
        Some(stage) => eprintln!("local speech engine initialization failed: {stage}"),
        None => eprintln!("local speech engine failed"),
    }
    ExitCode::FAILURE
}
