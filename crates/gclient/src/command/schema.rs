//! `gobby schema`: applies the hub's schema migrations through `gdaemon schema apply`.
//!
//! That subcommand admits any caller, so this verb asks for admission before it starts it.

use std::path::Path;

use gobby_core::host_usage::file_identity;
use gobby_core::installed_set::promotion::generations::GenerationLock;
use serde_json::Value;

use super::operator::OperatorOutput;
use super::operator_dispatch::OperatorContext;
use super::postgres_admin::{capture_native, failure, text, unknown_option, usage_error};
use super::rollback::python_repr;
use super::CommandError;

const GROUP_USAGE: &str = "gobby schema [OPTIONS] COMMAND [ARGS]...";
const APPLY_USAGE: &str = "gobby schema apply [OPTIONS]";
const GROUP_HELP: &str = "Usage: gobby schema [OPTIONS] COMMAND [ARGS]...\n\n\
  \x20\x20Inspect or apply the hub schema migration chain.\n\n\
  Options:\n\
  \x20\x20--help  Show this message and exit.\n\n\
  Commands:\n\
  \x20\x20apply  Apply every pending migration.\n";
const APPLY_HELP: &str = "Usage: gobby schema apply [OPTIONS]\n\n\
  \x20\x20Apply every pending migration.\n\n\
  Options:\n\
  \x20\x20--help  Show this message and exit.\n";

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let arguments = arguments.to_vec();
    let context = context.clone();
    tokio::task::spawn_blocking(move || {
        run_installed(
            &arguments,
            &context,
            || gobby_core::activation::refusal("schema apply", false),
            |path, args| capture_native(path, context.config_path.as_deref(), args),
        )
    })
    .await
    .unwrap_or_else(|_| failure("Schema apply could not run"))
}

fn run_installed(
    arguments: &[String],
    context: &OperatorContext,
    refusal: impl FnOnce() -> Option<&'static str>,
    mut capture: impl FnMut(&Path, &[&str]) -> Result<OperatorOutput, CommandError>,
) -> OperatorOutput {
    let mut candidate = None;
    let mut replaced = false;
    run_with(arguments, refusal, |args| {
        let changed =
            || CommandError::connection("Error: gdaemon generation could not be confirmed");
        if replaced {
            return Err(changed());
        }
        if candidate.is_none() {
            let daemon = context.gdaemon()?;
            // Managed promotions take this lock. A daemon found on PATH may be read-only.
            let lock = if daemon.path().parent() == Some(context.bin_dir.as_path()) {
                Some(GenerationLock::acquire(&context.bin_dir).map_err(|_| changed())?)
            } else {
                None
            };
            let identity = file_identity(daemon.path()).ok_or_else(changed)?;
            candidate = Some((daemon, identity, lock));
        }
        let (daemon, identity, _lock) = candidate.as_ref().ok_or_else(changed)?;
        if file_identity(daemon.path()) != Some(*identity) {
            return Err(changed());
        }
        let output = capture(daemon.path(), args)?;
        replaced = file_identity(daemon.path()) != Some(*identity);
        // Keep a successful apply result so a replacement reports an unconfirmed version.
        if replaced && args == ["schema", "version", "--json"] {
            return Err(changed());
        }
        Ok(output)
    })
}

pub(super) fn run_with(
    arguments: &[String],
    refusal: impl FnOnce() -> Option<&'static str>,
    mut launch: impl FnMut(&[&str]) -> Result<OperatorOutput, CommandError>,
) -> OperatorOutput {
    let words: Vec<_> = arguments.iter().map(String::as_str).collect();
    let error = match words.as_slice() {
        [] => {
            return OperatorOutput {
                exit: 2,
                stderr: GROUP_HELP.into(),
                ..OperatorOutput::default()
            }
        }
        ["--help", ..] => return text(GROUP_HELP),
        ["apply", "--help", ..] => return text(APPLY_HELP),
        ["apply", option, ..] if option.starts_with('-') => {
            unknown_option(APPLY_USAGE, "gobby schema apply", option)
        }
        ["apply", extra, ..] => usage_error(
            APPLY_USAGE,
            "gobby schema apply",
            &format!("Got unexpected extra argument ({extra})"),
        ),
        ["apply"] => {
            if let Some(reason) = refusal() {
                return failure(reason);
            }
            if !launch(&["schema", "apply"]).is_ok_and(|output| output.exit == 0) {
                return failure("Schema apply failed");
            }
            let version = launch(&["schema", "version", "--json"])
                .ok()
                .filter(|output| output.exit == 0)
                .and_then(|output| serde_json::from_str::<Value>(&output.stdout).ok())
                .and_then(|identity| identity["latest_version"].as_u64());
            return match version {
                Some(version) => text(&format!("Schema is at version {version}\n")),
                None => failure("Schema apply completed but the version could not be confirmed"),
            };
        }
        [option, ..] if option.starts_with('-') => {
            unknown_option(GROUP_USAGE, "gobby schema", option)
        }
        [command, ..] => usage_error(
            GROUP_USAGE,
            "gobby schema",
            &format!("No such command {}.", python_repr(command)),
        ),
    };
    OperatorOutput::from_error(error)
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs::{self, File, Permissions};
    use std::os::unix::fs::PermissionsExt;

    use gobby_core::durable_file::try_exclusive_lock;

    use super::*;

    #[test]
    fn managed_generation_stays_locked_until_schema_version_is_read() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let bin_dir = home.path().join("bin");
        drop(GenerationLock::acquire(&bin_dir)?);
        let lock = bin_dir.join(".locks/generations.lock");
        let executable = bin_dir.join("gdaemon");
        fs::write(&executable, b"test gdaemon")?;
        fs::set_permissions(&executable, Permissions::from_mode(0o700))?;
        let context = OperatorContext {
            config_path: None,
            cwd: home.path().to_owned(),
            gobby_home: home.path().to_owned(),
            bin_dir,
            search_path: None,
            session: None,
            daemon_url: None,
            cargo_target_dir: None,
        };

        let mut calls = 0;
        let output = run_installed(
            &["apply".into()],
            &context,
            || None,
            |path, _| {
                assert_eq!(path, executable);
                let contender = File::options().read(true).write(true).open(&lock).unwrap();
                assert!(
                    !try_exclusive_lock(&contender).unwrap(),
                    "promotion can swap gdaemon during schema apply"
                );
                calls += 1;
                Ok(text(r#"{"latest_version":5}"#))
            },
        );
        assert_eq!(calls, 2);
        assert_eq!(output.stdout, "Schema is at version 5\n");
        let contender = File::options().read(true).write(true).open(lock)?;
        assert!(try_exclusive_lock(&contender)?);
        Ok(())
    }
}
