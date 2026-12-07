//! The native CLI observer: a CLI case replayed through the checkout's own `gclient` against an
//! isolated test daemon.
//!
//! The target is one sealed unit: the test daemon's loopback URL, its per-run harness database
//! and the operator key its fixture minted, plus the canonical absolute `gclient` artifact the
//! test driver built (`cargo build --locked -p gobby-client --bin gclient`, passed as
//! `GOBBY_TEST_GCLIENT_BIN`). Nothing falls back to `PATH`, an installed binary or Python.
//!
//! The run goes through the shared sealed runner, which refuses an operator daemon port, a
//! non-loopback host and a database that is not a per-run harness database before any child
//! starts, and stages the operator key as the owner-only bootstrap's `api_key`. The sandbox, and
//! with it the bootstrap, is removed before the runner returns. Before the runner is reached, a
//! case argv that passes `--daemon-url` or `--token-file` (either form) is refused, since it
//! would point the child at another endpoint or authority than the target's.
//!
//! An observation is native only with the runner's [`RunWitness`] for the target's binary: a
//! recorded self-response or a fixture process has none. The key never appears in `Debug`, an
//! error or the observation: an observation that carries it in any decoded string fails the case.
//! `Debug` hides the run database URL too, since it holds the database's credentials.

use std::fmt;
use std::path::PathBuf;

use serde_json::Value;

use super::cli_observe::{RunWitness, live_observation, run_sealed_native};
use super::corpus::Case;
use super::differential::Observation;
use super::normalize::Window;
use super::{DriverError, shape};

/// The options that would override the sealed target's endpoint or authority.
const TARGET_OVERRIDES: [&str; 2] = ["--daemon-url", "--token-file"];

/// One isolated test daemon and the candidate `gclient` that replays against it.
pub(super) struct NativeCliTarget {
    binary: PathBuf,
    endpoint: String,
    database_url: String,
    operator_key: String,
}

impl NativeCliTarget {
    /// The target for `binary` against the daemon at `endpoint`, its run database and the
    /// operator key its fixture minted.
    pub(super) fn new(
        binary: PathBuf,
        endpoint: impl Into<String>,
        database_url: impl Into<String>,
        operator_key: impl Into<String>,
    ) -> Self {
        Self {
            binary,
            endpoint: endpoint.into(),
            database_url: database_url.into(),
            operator_key: operator_key.into(),
        }
    }
}

impl fmt::Debug for NativeCliTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeCliTarget")
            .field("binary", &self.binary)
            .field("endpoint", &self.endpoint)
            .field("database_url", &"[REDACTED]")
            .field("operator_key", &"[REDACTED]")
            .finish()
    }
}

/// A run's observation and the witness of the child that produced it, if one did. Only
/// [`launch_native_cli`] pairs a witness with an observation.
#[derive(Debug)]
pub(super) struct NativeRun {
    observation: Observation,
    witness: Option<RunWitness>,
}

impl NativeRun {
    /// An observation no native child produced, such as a recorded self-response.
    pub(super) fn unwitnessed(observation: Observation) -> Self {
        Self {
            observation,
            witness: None,
        }
    }

    /// The launch's witness, if a native child produced the observation.
    pub(super) fn witness(&self) -> Option<&RunWitness> {
        self.witness.as_ref()
    }

    /// The observation, once its witness shows a real child of the target's binary ran and its
    /// sealed home is gone.
    pub(super) fn into_native(
        self,
        case: &Case,
        target: &NativeCliTarget,
    ) -> Result<Observation, DriverError> {
        let witness = self.witness.ok_or_else(|| {
            shape(format!(
                "{}: the observation has no native run witness, so it is no native CLI result",
                case.name
            ))
        })?;
        if witness.binary() != target.binary {
            return Err(shape(format!(
                "{}: the native run witness names {:?}, which is not the target's canonical \
                 gclient {:?}",
                case.name,
                witness.binary(),
                target.binary
            )));
        }
        if witness.sealed_home().exists() {
            return Err(shape(format!(
                "{}: the native run's sealed home outlived the run",
                case.name
            )));
        }
        Ok(self.observation)
    }
}

/// Launch `case` through the target's `gclient` and observe what that one child did.
pub(super) fn launch_native_cli(
    case: &Case,
    window: &Window,
    target: &NativeCliTarget,
) -> Result<NativeRun, DriverError> {
    refuse_target_overrides(case)?;
    let mut run = run_sealed_native(
        case,
        &target.binary,
        &target.endpoint,
        &target.database_url,
        &target.operator_key,
    )?;
    let witness = run.witness.take();
    let observation = live_observation(case, run, window)?;
    if carries(&observation, &target.operator_key) {
        return Err(shape(format!(
            "{}: the native CLI observation carries the staged operator key",
            case.name
        )));
    }
    Ok(NativeRun {
        observation,
        witness,
    })
}

/// Observe `case` natively: the target's `gclient` ran it, and only its witnessed run answers.
pub(super) fn observe_native_cli(
    case: &Case,
    window: &Window,
    target: &NativeCliTarget,
) -> Result<Observation, DriverError> {
    launch_native_cli(case, window, target)?.into_native(case, target)
}

fn refuse_target_overrides(case: &Case) -> Result<(), DriverError> {
    let argv = case
        .invocation
        .as_ref()
        .map(|invocation| &invocation["argv"])
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for arg in argv {
        for option in TARGET_OVERRIDES {
            let named = arg
                .strip_prefix(option)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('='));
            if named {
                return Err(shape(format!(
                    "{}: the native CLI case passes {option}, which would override the sealed \
                     target's endpoint or authority",
                    case.name
                )));
            }
        }
    }
    Ok(())
}

/// Whether any decoded string in the observation, an object key included, contains `key`. The
/// check reads values rather than serialized text, so JSON escaping cannot hide the key.
pub(super) fn carries(observation: &Observation, key: &str) -> bool {
    std::iter::once(&observation.response)
        .chain(&observation.db_delta)
        .chain(&observation.side_effects)
        .any(|value| value_carries(value, key))
}

fn value_carries(value: &Value, key: &str) -> bool {
    match value {
        Value::String(text) => text.contains(key),
        Value::Array(items) => items.iter().any(|item| value_carries(item, key)),
        Value::Object(map) => map
            .iter()
            .any(|(name, item)| name.contains(key) || value_carries(item, key)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}
