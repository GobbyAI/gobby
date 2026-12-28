//! Dormant native Web UI commands.

use gobby_core::bootstrap::is_loopback_host;
use reqwest::{Method, StatusCode, Url};
use serde_json::Value;

use super::click::Click;
use super::operator::{escape_terminal_text, OperatorClient, OperatorOutput};
use super::operator_dispatch::OperatorContext;

const UI: Click<'static> = Click {
    command: "ui",
    usage: "Usage: gobby ui [OPTIONS] COMMAND [ARGS]...\n",
};
const SIGN_IN: Click<'static> = Click {
    command: "ui sign-in-link",
    usage: "Usage: gobby ui sign-in-link [OPTIONS]\n",
};
const UI_HELP: &str = concat!(
    "\n  Web UI management and development commands.\n\n",
    "Options:\n  --help  Show this message and exit.\n\n",
    "Commands:\n",
    "  build         Build the web UI for production.\n",
    "  dev           Start the web UI development server with hot-reload...\n",
    "  expose        Expose the web UI to this machine's Tailscale network and...\n",
    "  install-deps  Install web UI dependencies.\n",
    "  mcp-expose    Expose only the /mcp route on this node, optionally over...\n",
    "  mcp-unexpose  Remove Gobby's recorded /mcp Tailscale handler.\n",
    "  restart       Restart the web UI server.\n",
    "  sign-in-link  Print a one-time loopback browser sign-in URL (valid for...\n",
    "  start         Start the web UI server.\n",
    "  status        Show web UI server status.\n",
    "  stop          Stop the web UI server.\n",
    "  unexpose      Remove Gobby's recorded Web UI Tailscale handler.\n",
);
const SIGN_IN_HELP: &str =
    "\n  Print a one-time loopback browser sign-in URL (valid for 120 seconds).\n\n\
Options:\n  --help  Show this message and exit.\n";
const REFUSAL: &str = "Error: Sign-in link refused; use an operator or live managed credential\n";

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let (name, rest) = match UI.subcommand(arguments, UI_HELP) {
        Ok(command) => command,
        Err(output) => return output,
    };
    match name {
        "sign-in-link" => sign_in(rest, context).await,
        "build" | "dev" | "expose" | "install-deps" | "mcp-expose" | "mcp-unexpose" | "restart"
        | "start" | "status" | "stop" | "unexpose" => OperatorOutput {
            exit: 1,
            stderr: format!("Error: Command '{name}' is not available in gclient.\n"),
            ..OperatorOutput::default()
        },
        _ => UI.unknown_command(name),
    }
}

async fn sign_in(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let parsed = match SIGN_IN.parse(arguments, &[], &[]) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return SIGN_IN.help(SIGN_IN_HELP);
    }
    if let Err(output) = SIGN_IN.exact_positions(&parsed.positions, &[]) {
        return output;
    }
    match mint_link(context).await {
        Some(link) => OperatorOutput {
            stdout: format!("{link}\n"),
            ..OperatorOutput::default()
        },
        None => OperatorOutput {
            exit: 1,
            stderr: REFUSAL.to_owned(),
            ..OperatorOutput::default()
        },
    }
}

async fn mint_link(context: &OperatorContext) -> Option<String> {
    let daemon_url = context.daemon_url().ok()?;
    let client = OperatorClient::for_browser_sign_in(
        &daemon_url,
        &context.gobby_home.join("bootstrap.yaml"),
    )
    .ok()?;
    let reply = client
        .request(
            Method::POST,
            &["api", "auth", "sign-in-link"],
            &[],
            None,
            None,
        )
        .await
        .ok()?;
    if reply.status != StatusCode::OK {
        return None;
    }
    let body = reply.body?;
    let link = body.get("url").and_then(Value::as_str)?;
    let url = Url::parse(link).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(is_loopback_host)
        && url.username().is_empty()
        && url.password().is_none()
        && link.trim() == link
        && escape_terminal_text(link) == link)
        .then(|| link.to_owned())
}
