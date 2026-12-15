use std::fs;

use super::materialize;
use crate::llm::images::prepare_image_inputs;

const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Wl2lJkAAAAASUVORK5CYII=";
const GIF: &str = "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
const PNG_BYTES: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4, 0,
    0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 252, 255, 31, 0, 2, 235, 1,
    245, 105, 118, 148, 153, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
const GIF_BYTES: &[u8] = &[
    71, 73, 70, 56, 57, 97, 1, 0, 1, 0, 128, 0, 0, 0, 0, 0, 255, 255, 255, 33, 249, 4, 1, 0, 0, 0,
    0, 44, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 1, 68, 0, 59,
];

#[tokio::test]
async fn materialize_decodes_data_urls_and_keeps_original_indexes() {
    let source = tempfile::tempdir().expect("synthetic source directory");
    let original = source.path().join("sample.png");
    fs::write(&original, PNG_BYTES).expect("write synthetic image");
    let cwd = tempfile::tempdir().expect("temporary workspace");
    let images = vec![
        original.to_str().expect("synthetic path").to_owned(),
        GIF.to_owned(),
        PNG.to_owned(),
    ];
    let prepared = prepare_image_inputs(&images)
        .await
        .expect("ordinary prepared images");
    let actual = materialize(&prepared, cwd.path()).expect("materialize images");
    let gif = cwd.path().join("image-1.gif");
    let png = cwd.path().join("image-2.png");
    assert_eq!(actual, [original, gif.clone(), png.clone()]);
    assert_eq!(fs::read(gif).expect("staged GIF"), GIF_BYTES);
    assert_eq!(fs::read(png).expect("staged PNG"), PNG_BYTES);
    assert!(
        !cwd.path().join("image-0.png").exists(),
        "local image needs no copy"
    );
}
