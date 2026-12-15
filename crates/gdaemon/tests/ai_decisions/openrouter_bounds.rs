use super::{
    Map, RecordedRequest, Value, assert_provider_requests, fixture_with_settings, json,
    materialize_box, mpsc, questions,
};
use std::time::Duration;

fn box_recording() -> Value {
    serde_json::from_str(include_str!(
        "../../../../tests/contracts/v3/catalog_ai_decisions_box.json"
    ))
    .expect("v3 Box recording")
}

async fn evaluate(
    recording: &Value,
    names: &[&str],
    settings: Map<String, Value>,
) -> (Value, mpsc::UnboundedReceiver<RecordedRequest>) {
    let (ai, requests) = fixture_with_settings(recording, settings).await;
    let args = &recording["invocation"]["arguments"];
    let questions = questions(recording, names);
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        gobby_ai::decisions::evaluate_tool(&ai, &args["state"], &questions),
    )
    .await
    .expect("Box evaluation completed");
    (result, requests)
}

async fn evaluate_image_path(path: Value) -> (Value, Value) {
    let mut recording = box_recording();
    recording["invocation"]["arguments"]["questions"]["logo"]["image_path"] = path;
    let (result, mut requests) = evaluate(&recording, &["logo"], Map::new()).await;
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    (result["reason"].clone(), result["detail"].clone())
}

#[tokio::test]
async fn box_refuses_relative_image_path() {
    assert_eq!(
        evaluate_image_path(json!("shape.png")).await,
        (
            json!("invalid_request"),
            json!("image_path must be an absolute path")
        )
    );
}

#[tokio::test]
async fn box_refuses_image_data_url() {
    let recording = box_recording();
    let image = &recording["side_effects"][0]["recorded"][0]["body"]["questions"]["logo"]["instructions"]
        [1]["image_url"]["url"];
    assert_eq!(
        evaluate_image_path(image.clone()).await,
        (
            json!("invalid_request"),
            json!("image_path must be an absolute path")
        )
    );
}

#[cfg(unix)]
#[test]
fn box_refuses_a_fifo_without_waiting_for_a_writer() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let checkout = tempfile::tempdir().expect("synthetic image directory");
    let path = checkout.path().join("image.png");
    let fifo = CString::new(path.as_os_str().as_bytes()).expect("no nul in temporary path");
    // SAFETY: fifo is a live NUL-terminated path in the test's private temp directory.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("temporary Box runtime");
    // Bound shutdown too, so a regression blocking on a FIFO cannot strand the test runtime.
    let result = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut recording = box_recording();
            recording["invocation"]["arguments"]["questions"]["logo"]["image_path"] = json!(path);
            evaluate(&recording, &["logo"], Map::new()).await
        })
        .await
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    let (result, mut requests) = result.expect("Box refusal did not wait for a FIFO writer");
    assert_eq!(result["reason"], "invalid_request");
    assert_eq!(result["detail"], "image_path must name a regular file");
    assert!(
        requests.try_recv().is_err(),
        "no POST should be queued after runtime shutdown"
    );
}

#[tokio::test]
async fn box_identifies_png_and_jpeg_by_signature() {
    let mut recording = box_recording();
    recording["seed"][1]["file"]["path"] = json!("png-with-jpeg-extension.jpg");
    recording["seed"][2]["file"]["path"] = json!("jpeg-without-extension");
    let args = &mut recording["invocation"]["arguments"]["questions"];
    args["logo"]["image_path"] = json!("@checkout@/png-with-jpeg-extension.jpg");
    args["button"]["image_path"] = json!("@checkout@/jpeg-without-extension");
    let names = &["logo", "button"];
    let _checkout = materialize_box(&mut recording, names);
    let (result, requests) = evaluate(&recording, names, Map::new()).await;
    assert_eq!(result["success"].as_bool(), Some(true));
    assert_provider_requests(requests, &recording);
}

async fn budget_refusal(settings: Map<String, Value>) -> Value {
    let mut recording = box_recording();
    let names = &["logo"];
    let _checkout = materialize_box(&mut recording, names);
    let args = &mut recording["invocation"]["arguments"];
    args["state"] = json!({});
    // 266 estimated tokens with both provider fields and the textual image envelope.
    // Omitting either drops it below the 256-token threshold.
    args["questions"]["logo"]["instructions"] = json!("x".repeat(830));
    let (result, mut requests) = evaluate(&recording, names, settings).await;
    assert_eq!(result["reason"], "oversize");
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    result
}

#[tokio::test]
async fn box_total_token_budget_counts_wire_envelope() {
    let result = budget_refusal(Map::from_iter([(
        "ai.decisions.max_input_tokens".into(),
        json!(256),
    )]))
    .await;
    assert_eq!(result["detail"], "~266 tokens exceeds 256");
}

#[tokio::test]
async fn box_per_question_token_budget_counts_provider_and_image_fields() {
    let result = budget_refusal(Map::from_iter([(
        "ai.decisions.backend_max_question_tokens".into(),
        json!(256),
    )]))
    .await;
    assert_eq!(result["detail"], "question logo exceeds 256 tokens");
}

#[tokio::test]
async fn box_token_budget_omits_the_base64_bytes() {
    let mut recording = box_recording();
    let names = &["logo", "button"];
    let _checkout = materialize_box(&mut recording, names);
    let settings = Map::from_iter([("ai.decisions.max_input_tokens".into(), json!(256))]);
    let (result, requests) = evaluate(&recording, names, settings).await;
    assert_eq!(result["success"].as_bool(), Some(true));
    assert_provider_requests(requests, &recording);
}

#[tokio::test]
async fn box_serialized_byte_budget_includes_the_base64_bytes() {
    let mut recording = box_recording();
    let names = &["logo", "button"];
    let _checkout = materialize_box(&mut recording, names);
    let settings = Map::from_iter([
        ("ai.decisions.max_input_tokens".into(), json!(256)),
        ("ai.decisions.max_request_bytes".into(), json!(1027)),
    ]);
    let (result, mut requests) = evaluate(&recording, names, settings).await;
    assert_eq!(result["reason"], "oversize");
    assert_eq!(result["detail"], "1575 bytes exceeds 1027");
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}
