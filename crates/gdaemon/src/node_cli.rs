use anyhow::Result;
use clap::Subcommand;
use gobby_daemon::node_commands::CONTRACT_VERSION;

#[derive(Debug, Subcommand)]
pub(crate) enum NodeCommand {
    /// Print the daemon release version and node protocol contract.
    ReleaseInfo {
        #[arg(long)]
        json: bool,
    },
}

pub(crate) fn run(command: NodeCommand) -> Result<()> {
    match command {
        NodeCommand::ReleaseInfo { json } => {
            let release = env!("CARGO_PKG_VERSION");
            if json {
                let info = serde_json::json!({"release": release, "contract": CONTRACT_VERSION});
                println!("{info}");
            } else {
                println!("gdaemon {release}, node contract {CONTRACT_VERSION}");
            }
            Ok(())
        }
    }
}
