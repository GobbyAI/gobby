//! `npm` in the web source folder, on this process's own streams and environment.

use std::io::{self, Write as _};
use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;

use gobby_core::vite_process::{install_plan, npm_program};
use tokio::process::{Child, Command};

use super::verbs::{failed, printed};
use crate::command::operator::{escape_terminal_text, OperatorOutput};

const INSTALL_LIMIT: Duration = Duration::from_secs(120);
/// How long Python's `subprocess.run` lets a child end by itself after Ctrl+C.
const INTERRUPT_GRACE: Duration = Duration::from_millis(250);
const NOT_FOUND: &str = "npm not found. Please install Node.js and npm.\n";

/// `_ensure_npm_deps_installed`: installs the dependencies unless they match the lock file.
pub(super) async fn install(web_dir: &Path) -> Result<(), OperatorOutput> {
    let Some(plan) = install_plan(web_dir) else {
        return Ok(());
    };
    // The reason quotes the lock files.
    show(&format!(
        "Installing dependencies: {}\n",
        escape_terminal_text(&plan.reason)
    ));
    let problem = match run_install(web_dir, plan.verb).await {
        Ok(Some(status)) if status.success() => return Ok(()),
        Ok(Some(_)) => String::new(),
        Ok(None) => format!("npm {} timed out after 120 seconds\n", plan.verb),
        Err(error) => start_problem(plan.verb, &error),
    };
    Err(failed(&format!(
        "{problem}Failed to install dependencies\n"
    )))
}

/// `None` when the install took too long and was ended.
async fn run_install(web_dir: &Path, verb: &str) -> io::Result<Option<ExitStatus>> {
    let mut child = start(web_dir, &[verb])?;
    match tokio::time::timeout(INSTALL_LIMIT, child.wait()).await {
        Ok(status) => status.map(Some),
        Err(_) => {
            child.kill().await?;
            Ok(None)
        }
    }
}

pub(super) async fn build(web_dir: &Path) -> Result<OperatorOutput, OperatorOutput> {
    show("Building web UI...\n");
    let status = async { start(web_dir, &["run", "build"])?.wait().await }.await;
    let status = status.map_err(|error| failed(&start_problem("run build", &error)))?;
    if !status.success() {
        return Err(OperatorOutput {
            exit: return_code(status),
            ..failed("Build failed\n")
        });
    }
    Ok(printed(&format!(
        "Build complete: {}\n",
        web_dir.join("dist").display()
    )))
}

/// Serves in the foreground until `npm` ends or the operator presses Ctrl+C.
pub(super) async fn dev(
    web_dir: &Path,
    host: &str,
    port: i64,
) -> Result<OperatorOutput, OperatorOutput> {
    show(&format!(
        "Starting dev server at http://{}:{port}\nPress Ctrl+C to stop\n\n",
        escape_terminal_text(host)
    ));
    let port = port.to_string();
    let line = ["run", "dev", "--", "--host", host, "--port", &port];
    let status = serve(web_dir, &line).await;
    match status.map_err(|error| failed(&start_problem("run dev", &error)))? {
        None => Ok(printed("\nDev server stopped\n")),
        Some(status) if status.success() => Ok(OperatorOutput::default()),
        Some(status) => {
            let code = return_code(status);
            Err(OperatorOutput {
                exit: code,
                ..failed(&format!("Dev server failed with code {code}\n"))
            })
        }
    }
}

/// `None` when Ctrl+C ended the server. The terminal sends it to `npm` too.
async fn serve(web_dir: &Path, line: &[&str]) -> io::Result<Option<ExitStatus>> {
    let mut interrupt = std::pin::pin!(tokio::signal::ctrl_c());
    // The first poll installs the handler, so that no Ctrl+C after the start is missed.
    tokio::select! {
        biased;
        pressed = &mut interrupt => return pressed.map(|()| None),
        () = std::future::ready(()) => {}
    }
    let mut child = start(web_dir, line)?;
    tokio::select! {
        biased;
        pressed = &mut interrupt => pressed?,
        status = child.wait() => return status.map(Some),
    }
    if tokio::time::timeout(INTERRUPT_GRACE, child.wait())
        .await
        .is_err()
    {
        child.kill().await?;
    }
    Ok(None)
}

fn start(web_dir: &Path, line: &[&str]) -> io::Result<Child> {
    let program = npm_program(&std::env::vars_os().collect())?;
    Command::new(program)
        .args(line)
        .current_dir(web_dir)
        .spawn()
}

fn start_problem(line: &str, error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::NotFound {
        NOT_FOUND.to_owned()
    } else {
        format!("Failed to run npm {line}: {error}\n")
    }
}

/// Prints before `npm` does. The verb's own output is printed when it returns.
fn show(text: &str) {
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

/// `Popen.returncode`: on Unix the negative of the signal that ended the process. The system
/// keeps the low eight bits of it as the exit code, as after Python's `sys.exit`.
fn return_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return -signal;
    }
    status.code().unwrap_or(1)
}
