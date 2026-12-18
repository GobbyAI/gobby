#![cfg(feature = "local-tts")]

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command;
use tokio::time::timeout;

const PHRASE: &str = "Red balloons drift over the river.";
const PROOF_LIMIT: Duration = Duration::from_secs(180);

fn fixture(name: &str) -> OsString {
    env::var_os(name).unwrap_or_default()
}

#[tokio::test]
async fn say_wav_round_trips_through_whisper() {
    let dir = match env::var_os("GVOICE_PROOF_ARTIFACT_DIR") {
        Some(path) => tempfile::tempdir_in(path).unwrap(),
        None => tempfile::tempdir().unwrap(),
    };
    let wav = dir.path().join("speech.wav");
    let events = dir.path().join("events.jsonl");
    let started = std::time::Instant::now();
    let result = timeout(
        PROOF_LIMIT,
        Command::new(env!("CARGO_BIN_EXE_gvoice"))
            .kill_on_drop(true)
            .args(["tts", "--say", PHRASE, "--wav"])
            .arg(&wav)
            .arg("--events")
            .arg(&events)
            .arg("--model-dir")
            .arg(fixture("GVOICE_PROOF_MODEL_DIR"))
            .arg("--reference-wav")
            .arg(fixture("GVOICE_PROOF_REFERENCE_WAV"))
            .arg("--reference-transcript-file")
            .arg(fixture("GVOICE_PROOF_REFERENCE_TEXT"))
            .output(),
    )
    .await
    .expect("bounded WAV synthesis")
    .expect("start gvoice");
    assert!(result.status.success(), "gvoice must produce a WAV");
    let elapsed = started.elapsed();

    let mut reader = hound::WavReader::open(&wav).expect("finalized WAV");
    let spec = reader.spec();
    assert_eq!(spec.channels, 1);
    assert_eq!(spec.bits_per_sample, 16);
    assert_eq!(spec.sample_format, hound::SampleFormat::Int);
    assert_eq!(spec.sample_rate, 24_000);
    let samples = reader
        .samples::<i16>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(samples.iter().any(|sample| *sample != 0));
    assert!(
        !samples
            .iter()
            .any(|sample| matches!(*sample, i16::MIN | i16::MAX))
    );
    let joins = verify_chunks(&events, samples.len());
    let greatest_adjacent_change = samples
        .windows(2)
        .enumerate()
        .filter(|(i, _)| joins.binary_search(&(i + 1)).is_err())
        .map(|(_, p)| p[0].abs_diff(p[1]))
        .max()
        .unwrap();
    let greatest_join_change = joins
        .into_iter()
        .map(|n| samples[n - 1].abs_diff(samples[n]))
        .max()
        .unwrap_or(0);
    assert!(
        greatest_join_change <= greatest_adjacent_change,
        "a PCM join introduced the largest sample discontinuity"
    );

    let whisper = env::var_os("GVOICE_PROOF_WHISPER")
        .expect("approved Whisper harness executable is required");
    let recognition = timeout(
        PROOF_LIMIT,
        Command::new(whisper).kill_on_drop(true).arg(&wav).output(),
    )
    .await
    .expect("bounded Whisper run")
    .expect("run Whisper harness");
    assert!(
        recognition.status.success(),
        "Whisper harness must transcribe the WAV"
    );
    let expected = words(PHRASE);
    let actual = words(std::str::from_utf8(&recognition.stdout).unwrap());
    let edits = word_edits(&expected, &actual);
    fs::write(
        dir.path().join("metrics.json"),
        json!({
            "sample_rate": spec.sample_rate,
            "samples": samples.len(),
            "max_adjacent_change": greatest_adjacent_change,
            "max_join_change": greatest_join_change,
            "synthesis_ms": elapsed.as_millis(),
            "word_errors": edits,
            "reference_words": expected.len(),
            "wer": edits as f64 / expected.len() as f64,
        })
        .to_string(),
    )
    .unwrap();
    if env::var_os("GVOICE_PROOF_ARTIFACT_DIR").is_some() {
        eprintln!("WAV proof artifacts: {}", dir.keep().display());
    }
    assert_eq!(actual, expected, "normalized speech must round-trip");
}

fn verify_chunks(events: &Path, total: usize) -> Vec<usize> {
    let mut next = 0;
    let mut joins = Vec::new();
    let mut eos = None;
    for line in fs::read_to_string(events).unwrap().lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        match event["kind"].as_str() {
            Some("pcm") => {
                assert!(eos.is_none());
                assert_eq!(event["first_sample"].as_u64(), Some(next as u64));
                let len = usize::try_from(event["samples"].as_u64().unwrap()).unwrap();
                assert_ne!(len, 0);
                if next != 0 {
                    joins.push(next);
                }
                next += len;
                assert!(next <= total);
            }
            Some("done") => {
                assert!(eos.replace(event["samples"].as_u64().unwrap()).is_none());
            }
            _ => {}
        }
    }
    assert_eq!(next, total);
    assert_eq!(eos, Some(total as u64));
    joins
}

fn words(text: &str) -> Vec<String> {
    text.split(|ch: char| !ch.is_alphabetic())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn word_edits(expected: &[String], actual: &[String]) -> usize {
    let mut row: Vec<_> = (0..=actual.len()).collect();
    for (i, word) in expected.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, other) in actual.iter().enumerate() {
            let old = row[j + 1];
            row[j + 1] = (row[j] + 1)
                .min(old + 1)
                .min(diagonal + usize::from(word != other));
            diagonal = old;
        }
    }
    row[actual.len()]
}
