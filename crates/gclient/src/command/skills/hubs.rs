//! Skill hub reads and compare-and-set configuration writes.

use std::fmt::Write;

use gobby_core::config::encode_dynamic_segment;
use reqwest::Method;
use serde_json::{json, Map, Value};

use super::{pretty_json, stdout};
use crate::command::click::{Arguments, Click, ValueOption};
use crate::command::config::{is_commit_receipt, revision_conflict, VALUES};
use crate::command::operator::{
    escape_terminal_text, status_error, OperatorClient, OperatorOutput,
};
use crate::command::rollback::python_repr;

const HUBS: &[&str] = &["api", "skills", "hubs"];
const SEARCH_ROUTE: &[&str] = &["api", "skills", "hubs", "search"];
const GROUP: Click<'_> = Click {
    command: "skills hub",
    usage: "Usage: gobby skills hub [OPTIONS] COMMAND [ARGS]...\n",
};
const LIST: Click<'_> = Click {
    command: "skills hub list",
    usage: "Usage: gobby skills hub list [OPTIONS]\n",
};
const ADD: Click<'_> = Click {
    command: "skills hub add",
    usage: "Usage: gobby skills hub add [OPTIONS] NAME\n",
};
const SEARCH: Click<'_> = Click {
    command: "skills search",
    usage: "Usage: gobby skills search [OPTIONS] QUERY\n",
};
const GROUP_HELP: &str = concat!(
    "\n  Manage skill hubs (registries).\n",
    "\nOptions:\n  --help  Show this message and exit.\n",
    "\nCommands:\n  add   Add a new skill hub.\n  list  List configured skill hubs.\n",
);
const ADD_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--type",
        short: None,
    },
    ValueOption {
        long: "--url",
        short: None,
    },
    ValueOption {
        long: "--repo",
        short: None,
    },
    ValueOption {
        long: "--branch",
        short: None,
    },
    ValueOption {
        long: "--auth-key",
        short: None,
    },
];

pub(super) async fn run(args: &[String], client: &OperatorClient) -> OperatorOutput {
    let (command, rest) = match GROUP.subcommand(args, GROUP_HELP) {
        Ok(command) => command,
        Err(output) => return output,
    };
    let output = match command {
        "list" => list(rest, client).await,
        "add" => add(rest, client).await,
        _ => return GROUP.unknown_command(command),
    };
    output.unwrap_or_else(|error| error)
}

async fn list(args: &[String], client: &OperatorClient) -> Result<OperatorOutput, OperatorOutput> {
    let parsed = LIST.parse(args, &["--json"], &[])?;
    if parsed.has("--help") {
        return Ok(LIST.help(concat!(
            "\n  List configured skill hubs.\n\n  Requires daemon to be running.\n",
            "\nOptions:\n  --json  Output as JSON\n  --help  Show this message and exit.\n",
        )));
    }
    LIST.exact_positions(&parsed.positions, &[])?;
    let body = get(client, HUBS, &[]).await?;
    let hubs = array(&body, "hubs")?;
    if parsed.has("--json") {
        let items: Vec<_> = hubs
            .iter()
            .map(|hub| {
                let mut public = json!({
                    "name": hub["name"],
                    "type": hub["type"],
                    "base_url": hub["base_url"],
                    "auth_required": hub["auth_required"],
                });
                if let Some(name) = hub.get("auth_key_name") {
                    public["auth_key_name"] = name.clone();
                }
                public["auth_configured"] = hub["auth_configured"].clone();
                public
            })
            .collect();
        return json_output(&items);
    }
    if hubs.is_empty() {
        return Ok(stdout(
            concat!(
                "No hubs configured.\n\n",
                "To add hubs, use: gobby skills hub add <name> --type <type>\n",
            )
            .into(),
        ));
    }
    let mut output = String::from("Configured hubs:\n\n");
    for hub in hubs {
        let name = escape_terminal_text(hub["name"].as_str().unwrap_or("unknown"));
        let kind = escape_terminal_text(hub["type"].as_str().unwrap_or("unknown"));
        let _ = write!(output, "  {name} [{kind}]");
        if let Some(url) = hub["base_url"].as_str().filter(|url| !url.is_empty()) {
            let _ = write!(output, " ({})", escape_terminal_text(url));
        }
        output.push('\n');
    }
    Ok(stdout(output))
}

pub(super) async fn search(args: &[String], client: &OperatorClient) -> OperatorOutput {
    search_results(args, client)
        .await
        .unwrap_or_else(|error| error)
}

async fn search_results(
    args: &[String],
    client: &OperatorClient,
) -> Result<OperatorOutput, OperatorOutput> {
    let options = [
        ValueOption {
            long: "--hub",
            short: Some("-h"),
        },
        ValueOption {
            long: "--limit",
            short: Some("-n"),
        },
    ];
    let parsed = SEARCH.parse(args, &["--json"], &options)?;
    if parsed.has("--help") {
        return Ok(SEARCH.help(concat!(
            "\n  Search for skills across configured hubs.\n",
            "\n  QUERY is the search term (e.g., 'commit message', 'code review').\n",
            "\n  Use --hub to search only in a specific hub.\n\n  Requires daemon to be running.\n",
            "\nOptions:\n  -h, --hub TEXT       Search only in specific hub\n",
            "  -n, --limit INTEGER  Maximum results to show\n",
            "  --json               Output as JSON\n  --help               Show this message and exit.\n",
        )));
    }
    SEARCH.exact_positions(&parsed.positions, &["QUERY"])?;
    let limit = parsed.value("--limit").unwrap_or("20");
    let limit = limit
        .trim()
        .parse::<i64>()
        .map_err(|_| {
            SEARCH.usage_error(&format!(
                "Invalid value for '--limit' / '-n': {} is not a valid integer.",
                python_repr(limit)
            ))
        })?
        .to_string();
    let query = parsed.positions[0].trim();
    if query.is_empty() {
        return Err(failure("Error: Query is required and cannot be empty"));
    }
    let mut params = vec![("q", query), ("limit", limit.as_str())];
    if let Some(hub) = parsed.value("--hub").filter(|hub| !hub.is_empty()) {
        params.push(("hub_name", hub));
    }
    let body = get(client, SEARCH_ROUTE, &params).await?;
    let results = array(&body, "results")?;
    if parsed.has("--json") {
        let items: Vec<_> = results
            .iter()
            .map(|skill| {
                json!({
                    "slug": skill["slug"], "display_name": skill["display_name"],
                    "description": skill["description"], "hub_name": skill["hub_name"],
                    "version": skill["version"], "score": skill["score"],
                })
            })
            .collect();
        return json_output(&items);
    }
    if results.is_empty() {
        return Ok(stdout("No skills found matching your query.\n".into()));
    }
    let mut output = format!("Found {} skill(s):\n\n", results.len());
    for skill in results {
        let hub = escape_terminal_text(skill["hub_name"].as_str().unwrap_or("unknown"));
        let slug = skill["slug"].as_str().unwrap_or("unknown");
        let name = escape_terminal_text(skill["display_name"].as_str().unwrap_or(slug));
        let desc: String = skill["description"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(60)
            .collect();
        let _ = writeln!(output, "  [{hub}] {name}");
        if !desc.is_empty() {
            let _ = writeln!(output, "          {}", escape_terminal_text(&desc));
        }
        let _ = writeln!(
            output,
            "          Install: gobby skills install {hub}:{}\n",
            escape_terminal_text(slug)
        );
    }
    Ok(stdout(output))
}

async fn add(args: &[String], client: &OperatorClient) -> Result<OperatorOutput, OperatorOutput> {
    let parsed = ADD.parse(args, &[], ADD_OPTIONS)?;
    if parsed.has("--help") {
        return Ok(ADD.help(concat!(
            "\n  Add a new skill hub.\n",
            "\n  NAME is the hub name (e.g., 'my-skills', 'company-hub').\n",
            "\n  Hub types: - clawdhub: ClawdHub CLI-based hub - skillsmp: SkillsMP\n",
            "  marketplace (requires --url, optional --auth-key) - github: GitHub\n",
            "  repository collection (requires --repo) - claude-plugins: Claude Plugins\n",
            "  directory (requires --url)\n",
            "\n  Examples: gobby skills hub add my-skillsmp --type skillsmp --url\n",
            "  https://skillsmp.com/api/v1 gobby skills hub add company-skills --type github\n",
            "  --repo myorg/skills\n",
            "\nOptions:\n  --type TEXT      Hub type (clawdhub, skillsmp, github, claude-plugins)\n",
            "                   [required]\n",
            "  --url TEXT       Base URL for skillsmp/claude-plugins type\n",
            "  --repo TEXT      GitHub repo (owner/repo) for github type\n",
            "  --branch TEXT    Branch for github type (default: main)\n",
            "  --auth-key TEXT  Environment variable name for auth key\n",
            "  --help           Show this message and exit.\n",
        )));
    }
    ADD.exact_positions(&parsed.positions, &["NAME"])?;
    let kind = parsed
        .value("--type")
        .ok_or_else(|| ADD.usage_error("Missing option '--type'."))?;
    validate_options(kind, &parsed)?;
    let name = parsed.positions[0];
    let segment =
        encode_dynamic_segment(name).map_err(|_| failure("Error: Hub name cannot be empty"))?;
    let prefix = format!("skills.hubs.{segment}");
    let stored_type = if kind == "github" {
        "github-collection"
    } else {
        kind
    };
    let mut values = Map::from_iter([(format!("{prefix}.type"), json!(stored_type))]);
    for (option, field) in [
        ("--url", "base_url"),
        ("--repo", "repo"),
        ("--branch", "branch"),
        ("--auth-key", "auth_key_name"),
    ] {
        if let Some(value) = parsed.value(option).filter(|value| !value.is_empty()) {
            values.insert(format!("{prefix}.{field}"), json!(value));
        }
    }
    add_config(client, name, &segment, &values).await?;
    Ok(stdout(format!(
        "Added hub: {} [{kind}]\n\nRestart the daemon for changes to take effect: gobby restart\n",
        escape_terminal_text(name)
    )))
}

fn validate_options(kind: &str, args: &Arguments<'_>) -> Result<(), OperatorOutput> {
    match kind {
        "skillsmp" | "claude-plugins" if args.value("--url").is_none_or(str::is_empty) => {
            Err(failure(&format!("Error: --url is required for {kind} type")))
        }
        "github" if args.value("--repo").is_none_or(str::is_empty) => {
            Err(failure("Error: --repo is required for github type"))
        }
        "clawdhub" | "skillsmp" | "claude-plugins" | "github" => Ok(()),
        _ => Err(failure(&format!(
            "Error: Invalid hub type '{kind}'. Must be one of: clawdhub, skillsmp, github, claude-plugins"
        ))),
    }
}

async fn add_config(
    client: &OperatorClient,
    name: &str,
    segment: &str,
    values: &Map<String, Value>,
) -> Result<(), OperatorOutput> {
    for _ in 0..2 {
        let snapshot = get(client, VALUES, &[]).await?;
        let revision = snapshot["revision"]
            .as_u64()
            .ok_or_else(|| failure("Error: Failed to read hub config revision"))?;
        let desired = &snapshot["desired"];
        let skills = &desired["skills"];
        let hubs = &skills["hubs"];
        if !(desired.is_object()
            && (skills.is_null() || skills.is_object())
            && (hubs.is_null() || hubs.is_object()))
        {
            return Err(failure("Error: Invalid hub config snapshot"));
        }
        if !hubs[segment]["type"].is_null() {
            return Err(failure(&format!(
                "Error: Hub '{name}' already exists. Choose another name, or update skills.hubs.{name} through configuration."
            )));
        }
        let patch = json!({"expected_revision": revision, "values": values});
        let reply = client
            .request(Method::PATCH, VALUES, &[], None, Some(&patch))
            .await
            .map_err(|_| {
                failure("Error: Hub config write outcome unknown. Re-read before retrying.")
            })?;
        if revision_conflict(&reply) {
            continue;
        }
        if reply.status.is_server_error()
            || (reply.status.is_success() && !reply.body.as_ref().is_some_and(is_commit_receipt))
        {
            return Err(failure(
                "Error: Hub config write outcome unknown. Re-read before retrying.",
            ));
        }
        if !reply.status.is_success() {
            return Err(failure(&format!(
                "Error: Failed to save hub config: {}",
                status_error(reply.status)
            )));
        }
        return Ok(());
    }
    Err(failure(
        "Error: Configuration changed concurrently while writing. Re-run the command.",
    ))
}

async fn get(
    client: &OperatorClient,
    path: &[&str],
    query: &[(&str, &str)],
) -> Result<Value, OperatorOutput> {
    let reply = client
        .request(Method::GET, path, query, None, None)
        .await
        .map_err(|_| failure("Error: Could not reach the daemon. Start with: gobby start"))?;
    if !reply.status.is_success() {
        return Err(failure(&format!("Error: {}", status_error(reply.status))));
    }
    reply
        .body
        .ok_or_else(|| failure("Error: Invalid daemon response"))
}

fn array<'a>(body: &'a Value, key: &str) -> Result<&'a [Value], OperatorOutput> {
    body[key]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| failure("Error: Invalid skill hub response"))
}

fn json_output(items: &[Value]) -> Result<OperatorOutput, OperatorOutput> {
    let json = pretty_json(&items).map_err(OperatorOutput::from_error)?;
    Ok(stdout(format!("{json}\n")))
}

fn failure(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("{}\n", escape_terminal_text(message)),
        ..OperatorOutput::default()
    }
}
