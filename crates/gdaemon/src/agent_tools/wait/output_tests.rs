use std::future::{Future, pending, poll_fn};
use std::task::Poll;

use super::*;

const CORPUS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/agents_launch/cases/wait_for_output.json"
));

#[tokio::test(start_paused = true)]
async fn recorded_output_polling_and_linear_regex_delta() {
    let corpus: Value = serde_json::from_str(CORPUS).expect("recorded corpus");
    let cases = corpus["cases"].as_array().expect("recorded cases");
    let mut replayed = 0;
    for case in cases {
        let id = case["id"].as_str().expect("case id");
        let input = &case["input"];
        let arguments = &input["arguments"];
        if matches!(
            id,
            "wait-output-invalid-run"
                | "wait-output-no-terminal"
                | "wait-output-runtime-unavailable"
                | "wait-output-invalid-pattern"
        ) {
            continue;
        }
        let wait = OutputWait::new(
            arguments["pattern"].as_str().expect("pattern"),
            &arguments["timeout_seconds"],
            &arguments["poll_interval_seconds"],
        )
        .expect("bounded pattern");
        let status = if input["setup"] == "run_terminal" {
            RunStatus::Cancelled
        } else {
            RunStatus::Running
        };
        let snapshots = input["snapshots"].as_array();
        let mut index = 0;
        let repeated = input.get("snapshot_repeat").map(|spec| {
            let text = spec["text"].as_str().expect("repeat text");
            let count = spec["times"].as_u64().expect("repeat count");
            let suffix = spec["then"].as_str().expect("repeat suffix");
            format!(
                "{}{suffix}",
                text.repeat(usize::try_from(count).expect("small fixture"))
            )
        });
        let actual = wait
            .poll(status, || {
                let value = snapshots
                    .and_then(|items| items.get(index))
                    .unwrap_or(&input["snapshot_text"]);
                index += 1;
                let capture = if let Some(text) = value.as_str().or(repeated.as_deref()) {
                    Capture::Text(text.to_owned())
                } else if input["setup"] == "pane_gone" {
                    Capture::Gone
                } else {
                    Capture::Failed
                };
                std::future::ready(Ok(Sample { status, capture }))
            })
            .await;
        if id == "wait-output-pattern-timeout" {
            assert_eq!(case["expect"]["result"]["error"], "pattern_timeout");
            assert_eq!(actual, unmatched("timeout", RunStatus::Running), "{id}");
        } else {
            assert_eq!(actual, case["expect"]["result"], "{id}");
        }
        replayed += 1;
    }
    assert_eq!(replayed, 6);
}

#[tokio::test(start_paused = true)]
async fn a_stalled_capture_stops_at_the_capped_deadline() {
    let wait = OutputWait::new("READY", &json!(9_999), &json!(99)).expect("bounded wait");
    let start = Instant::now();
    let observed = wait.poll(RunStatus::Running, pending).await;
    assert_eq!(observed, unmatched("timeout", RunStatus::Running));
    assert_eq!(start.elapsed(), Duration::from_secs(300));
    assert_eq!(wait.interval, Duration::from_secs(30));
}

#[tokio::test]
async fn dropping_the_wait_drops_its_in_flight_capture() {
    use std::cell::Cell;

    struct InFlight<'a>(&'a Cell<bool>);
    impl Drop for InFlight<'_> {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }

    let wait = OutputWait::new("READY", &json!(20), &json!(1)).expect("bounded wait");
    let capturing = Cell::new(false);
    let mut future = Box::pin(wait.poll(RunStatus::Running, || async {
        capturing.set(true);
        let _capture = InFlight(&capturing);
        pending().await
    }));
    poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert!(capturing.get());
    drop(future);
    assert!(!capturing.get());
}

#[test]
fn rejects_unsupported_and_oversized_compiled_patterns_with_fixed_errors() {
    let cases = [
        "(?=private-lookaround)",
        "(private-backreference)\\1",
        r"\p{L}{1000}",
    ];
    for pattern in cases {
        let response = OutputWait::new(pattern, &json!(1), &json!(1))
            .err()
            .expect("invalid or oversized regular expression");
        assert_eq!(
            response,
            refusal(
                "invalid_pattern",
                "invalid or unsupported regular expression"
            ),
        );
    }
}

#[test]
fn trace_omits_the_caller_pattern_and_captured_terminal_text() {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    struct LogWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for LogWriter {
        fn write(&mut self, input: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("test log").extend_from_slice(input);
            Ok(input.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let writer_log = Arc::clone(&log);
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || LogWriter(Arc::clone(&writer_log)))
        .finish();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("test runtime");
    let pattern = "TRACE_PRIVATE_PATTERN|READY";
    let terminal = "READY TRACE_PRIVATE_TERMINAL";
    tracing::subscriber::with_default(subscriber, || {
        tracing::trace!("agent output wait test capture enabled");
        runtime.block_on(async {
            let wait = OutputWait::new(pattern, &json!(2), &json!(1)).expect("bounded wait");
            let reply = wait
                .poll(RunStatus::Running, || async {
                    Ok(Sample {
                        status: RunStatus::Running,
                        capture: Capture::Text(terminal.to_owned()),
                    })
                })
                .await;
            assert_eq!(reply["excerpt"], terminal);
        });
    });
    let bytes = log.lock().expect("test log");
    let text = std::str::from_utf8(&bytes).expect("text log");
    assert!(text.contains("agent output wait test capture enabled"));
    assert!(!text.contains("TRACE_PRIVATE_PATTERN"));
    assert!(!text.contains("TRACE_PRIVATE_TERMINAL"));
}

#[test]
fn bounds_scanned_text_and_multibyte_excerpt() {
    let many_lines = format!("outside\n{}", "inside\n".repeat(200));
    assert_eq!(scanned_text(&many_lines).lines().count(), 200);
    assert!(!scanned_text(&many_lines).contains("outside"));
    let multibyte = format!("{}tail!", "界".repeat(MAX_SCAN_BYTES));
    let scanned = scanned_text(&multibyte);
    assert_eq!(scanned.len(), MAX_SCAN_BYTES - 2);
    let reply = excerpt(scanned);
    assert!(reply.chars().count() <= EXCERPT_CHARS);
    assert!(reply.contains(OMISSION));
    assert!(reply.ends_with("tail!"));
}
