use serde_json::{json, Value};

use super::run;
use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator::{OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const SLACK: &str = "c5b00000-0000-4000-8000-000000000001";
const RETIRED: &str = "c5b00000-0000-4000-8000-000000000002";
/// The three spellings that read the channel list.
const READS: [&[&str]; 3] = [
    &["status"],
    &["channels", "list"],
    &["channels", "list-default"],
];

fn channel(id: &str, name: &str, channel_type: &str) -> Value {
    json!({
        "id": id, "name": name, "channel_type": channel_type,
        "enabled": true, "active": true, "init_error": null
    })
}

/// The two channels the recorded cases list.
fn recorded_channels() -> Value {
    json!([
        channel(SLACK, "cli-v5b-slack", "slack"),
        channel(RETIRED, "cli-v5b-retired-channel", "gobby_chat"),
    ])
}

/// Run the words after `comms`. `reply` answers the only request; without it none may be sent.
async fn run_words(arguments: &[&str], reply: Option<(u16, Value)>) -> OperatorOutput {
    let daemon = MockDaemon::start("operator").await;
    let expected = usize::from(reply.is_some());
    if let Some((status, body)) = reply {
        daemon.enqueue("GET", "/api/comms/channels", status, body);
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
    let output = run(&arguments, &client).await;
    let requests = daemon.requests();
    assert_eq!(requests.len(), expected, "requests sent by {arguments:?}");
    for request in requests {
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, "/api/comms/channels");
        assert_eq!(request.authorization.as_deref(), Some("Bearer operator"));
    }
    output
}

fn recorded(case_name: &str) -> (CliGolden, Vec<String>) {
    let golden = CliGolden::load(case_name).expect("recorded comms case");
    let (group, arguments) = golden.invocation.argv.split_first().expect("comms group");
    assert_eq!(group, "comms");
    let arguments = arguments.to_vec();
    (golden, arguments)
}

#[tokio::test]
async fn help_and_usage_errors_match_recorded_cli_without_a_request() {
    for case_name in [
        "cli_v5b_comms_help",
        "cli_v5b_comms_channels_help",
        "cli_v5b_comms_unknown_subcommand",
        "cli_v5b_comms_channels_unknown_subcommand",
        "cli_v5b_comms_status_unknown_option",
        "cli_v5b_comms_channels_list_unknown_option",
        "cli_v5b_comms_channels_list_default_unknown_option",
    ] {
        let (golden, arguments) = recorded(case_name);
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        let output = run_words(&arguments, None).await;
        assert_eq!(output.exit, golden.response.exit, "{case_name}");
        assert_eq!(output.stdout, golden.response.stdout, "{case_name}");
        assert_eq!(output.stderr, golden.response.stderr, "{case_name}");
    }
}

#[tokio::test]
async fn reads_match_recorded_cli() {
    for case_name in [
        "cli_v5b_comms_status",
        "cli_v5b_comms_channels_list",
        "cli_v5b_comms_channels_list_default",
    ] {
        let (golden, arguments) = recorded(case_name);
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        let output = run_words(&arguments, Some((200, recorded_channels()))).await;
        let stdout = output
            .stdout
            .replace(SLACK, "@uuid:1@")
            .replace(RETIRED, "@uuid:2@");
        assert_eq!(output.exit, golden.response.exit, "{case_name}");
        assert_eq!(stdout, golden.response.stdout, "{case_name}");
        assert_eq!(output.stderr, golden.response.stderr, "{case_name}");
    }
}

#[tokio::test]
async fn command_help_matches_python_without_a_request() {
    const HELP: &str = "Options:\n  --help  Show this message and exit.\n";
    for (arguments, text) in [
        (
            READS[0],
            "status [OPTIONS]\n\n  Show status of enabled channels and message counts.\n\n",
        ),
        (
            READS[1],
            "channels list [OPTIONS]\n\n  List all configured communication channels.\n\n",
        ),
        (READS[2], "channels list-default [OPTIONS]\n\n"),
    ] {
        let arguments = [arguments, &["--help"]].concat();
        let output = run_words(&arguments, None).await;
        assert_eq!(output.exit, 0, "{arguments:?}");
        assert_eq!(output.stdout, format!("Usage: gobby comms {text}{HELP}"));
        assert_eq!(output.stderr, "", "{arguments:?}");
    }
}

#[tokio::test]
async fn a_group_without_a_command_prints_its_help_as_an_error() {
    for (arguments, case_name) in [
        (&[][..], "cli_v5b_comms_help"),
        (&["channels"], "cli_v5b_comms_channels_help"),
    ] {
        let (golden, _) = recorded(case_name);
        let output = run_words(arguments, None).await;
        assert_eq!(output.exit, 2, "{arguments:?}");
        assert_eq!(output.stdout, "", "{arguments:?}");
        assert_eq!(output.stderr, golden.response.stdout, "{arguments:?}");
    }
}

#[tokio::test]
async fn other_usage_errors_match_python_without_a_request() {
    const STATUS: &str = "Usage: gobby comms status [OPTIONS]\n\
                          Try 'gobby comms status --help' for help.\n\n";
    const LIST: &str = "Usage: gobby comms channels list [OPTIONS]\n\
                        Try 'gobby comms channels list --help' for help.\n\n";
    for (arguments, usage, message) in [
        (
            &["status", "extra"][..],
            STATUS,
            "Got unexpected extra argument (extra)",
        ),
        (
            &["channels", "list", "a", "b"],
            LIST,
            "Got unexpected extra arguments (a b)",
        ),
        (&["status", "-xy"], STATUS, "No such option '-x'."),
        (&["status", "a", "--bad"], STATUS, "No such option '--bad'."),
        (
            &["status", "--", "--help"],
            STATUS,
            "Got unexpected extra argument (--help)",
        ),
        (
            &["status", "--help=1"],
            "",
            "Option '--help' does not take a value.",
        ),
        (
            &["status", "\u{1b}"],
            STATUS,
            r"Got unexpected extra argument (\u{1b})",
        ),
    ] {
        let output = run_words(arguments, None).await;
        assert_eq!(output.exit, 2, "{arguments:?}");
        assert_eq!(output.stdout, "", "{arguments:?}");
        assert_eq!(output.stderr, format!("{usage}Error: {message}\n"));
    }
}

#[tokio::test]
async fn reads_without_channels_say_so() {
    for arguments in READS {
        let output = run_words(arguments, Some((200, json!([])))).await;
        assert_eq!(output.exit, 0, "{arguments:?}");
        assert_eq!(output.stdout, "No communications channels configured.\n");
        assert_eq!(output.stderr, "", "{arguments:?}");
    }
}

#[tokio::test]
async fn status_names_failed_inactive_and_disabled_channels() {
    let mut failed = channel(SLACK, "a", "slack");
    failed["init_error"] = json!("synthetic failure");
    let mut idle = channel(RETIRED, "b", "slack");
    idle["active"] = json!(false);
    idle["enabled"] = json!(false);
    let output = run_words(&["status"], Some((200, json!([failed, idle])))).await;
    assert_eq!(output.exit, 0);
    // Python counts nine color bytes in the Status width, so the header is 17 wide.
    let header = format!("Name | Type  | Enabled | Status{}", " ".repeat(11));
    assert_eq!(
        output.stdout,
        format!(
            "\nChannel Status\n{}\n{header}\n{}\n\
             a    | slack | Yes     | error   \n\
             b    | slack | No      | inactive\n",
            "=".repeat(40),
            "-".repeat(header.len())
        )
    );
}

#[tokio::test]
async fn refused_reads_print_the_escaped_body_and_fail() {
    for arguments in READS {
        let reply = json!({"detail": "down\u{202e}"});
        let output = run_words(arguments, Some((500, reply))).await;
        let subject = if arguments == READS[0] {
            "channel status"
        } else {
            "channels"
        };
        assert_eq!(output.exit, 1, "{arguments:?}");
        assert_eq!(
            output.stdout,
            format!(
                "Error: Failed to fetch {subject}: {}\n",
                r#"{"detail":"down\u{202e}"}"#
            )
        );
        assert_eq!(output.stderr, "", "{arguments:?}");
    }
}

/// The daemon's own 502 and 503 replies can quote the backend's last output line or a runtime
/// error, so the reads print none of their text.
#[tokio::test]
async fn backend_failures_print_a_fixed_error_without_the_daemon_text() {
    const LEAK: &str = "synthetic backend output";
    for arguments in READS {
        let subject = if arguments == READS[0] {
            "channel status"
        } else {
            "channels"
        };
        for (status, reply) in [
            (
                503,
                json!({
                    "error": "backend_refused", "status": "unavailable",
                    "backend": {"state": "refused", "refusal": LEAK, "target": "127.0.0.1:1"}
                }),
            ),
            (
                503,
                json!({
                    "status": "unavailable",
                    "backend": {"state": "starting", "wait": LEAK, "target": "127.0.0.1:1"}
                }),
            ),
            (
                502,
                json!({
                    "status": "bad_gateway", "error": LEAK,
                    "backend": {"target": "127.0.0.1:1"}
                }),
            ),
        ] {
            let output = run_words(arguments, Some((status, reply))).await;
            assert_eq!(output.exit, 1, "{arguments:?} {status}");
            assert_eq!(
                output.stdout,
                format!(
                    "Error: Failed to fetch {subject}: daemon backend unavailable (HTTP {status})\n"
                )
            );
            assert_eq!(output.stderr, "", "{arguments:?} {status}");
        }
    }
}

/// An error body past 16 KiB is dropped, and the text of a 502 or 503 could have come from
/// anything, so both print the status alone.
#[tokio::test]
async fn oversized_and_unclassified_errors_print_only_the_status() {
    let oversized = || json!({"detail": "x".repeat(16 * 1024)});
    for (status, reply, reason) in [
        (500, oversized(), "daemon returned HTTP 500"),
        (503, oversized(), "daemon backend unavailable (HTTP 503)"),
        (
            502,
            json!("synthetic text"),
            "daemon backend unavailable (HTTP 502)",
        ),
        (
            503,
            json!(["synthetic text"]),
            "daemon backend unavailable (HTTP 503)",
        ),
        (
            503,
            json!({"detail": "synthetic text"}),
            "daemon backend unavailable (HTTP 503)",
        ),
    ] {
        let output = run_words(READS[1], Some((status, reply))).await;
        assert_eq!(output.exit, 1, "{status}");
        assert_eq!(
            output.stdout,
            format!("Error: Failed to fetch channels: {reason}\n")
        );
        assert_eq!(output.stderr, "", "{status}");
    }
}

#[tokio::test]
async fn malformed_replies_are_not_printed_as_channels() {
    for arguments in READS {
        for (reply, message) in [
            (json!({}), "daemon returned an invalid channel list\n"),
            (json!([{}]), "daemon returned a channel without name\n"),
        ] {
            let output = run_words(arguments, Some((200, reply))).await;
            assert_eq!(output.exit, 3, "{arguments:?}");
            assert_eq!(output.stdout, "", "{arguments:?}");
            assert_eq!(output.stderr, message, "{arguments:?}");
        }
    }
}

#[tokio::test]
async fn reads_escape_text_before_padding() {
    let channels = json!([
        channel("id\u{7}", "é\u{1b}", "\u{9b}t"),
        channel("plain", "longer-name", "slack"),
    ]);
    let list = run_words(&["channels", "list"], Some((200, channels.clone()))).await;
    assert_eq!(
        list.stdout.lines().skip(2).collect::<Vec<_>>(),
        [
            r"id\u{7} | é\u{1b}     | \u{9b}t | Yes    ",
            r"plain   | longer-name | slack   | Yes    ",
        ]
    );
    let status = run_words(&["status"], Some((200, channels))).await;
    assert_eq!(
        status.stdout.lines().skip(5).collect::<Vec<_>>(),
        [
            r"é\u{1b}     | \u{9b}t | Yes     | active",
            r"longer-name | slack   | Yes     | active",
        ]
    );
}

#[tokio::test]
async fn an_unreachable_daemon_exits_three() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind closed port");
    let url = format!("http://{}", listener.local_addr().expect("closed port"));
    drop(listener);
    let client = OperatorClient::new(&url, Some("operator")).expect("operator client");
    assert_eq!(
        run(&["status".to_owned()], &client).await,
        OperatorOutput {
            exit: 3,
            stdout: String::new(),
            stderr: "daemon request failed\n".into(),
        }
    );
}
