//! `gobby status`: the daemon, its dependencies and its datastores on one page.

use std::io::Read as _;
use std::path::Path;
use std::time::{Duration, Instant};

use gobby_core::dependencies::{
    collect_dependency_report, unsupported_platform_error, DependencyOptions,
};

use super::operator::{escape_terminal_text, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;

mod probe;
mod render;
mod versions;

#[cfg(all(test, unix))]
mod tests;

const USAGE: &str = "Usage: gobby status [OPTIONS]\n";
const DEPENDENCY_DEADLINE: Duration = Duration::from_secs(5);

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    if let Some(argument) = arguments.first() {
        return usage(argument, arguments);
    }

    let bin_dir = context.bin_dir.clone();
    let coherence = tokio::task::spawn_blocking(move || versions::coherence(&bin_dir));
    let report = dashboard(context).await;
    let coherence = coherence.await.ok().flatten();
    let stdout = match coherence {
        Some(warning) => format!("{warning}\n{report}"),
        None => report,
    };
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

fn usage(argument: &str, arguments: &[String]) -> OperatorOutput {
    if argument == "--help" {
        return OperatorOutput {
            stdout: format!(
                "{USAGE}\n  Show Gobby daemon operational health dashboard.\n\nOptions:\n  --help  Show this message and exit.\n"
            ),
            ..OperatorOutput::default()
        };
    }
    let message = if argument.starts_with('-') {
        let option = argument.split_once('=').map_or(argument, |(name, _)| name);
        format!("No such option {}.", python_repr(option))
    } else {
        let values = arguments.join(" ");
        let suffix = if arguments.len() == 1 { "" } else { "s" };
        format!(
            "Got unexpected extra argument{suffix} ({})",
            escape_terminal_text(&values)
        )
    };
    OperatorOutput {
        exit: 2,
        stderr: format!("{USAGE}Try 'gobby status --help' for help.\n\nError: {message}\n"),
        ..OperatorOutput::default()
    }
}

async fn dashboard(context: &OperatorContext) -> String {
    if unsupported_platform_error().is_some() {
        return render::minimal("Unsupported (native Windows; use WSL 2)");
    }
    let pid_file = context.gobby_home.join("gobby.pid");
    let has_lock = match singleton(&pid_file) {
        Ok(held) => held,
        Err(line) => return format!("{line}\n"),
    };
    let configured = context.gobby_home.join("bootstrap.yaml").is_file()
        || (context.daemon_url.is_none() && std::env::var_os("GOBBY_DATABASE_URL").is_some());
    if !configured && !has_lock {
        return render::minimal("Stopped");
    }
    let pid = has_lock.then(|| read_pid(&pid_file)).flatten();
    let (runtime, hub) = tokio::join!(probe::runtime(context, has_lock, pid), probe::hub(context));
    let hub_data = hub.as_ref().unwrap_or(&serde_json::Value::Null);
    let options = DependencyOptions {
        gobby_home: context.gobby_home.clone(),
        search_path: context.search_path.clone().unwrap_or_default(),
        managed_services: context
            .gobby_home
            .join("services/docker-compose.yml")
            .is_file(),
        srt: serde_json::from_value(hub_data["srt"].clone()).ok(),
        include_ocr: true,
        deadline: Some(Instant::now() + DEPENDENCY_DEADLINE),
    };
    let dependencies = tokio::task::spawn_blocking(move || collect_dependency_report(&options));
    let versions = versions::collect(context, &runtime.data).await;
    let dependencies = dependencies.await.ok();
    render::dashboard(
        &runtime,
        hub.as_ref().map_err(|&error| error),
        dependencies.as_ref(),
        &versions,
    )
}

#[cfg(unix)]
fn singleton(pid_file: &Path) -> Result<bool, &'static str> {
    use gobby_core::pid_file::{probe_daemon_lock, ProbeState};

    match probe_daemon_lock(pid_file) {
        Ok(ProbeState::Daemon) => Ok(true),
        Ok(ProbeState::Absent) => Ok(false),
        Ok(ProbeState::Maintenance) => Err("Gobby singleton: maintenance"),
        Ok(ProbeState::LiveReservation) => {
            Err("Gobby daemon: starting; a start reservation is live, retry shortly")
        }
        Ok(ProbeState::StaleReservation) => {
            Err("Gobby daemon: not running; an earlier start did not finish, run `gobby start`")
        }
        Ok(ProbeState::Transitioning) | Err(_) => Err("Gobby singleton: transitioning"),
    }
}

#[cfg(not(unix))]
fn singleton(_pid_file: &Path) -> Result<bool, &'static str> {
    Ok(false)
}

fn read_pid(path: &Path) -> Option<u32> {
    if !path.is_file() {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(32)
        .read_to_string(&mut text)
        .ok()?;
    text.trim().parse().ok().filter(|pid| *pid != 0)
}
