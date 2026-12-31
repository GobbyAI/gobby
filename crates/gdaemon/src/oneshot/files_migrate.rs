//! Offline composition of the files-home migration engine.

use std::fmt::Write as _;

use gobby_core::activation;
use gobby_core::bootstrap::{RunMode, read_hub_database_bootstrap_file};
use gobby_core::pid_file::{PidFileClaim, Role, claim_pid_file};
use gobby_projects::migration::{self, MigrationReport, SingletonClaim};

use super::Caller;

struct MaintenanceClaim {
    _claim: PidFileClaim,
}

impl SingletonClaim for MaintenanceClaim {}

pub(super) fn run(caller: Caller) -> i32 {
    match migrate(caller).and_then(|report| pretty_report(&report)) {
        Ok(report) => {
            println!("{report}");
            0
        }
        Err(error) => {
            eprintln!("Error: {error}");
            1
        }
    }
}

fn migrate(caller: Caller) -> anyhow::Result<MigrationReport> {
    anyhow::ensure!(
        !caller.agent_token_present() && !activation::caller_is_spawned(),
        "spawned_agent_refused: spawned agents may not migrate the hub files home"
    );
    let home = gobby_core::gobby_home()?;
    let bootstrap = read_hub_database_bootstrap_file(&home.join("bootstrap.yaml"))
        .map_err(|_| anyhow::anyhow!("could not read a valid bootstrap.yaml"))?;
    anyhow::ensure!(
        !bootstrap.is_some_and(|config| config.mode == RunMode::Node),
        "files migrate is hub-local only"
    );

    let claim = claim_pid_file(&home.join("gobby.pid"), Role::Maintenance)?.ok_or_else(|| {
        anyhow::anyhow!(
            "cannot migrate while the hub daemon or another maintenance campaign is running"
        )
    })?;
    let claim = MaintenanceClaim { _claim: claim };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // The Python CLI supplies no attachment-locator store when run directly.
    Ok(runtime.block_on(migration::migrate(&home, &claim, None))?)
}

fn pretty_report(report: &MigrationReport) -> anyhow::Result<String> {
    let pretty = serde_json::to_string_pretty(&report.to_json())?;
    // After serialization, DEL and non-ASCII characters can only occur inside strings.
    // Escape them as Python's json.dumps(indent=2) does.
    let mut ascii = String::with_capacity(pretty.len());
    for character in pretty.chars() {
        if character < '\u{7f}' {
            ascii.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                write!(ascii, "\\u{unit:04x}")?;
            }
        }
    }
    Ok(ascii)
}
