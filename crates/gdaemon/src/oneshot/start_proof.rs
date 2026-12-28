//! `gdaemon start-proof`: proves that a start would succeed before anything stops.

use std::path::PathBuf;

use gobby_core::activation;

use super::Caller;
use crate::lifecycle::start_proof::{prove_local_only, prove_oneshot};
use crate::logging;

#[derive(Debug, clap::Args)]
pub struct Options {
    /// Prove local prerequisites for cold start without reading the hub.
    #[arg(long, requires = "checkout", conflicts_with_all = ["candidate", "expected_identity"])]
    local_only: bool,
    /// Git checkout root whose schema pin should match the binary.
    #[arg(long)]
    checkout: Option<PathBuf>,
    /// Check this gdaemon instead of the installed binary set.
    #[arg(long)]
    candidate: Option<PathBuf>,
    /// Expected candidate schema identity as JSON.
    #[arg(long)]
    expected_identity: Option<String>,
}

pub fn run(options: Options, caller: Caller) -> i32 {
    let local_only = options.local_only;
    match dispatch(
        options,
        || activation::refusal("start", caller.agent_token_present()),
        prove,
    ) {
        Ok(()) => {
            if local_only {
                println!("Local-only start proof passed.");
            }
            0
        }
        Err(message) => {
            logging::raw_stderr(&message);
            1
        }
    }
}

fn dispatch(
    options: Options,
    check_admission: impl FnOnce() -> Option<&'static str>,
    prove: impl FnOnce(Options) -> Result<(), String>,
) -> Result<(), String> {
    if let Some(refusal) = check_admission() {
        return Err(refusal.to_owned());
    }
    prove(options)
}

fn prove(options: Options) -> Result<(), String> {
    if options.local_only {
        return prove_local_only(options.checkout.as_deref().ok_or("checkout is required")?);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "start proof is unavailable: cannot initialize the runtime")?;
    runtime.block_on(prove_oneshot(
        options.checkout,
        options.candidate,
        options.expected_identity,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Options {
        Options {
            local_only: false,
            checkout: None,
            candidate: None,
            expected_identity: None,
        }
    }

    #[test]
    fn an_unmarked_caller_without_a_credential_cannot_dispatch() -> anyhow::Result<()> {
        let account = tempfile::tempdir()?;
        let refusal = dispatch(
            options(),
            || activation::refusal_for_test("start", account.path()),
            |_| panic!("proof work must not run for a refused caller"),
        );
        assert_eq!(
            refusal,
            Err(
                "spawned_agent_refused: no spawn marker and no readable operator credential; \
                 daemon activation follows the configured owner"
                    .to_owned()
            )
        );
        Ok(())
    }

    #[test]
    fn an_unmarked_operator_can_dispatch() -> anyhow::Result<()> {
        let account = tempfile::tempdir()?;
        let home = account.path().join(".gobby");
        std::fs::create_dir(&home)?;
        std::fs::write(home.join("bootstrap.yaml"), b"mode: standalone\n")?;
        let dispatched = std::cell::Cell::new(false);
        let result = dispatch(
            options(),
            || activation::refusal_for_test("start", account.path()),
            |_| {
                dispatched.set(true);
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert!(dispatched.get());
        Ok(())
    }
}
