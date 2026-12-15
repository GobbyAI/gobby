//! Routed logging of a hub or standalone start: when it activates, and which backend command
//! shares its files.

use std::path::Path;

use anyhow::Result;

use crate::lifecycle::backend::BackendConfig;
use crate::startup::StartForm;

/// The backend command whose handler rotates the log files it shares with gdaemon, if any.
pub(super) fn routed_backend_command(form: StartForm, home: &Path) -> Result<Option<String>> {
    if form == StartForm::NoWorker {
        return Ok(None);
    }
    let command = BackendConfig::from_environment(home)?.command;
    let command: Vec<_> = command.iter().map(|part| part.to_string_lossy()).collect();
    Ok(Some(command.join(" ")))
}

/// Routed logging for a hub or standalone start. It activates only after the first
/// successful configuration read; until then the pre-configuration sink (stderr) stays.
pub(super) struct RoutedActivation {
    pub(super) settings: crate::logging::LogSettings,
    pub(super) backend_command: Option<String>,
    pub(super) start_warnings: Vec<String>,
    pub(super) diagnostics: crate::startup::diagnostics::StartupDiagnostics,
    pub(super) config: tokio::sync::watch::Receiver<gobby_core::family::ConfigEpoch>,
}

/// The epoch applier task, and the signal the poller fires on its first successful read
/// when activation waits for it.
pub(super) type RoutedTasks = (
    Option<tokio::task::JoinHandle<()>>,
    Option<tokio::sync::oneshot::Sender<()>>,
);

impl RoutedActivation {
    /// When the start's own read succeeded, activates now, so files that cannot be opened
    /// fail the start. Otherwise a task waits for the poller's first successful read and
    /// activates then; a failure there is reported on stderr and the pre-configuration
    /// sink stays. Each path activates, applies the current epoch, replays the start's
    /// warnings, then follows the epochs.
    pub(super) async fn start(self, config_read: bool) -> Result<RoutedTasks> {
        let Self {
            settings,
            backend_command,
            start_warnings,
            diagnostics,
            mut config,
        } = self;
        // The files open under the epoch current at activation; the applier then applies
        // that epoch from the same channel and reports its rejected settings.
        let activate = move |current: gobby_core::family::ConfigEpoch| {
            crate::logging::activate_at(
                settings,
                backend_command.as_deref(),
                &current.active_values,
            )?;
            diagnostics.emit();
            Ok(())
        };
        if config_read {
            crate::family_start::activate_after_first_read(None, config.clone(), activate).await?;
            let applier = crate::logging::epoch::spawn_applier(config);
            crate::family_start::replay_start_warnings(&start_warnings);
            return Ok((Some(applier), None));
        }
        let (signal, readable) = tokio::sync::oneshot::channel();
        let applier = tokio::spawn(async move {
            let gate = config.clone();
            match crate::family_start::activate_after_first_read(Some(readable), gate, activate)
                .await
            {
                Ok(()) => {
                    crate::logging::epoch::apply_current(&mut config);
                    crate::family_start::replay_start_warnings(&start_warnings);
                    crate::logging::epoch::follow(config).await;
                }
                Err(error) => crate::logging::raw_stderr(&format!(
                    "gdaemon serve: routed logging did not activate; records stay on stderr: \
                     {error:#}"
                )),
            }
        });
        Ok((Some(applier), Some(signal)))
    }
}
