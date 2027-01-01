//! Disposable store verification containers.
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::{io, path::Path, time::Duration};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::{ProofFailure, ProofStage, VerifyContext, check_cancel, invalid};
use crate::services::docker_guard::{DockerError, Invocation, Output};

pub(super) const DISPOSABLE: &str = "io.gobby.disposable";
pub(super) const RUN_ID: &str = "io.gobby.run-id";
pub(super) const CONTROL_LIMIT: Duration = Duration::from_secs(60);

pub(super) struct Container<'a> {
    context: &'a VerifyContext<'a>,
    id: String,
    name: String,
    nonce: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Inspection {
    id: String,
    name: String,
    config: Config,
    network_settings: Option<Value>,
    state: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ContainerState {
    status: String,
    exit_code: i32,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Config {
    labels: BTreeMap<String, String>,
}

impl Inspection {
    fn parse(output: &Output) -> Option<Self> {
        if output.code != 0 || output.stdout_cut {
            return None;
        }
        let [record]: [Self; 1] = serde_json::from_slice(&output.stdout).ok()?;
        valid_id(&record.id).then_some(record)
    }

    fn owns(&self, name: &str, nonce: &str) -> bool {
        let labels = &self.config.labels;
        self.name.strip_prefix('/') == Some(name)
            && labels.get(DISPOSABLE).is_some_and(|value| value == "true")
            && labels.get(RUN_ID).is_some_and(|value| value == nonce)
            && !labels
                .keys()
                .any(|name| name.starts_with("com.docker.compose."))
    }
}

impl<'a> Container<'a> {
    pub(super) async fn start(
        context: &'a VerifyContext<'a>,
        store: &str,
        options: &[&str],
        command: &[&str],
    ) -> io::Result<Self> {
        let (container, started) =
            Self::launch(context, store, "none", options, command, Default::default()).await?;
        match started {
            Ok(()) => Ok(container),
            Err(error) => container.finish(Err(error)).await,
        }
    }

    pub(super) async fn launch(
        context: &'a VerifyContext<'a>,
        store: &str,
        network: &str,
        options: &[&str],
        command: &[&str],
        overlay: ProviderEnvironment,
    ) -> io::Result<(Self, io::Result<()>)> {
        check_cancel(context.cancel)?;
        verify_image(context.image)?;
        let nonce = Uuid::new_v4().simple().to_string();
        let name = format!("gobby-verify-{store}-{nonce}");
        let disposable = format!("{DISPOSABLE}=true");
        let run_label = format!("{RUN_ID}={nonce}");
        let args = [
            "run",
            "--detach",
            "--name",
            &name,
            "--label",
            &disposable,
            "--label",
            &run_label,
            "--pull",
            "never",
            "--security-opt",
            "no-new-privileges",
            "--network",
            network,
        ]
        .into_iter()
        .chain(options.iter().copied())
        .chain([context.image])
        .chain(command.iter().copied());
        let output = run_overlay(context, args, CONTROL_LIMIT, context.cancel, overlay).await;
        let id = output.as_ref().ok().and_then(complete_id);
        let started = match output {
            Ok(output) if output.code == 0 && id.is_some() => check_cancel(context.cancel),
            Ok(output) if output.code != 0 => Err(ProofFailure::exit(
                ProofStage::Start,
                output.code,
                "scratch container failed to start",
            )),
            Ok(_) => Err(io::Error::other("scratch container failed to start")),
            Err(error) => Err(error),
        };
        let id = match id {
            Some(id) => id,
            None => {
                let cancel = CancelSignal::new();
                let inspection = run(
                    context,
                    ["container", "inspect", &name],
                    CONTROL_LIMIT,
                    &cancel,
                )
                .await;
                let confirmed = inspection
                    .as_ref()
                    .ok()
                    .and_then(Inspection::parse)
                    .filter(|record| record.owns(&name, &nonce));
                let Some(record) = confirmed else {
                    let message =
                        format!("scratch container {name} may remain without a confirmed ID");
                    return Err(match started {
                        Err(error) => ProofFailure::with_context(error, message),
                        Ok(()) => io::Error::other(message),
                    });
                };
                record.id
            }
        };
        let container = Self {
            context,
            id,
            name,
            nonce,
        };
        Ok((container, started))
    }

    pub(super) async fn exec(&self, arguments: &[&str], limit: Duration) -> io::Result<Output> {
        check_cancel(self.context.cancel)?;
        let args = ["exec", &self.id]
            .into_iter()
            .chain(arguments.iter().copied());
        run(self.context, args, limit, self.context.cancel).await
    }

    pub(super) async fn copy(&self, file: &Path, path: &str, limit: Duration) -> io::Result<()> {
        check_cancel(self.context.cancel)?;
        let source = file
            .to_str()
            .ok_or_else(|| invalid("invalid scratch artifact path"))?;
        let destination = format!("{}:{path}", self.id);
        let result = run(
            self.context,
            ["cp", source, &destination],
            limit,
            self.context.cancel,
        )
        .await?;
        if result.code != 0 {
            return Err(io::Error::other(
                "could not copy an artifact into the scratch container",
            ));
        }
        Ok(())
    }

    pub(super) async fn finish<T>(&self, result: io::Result<T>) -> io::Result<T> {
        settled(result, self.remove().await)
    }

    pub(super) async fn remove(&self) -> io::Result<()> {
        // A cancelled verification must not cancel its own cleanup.
        let cancel = CancelSignal::new();
        match self.inspect(&cancel, CONTROL_LIMIT).await {
            Some(None) => return Ok(()),
            Some(Some(_)) => {}
            None => {
                return Err(io::Error::other(format!(
                    "refusing to remove scratch container {}: identity or disposal labels did not match",
                    self.name
                )));
            }
        }
        let _ = run(
            self.context,
            ["rm", "-f", "-v", &self.id],
            CONTROL_LIMIT,
            &cancel,
        )
        .await;
        if matches!(self.inspect(&cancel, CONTROL_LIMIT).await, Some(None)) {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "could not confirm removal of scratch container {}",
            self.name
        )))
    }

    pub(super) async fn network_settings(&self, limit: Duration) -> io::Result<Value> {
        let inspection = self.inspect(self.context.cancel, limit).await;
        check_cancel(self.context.cancel)?;
        let record = inspection
            .flatten()
            .ok_or_else(|| invalid("scratch Qdrant binding ownership could not be confirmed"))?;
        let state = record
            .state
            .and_then(|state| serde_json::from_value::<ContainerState>(state).ok());
        match state {
            Some(state) if state.status == "running" => {}
            Some(state) if matches!(state.status.as_str(), "exited" | "dead") => {
                return Err(ProofFailure::exit(
                    ProofStage::Readiness,
                    state.exit_code,
                    "scratch Qdrant stopped",
                ));
            }
            _ => {
                return Err(invalid(
                    "scratch Qdrant running state could not be confirmed",
                ));
            }
        }
        record
            .network_settings
            .ok_or_else(|| invalid("scratch Qdrant binding ownership could not be confirmed"))
    }

    // Some(None) requires Docker's exact absence diagnostic for this ID.
    async fn inspect(&self, cancel: &CancelSignal, limit: Duration) -> Option<Option<Inspection>> {
        let output = run(
            self.context,
            ["container", "inspect", &self.id],
            limit,
            cancel,
        )
        .await
        .ok()?;
        if absent(
            &output,
            &format!("Error response from daemon: No such container: {}", self.id),
        ) {
            return Some(None);
        }
        let record = Inspection::parse(&output)?;
        (record.id == self.id && record.owns(&self.name, &self.nonce)).then_some(Some(record))
    }
}

pub(super) fn absent(output: &Output, exact_error: &str) -> bool {
    output.code == 1
        && !output.stdout_cut
        && matches!(output.stdout.trim_ascii(), b"" | b"[]")
        && output.stderr.trim_ascii() == exact_error.as_bytes()
}

pub(super) async fn run<'arg>(
    context: &VerifyContext<'_>,
    arguments: impl IntoIterator<Item = &'arg str>,
    limit: Duration,
    cancel: &CancelSignal,
) -> io::Result<Output> {
    run_overlay(context, arguments, limit, cancel, Default::default()).await
}

async fn run_overlay<'arg>(
    context: &VerifyContext<'_>,
    arguments: impl IntoIterator<Item = &'arg str>,
    limit: Duration,
    cancel: &CancelSignal,
    overlay: ProviderEnvironment,
) -> io::Result<Output> {
    let environment = context
        .environment
        .iter()
        .filter(|(key, _)| {
            !matches!(
                key.to_str(),
                Some(
                    "DATABASE_URL"
                        | "GOBBY_DATABASE_URL"
                        | "GOBBY_SCHEMA_TEST_DATABASE_URL"
                        | "PGPASSWORD"
                        | "PGPASSFILE"
                        | "REDISCLI_AUTH"
                        | "GOBBY_FALKORDB_PASSWORD"
                        | "QDRANT_API_KEY"
                        | "GOBBY_QDRANT_API_KEY"
                        | "QDRANT__SERVICE__API_KEY"
                )
            )
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    context
        .docker
        .run(Invocation {
            context: "hub backup disposable verification",
            args: arguments.into_iter().map(OsString::from).collect(),
            directory: context.root,
            environment: &environment,
            overlay,
            limit,
            cancel,
        })
        .await
        .map_err(|error| match error {
            DockerError::Interrupted => io::Error::new(
                io::ErrorKind::Interrupted,
                "scratch verification interrupted",
            ),
            DockerError::TimedOut => {
                io::Error::new(io::ErrorKind::TimedOut, "scratch Docker command timed out")
            }
            _ => io::Error::other("scratch Docker command could not run"),
        })
}

pub(super) fn complete_id(output: &Output) -> Option<String> {
    if output.stdout_cut {
        return None;
    }
    let id = std::str::from_utf8(output.stdout.trim_ascii()).ok()?;
    valid_id(id).then(|| id.to_owned())
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn verify_image(image: &str) -> io::Result<()> {
    if !image.strip_prefix("sha256:").is_some_and(valid_id) {
        return Err(invalid(
            "scratch verification requires a pinned local image ID",
        ));
    }
    Ok(())
}

pub(super) fn settled<T>(result: io::Result<T>, cleanup: io::Result<()>) -> io::Result<T> {
    match (result, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(cleanup)) => Err(cleanup),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(cleanup)) => {
            let message = format!("{error}; {cleanup}");
            Err(ProofFailure::with_context(error, message))
        }
    }
}
