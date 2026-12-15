use std::ffi::OsString;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use gobby_core::acp::{AcpCallbacks, AcpClient, AcpLaunchOptions, SupervisorCommand};
use serde_json::{Value, json};

async fn own_provider(observation: OsString, delayed_supervisor: bool) -> anyhow::Result<()> {
    let executable = std::env::current_exe()?;
    let workspace = PathBuf::from(&observation);
    let cwd = workspace.parent().expect("fixture parent").to_owned();
    let supervisor = if delayed_supervisor {
        let relocated = cwd.join("delayed-supervisor");
        std::fs::copy(&executable, &relocated)?;
        SupervisorCommand {
            executable: relocated,
            dispatch_arg: "--fixture-delayed-supervisor".into(),
        }
    } else {
        SupervisorCommand {
            executable: executable.clone(),
            dispatch_arg: "--acp-supervisor".into(),
        }
    };
    let options = AcpLaunchOptions {
        cli_name: "fixture-provider".into(),
        display_name: "Fixture provider".into(),
        cli_path: Some(executable.clone()),
        base_args: vec!["--fixture-provider".into(), observation],
        extra_args: Vec::new(),
        base_env: Default::default(),
        env_overrides: Default::default(),
        required_env: Default::default(),
        cwd: cwd.clone(),
        roots: vec![cwd],
        additional_directories: Vec::new(),
        session_id: None,
        request_timeout: Duration::from_secs(20),
        prompt_timeout: None,
        protocol_version: 1,
        auto_session: false,
        supports_cached_auth: false,
        model: None,
        reasoning_effort: None,
        purpose: "owner-death-test".into(),
        sandbox: None,
        supervisor,
    };
    let mut client = AcpClient::start(options, AcpCallbacks::default()).await?;
    std::io::stdout().write_all(b"ready\n")?;
    std::io::stdout().flush()?;
    let mut stop = String::new();
    std::io::stdin().read_line(&mut stop)?;
    client.stop().await;
    Ok(())
}

fn run_provider(observation: OsString) -> anyhow::Result<()> {
    let marker = PathBuf::from(&observation).with_file_name("fixture-alive");
    let provider_marker = marker.clone();
    let abort = marker.with_file_name("abort-provider");
    std::thread::spawn(move || {
        while provider_marker.is_file() && !abort.is_file() {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::process::exit(0);
    });
    let mut descendant = Command::new(std::env::current_exe()?)
        .arg("--fixture-descendant")
        .arg(marker)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let ids = [std::process::id(), descendant.id()];
    std::fs::write(observation, serde_json::to_vec(&ids)?)?;
    for line in std::io::stdin().lock().lines() {
        let data: Value = serde_json::from_str(&line?)?;
        let response = json!({
            "jsonrpc":"2.0",
            "id":data["id"],
            "result":{"protocolVersion":1}
        });
        writeln!(std::io::stdout(), "{response}")?;
        std::io::stdout().flush()?;
    }
    // A normal stdin close disposes the fixture child. An owner-death run keeps
    // it available for the watchdog as long as the watchdog retains the pipe.
    descendant.kill()?;
    descendant.wait()?;
    Ok(())
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(mode) = args.next() else {
        return ExitCode::SUCCESS;
    };
    // Nextest discovers this harness-free executable as a test target. It has
    // no tests to list, including when asked to list only ignored tests.
    if mode == "--list"
        && args.next().is_some_and(|arg| arg == "--format")
        && args.next().is_some_and(|arg| arg == "terse")
        && args.next().is_none_or(|arg| arg == "--ignored")
        && args.next().is_none()
    {
        return ExitCode::SUCCESS;
    }
    if mode == "--fixture-descendant"
        && let Some(marker) = args.next()
    {
        wait_for_fixture_cleanup(marker.into());
        return ExitCode::SUCCESS;
    }
    if (mode == "--fixture-owner" || mode == "--fixture-owner-before-start")
        && let Some(observation) = args.next()
    {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(anyhow::Error::from)
            .and_then(|runtime| {
                runtime.block_on(own_provider(
                    observation,
                    mode == "--fixture-owner-before-start",
                ))
            });
        return outcome(result);
    }
    if mode == "--fixture-provider"
        && let Some(observation) = args.next()
    {
        return outcome(run_provider(observation));
    }
    if (mode == "--acp-supervisor" || mode == "--fixture-delayed-supervisor")
        && let Some(endpoint) = args.next()
        && args.next().is_none()
    {
        if mode == "--fixture-delayed-supervisor" {
            return outcome(delayed_supervisor(endpoint));
        }
        return match gobby_core::acp::supervisor_main(&endpoint) {
            Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    // Test runners treat this harness-free executable as a test target and pass it
    // their own arguments (nextest's `--list`, libtest's `--skip` or `--quiet`). It
    // owns no tests, so an argument naming none of its modes gets an empty,
    // successful answer. A known mode missing its arguments still fails.
    const MODES: [&str; 6] = [
        "--acp-supervisor",
        "--fixture-delayed-supervisor",
        "--fixture-owner",
        "--fixture-owner-before-start",
        "--fixture-provider",
        "--fixture-descendant",
    ];
    if MODES.iter().any(|known| mode == *known) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn delayed_supervisor(endpoint: OsString) -> anyhow::Result<()> {
    let executable = std::env::current_exe()?;
    let scratch = executable.parent().expect("fixture parent");
    std::fs::write(scratch.join("watchdog-arrived"), b"")?;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !scratch.join("watchdog-release").is_file() {
        anyhow::ensure!(
            scratch.join("fixture-alive").is_file(),
            "fixture was cleaned up"
        );
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "fixture was never released"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let result = gobby_core::acp::supervisor_main(&endpoint);
    std::fs::write(scratch.join("watchdog-returned"), b"")?;
    result?;
    Ok(())
}

fn wait_for_fixture_cleanup(marker: PathBuf) {
    // On an assertion failure the test's TempDir removes the marker, so the
    // fake processes can exit without a signal to a potentially recycled PID.
    while marker.is_file() {
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn outcome(result: anyhow::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
