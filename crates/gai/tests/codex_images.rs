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

const ENDPOINT: &str = "synthetic-image-endpoint";
const ENDPOINT_MODEL: &str = "synthetic-image-model";
const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Wl2lJkAAAAASUVORK5CYII=";
const GIF: &str = "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
const PNG_BYTES: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4, 0,
    0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 252, 255, 31, 0, 2, 235, 1,
    245, 105, 118, 148, 153, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

/// Python stages Codex images only behind a Responses-wire endpoint: a plain CLI provider other
/// than Claude is not an image-eligible transport (`_image_routing.py:77-87`), and such an
/// endpoint runs the Codex adapter (`_text_generation_builder.py:126-139`). Its key is a
/// synthetic literal, and its input modalities admit images.
async fn endpoint_record(images: Vec<String>) -> Record {
    let prefix = format!("ai.generation.endpoints.{ENDPOINT}");
    let fixture = Fixture::with_values(
        "codex",
        SCRIPT,
        json!({
            (format!("{prefix}.api_base")): "https://synthetic-image-endpoint.example.test/v1",
            (format!("{prefix}.wire_api")): "responses",
            (format!("{prefix}.model")): ENDPOINT_MODEL,
            (format!("{prefix}.api_key")): "synthetic-image-credential",
            (format!("{prefix}.input_modalities")): ["text", "image"],
        }),
    );
    fixture
        .generate_with_images(
            &format!("endpoint:{ENDPOINT}"),
            ENDPOINT_MODEL,
            None,
            Some(images),
        )
        .await;
    fixture.record()
}

/// The `--image` values, which Python puts last before `-` (`_text_generation_adapters.py:485-492`).
/// `None` when an `--image` option stands anywhere else.
fn trailing_images(record: &Record) -> Option<Vec<PathBuf>> {
    let (last, mut rest) = record.argv.split_last()?;
    if last != OsStr::new("-") {
        return None;
    }
    let mut images = Vec::new();
    while let [head @ .., option, value] = rest {
        if option != OsStr::new("--image") {
            break;
        }
        images.push(PathBuf::from(value));
        rest = head;
    }
    images.reverse();
    let options = record
        .argv
        .iter()
        .filter(|arg| *arg == OsStr::new("--image"))
        .count();
    (options == images.len()).then_some(images)
}

/// Whether `path` names `name` directly inside the child's workspace. The fake child records its
/// resolved working directory, so the workspace is matched by its unique directory name.
fn in_workspace(record: &Record, path: &Path, name: &str) -> bool {
    path.file_name() == Some(OsStr::new(name))
        && path.parent().and_then(Path::file_name) == record.cwd.file_name()
}

#[tokio::test]
async fn codex_endpoint_data_url_is_staged() {
    let record = endpoint_record(vec![PNG.to_owned()]).await;
    let images = trailing_images(&record).expect("image arguments last before stdin");
    assert!(
        matches!(images.as_slice(), [png] if in_workspace(&record, png, "image-0.png")),
        "a data URL is staged and passed as an image argument"
    );
    assert_eq!(staged_file_names(&record), ["image-0.png"]);
}

#[tokio::test]
async fn codex_endpoint_local_path_is_passed_without_copy() {
    let source = tempfile::tempdir().expect("synthetic image directory");
    let path = source.path().join("sample.png");
    fs::write(&path, PNG_BYTES).expect("write synthetic image");
    let record = endpoint_record(vec![path.to_str().expect("test path").to_owned()]).await;
    assert_eq!(
        trailing_images(&record),
        Some(vec![path]),
        "a local image is passed by its own path"
    );
    assert!(
        staged_file_names(&record).is_empty(),
        "a local image is not copied"
    );
}

#[tokio::test]
async fn codex_endpoint_images_keep_request_order() {
    let record = endpoint_record(vec![GIF.to_owned(), PNG.to_owned()]).await;
    let images = trailing_images(&record).expect("image arguments last before stdin");
    assert!(
        matches!(
            images.as_slice(),
            [gif, png] if in_workspace(&record, gif, "image-0.gif")
                && in_workspace(&record, png, "image-1.png")
        ),
        "image arguments follow the request order"
    );
    assert_eq!(staged_file_names(&record), ["image-0.gif", "image-1.png"]);
}
