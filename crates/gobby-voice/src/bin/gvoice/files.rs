use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

pub(crate) const SAMPLE_RATE: u32 = 24_000;
pub(crate) const MAX_TEXT_BYTES: usize = 4_096;
const MAX_REFERENCE_SECONDS: usize = 15;
const MAX_REFERENCE_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn read_regular(path: &Path, max_bytes: usize) -> Result<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    ensure!(
        path.symlink_metadata()?.is_file(),
        "expected a regular file"
    );
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= max_bytes as u64,
        "file exceeds admission limits"
    );
    let mut data = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut data)?;
    ensure!(data.len() <= max_bytes, "file exceeds admission limits");
    Ok(data)
}

pub(crate) fn read_model_asset(
    folder: &gobby_core::files_home::held_folder::HeldFolder,
    artifact: &str,
) -> Result<Vec<u8>> {
    let (size, expected) = gobby_voice::engine::local_model_asset(artifact)
        .ok_or_else(|| anyhow::anyhow!("unrecognized model artifact"))?;
    let leaf = artifact
        .rsplit('/')
        .next()
        .context("invalid model artifact")?;
    let file = gobby_voice::stt::artifact::open_owned_cache_artifact(folder, leaf)
        .map_err(|_| anyhow::anyhow!("model artifact could not be opened"))?;
    let size_limit = u64::try_from(size)?;
    ensure!(
        file.metadata()?.len() == size_limit,
        "invalid model artifact length"
    );
    let mut bytes = Vec::with_capacity(size);
    file.take(size_limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() == size, "invalid model artifact length");
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == expected,
        "model artifact digest mismatch"
    );
    Ok(bytes)
}

pub(crate) fn private_output(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

pub(crate) fn read_reference_text(path: &Path) -> Result<String> {
    Ok(String::from_utf8(read_regular(path, MAX_TEXT_BYTES)?)?)
}

pub(crate) fn read_reference_wav(path: &Path) -> Result<Vec<f32>> {
    let data = read_regular(path, MAX_REFERENCE_BYTES)?;
    let mut reader = hound::WavReader::new(Cursor::new(data))?;
    let spec = reader.spec();
    let rate = spec.sample_rate as usize;
    let channels = usize::from(spec.channels);
    let duration = reader.duration() as usize;
    ensure!(
        (8_000..=96_000).contains(&rate)
            && (1..=2).contains(&channels)
            && (rate / 4..=rate * MAX_REFERENCE_SECONDS).contains(&duration),
        "reference WAV exceeds admission limits"
    );
    let samples = match spec.sample_format {
        hound::SampleFormat::Float => mono(reader.samples::<f32>(), channels, |sample| sample)?,
        hound::SampleFormat::Int => {
            ensure!(
                (8..=32).contains(&spec.bits_per_sample),
                "unsupported WAV sample size"
            );
            let scale = (1_u32 << (spec.bits_per_sample - 1)) as f32;
            mono(reader.samples::<i32>(), channels, |sample| {
                sample as f32 / scale
            })?
        }
    };
    ensure!(samples.len() == duration, "incomplete reference WAV");
    if spec.sample_rate == SAMPLE_RATE {
        return Ok(samples);
    }
    let target = SAMPLE_RATE as usize;
    let output = (0..duration * target / rate)
        .map(|frame| {
            let position = frame * rate;
            let index = position / target;
            let fraction = (position % target) as f32 / SAMPLE_RATE as f32;
            let next = (index + 1).min(duration - 1);
            samples[index] + (samples[next] - samples[index]) * fraction
        })
        .collect();
    Ok(output)
}

fn mono<T>(
    mut samples: impl Iterator<Item = hound::Result<T>>,
    channels: usize,
    convert: impl Fn(T) -> f32,
) -> Result<Vec<f32>> {
    let mut output = Vec::new();
    while let Some(first) = samples.next() {
        let mut value = convert(first?);
        for _ in 1..channels {
            value += convert(samples.next().context("incomplete WAV frame")??);
        }
        let sample = value / channels as f32;
        ensure!(
            sample.is_finite() && sample.abs() <= 1.0,
            "invalid reference sample"
        );
        output.push(sample);
    }
    Ok(output)
}
