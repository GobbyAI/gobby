//! Ordinary image arguments and temporary staging against the synthetic Codex fixture.
#![cfg(unix)]

include!("cli_adapters/support.rs");

use std::ffi::{OsStr, OsString};

const MODEL: &str = "gpt-5";
const SCRIPT: &str =
    "launch *\nread-stdin\nwrite last-message.txt The synthetic fixture is ready.\nexit 0\n";

fn image_suffix_matches(record: &Record, images: &[PathBuf]) -> bool {
    let mut expected = vec![OsString::from("--model"), OsString::from(MODEL)];
    for path in images {
        expected.push(OsString::from("--image"));
        expected.push(path.as_os_str().to_owned());
    }
    expected.push(OsString::from("-"));
    record.argv.ends_with(&expected)
        && record
            .argv
            .iter()
            .filter(|arg| *arg == OsStr::new("--image"))
            .count()
            == images.len()
}

fn staged_file_names(record: &Record) -> Vec<&str> {
    let mut staged: Vec<_> = record
        .cwd_files
        .as_ref()
        .expect("recorded workspace files")
        .iter()
        .filter_map(|name| name.to_str())
        .filter(|name| name.starts_with("image-"))
        .collect();
    staged.sort_unstable();
    staged
}

#[tokio::test]
async fn codex_without_images_has_no_image_argument() {
    let fixture = Fixture::new("codex", SCRIPT);
    fixture.generate("codex", MODEL, None).await;
    let record = fixture.record();
    assert_ordinary_args(
        &record,
        &[
            "exec",
            "--output-last-message",
            "last-message.txt",
            "--model",
            MODEL,
            "-",
        ],
    );
    assert!(image_suffix_matches(&record, &[]), "no image option");
    assert!(staged_file_names(&record).is_empty());
    assert_eq!(record.stdin.as_deref(), Some(composed_prompt().as_bytes()));
}
