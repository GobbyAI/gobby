#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::{Read as _, Write as _};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::time::{Duration, Instant};

use serde_json::{json, Value};

#[cfg(unix)]
use super::prompt::Stop;
use super::{run, Console};
use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator::{OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

#[path = "comms_send_verb.rs"]
mod send;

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
    let mut console = Console::scripted("");
    let output = run(&arguments, &client, &mut console).await;
    assert_eq!(console.shown(), "", "{arguments:?} prompted");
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
        run(&["status".to_owned()], &client, &mut Console::scripted("")).await,
        OperatorOutput {
            exit: 3,
            stdout: String::new(),
            stderr: "daemon request failed\n".into(),
        }
    );
}

const CHANNELS_PATH: &str = "/api/comms/channels";
const RETIRED_PATH: &str = "/api/comms/channels/c5b00000-0000-4000-8000-000000000002";
const ADD_USAGE: &str = "Usage: gobby comms channels add [OPTIONS] CHANNEL_TYPE NAME\n\
                         Try 'gobby comms channels add --help' for help.\n\n";
const REMOVE_USAGE: &str = "Usage: gobby comms channels remove [OPTIONS] NAME\n\
                            Try 'gobby comms channels remove --help' for help.\n\n";
const CONFIRM: &str = "Are you sure you want to remove this channel? [y/N]: ";

/// One reply of the mock daemon: method, path, status and body.
type Reply = (&'static str, &'static str, u16, Value);

/// What a write printed, the console's text first, and the method, path and body it sent.
struct Written {
    exit: i32,
    stdout: String,
    stderr: String,
    requests: Vec<(String, String, Option<Value>)>,
}

impl Written {
    fn sent(&self) -> Vec<(&str, &str)> {
        self.requests
            .iter()
            .map(|(method, target, _)| (method.as_str(), target.as_str()))
            .collect()
    }

    /// The body of the one channel the write added.
    fn added(&self) -> &Value {
        assert_eq!(self.sent(), [("POST", CHANNELS_PATH)]);
        self.requests[0].2.as_ref().expect("added channel body")
    }
}

/// Run the words after `comms` with `input` piped to its prompts.
async fn write(arguments: &[&str], input: &str, replies: Vec<Reply>) -> Written {
    let daemon = MockDaemon::start("operator").await;
    for (method, path, status, body) in replies {
        daemon.enqueue(method, path, status, body);
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
    let mut console = Console::scripted(input);
    let output = run(&arguments, &client, &mut console).await;
    let requests = daemon
        .requests()
        .into_iter()
        .map(|request| {
            assert_eq!(request.authorization.as_deref(), Some("Bearer operator"));
            (request.method, request.target, request.body)
        })
        .collect();
    Written {
        exit: output.exit,
        stdout: format!("{}{}", console.shown(), output.stdout),
        stderr: output.stderr,
        requests,
    }
}

fn added() -> Reply {
    ("POST", CHANNELS_PATH, 200, json!({"id": SLACK}))
}

fn listed() -> Reply {
    ("GET", CHANNELS_PATH, 200, recorded_channels())
}

fn deleted() -> Reply {
    ("DELETE", RETIRED_PATH, 200, json!({"status": "deleted"}))
}

#[tokio::test]
async fn channel_writes_match_recorded_cli() {
    let list = ("GET", CHANNELS_PATH);
    for (case_name, replies, sent) in [
        (
            "cli_v5b_comms_channels_add",
            vec![added()],
            &[("POST", CHANNELS_PATH)][..],
        ),
        ("cli_v5b_comms_channels_add_invalid_config", vec![], &[]),
        (
            "cli_v5b_comms_channels_remove",
            vec![listed(), deleted()],
            &[list, ("DELETE", RETIRED_PATH)],
        ),
        ("cli_v5b_comms_channels_remove_unconfirmed", vec![], &[]),
        (
            "cli_v5b_comms_channels_remove_unknown_channel",
            vec![listed()],
            &[list],
        ),
    ] {
        let (golden, arguments) = recorded(case_name);
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        let input = golden.invocation.stdin.as_deref().unwrap_or("");
        let written = write(&arguments, input, replies).await;
        assert_eq!(written.exit, golden.response.exit, "{case_name}");
        assert_eq!(written.stdout, golden.response.stdout, "{case_name}");
        assert_eq!(written.stderr, golden.response.stderr, "{case_name}");
        assert_eq!(written.sent(), sent, "{case_name}");
    }
    let written = write(
        &["channels", "add", "gobby_chat", "chat"],
        "",
        vec![added()],
    )
    .await;
    assert_eq!(
        written.added(),
        &json!({"name": "chat", "channel_type": "gobby_chat", "config": {}, "secrets": null})
    );
}

#[tokio::test]
async fn write_help_matches_python_without_a_request() {
    const HELP: &str = "  --help  Show this message and exit.\n";
    for (arguments, text) in [
        (
            &["channels", "add", "--help"][..],
            format!(
                "add [OPTIONS] CHANNEL_TYPE NAME\n\n  Add a new communication channel.\n\n  \
                 You will be prompted for type-specific configuration.\n\nOptions:\n{HELP}"
            ),
        ),
        (
            &["channels", "remove", "--yes", "--help"],
            format!(
                "remove [OPTIONS] NAME\n\n  Remove a communication channel by name.\n\n\
                 Options:\n  --yes   Confirm the action without prompting.\n{HELP}"
            ),
        ),
    ] {
        let output = run_words(arguments, None).await;
        assert_eq!(output.exit, 0, "{arguments:?}");
        assert_eq!(output.stdout, format!("Usage: gobby comms channels {text}"));
        assert_eq!(output.stderr, "", "{arguments:?}");
    }
}

#[tokio::test]
async fn write_usage_errors_match_python_without_a_prompt_or_request() {
    for (arguments, usage, message) in [
        (
            &["channels", "add"][..],
            ADD_USAGE,
            "Missing argument 'CHANNEL_TYPE'.",
        ),
        (
            &["channels", "add", "slack"],
            ADD_USAGE,
            "Missing argument 'NAME'.",
        ),
        (
            &["channels", "add", "a", "b", "c"],
            ADD_USAGE,
            "Got unexpected extra argument (c)",
        ),
        (
            &["channels", "add", "--bogus", "a", "b"],
            ADD_USAGE,
            "No such option '--bogus'.",
        ),
        (
            &["channels", "add", "--yes", "a", "b"],
            ADD_USAGE,
            "No such option '--yes'.",
        ),
        (
            &["channels", "remove"],
            REMOVE_USAGE,
            "Missing argument 'NAME'.",
        ),
        (
            &["channels", "remove", "a", "b", "--yes"],
            REMOVE_USAGE,
            "Got unexpected extra argument (b)",
        ),
        (
            &["channels", "remove", "--yes=1", "a"],
            "",
            "Option '--yes' does not take a value.",
        ),
    ] {
        let output = run_words(arguments, None).await;
        assert_eq!(output.exit, 2, "{arguments:?}");
        assert_eq!(output.stdout, "", "{arguments:?}");
        assert_eq!(output.stderr, format!("{usage}Error: {message}\n"));
    }
}

/// Every typed channel's prompts. A hidden answer is never shown, and an empty one is dropped.
#[tokio::test]
async fn secret_prompts_are_read_without_showing_the_answer() {
    for (channel_type, input, prompts, config, secrets) in [
        (
            "slack",
            "synthetic-bot\nsynthetic-signing\n\n",
            "Bot Token: \nSigning Secret: \nChannel ID (optional) []: ",
            json!({}),
            json!({"bot_token": "synthetic-bot", "signing_secret": "synthetic-signing"}),
        ),
        (
            "telegram",
            "synthetic-bot\n-100\n",
            "Bot Token: \nChat ID (optional) []: ",
            json!({"default_destination": "-100"}),
            json!({"bot_token": "synthetic-bot"}),
        ),
        (
            "discord",
            "synthetic-bot\n42\n",
            "Bot Token: \nChannel ID (optional) []: ",
            json!({"default_destination": "42"}),
            json!({"bot_token": "synthetic-bot"}),
        ),
        (
            "teams",
            "synthetic-app\nsynthetic-password\n",
            "App ID: \nApp Password: \n",
            json!({}),
            json!({"app_id": "synthetic-app", "app_password": "synthetic-password"}),
        ),
        (
            "sms",
            "synthetic-auth\nAC1\n+15550100\n\n",
            "Auth Token: \nAccount SID: From Number: \
             Webhook URL (for signature verification, optional) []: ",
            json!({"account_sid": "AC1", "from_number": "+15550100"}),
            json!({"auth_token": "synthetic-auth"}),
        ),
    ] {
        let written = write(
            &["channels", "add", channel_type, "team"],
            input,
            vec![added()],
        )
        .await;
        assert_eq!(written.exit, 0, "{channel_type}");
        assert_eq!(
            written.stdout,
            format!(
                "Configuring {channel_type} channel: team\n{prompts}\
                 Channel 'team' added successfully.\n"
            )
        );
        assert_eq!(written.stderr, "", "{channel_type}");
        assert_eq!(
            written.added(),
            &json!({
                "name": "team", "channel_type": channel_type,
                "config": config, "secrets": secrets
            })
        );
    }
}

/// An empty answer to a prompt without a default asks again, and so does a port that is not
/// an integer.
#[tokio::test]
async fn prompts_ask_again_until_the_answer_is_valid() {
    let input = "synthetic-password\n\nsmtp.test\nx\n25\nimap.test\n993\nfrom@test\n";
    let written = write(&["channels", "add", "email", "mail"], input, vec![added()]).await;
    assert_eq!(written.exit, 0);
    assert_eq!(
        written.stdout,
        "Configuring email channel: mail\nPassword: \nSMTP Host: SMTP Host: \
         SMTP Port: Error: 'x' is not a valid integer.\nSMTP Port: IMAP Host: IMAP Port: \
         From Address: Channel 'mail' added successfully.\n"
    );
    assert_eq!(
        written.added(),
        &json!({
            "name": "mail", "channel_type": "email",
            "config": {
                "smtp_host": "smtp.test", "smtp_port": 25, "imap_host": "imap.test",
                "imap_port": 993, "from_address": "from@test"
            },
            "secrets": {"password": "synthetic-password"}
        })
    );
    let written = write(
        &["channels", "remove", "cli-v5b-retired-channel"],
        "maybe\nYES\n",
        vec![listed(), deleted()],
    )
    .await;
    assert_eq!(written.exit, 0);
    assert_eq!(
        written.stdout,
        format!(
            "{CONFIRM}Error: invalid input\n{CONFIRM}\
             Channel 'cli-v5b-retired-channel' removed successfully.\n"
        )
    );
    assert_eq!(
        written.sent(),
        [("GET", CHANNELS_PATH), ("DELETE", RETIRED_PATH)]
    );
}

#[tokio::test]
async fn raw_configuration_must_be_a_json_object() {
    const SHOWN: &str = "Configuring custom channel: raw\n\
                         Enter raw JSON configuration for this channel type:\nConfig JSON [{}]: ";
    let written = write(&["channels", "add", "custom", "raw"], "[1]\n", vec![]).await;
    assert_eq!(written.exit, 1);
    assert_eq!(
        written.stdout,
        format!("{SHOWN}Error: Configuration must be a JSON object.\n")
    );
    assert_eq!(written.stderr, "");
    assert!(written.requests.is_empty());
    for (input, config) in [
        ("\n", json!({})),
        ("{\"a\": \"\", \"b\": 1}\n", json!({"b": 1})),
    ] {
        let written = write(&["channels", "add", "custom", "raw"], input, vec![added()]).await;
        assert_eq!(written.exit, 0, "{input:?}");
        assert_eq!(
            written.stdout,
            format!("{SHOWN}Channel 'raw' added successfully.\n")
        );
        assert_eq!(
            written.added(),
            &json!({"name": "raw", "channel_type": "custom", "config": config, "secrets": null})
        );
    }
}

/// Input that ends before an answer, or a refusal, aborts as Click does, before any request.
#[tokio::test]
async fn ended_input_and_refusals_abort_without_a_request() {
    for (arguments, input, shown) in [
        (
            &["channels", "add", "slack", "s"][..],
            "",
            "Configuring slack channel: s\nBot Token: \n",
        ),
        (
            &["channels", "add", "custom", "c"],
            "",
            "Configuring custom channel: c\n\
             Enter raw JSON configuration for this channel type:\nConfig JSON [{}]: ",
        ),
        (&["channels", "remove", "x"], "", CONFIRM),
        (&["channels", "remove", "x"], "\n", CONFIRM),
    ] {
        let written = write(arguments, input, vec![]).await;
        assert_eq!(written.exit, 1, "{arguments:?} {input:?}");
        assert_eq!(written.stdout, shown, "{arguments:?} {input:?}");
        assert_eq!(written.stderr, "Aborted!\n", "{arguments:?} {input:?}");
        assert!(written.requests.is_empty(), "{arguments:?} {input:?}");
    }
}

/// Refused writes follow the shared error rule: the body is escaped, and a 502, a 503 or an
/// oversized body prints the status alone.
#[tokio::test]
async fn refused_writes_print_the_escaped_body_or_the_status_alone() {
    const LEAK: &str = "synthetic backend output";
    const CHAT: &str = "Configuring gobby_chat channel: g\nNo additional configuration required.\n";
    let leak =
        || json!({"status": "unavailable", "backend": {"state": "refused", "refusal": LEAK}});
    for (status, body, reason) in [
        (
            400,
            json!({"detail": "bad\u{202e}"}),
            r#"{"detail":"bad\u{202e}"}"#,
        ),
        (503, leak(), "daemon backend unavailable (HTTP 503)"),
        (
            500,
            json!({"detail": "x".repeat(16 * 1024)}),
            "daemon returned HTTP 500",
        ),
    ] {
        let reply = ("POST", CHANNELS_PATH, status, body.clone());
        let written = write(&["channels", "add", "gobby_chat", "g"], "", vec![reply]).await;
        assert_eq!(written.exit, 1, "{status}");
        assert_eq!(
            written.stdout,
            format!("{CHAT}Error: Failed to add channel: {reason}\n")
        );
        assert_eq!(written.stderr, "", "{status}");
        let reply = ("DELETE", RETIRED_PATH, status, body);
        let written = write(
            &["channels", "remove", "cli-v5b-retired-channel", "--yes"],
            "",
            vec![listed(), reply],
        )
        .await;
        assert_eq!(written.exit, 1, "{status}");
        assert_eq!(
            written.stdout,
            format!("Error: Failed to remove channel: {reason}\n")
        );
        assert_eq!(written.stderr, "", "{status}");
    }
    let refused = ("GET", CHANNELS_PATH, 503, leak());
    let written = write(&["channels", "remove", "x", "--yes"], "", vec![refused]).await;
    assert_eq!(written.exit, 1);
    assert_eq!(
        written.stdout,
        "Error: Failed to fetch channels to find ID.\n"
    );
    assert_eq!(written.sent(), [("GET", CHANNELS_PATH)]);
}

#[tokio::test]
async fn malformed_channel_lists_are_not_searched() {
    let malformed = ("GET", CHANNELS_PATH, 200, json!({}));
    let written = write(&["channels", "remove", "x", "--yes"], "", vec![malformed]).await;
    assert_eq!(written.exit, 3);
    assert_eq!(written.stdout, "");
    assert_eq!(written.stderr, "daemon returned an invalid channel list\n");
}

#[tokio::test]
async fn writes_escape_the_names_they_print() {
    let written = write(
        &["channels", "add", "t\u{7}", "n\u{1b}"],
        "\n",
        vec![added()],
    )
    .await;
    assert_eq!(written.exit, 0);
    assert_eq!(
        written.stdout,
        "Configuring t\\u{7} channel: n\\u{1b}\n\
         Enter raw JSON configuration for this channel type:\nConfig JSON [{}]: \
         Channel 'n\\u{1b}' added successfully.\n"
    );
    assert_eq!(written.added()["name"], "n\u{1b}");
    let written = write(
        &["channels", "remove", "z\u{9b}", "--yes"],
        "",
        vec![listed()],
    )
    .await;
    assert_eq!(written.exit, 1);
    assert_eq!(written.stdout, "Error: Channel 'z\\u{9b}' not found.\n");
}

/// A daemon may quote submitted secrets back in any encoding, so a refused add that carried
/// any prints its status alone.
#[tokio::test]
async fn refused_adds_with_secrets_print_the_status_alone() {
    let body = json!({"detail": "rejected synthetic-bot and synthetic-signing"});
    let written = write(
        &["channels", "add", "slack", "team"],
        "synthetic-bot\nsynthetic-signing\n\n",
        vec![("POST", CHANNELS_PATH, 400, body)],
    )
    .await;
    assert_eq!(written.exit, 1);
    assert_eq!(
        written.stdout,
        "Configuring slack channel: team\nBot Token: \nSigning Secret: \n\
         Channel ID (optional) []: Error: Failed to add channel: daemon returned HTTP 400\n"
    );
    assert_eq!(written.stderr, "");
}

#[cfg(windows)]
#[tokio::test]
async fn windows_terminal_secret_is_refused_before_prompt_read_or_submission() {
    struct Unreadable;

    impl std::io::Read for Unreadable {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("refusing a hidden prompt must leave terminal input unread");
        }
    }

    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let arguments = ["channels", "add", "slack", "team"].map(str::to_owned);
    let mut console = Console::terminal(std::io::BufReader::new(Unreadable));
    let output = run(&arguments, &client, &mut console).await;

    assert_eq!(output.exit, 1);
    assert_eq!(
        output.stderr,
        "Hidden terminal input is unavailable on Windows.\n"
    );
    assert!(output.stdout.is_empty());
    assert_eq!(console.shown(), "Configuring slack channel: team\n");
    assert!(daemon.requests().is_empty());
    daemon.shutdown().await;
}

/// A new pseudo-terminal: its controlling side, where the test types, and the terminal side.
#[cfg(unix)]
fn open_pty() -> (File, File) {
    let (mut controller, mut terminal) = (-1, -1);
    // SAFETY: the two pointers name live integers, and the optional arguments may be null.
    let opened = unsafe {
        libc::openpty(
            &raw mut controller,
            &raw mut terminal,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: a successful openpty opened both descriptors, and nothing else owns them.
    unsafe { (File::from_raw_fd(controller), File::from_raw_fd(terminal)) }
}

/// The terminal settings a hidden read changes: input flags, local flags and control keys.
#[cfg(unix)]
fn settings(terminal: &File) -> (libc::tcflag_t, libc::tcflag_t, [libc::cc_t; libc::NCCS]) {
    let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: the descriptor is open, and tcgetattr fills the value when it returns 0.
    let read = unsafe { libc::tcgetattr(terminal.as_raw_fd(), settings.as_mut_ptr()) };
    assert_eq!(read, 0, "tcgetattr: {}", std::io::Error::last_os_error());
    // SAFETY: tcgetattr returned 0, so it initialized the value.
    let settings = unsafe { settings.assume_init() };
    (settings.c_iflag, settings.c_lflag, settings.c_cc)
}

/// Whatever the terminal has sent back to the controlling side, without waiting.
#[cfg(unix)]
fn echoed(controller: &mut File) -> Vec<u8> {
    let fd = controller.as_raw_fd();
    // SAFETY: the descriptor is open; F_GETFL and F_SETFL only read and set its status flags.
    unsafe {
        libc::fcntl(
            fd,
            libc::F_SETFL,
            libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK,
        )
    };
    let mut echoed = vec![0; 256];
    match controller.read(&mut echoed) {
        Ok(count) => echoed.truncate(count),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => echoed.clear(),
        Err(error) => panic!("read the controlling side: {error}"),
    }
    echoed
}

/// A hidden answer on a terminal is read with echo off, using the terminal's own erase,
/// interrupt and end-of-file keys, and every outcome gives the settings back.
#[cfg(unix)]
#[test]
fn hidden_terminal_answers_are_not_echoed_and_the_settings_come_back() {
    for (typed, expected) in [
        (&b"synthetic-pty\x7fY\r"[..], Ok("synthetic-ptY".to_owned())),
        (b"synth\x03", Err(Stop::Aborted)),
        (b"\x04", Err(Stop::Aborted)),
    ] {
        let (mut controller, terminal) = open_pty();
        let before = settings(&terminal);
        let reader = terminal.try_clone().expect("terminal reader");
        let asking = std::thread::spawn(move || {
            let mut console = Console::terminal(reader);
            let answer = console.hidden("Token");
            (answer, console.shown().to_owned())
        });
        // Type only once echo is off, as a person answering the prompt would.
        let deadline = Instant::now() + Duration::from_secs(5);
        while settings(&terminal).1 & libc::ECHO != 0 {
            assert!(Instant::now() < deadline, "echo never went off");
            std::thread::yield_now();
        }
        controller.write_all(typed).expect("type the answer");
        let (answer, shown) = asking.join().expect("prompt thread");
        assert_eq!(answer, expected, "{typed:?}");
        assert_eq!(shown, "Token: \n", "{typed:?}");
        assert_eq!(settings(&terminal), before, "{typed:?}");
        assert_eq!(echoed(&mut controller), b"", "{typed:?}");
    }
}
