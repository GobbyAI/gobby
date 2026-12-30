//! `gdaemon ui`: the parts of the `gobby ui` verbs that need the hub.

use super::Caller;
use crate::logging;

#[derive(Debug, clap::Args)]
pub struct Options {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Serve the web UI on this node's tailnet, and record the choice.
    Expose {
        #[arg(long, default_value_t = 443)]
        port: u16,
    },
    /// Remove the recorded web UI route.
    Unexpose {
        /// Record the removal without a change to Tailscale.
        #[arg(long)]
        forget: bool,
    },
    /// Serve only /mcp on this node, and record the choice.
    McpExpose {
        #[arg(long, default_value_t = 443)]
        port: u16,
        /// Publish the route on the public internet.
        #[arg(long)]
        funnel: bool,
    },
    /// Remove the recorded /mcp route.
    McpUnexpose {
        /// Record the removal without a change to Tailscale.
        #[arg(long)]
        forget: bool,
    },
    /// Print the web UI settings as JSON.
    Settings,
    /// Print the state of both recorded routes.
    ExposureStatus,
}

pub fn run(options: Options, _caller: Caller) -> i32 {
    logging::raw_stderr(&format!("not implemented: {:?}", options.action));
    1
}
