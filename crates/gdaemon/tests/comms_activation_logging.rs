use std::cell::Cell;
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::ConfigEpoch;
use gobby_daemon::logging::{self, LogSettings};
use serde_json::{Value, json};
use tracing::Level;
use tracing_subscriber::filter::Targets;

const CHILD_LOG_DIR: &str = "GOBBY_A5_CHILD_LOG_DIR";
const WRAPPER: &str = "gobby.daemon";
const PROBE_USED: &str = "A5_PAYLOAD_FORMATTER_RAN";
const PRE_CONFIG: &str = "pre_config";
const INITIAL: [(&str, Level); 3] = [
    ("initial_trace", Level::TRACE),
    ("initial_debug", Level::DEBUG),
    ("initial_warn", Level::WARN),
];
const REFRESHED: [(&str, Level); 3] = [
    ("refreshed_trace", Level::TRACE),
    ("refreshed_debug", Level::DEBUG),
    ("refreshed_warn", Level::WARN),
];

#[derive(Clone, Copy)]
enum Provider {
    Imap,
    Discord,
}

impl Provider {
    fn directives(self) -> &'static str {
        match self {
            Self::Imap => "async_imap=trace,gobby.daemon=trace",
            Self::Discord => "tungstenite=trace,tokio_tungstenite=trace,gobby.daemon=trace",
        }
    }

    fn targets(self) -> &'static [&'static str] {
        match self {
            Self::Imap => &["async_imap", "async_imap::client"],
            Self::Discord => &[
                "tungstenite",
                "tungstenite::protocol",
                "tokio_tungstenite",
                "tokio_tungstenite::stream",
            ],
        }
    }

    fn near_names(self) -> &'static [&'static str] {
        match self {
            Self::Imap => &["async_imap_extra::fixture"],
            Self::Discord => &[
                "tungstenite_extra::fixture",
                "tokio_tungstenite_extra::fixture",
            ],
        }
    }

    fn samples(self) -> &'static [&'static str] {
        match self {
            Self::Imap => &["a5_fake_mailbox", "a5_fake_imap_auth"],
            Self::Discord => &["a5_fake_token", "a5_fake_message", "a5_fake_close_reason"],
        }
    }
}

#[test]
fn imap_trace_is_excluded_at_process_entry() {
    witness(
        Provider::Imap,
        "comms_activation_logging::imap_trace_is_excluded_at_process_entry",
    );
}

#[test]
fn discord_trace_is_excluded_at_process_entry() {
    witness(
        Provider::Discord,
        "comms_activation_logging::discord_trace_is_excluded_at_process_entry",
    );
}

fn witness(provider: Provider, test_name: &str) {
    if let Some(dir) = std::env::var_os(CHILD_LOG_DIR) {
        emit_in_child(provider, Path::new(&dir));
        return;
    }

    let logs = tempfile::tempdir().expect("isolated log directory");
    let output = Command::new(std::env::current_exe().expect("suite executable"))
        .args(["--exact", test_name, "--nocapture"])
        .env(CHILD_LOG_DIR, logs.path())
        .env("RUST_LOG", provider.directives())
        .output()
        .expect("run isolated logging witness");
    let stdout = String::from_utf8(output.stdout).expect("child stdout UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("child stderr UTF-8");
    assert!(
        output.status.success(),
        "child setup failed:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("A5_EMISSION_COMPLETE"),
        "child never emitted"
    );

    let daemon = fs::read_to_string(logs.path().join("daemon.log")).expect("read daemon sink");
    let errors = fs::read_to_string(logs.path().join("errors.log")).expect("read error sink");
    assert_controls(provider, PRE_CONFIG, &stderr);
    for (phase, level) in INITIAL.into_iter().chain(REFRESHED) {
        if level == Level::TRACE {
            assert!(
                !daemon.contains(&format!("{phase}:ordinary_control")),
                "native routing must preserve its TRACE exclusion"
            );
            continue;
        }
        assert_controls(provider, phase, &daemon);
        if level == Level::WARN {
            assert_controls(provider, phase, &errors);
        }
    }
    for phase in ["initial_debug", "refreshed_debug"] {
        let marker = format!("{phase}:ordinary_control");
        let line = daemon
            .lines()
            .find(|line| line.contains(&marker))
            .expect("epoch control");
        if phase == "initial_debug" {
            assert!(
                serde_json::from_str::<Value>(line).is_err(),
                "initial epoch must be text"
            );
        } else {
            assert!(
                serde_json::from_str::<Value>(line).is_ok(),
                "refreshed epoch must be JSON"
            );
        }
    }

    let mut destinations = vec![("stderr".to_owned(), stderr)];
    for entry in fs::read_dir(logs.path()).expect("list configured sinks") {
        let entry = entry.expect("log directory entry");
        if entry.file_type().expect("sink file type").is_file() {
            destinations.push((
                entry.file_name().to_string_lossy().into_owned(),
                fs::read_to_string(entry.path()).expect("read configured sink"),
            ));
        }
    }
    let mut control_leaks = Vec::new();
    let mut bridge_leaks = Vec::new();
    for (destination, content) in destinations {
        let phases = std::iter::once((PRE_CONFIG, Level::WARN))
            .chain(INITIAL)
            .chain(REFRESHED);
        for (phase, level) in phases {
            for sample in provider.samples() {
                for form in ["direct", "bridged"] {
                    let marker = format!("{phase}:{form}:{sample}");
                    if content.contains(&marker) {
                        let found = format!("{destination}: {marker}");
                        if form == "direct"
                            || level == Level::TRACE
                            || (phase == PRE_CONFIG && destination != "stderr")
                        {
                            control_leaks.push(found);
                        } else {
                            bridge_leaks.push(found);
                        }
                    }
                }
            }
        }
    }
    assert!(
        control_leaks.is_empty(),
        "direct, native TRACE, or pre-config replay controls failed: {control_leaks:?}"
    );
    if stdout.contains(PROBE_USED) {
        bridge_leaks.push("excluded bridge reached payload formatter".into());
    }
    assert!(
        bridge_leaks.is_empty(),
        "dependency events escaped exclusion: {bridge_leaks:?}"
    );
}

fn assert_controls(provider: Provider, phase: &str, output: &str) {
    for marker in [
        "ordinary_control",
        "bridged_control",
        "payload_only_control",
    ] {
        assert!(
            output.contains(&format!("{phase}:{marker}")),
            "missing {phase}:{marker}"
        );
    }
    for target in provider.near_names() {
        assert!(
            output.contains(&format!("{phase}:near_name:{target}")),
            "missing near-name control {target} at {phase}"
        );
    }
}

fn emit_in_child(provider: Provider, dir: &Path) {
    let directives = std::env::var("RUST_LOG").expect("isolated operator target directives");
    assert_eq!(directives, provider.directives());
    let targets: Targets = directives
        .parse()
        .expect("parse operator target directives");
    if let Provider::Imap = provider {
        fake_imap_exchange(provider.samples());
    }

    let formatted = Cell::new(false);
    logging::install_pre_config();
    emit_phase(provider, PRE_CONFIG, Level::WARN, &targets, &formatted);

    let initial = json!({"logging.level": "debug", "logging.format": "text"});
    logging::activate_at(
        LogSettings::defaults(dir.to_path_buf()),
        None,
        initial.as_object().unwrap(),
    )
    .expect("activate process logging at DEBUG");
    for (phase, level) in INITIAL {
        emit_phase(provider, phase, level, &targets, &formatted);
    }

    let refreshed = json!({"logging.level": "debug", "logging.format": "json"});
    let (_epochs, mut rx) = tokio::sync::watch::channel(ConfigEpoch {
        revision: 2,
        active_values: Arc::new(refreshed.as_object().unwrap().clone()),
    });
    logging::epoch::apply_current(&mut rx);
    for (phase, level) in REFRESHED {
        emit_phase(provider, phase, level, &targets, &formatted);
    }

    if formatted.get() {
        println!("{PROBE_USED}");
    }
    println!("A5_EMISSION_COMPLETE");
}

struct FormattingProbe<'a>(&'a Cell<bool>);

impl fmt::Debug for FormattingProbe<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.set(true);
        formatter.write_str("synthetic formatter probe")
    }
}

macro_rules! emit_direct {
    ($target:expr, $level:expr, $message:expr) => {
        if $level == Level::TRACE {
            tracing::trace!(target: $target, message = %$message);
        } else if $level == Level::DEBUG {
            tracing::debug!(target: $target, message = %$message);
        } else {
            tracing::warn!(target: $target, message = %$message);
        }
    };
}

fn emit_phase(
    provider: Provider,
    phase: &str,
    level: Level,
    targets: &Targets,
    formatted: &Cell<bool>,
) {
    assert!(targets.would_enable(WRAPPER, &level));
    assert!(
        provider
            .targets()
            .iter()
            .all(|target| targets.would_enable(target, &Level::TRACE))
    );
    for sample in provider.samples() {
        let direct = format!("{phase}:direct:{sample}");
        match provider {
            Provider::Imap => {
                emit_direct!("async_imap", level, direct);
                emit_direct!("async_imap::client", level, direct);
            }
            Provider::Discord => {
                emit_direct!("tungstenite", level, direct);
                emit_direct!("tungstenite::protocol", level, direct);
                emit_direct!("tokio_tungstenite", level, direct);
                emit_direct!("tokio_tungstenite::stream", level, direct);
            }
        }
        let bridged = format!("{phase}:bridged:{sample}");
        for original in provider.targets() {
            emit_bridge(level, original, &bridged, formatted);
        }
    }
    for original in provider.near_names() {
        emit_bridge(
            level,
            original,
            &format!("{phase}:near_name:{original}"),
            &Cell::new(false),
        );
    }
    emit_direct!(WRAPPER, level, format!("{phase}:ordinary_control"));
    emit_direct!(
        WRAPPER,
        level,
        format!("{phase}:payload_only_control {}", provider.targets()[0])
    );
    emit_bridge(
        level,
        "fixture::safe",
        &format!("{phase}:bridged_control"),
        &Cell::new(false),
    );
}

fn emit_bridge(level: Level, original: &str, marker: &str, formatted: &Cell<bool>) {
    let probe = FormattingProbe(formatted);
    if level == Level::TRACE {
        tracing::event!(target: WRAPPER, Level::TRACE, { "log.target" = original, message = marker, probe = ?probe });
    } else if level == Level::DEBUG {
        tracing::event!(target: WRAPPER, Level::DEBUG, { "log.target" = original, message = marker, probe = ?probe });
    } else {
        tracing::event!(target: WRAPPER, Level::WARN, { "log.target" = original, message = marker, probe = ?probe });
    }
}

fn fake_imap_exchange(samples: &[&str]) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind fake IMAP peer");
    let address = listener.local_addr().unwrap();
    let timeout = Duration::from_secs(3);
    let stream = TcpStream::connect_timeout(&address, timeout).expect("connect to fake IMAP peer");
    let (mut peer, _) = listener.accept().expect("accept connected client");
    for stream in [&stream, &peer] {
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.set_write_timeout(Some(timeout)).unwrap();
    }
    let mut client = BufReader::new(stream);
    let mut line = String::new();
    write!(peer, "* OK {}\r\n", samples[0]).unwrap();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, format!("* OK {}\r\n", samples[0]));
    line.clear();
    write!(client.get_mut(), "A01 LOGIN fixture {}\r\n", samples[1]).unwrap();
    let mut peer = BufReader::new(peer);
    peer.read_line(&mut line).unwrap();
    assert_eq!(line, format!("A01 LOGIN fixture {}\r\n", samples[1]));
    line.clear();
    peer.get_mut().write_all(b"A01 OK fake auth\r\n").unwrap();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "A01 OK fake auth\r\n");
}
