//! `gobby comms send` and `gobby comms attach`, as `src/gobby/cli/communications.py` prints
//! them.

use serde_json::{json, Value};

use super::{recorded, write, Reply, Written};

const SEND_PATH: &str = "/api/comms/send";
const ATTACHMENT_PATH: &str = "/api/comms/attachment";
/// Python's `MAX_LOG_ATTACHMENT_BYTES`.
const CAP: usize = 64 * 1024;
const BOT_URL: &str = "https://api.telegram.org/bot123456:SYNTHETICbotvalue/sendMessage";
const BOT_URL_REDACTED: &str = "https://api.telegram.org/bot<redacted>/sendMessage";
const OMISSION: &str = "Log attachment omitted: over the 64 KiB cap.";

fn sent_message() -> Reply {
    (
        "POST",
        SEND_PATH,
        200,
        json!({"id": "m1", "content_type": "text"}),
    )
}

fn attached() -> Reply {
    (
        "POST",
        ATTACHMENT_PATH,
        200,
        json!({"message": {"id": "m1", "content_type": "attachment"}}),
    )
}

impl Written {
    /// The body of the one request the command sent to `path`.
    fn body(&self, path: &str) -> &Value {
        assert_eq!(self.sent(), [("POST", path)]);
        self.requests[0].2.as_ref().expect("request body")
    }
}

#[tokio::test]
async fn send_and_attach_match_recorded_cli() {
    let bad_filename = (
        "POST",
        ATTACHMENT_PATH,
        400,
        json!({"detail": "filename must be a bare .txt or .log name"}),
    );
    let missing = (
        "POST",
        SEND_PATH,
        404,
        json!({"detail": "Channel 'cli-v5b-absent-channel' not found or not active"}),
    );
    for (case_name, reply, body) in [
        (
            "cli_v5b_comms_send",
            sent_message(),
            json!({"channel_name": "cli-v5b-slack", "content": "cli-v5b message"}),
        ),
        (
            "cli_v5b_comms_send_unknown_channel",
            missing,
            json!({"channel_name": "cli-v5b-absent-channel", "content": "cli-v5b message"}),
        ),
        (
            "cli_v5b_comms_attach",
            attached(),
            json!({
                "channel_name": "cli-v5b-slack", "filename": "cli-v5b-log.txt",
                "content": "cli-v5b attachment line\n", "caption": "cli-v5b caption"
            }),
        ),
        (
            "cli_v5b_comms_attach_bad_filename",
            bad_filename,
            json!({
                "channel_name": "cli-v5b-slack", "filename": "cli-v5b-log.md",
                "content": "cli-v5b attachment line\n", "caption": ""
            }),
        ),
    ] {
        let (golden, arguments) = recorded(case_name);
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        let input = golden.invocation.stdin.as_deref().unwrap_or("");
        let path = reply.1;
        let written = write(&arguments, input, vec![reply]).await;
        assert_eq!(written.exit, golden.response.exit, "{case_name}");
        assert_eq!(written.stdout, golden.response.stdout, "{case_name}");
        assert_eq!(written.stderr, golden.response.stderr, "{case_name}");
        assert_eq!(written.body(path), &body, "{case_name}");
    }
}

#[tokio::test]
async fn send_and_attach_help_match_python_without_a_request() {
    for (arguments, text) in [
        (
            &["send", "--help"][..],
            "Usage: gobby comms send [OPTIONS] CHANNEL_NAME MESSAGE\n\n  \
             Send a message to a specific channel.\n\nOptions:\n  \
             --redact  Scrub secrets and home paths, then cut the message to Telegram's\n            \
             message-length limit. For alerts that quote log lines.\n  \
             --help    Show this message and exit.\n",
        ),
        (
            &["attach", "x", "--help"],
            "Usage: gobby comms attach [OPTIONS] CHANNEL_NAME FILENAME\n\n  \
             Send stdin as a redacted text document, or a short omission note when it is\n  \
             too big.\n\n  \
             Secrets and home paths are scrubbed first. Content over 64 KiB after\n  \
             redaction is not sent; the channel gets a one-line note instead.\n\nOptions:\n  \
             --caption TEXT  Short caption for the document.\n  \
             --help          Show this message and exit.\n",
        ),
    ] {
        let written = write(arguments, "", vec![]).await;
        assert_eq!(written.exit, 0, "{arguments:?}");
        assert_eq!(written.stdout, text, "{arguments:?}");
        assert_eq!(written.stderr, "", "{arguments:?}");
        assert!(written.requests.is_empty(), "{arguments:?}");
    }
}

#[tokio::test]
async fn send_and_attach_usage_errors_match_python_without_a_request() {
    const SEND: &str = "Usage: gobby comms send [OPTIONS] CHANNEL_NAME MESSAGE\n\
                        Try 'gobby comms send --help' for help.\n\n";
    const ATTACH: &str = "Usage: gobby comms attach [OPTIONS] CHANNEL_NAME FILENAME\n\
                          Try 'gobby comms attach --help' for help.\n\n";
    for (arguments, stderr) in [
        (
            &["send", "team"][..],
            format!("{SEND}Error: Missing argument 'MESSAGE'.\n"),
        ),
        (
            &["send", "team", "hi", "extra"],
            format!("{SEND}Error: Got unexpected extra argument (extra)\n"),
        ),
        (
            &["send", "team", "hi", "--redact=yes"],
            "Error: Option '--redact' does not take a value.\n".to_owned(),
        ),
        (
            &["send", "team", "hi", "--caption", "x"],
            format!("{SEND}Error: No such option '--caption'.\n"),
        ),
        (
            &["attach", "team"],
            format!("{ATTACH}Error: Missing argument 'FILENAME'.\n"),
        ),
        (
            &["attach", "team", "log.txt", "--caption"],
            format!("{ATTACH}Error: Option '--caption' requires an argument.\n"),
        ),
        (
            &["attach", "team", "log.txt", "--redact"],
            format!("{ATTACH}Error: No such option '--redact'.\n"),
        ),
    ] {
        let written = write(arguments, "never read\n", vec![]).await;
        assert_eq!(written.exit, 2, "{arguments:?}");
        assert_eq!(written.stdout, "", "{arguments:?}");
        assert_eq!(written.stderr, stderr, "{arguments:?}");
        assert!(written.requests.is_empty(), "{arguments:?}");
    }
}

/// Without `--redact` the message goes as given; with it, secrets are scrubbed and the text
/// is cut to Telegram's 4096 characters, marker included.
#[tokio::test]
async fn redact_scrubs_and_bounds_the_message() {
    let message = format!("{BOT_URL} {}", "x".repeat(5000));
    let written = write(&["send", "team", &message], "", vec![sent_message()]).await;
    assert_eq!(written.exit, 0);
    assert_eq!(written.stdout, "Message sent to team\n");
    assert_eq!(
        written.body(SEND_PATH),
        &json!({"channel_name": "team", "content": message})
    );

    let written = write(
        &["send", "--redact", "team", &message],
        "",
        vec![sent_message()],
    )
    .await;
    assert_eq!(written.exit, 0);
    let marker = "\n…(truncated)";
    let kept = 4096 - marker.chars().count() - BOT_URL_REDACTED.chars().count() - 1;
    let bounded = format!("{BOT_URL_REDACTED} {}{marker}", "x".repeat(kept));
    assert_eq!(bounded.chars().count(), 4096);
    assert_eq!(
        written.body(SEND_PATH),
        &json!({"channel_name": "team", "content": bounded})
    );
}

/// Standard input is read as Python reads text: every line ending becomes `\n`. Secrets are
/// scrubbed before the size check, and `--caption=TEXT` is the same option.
#[tokio::test]
async fn attach_reads_stdin_as_redacted_text() {
    let input = format!("one\r\ntwo\rthree {BOT_URL}\n");
    let written = write(
        &["attach", "team", "log.txt", "--caption=build log"],
        &input,
        vec![attached()],
    )
    .await;
    assert_eq!(written.exit, 0);
    assert_eq!(written.stdout, "log.txt attached to team\n");
    assert_eq!(
        written.body(ATTACHMENT_PATH),
        &json!({
            "channel_name": "team", "filename": "log.txt",
            "content": format!("one\ntwo\nthree {BOT_URL_REDACTED}\n"), "caption": "build log"
        })
    );
}

/// Content at the 64 KiB cap is attached; past it, counted in UTF-8 bytes, the channel gets a
/// fixed note that never names the file.
#[tokio::test]
async fn attach_over_the_cap_sends_only_an_omission_note() {
    let at_cap = "x".repeat(CAP);
    let written = write(&["attach", "team", "log.txt"], &at_cap, vec![attached()]).await;
    assert_eq!(written.exit, 0);
    assert_eq!(written.body(ATTACHMENT_PATH)["content"], json!(at_cap));

    let wide = "✓".repeat(CAP / 3 + 1);
    for input in ["x".repeat(CAP + 1), wide] {
        let written = write(
            &["attach", "team", "/home/someone/secret-plan.log"],
            &input,
            vec![sent_message()],
        )
        .await;
        assert_eq!(written.exit, 0);
        assert_eq!(
            written.stdout,
            "/home/someone/secret-plan.log over the attachment cap; omission note sent\n"
        );
        assert_eq!(
            written.body(SEND_PATH),
            &json!({"channel_name": "team", "content": OMISSION})
        );
    }
}

/// Standard input is read up to 16 times the cap and no further, even when redaction would
/// have shrunk it under the cap: past that bound only the note is sent.
#[tokio::test]
async fn attach_reads_a_bounded_amount_of_input() {
    let token = "y".repeat(16 * CAP);
    let input = format!("https://api.telegram.org/bot{token}/getMe\n");
    let written = write(&["attach", "team", "log.txt"], &input, vec![sent_message()]).await;
    assert_eq!(written.exit, 0);
    assert_eq!(
        written.body(SEND_PATH),
        &json!({"channel_name": "team", "content": OMISSION})
    );

    let input = format!(
        "https://api.telegram.org/bot{}/getMe\n",
        "y".repeat(2 * CAP)
    );
    let written = write(&["attach", "team", "log.txt"], &input, vec![attached()]).await;
    assert_eq!(
        written.body(ATTACHMENT_PATH)["content"],
        json!("https://api.telegram.org/bot<redacted>/getMe\n")
    );
}

/// Refusals follow the shared client rule: the escaped body, or the status alone for a
/// gateway reply.
#[tokio::test]
async fn refused_sends_and_attachments_fail() {
    let refused = (
        "POST",
        SEND_PATH,
        503,
        json!({"detail": "backend said something private"}),
    );
    let written = write(&["send", "team", "hi"], "", vec![refused]).await;
    assert_eq!(written.exit, 1);
    assert_eq!(
        written.stdout,
        "Error: Failed to send message: daemon backend unavailable (HTTP 503)\n"
    );

    let refused = ("POST", SEND_PATH, 404, json!({"detail": "no\u{1b}[31m"}));
    let input = "x".repeat(CAP + 1);
    let written = write(&["attach", "team", "log.txt"], &input, vec![refused]).await;
    assert_eq!(written.exit, 1);
    assert_eq!(
        written.stdout,
        "Error: Failed to send log.txt: {\"detail\":\"no\\u001b[31m\"}\n"
    );

    let refused = ("POST", ATTACHMENT_PATH, 500, json!({"detail": "boom"}));
    let written = write(&["attach", "team", "log\u{7}.txt"], "x", vec![refused]).await;
    assert_eq!(written.exit, 1);
    assert_eq!(
        written.stdout,
        "Error: Failed to send log\\u{7}.txt: {\"detail\":\"boom\"}\n"
    );
}

/// Names the caller typed are escaped before they are printed, and sent as typed.
#[tokio::test]
async fn printed_names_are_escaped() {
    let written = write(&["send", "team\u{7}", "hi"], "", vec![sent_message()]).await;
    assert_eq!(written.stdout, "Message sent to team\\u{7}\n");
    assert_eq!(written.body(SEND_PATH)["channel_name"], json!("team\u{7}"));
    let written = write(
        &["attach", "team\u{7}", "log\u{1b}.txt"],
        "x",
        vec![attached()],
    )
    .await;
    assert_eq!(written.stdout, "log\\u{1b}.txt attached to team\\u{7}\n");
}
