use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use crate::stt::{
    SttEngine, TranscribeRequest, TranscriptionTask, WhisperInference, WhisperReadiness,
    WhisperSettings,
};

#[tokio::test]
#[ignore = "requires verified local Whisper base and Silero artifacts plus synthetic WAV clips"]
async fn pinned_whisper_base_meets_per_clip_word_error_limit() {
    // test-quality: allow UNCONDITIONAL_SKIP -- opt-in proof requires verified model files and synthetic clips outside the repository
    let cache_path =
        PathBuf::from(env::var_os("GOBBY_WHISPER_ACCURACY_CACHE").expect("cache path"));
    let clips = PathBuf::from(env::var_os("GOBBY_WHISPER_ACCURACY_CLIPS").expect("clip directory"));
    let native = WhisperInference {
        cache_path,
        selected: std::sync::Mutex::default(),
        slot: Arc::new(Mutex::new(())),
    };
    let settings = WhisperSettings {
        model: "base",
        use_gpu: false,
    };
    // Preload the same slot used by transcription through the cache-only loader.
    native
        .cache(settings)
        .expect("pinned base cache")
        .initialize_native(
            tokio::time::Instant::now() + Duration::from_secs(120),
            false,
        )
        .await
        .expect("verified local base model and Silero VAD");
    let engine = WhisperReadiness {
        search_path: env::var_os("PATH").expect("explicit ffmpeg search path"),
        native: Some(native),
    };

    let mut failed = Vec::new();
    for clip in ["river", "bread", "station"] {
        let expected = fs::read_to_string(clips.join(format!("{clip}.txt"))).expect("transcript");
        let audio = fs::read(clips.join(format!("{clip}.wav"))).expect("synthetic WAV");
        let transcript = engine
            .transcribe_configured(
                TranscribeRequest {
                    audio: &audio,
                    mime_type: "audio/wav",
                    deadline: Instant::now() + Duration::from_secs(120),
                    task: TranscriptionTask::Transcribe,
                    language: Some("en"),
                    prompt: None,
                },
                settings,
            )
            .await
            .expect("native transcription");
        let expected = words(&expected);
        assert!(!expected.is_empty(), "{clip} must contain reference words");
        let actual = words(&transcript.text);
        let edits = word_edits(&expected, &actual);
        let wer = edits as f64 / expected.len() as f64;
        eprintln!(
            "{clip}: {edits}/{} word errors, WER {:.1}%",
            expected.len(),
            wer * 100.0
        );
        if edits > expected.len() / 5 {
            failed.push(clip);
        }
    }
    assert!(failed.is_empty(), "WER exceeded 20% for {failed:?}");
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
