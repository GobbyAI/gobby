use std::fs;
use std::path::{Path, PathBuf};

use gobby_chat::cli_attachments::{CliAttachmentError, prepare_cli_attachments};
use gobby_core::files_home::Cancel;
use serde_json::{Value, json};
use uuid::Uuid;

const SESSION: Uuid = Uuid::from_u128(1);
const BATCH: Uuid = Uuid::from_u128(2);
const MAX_FILE: u64 = 25 * 1024 * 1024;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("gobby-cli-attachments-{}", Uuid::new_v4()));
        fs::create_dir(&dir).expect("create isolated scratch");
        Self(dir)
    }

    fn root(&self) -> &Path {
        &self.0
    }

    fn session(&self) -> PathBuf {
        self.root()
            .join("attachments/attached-sessions")
            .join(SESSION.to_string())
    }

    fn file(&self, index: usize, name: &str) -> PathBuf {
        self.session()
            .join(format!("{}_{index}_{name}", BATCH.simple()))
    }

    fn prepare(&self, content: &str, attachments: &[Value]) -> Result<String, CliAttachmentError> {
        prepare_cli_attachments(
            self.root(),
            SESSION,
            BATCH,
            content,
            attachments,
            &Cancel::new(),
        )
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn attachment(name: &str) -> Value {
    json!({"name": name, "base64": "aGVsbG8="})
}

#[test]
fn formats_prompt_with_sanitized_local_paths_and_complete_files() {
    let scratch = Scratch::new();
    let output = scratch
        .prepare(
            "see files ",
            &[
                attachment("../notes.txt"),
                json!({"filename": "image.png", "data": "data:image/png;base64,AAE="}),
            ],
        )
        .expect("prepare valid batch");
    let notes = scratch.file(0, "_notes.txt");
    let image = scratch.file(1, "image.png");
    assert_eq!(
        output,
        format!(
            "see files\n\nAttachments:\n{}\n{}",
            notes.display(),
            image.display()
        )
    );
    assert_eq!(fs::read(notes).expect("notes bytes"), b"hello");
    assert_eq!(fs::read(image).expect("image bytes"), [0, 1]);
}

#[test]
fn falsey_attachment_fields_use_their_aliases() {
    for falsey in [json!(false), json!(0), json!([]), json!({})] {
        let scratch = Scratch::new();
        let output = scratch
            .prepare(
                "see files",
                &[json!({
                    "name": falsey,
                    "filename": "notes.txt",
                    "base64": falsey,
                    "data": "aGVsbG8="
                })],
            )
            .expect("use attachment aliases for falsey fields");
        let notes = scratch.file(0, "notes.txt");
        assert_eq!(
            output,
            format!("see files\n\nAttachments:\n{}", notes.display())
        );
        assert_eq!(fs::read(notes).expect("notes bytes"), b"hello");
    }
}

#[test]
fn attachment_name_is_normalized_before_ascii_sanitization() {
    let scratch = Scratch::new();
    let output = scratch
        .prepare("see files", &[attachment("\u{212a}elvin.txt")])
        .expect("prepare attachment with Kelvin sign");
    let notes = scratch.file(0, "Kelvin.txt");
    assert_eq!(
        output,
        format!("see files\n\nAttachments:\n{}", notes.display())
    );
    assert_eq!(fs::read(notes).expect("notes bytes"), b"hello");
}

#[test]
fn rejects_too_many_attachments_before_creating_a_directory() {
    let scratch = Scratch::new();
    let files = vec![attachment("notes.txt"); 11];
    let result = scratch.prepare("", &files);
    assert!(
        matches!(result, Err(CliAttachmentError::Invalid(message)) if message == "Too many attachments: maximum is 10")
    );
    assert!(!scratch.root().join("attachments").exists());
}

#[test]
fn rejects_oversized_declared_file_before_publishing_an_earlier_file() {
    let scratch = Scratch::new();
    let result = scratch.prepare(
        "",
        &[
            attachment("first.txt"),
            json!({"name": "large.bin", "base64": "AA==", "size": MAX_FILE + 1}),
        ],
    );
    assert!(
        matches!(result, Err(CliAttachmentError::Invalid(message)) if message.contains("exceeds 25 MB"))
    );
    assert!(!scratch.root().join("attachments").exists());
}

#[test]
fn understated_declared_size_cannot_bypass_decoded_limit() {
    let scratch = Scratch::new();
    let coded = "AAAA".repeat((MAX_FILE as usize / 3) + 1);
    let result = scratch.prepare(
        "",
        &[json!({"name": "large.bin", "base64": coded, "size": 1})],
    );
    assert!(
        matches!(result, Err(CliAttachmentError::Invalid(message)) if message.contains("exceeds 25 MB"))
    );
    assert!(!scratch.root().join("attachments").exists());
}

#[test]
fn invalid_base64_in_later_attachment_writes_nothing() {
    let scratch = Scratch::new();
    let result = scratch.prepare(
        "",
        &[
            attachment("first.txt"),
            json!({"name": "broken.txt", "base64": "!!!!"}),
        ],
    );
    assert!(
        matches!(result, Err(CliAttachmentError::Invalid(message)) if message.contains("invalid base64"))
    );
    assert!(!scratch.root().join("attachments").exists());
}

#[test]
fn later_write_failure_removes_only_the_files_published_by_that_batch() {
    let scratch = Scratch::new();
    let obstruction = scratch.file(1, "second.txt");
    fs::create_dir_all(&obstruction).expect("block the second publication");
    let kept = scratch.session().join("previous.txt");
    fs::write(&kept, b"unrelated").expect("write unrelated file");
    let result = scratch.prepare("", &[attachment("first.txt"), attachment("second.txt")]);
    assert!(matches!(result, Err(CliAttachmentError::Storage(_))));
    assert!(!scratch.file(0, "first.txt").exists());
    assert!(obstruction.is_dir());
    assert_eq!(fs::read(&kept).expect("unrelated file"), b"unrelated");
    assert_eq!(
        fs::read_dir(scratch.session()).expect("directory").count(),
        2
    );
}

#[cfg(unix)]
#[test]
fn refuses_a_session_directory_that_is_a_symlink() {
    let scratch = Scratch::new();
    let outside = scratch.root().join("outside");
    fs::create_dir(&outside).expect("create unrelated directory");
    fs::create_dir_all(scratch.session().parent().expect("session parent")).expect("make parent");
    std::os::unix::fs::symlink(&outside, scratch.session()).expect("insert session symlink");
    let result = scratch.prepare("", &[attachment("notes.txt")]);
    assert!(matches!(result, Err(CliAttachmentError::Storage(_))));
    assert_eq!(
        fs::read_dir(outside).expect("unrelated directory").count(),
        0
    );
}
