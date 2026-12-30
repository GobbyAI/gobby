//! An operator's restart: the daemon's route, or a stop and a start when it cannot serve one.

use std::ffi::OsStr;
use std::fmt::Write;
use std::path::Path;
use std::time::Duration;

use gobby_core::bootstrap::HubDatabaseBootstrap;
use gobby_core::pid_file::CheckedDaemonIdentity;

use super::super::daemon_probe::{listener_owner, ListenerOwner, HEALTH_PATH};
use super::super::operator::{probe::Probe, OperatorClient, OperatorOutput};
use super::super::operator_dispatch::OperatorContext;
use super::super::protected_runs::clear_proved_runs;
use super::super::{start, stop};
use super::{
    answer, await_replacement, request, Halt, Options, Replacement, HEALTH_TIMEOUT, LEFT_ALONE,
    RESTART_TIMEOUT,
};

const PROOF_TIMEOUT: Duration = Duration::from_secs(60);

/// Proves that the installed daemon could start, while the running one is untouched.
pub(in crate::command) async fn prove_start(
    context: &OperatorContext,
    verbose: bool,
    output: &mut OperatorOutput,
) -> Result<HubDatabaseBootstrap, String> {
    let bootstrap = start::host_bootstrap(context)?;
    let daemon = context.gdaemon().map_err(|error| error.message)?;
    let proof = start::oneshot(
        daemon.path(),
        context,
        &bootstrap,
        [
            OsStr::new("start-proof"),
            OsStr::new("--checkout"),
            context.cwd.as_os_str(),
        ],
        PROOF_TIMEOUT,
    )
    .await?;
    if verbose && !proof.trim().is_empty() {
        let _ = writeln!(output.stdout, "{}", proof.trim());
    }
    Ok(bootstrap)
}

pub(super) async fn restart(
    context: &OperatorContext,
    bootstrap: &HubDatabaseBootstrap,
    options: &Options,
    readiness: Duration,
    output: &mut OperatorOutput,
) -> Result<(), Halt> {
    if !options.full && !options.docker {
        let pid_file = context.gobby_home.join("gobby.pid");
        let serving = serving_daemon(&pid_file, bootstrap.daemon_port)
            .await
            .map_err(Halt::Refused)?;
        if let Some(identity) = serving {
            // The proved listener owns this local port, so the operator key stays with the daemon.
            let url = gobby_core::daemon_url::local_daemon_url(
                &bootstrap.bind_host,
                bootstrap.daemon_port,
            );
            let key = gobby_core::local_token::read_api_key_for(&context.gobby_home).ok();
            let client = OperatorClient::new(&url, key.as_deref().map(str::trim))
                .map_err(|error| Halt::Refused(error.message))?;
            if matches!(
                client.probe(HEALTH_PATH, HEALTH_TIMEOUT).await,
                Probe::Answered { .. }
            ) {
                let route = Route {
                    client,
                    url,
                    pid_file: &pid_file,
                    bootstrap,
                    identity,
                };
                return route.restart(options, readiness, output).await;
            }
        }
        // No daemon answers. The stop comes next, so the first proof may be out of date.
        prove_start(context, false, output)
            .await
            .map_err(Halt::Refused)?;
    }
    stop_and_start(context, options, output).await;
    Ok(())
}

/// The singleton's daemon, once it is also proved to be the only listener on its port.
pub(in crate::command) async fn serving_daemon(
    pid_file: &Path,
    port: u16,
) -> Result<Option<CheckedDaemonIdentity>, String> {
    let Some(identity) = stop::checked_identity(pid_file.to_owned()).await? else {
        return Ok(None);
    };
    match listener_owner(identity.pid, port).await {
        Ok(ListenerOwner::Daemon) => Ok(Some(identity)),
        Ok(ListenerOwner::Unobserved) => Ok(None),
        Ok(ListenerOwner::Foreign) => Err(format!(
            "the listener on port {port} does not belong exclusively to daemon PID {}",
            identity.pid
        )),
        Err(_) => Err("could not inspect the daemon's listener".into()),
    }
}

struct Route<'a> {
    client: OperatorClient,
    url: String,
    pid_file: &'a Path,
    bootstrap: &'a HubDatabaseBootstrap,
    identity: CheckedDaemonIdentity,
}

impl Route<'_> {
    /// Both waits can be long, so this runs before every request that carries the key.
    async fn prove(&self) -> Result<(), String> {
        let current = serving_daemon(self.pid_file, self.bootstrap.daemon_port).await?;
        if current.as_ref() == Some(&self.identity) {
            Ok(())
        } else {
            Err("the daemon identity changed before the restart".into())
        }
    }

    async fn restart(
        &self,
        options: &Options,
        readiness: Duration,
        output: &mut OperatorOutput,
    ) -> Result<(), Halt> {
        // The route skips its own check under --force, so an unknown answer is reported here.
        if !clear_proved_runs(
            &self.client,
            async || self.prove().await,
            options.force,
            options.wait,
            |message, error| stop::step(output, message, error),
        )
        .await
        {
            output.exit = 1;
            stop::step(output, LEFT_ALONE, false);
            return Ok(());
        }
        let backend_pid = request(options.wait, output, async || {
            self.prove().await.map_err(Halt::Refused)?;
            let reply = self
                .client
                .restart(options.force, options.terminals, RESTART_TIMEOUT)
                .await
                .map_err(|error| Halt::Unconfirmed(error.message))?;
            Ok(answer(reply.status, reply.body.as_ref()))
        })
        .await?;
        let replacement = Replacement {
            url: &self.url,
            pid_file: self.pid_file,
            before: Some(&self.identity.generation),
            backend_pid,
            lease_window: self.bootstrap.lease_heartbeat_timeout,
        };
        await_replacement(&replacement, readiness, output).await
    }
}

async fn stop_and_start(context: &OperatorContext, options: &Options, output: &mut OperatorOutput) {
    let stopping = stop::Options {
        docker: options.docker,
        force: options.force,
        wait: options.wait,
        terminals: options.terminals,
        restart: true,
        ..stop::Options::default()
    };
    append(output, stop::stop_for_restart(context, &stopping).await);
    if output.exit != 0 {
        return;
    }
    let arguments: &[String] = if options.verbose {
        &["--verbose".to_owned()]
    } else {
        &[]
    };
    append(output, start::start(arguments, context, true).await);
}

fn append(output: &mut OperatorOutput, next: OperatorOutput) {
    output.stdout.push_str(&next.stdout);
    output.stderr.push_str(&next.stderr);
    output.exit = next.exit;
}
