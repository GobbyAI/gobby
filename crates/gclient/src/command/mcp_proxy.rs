//! Dormant operator mcp-proxy read verbs, as `gobby mcp-proxy` prints them
//! (`src/gobby/cli/mcp_proxy.py` and `src/gobby/cli/mcp_proxy_templates.py`).

use std::fmt::Write as _;
use std::path::Path;

use reqwest::{Method, StatusCode};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::operator::{
    escape_terminal_text, status_error, OperatorClient, OperatorOutput, OperatorReply,
};
use super::option_suggestion::no_such_option;
use super::CommandError;

#[cfg(test)]
#[path = "../../tests/mcp_proxy_verb.rs"]
mod tests;

const GROUP_USAGE: &str = "Usage: gobby mcp-proxy [OPTIONS] COMMAND [ARGS]...\n";
const GROUP_HELP: &str = "
  Manage MCP proxy servers and tools.

Options:
  --help  Show this message and exit.

Commands:
  add-server       Add a new MCP server configuration.
  auth             Sign in to an HTTP/SSE MCP server in your browser.
  call-tool        Execute a tool on an MCP server.
  get-schema       Get full schema for a specific tool.
  import-server    Import MCP server(s) from various sources.
  list-servers     List all configured MCP servers.
  list-templates   List MCP server templates visible to this project.
  list-tools       List tools from MCP servers.
  oauth-shape      Print which stored OAuth fields exist, as types, never...
  recommend-tools  Get AI-powered tool recommendations for a task.
  refresh          Refresh MCP tools - detect schema changes and re-index.
  remove-server    Remove an MCP server configuration.
  search-tools     Search for tools using semantic similarity.
  show-template    Print one template's parameter contract.
  status           Show MCP proxy status and health.
";
const OUTSIDE_PROJECT: &str =
    "not inside a registered Gobby project; pass --global for a machine-wide instance";
/// Python cuts a tool's brief to this many characters.
const BRIEF_CHARACTERS: usize = 60;

#[derive(Clone, Copy)]
enum Kind {
    ListServers,
    ListTools,
    GetSchema,
    Status,
    ListTemplates,
    ShowTemplate,
}

/// One subcommand's Click contract.
struct Verb {
    name: &'static str,
    kind: Kind,
    synopsis: &'static str,
    /// The help text after the usage line.
    help: &'static str,
    switches: &'static [&'static str],
    /// Whether `--server` (and `-s`) takes a value.
    server: bool,
    arguments: &'static [&'static str],
}

const VERBS: &[Verb] = &[
    Verb {
        name: "list-servers",
        kind: Kind::ListServers,
        synopsis: "[OPTIONS]",
        help: "
  List all configured MCP servers.

Options:
  --json  Output as JSON
  --help  Show this message and exit.
",
        switches: &["--json"],
        server: false,
        arguments: &[],
    },
    Verb {
        name: "list-tools",
        kind: Kind::ListTools,
        synopsis: "[OPTIONS]",
        help: "
  List tools from MCP servers.

Options:
  -s, --server TEXT  Filter by server name
  --json             Output as JSON
  --help             Show this message and exit.
",
        switches: &["--json"],
        server: true,
        arguments: &[],
    },
    // Python's help adds an examples paragraph that names third-party servers.
    Verb {
        name: "get-schema",
        kind: Kind::GetSchema,
        synopsis: "[OPTIONS] SERVER_NAME TOOL_NAME",
        help: "
  Get full schema for a specific tool.

Options:
  --help  Show this message and exit.
",
        switches: &[],
        server: false,
        arguments: &["SERVER_NAME", "TOOL_NAME"],
    },
    Verb {
        name: "status",
        kind: Kind::Status,
        synopsis: "[OPTIONS]",
        help: "
  Show MCP proxy status and health.

Options:
  --json  Output as JSON
  --help  Show this message and exit.
",
        switches: &["--json"],
        server: false,
        arguments: &[],
    },
    Verb {
        name: "list-templates",
        kind: Kind::ListTemplates,
        synopsis: "[OPTIONS]",
        help: "
  List MCP server templates visible to this project.

Options:
  --global  List global templates
  --json    Output as JSON
  --help    Show this message and exit.
",
        switches: &["--global", "--json"],
        server: false,
        arguments: &[],
    },
    Verb {
        name: "show-template",
        kind: Kind::ShowTemplate,
        synopsis: "[OPTIONS] NAME",
        help: "
  Print one template's parameter contract.

Options:
  --global  Look up a global template
  --help    Show this message and exit.
",
        switches: &["--global"],
        server: false,
        arguments: &["NAME"],
    },
];

/// A parsed subcommand: its switches, its last `--server` value and its arguments.
#[derive(Default)]
struct Call<'a> {
    switches: Vec<&'a str>,
    server: Option<&'a str>,
    positions: Vec<&'a str>,
}

impl Call<'_> {
    fn has(&self, switch: &str) -> bool {
        self.switches.contains(&switch)
    }
}

impl Verb {
    fn usage(&self) -> String {
        format!("Usage: gobby mcp-proxy {} {}\n", self.name, self.synopsis)
    }

    fn usage_error(&self, message: &str) -> OperatorOutput {
        usage_error(&self.usage(), &format!(" {}", self.name), message)
    }

    /// Parse as Click does: an unknown option refuses before `--help` prints, and `--help`
    /// prints before missing or extra arguments are refused. The error side is a finished
    /// output.
    fn parse<'a>(&self, arguments: &'a [String]) -> Result<Call<'a>, OperatorOutput> {
        let mut call = Call::default();
        let mut help = false;
        let mut words = arguments.iter().map(String::as_str);
        while let Some(word) = words.next() {
            if word == "--" {
                call.positions.extend(words.by_ref());
                break;
            }
            if word == "-" || !word.starts_with('-') {
                call.positions.push(word);
                continue;
            }
            let attached_short = word
                .strip_prefix("-s")
                .filter(|value| self.server && !value.is_empty() && !word.starts_with("--"));
            let (name, attached) = match (word.split_once('='), attached_short) {
                (_, Some(value)) => ("-s", Some(value)),
                (Some((name, value)), None) if name.starts_with("--") => (name, Some(value)),
                _ if word.starts_with("--") => (word, None),
                // Click reports a short cluster by its first letter.
                _ => (
                    word.char_indices()
                        .nth(2)
                        .map_or(word, |(end, _)| &word[..end]),
                    None,
                ),
            };
            if self.server && matches!(name, "--server" | "-s") {
                let value = attached
                    .or_else(|| words.next())
                    .ok_or_else(|| option_value_error(name, "requires an argument"))?;
                call.server = Some(value);
            } else if name == "--help" || self.switches.contains(&name) {
                if attached.is_some() {
                    return Err(option_value_error(name, "does not take a value"));
                }
                if name == "--help" {
                    help = true;
                } else {
                    call.switches.push(name);
                }
            } else {
                let server = self.server.then_some("--server");
                let long_options: Vec<&str> = std::iter::once("--help")
                    .chain(self.switches.iter().copied())
                    .chain(server)
                    .collect();
                return Err(self.usage_error(&no_such_option(name, &long_options)));
            }
        }
        if help {
            return Err(printed(format!("{}{}", self.usage(), self.help)));
        }
        if let Some(missing) = self.arguments.get(call.positions.len()) {
            return Err(self.usage_error(&format!("Missing argument '{missing}'.")));
        }
        let extra = &call.positions[self.arguments.len()..];
        if !extra.is_empty() {
            let noun = if extra.len() == 1 {
                "argument"
            } else {
                "arguments"
            };
            return Err(self.usage_error(&format!(
                "Got unexpected extra {noun} ({})",
                extra.join(" ")
            )));
        }
        Ok(call)
    }
}

/// Run the words after `mcp-proxy`. `cwd` locates the project marker.
pub async fn run(arguments: &[String], cwd: &Path, client: &OperatorClient) -> OperatorOutput {
    dispatch(arguments, cwd, client)
        .await
        .unwrap_or_else(|output| output)
}

/// The error side is a finished output: help, a usage error or a failed request.
async fn dispatch(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, OperatorOutput> {
    let Some((word, rest)) = arguments.split_first() else {
        return Err(OperatorOutput {
            exit: 2,
            stderr: format!("{GROUP_USAGE}{GROUP_HELP}"),
            ..OperatorOutput::default()
        });
    };
    let verb = match word.as_str() {
        "--help" => return Ok(printed(format!("{GROUP_USAGE}{GROUP_HELP}"))),
        option if option.starts_with('-') && option != "-" => {
            let name = if option.starts_with("--") {
                option.split_once('=').map_or(option, |(name, _)| name)
            } else {
                option
                    .char_indices()
                    .nth(2)
                    .map_or(option, |(end, _)| &option[..end])
            };
            if name == "--help" {
                return Err(option_value_error(name, "does not take a value"));
            }
            return Err(usage_error(
                GROUP_USAGE,
                "",
                &no_such_option(name, &["--help"]),
            ));
        }
        name => VERBS
            .iter()
            .find(|verb| verb.name == name)
            .ok_or_else(|| usage_error(GROUP_USAGE, "", &format!("No such command '{name}'.")))?,
    };
    let call = verb.parse(rest)?;
    let json = call.has("--json");
    let global = call.has("--global");
    let result = match verb.kind {
        Kind::ListServers => list_servers(cwd, client, json).await,
        Kind::ListTools => list_tools(cwd, client, call.server, json).await,
        Kind::GetSchema => get_schema(cwd, client, call.positions[0], call.positions[1]).await,
        Kind::Status => status(client, json).await,
        Kind::ListTemplates => list_templates(cwd, client, global, json).await,
        Kind::ShowTemplate => show_template(cwd, client, global, call.positions[0]).await,
    };
    result.map_err(failure)
}

async fn list_servers(
    cwd: &Path,
    client: &OperatorClient,
    json: bool,
) -> Result<OperatorOutput, CommandError> {
    let project = cwd_project(cwd, client).await?;
    let query: Vec<(&str, &str)> = project
        .as_deref()
        .map(|id| ("project_id", id))
        .into_iter()
        .collect();
    let result = get(client, &["api", "mcp", "servers"], &query).await?;
    if json {
        return OperatorOutput::json(&result);
    }
    let servers = items(result.get("servers"));
    if servers.is_empty() {
        return Ok(printed("No MCP servers configured.\n".to_owned()));
    }
    let mut stdout = format!(
        "MCP Servers ({}/{} connected):\nNAME  SCOPE  TEMPLATE  STATE\n",
        shown(result.get("connected"), "0"),
        shown(result.get("total"), "0"),
    );
    for server in servers {
        let _ = writeln!(
            stdout,
            "{}  {}  {}  {}",
            shown(server.get("name"), ""),
            shown(server.get("scope"), ""),
            shown(server.get("template"), ""),
            shown(server.get("state"), "unknown"),
        );
    }
    Ok(printed(stdout))
}

async fn list_tools(
    cwd: &Path,
    client: &OperatorClient,
    server: Option<&str>,
    json: bool,
) -> Result<OperatorOutput, CommandError> {
    let project = cwd_project(cwd, client).await?;
    let mut query = Vec::new();
    if let Some(server) = server.filter(|server| !server.is_empty()) {
        query.push(("server_filter", server));
    }
    if let Some(project) = project.as_deref() {
        query.push(("project_id", project));
    }
    let result = get(client, &["api", "mcp", "tools"], &query).await?;
    if json {
        return OperatorOutput::json(&result);
    }
    let Some(by_server) = result
        .get("tools")
        .and_then(Value::as_object)
        .filter(|tools| !tools.is_empty())
    else {
        return Ok(printed("No tools available.\n".to_owned()));
    };
    let mut stdout = String::new();
    for (name, tools) in by_server {
        let _ = writeln!(stdout, "\n{}:", escape_terminal_text(name));
        let tools = items(Some(tools));
        if tools.is_empty() {
            stdout.push_str("  (no tools)\n");
            continue;
        }
        for tool in tools {
            let _ = writeln!(stdout, "  • {}", shown(tool.get("name"), "unknown"));
            let brief = match tool.get("brief") {
                Some(brief) => text(Some(brief), ""),
                None => text(tool.get("description"), ""),
            };
            let brief: String = brief.chars().take(BRIEF_CHARACTERS).collect();
            if !brief.is_empty() {
                let _ = writeln!(stdout, "    {}", escape_terminal_text(&brief));
            }
        }
    }
    Ok(printed(stdout))
}

async fn get_schema(
    cwd: &Path,
    client: &OperatorClient,
    server: &str,
    tool: &str,
) -> Result<OperatorOutput, CommandError> {
    let mut body = Map::new();
    body.insert("server_name".to_owned(), Value::from(server));
    body.insert("tool_name".to_owned(), Value::from(tool));
    if let Some(project) = cwd_project(cwd, client).await? {
        body.insert("project_id".to_owned(), Value::from(project));
    }
    let reply = client
        .request(
            Method::POST,
            &["api", "mcp", "tools", "schema"],
            &[],
            None,
            Some(&Value::Object(body)),
        )
        .await?;
    OperatorOutput::json(&reply_body(reply)?)
}

async fn status(client: &OperatorClient, json: bool) -> Result<OperatorOutput, CommandError> {
    let result = get(client, &["api", "mcp", "status"], &[]).await?;
    if json {
        return OperatorOutput::json(&result);
    }
    let mut stdout = format!(
        "MCP Proxy Status:\n  Servers: {}\n  Connected: {}\n  Tools cached: {}\n",
        shown(result.get("total_servers"), "0"),
        shown(result.get("connected_servers"), "0"),
        shown(result.get("cached_tools"), "0"),
    );
    if let Some(health) = result
        .get("server_health")
        .and_then(Value::as_object)
        .filter(|health| !health.is_empty())
    {
        stdout.push_str("\nServer Health:\n");
        for (name, info) in health {
            let state = text(info.get("state"), "unknown");
            let icon = if state == "connected" { '●' } else { '○' };
            let _ = write!(
                stdout,
                "  {icon} {}: {} ({})",
                escape_terminal_text(name),
                escape_terminal_text(&state),
                shown(info.get("health"), "unknown"),
            );
            let failures = info.get("failures");
            if failures
                .and_then(Value::as_f64)
                .is_some_and(|count| count > 0.0)
            {
                let _ = write!(stdout, " - {} failures", shown(failures, "0"));
            }
            stdout.push('\n');
        }
    }
    Ok(printed(stdout))
}

async fn list_templates(
    cwd: &Path,
    client: &OperatorClient,
    global: bool,
    json: bool,
) -> Result<OperatorOutput, CommandError> {
    let result = templates(cwd, client, global).await?;
    if json {
        return OperatorOutput::json(&result);
    }
    let templates = items(result.get("templates"));
    if templates.is_empty() {
        return Ok(printed("No MCP templates visible.\n".to_owned()));
    }
    let mut stdout = String::new();
    for template in templates {
        let _ = writeln!(
            stdout,
            "{}  {}  {}",
            shown(template.get("name"), ""),
            shown(template.get("scope"), ""),
            shown(template.get("owner"), ""),
        );
    }
    Ok(printed(stdout))
}

async fn show_template(
    cwd: &Path,
    client: &OperatorClient,
    global: bool,
    name: &str,
) -> Result<OperatorOutput, CommandError> {
    let result = templates(cwd, client, global).await?;
    let Some(template) = items(result.get("templates"))
        .iter()
        .find(|template| template.get("name").and_then(Value::as_str) == Some(name))
    else {
        return Err(CommandError {
            code: 1,
            message: format!("template '{}' not found", escape_terminal_text(name)),
        });
    };
    let mut output = OperatorOutput::json(template)?;
    for parameter in items(template.get("params")) {
        let _ = writeln!(output.stdout, "{}", shown(parameter.get("name"), ""));
    }
    Ok(output)
}

/// The templates visible in the global scope, or in the working directory's registered project.
async fn templates(
    cwd: &Path,
    client: &OperatorClient,
    global: bool,
) -> Result<Value, CommandError> {
    if global {
        return get(client, &["api", "mcp", "templates"], &[("scope", "global")]).await;
    }
    let project = cwd_project(cwd, client)
        .await?
        .ok_or_else(|| CommandError {
            code: 1,
            message: OUTSIDE_PROJECT.to_owned(),
        })?;
    get(
        client,
        &["api", "mcp", "templates"],
        &[("scope", "project"), ("project_id", &project)],
    )
    .await
}

/// The working directory's project, as Python's `registered_project_id` finds it: the `id` of
/// the nearest `.gobby/project.json`, kept only when the daemon has that project.
async fn cwd_project(cwd: &Path, client: &OperatorClient) -> Result<Option<String>, CommandError> {
    let Some(id) = marker_id(cwd) else {
        return Ok(None);
    };
    let reply = client
        .request(Method::GET, &["api", "projects", &id], &[], None, None)
        .await?;
    if reply.status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    reply_body(reply)?;
    Ok(Some(id))
}

/// The canonical project ID in the nearest `.gobby/project.json`. Python looks for no other
/// marker, so a `gcode.json` root does not stop the walk.
fn marker_id(cwd: &Path) -> Option<String> {
    let resolved = cwd.canonicalize().ok();
    let start = resolved.as_deref().unwrap_or(cwd);
    let marker = start
        .ancestors()
        .map(|directory| directory.join(".gobby").join("project.json"))
        .find(|marker| marker.exists())?;
    let marker: Value = serde_json::from_slice(&std::fs::read(marker).ok()?).ok()?;
    let id = Uuid::parse_str(marker.get("id")?.as_str()?).ok()?;
    Some(id.to_string())
}

async fn get(
    client: &OperatorClient,
    path: &[&str],
    query: &[(&str, &str)],
) -> Result<Value, CommandError> {
    let reply = client.request(Method::GET, path, query, None, None).await?;
    reply_body(reply)
}

/// Python's `call_mcp_api`: any reply but 200 is refused with its body. A 5xx is described by
/// its status alone, because its body can quote backend output.
fn reply_body(reply: OperatorReply) -> Result<Value, CommandError> {
    if reply.status.is_server_error() {
        return Err(CommandError {
            code: 1,
            message: status_error(reply.status),
        });
    }
    if reply.status != StatusCode::OK {
        let message = if reply.text.is_empty() {
            status_error(reply.status)
        } else {
            escape_terminal_text(&reply.text).into_owned()
        };
        return Err(CommandError { code: 1, message });
    }
    reply.into_json()
}

/// The list a reply field holds, or none.
fn items(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// A reply field as Python formats it, with `default` for a missing or null field.
fn text(value: Option<&Value>, default: &str) -> String {
    match value {
        None | Some(Value::Null) => default.to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// A reply field escaped for the terminal.
fn shown(value: Option<&Value>, default: &str) -> String {
    escape_terminal_text(&text(value, default)).into_owned()
}

fn printed(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

/// Python prints a failed request's message after `Error: ` and exits with its code.
fn failure(error: CommandError) -> OperatorOutput {
    OperatorOutput {
        exit: error.code,
        stderr: format!("Error: {}\n", error.message),
        ..OperatorOutput::default()
    }
}

/// Python prints these errors without the usage block.
fn option_value_error(option: &str, problem: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!("Error: Option '{option}' {problem}.\n"),
        ..OperatorOutput::default()
    }
}

/// The message may quote arguments, so it is escaped here.
fn usage_error(usage: &str, verb: &str, message: &str) -> OperatorOutput {
    let message = escape_terminal_text(message);
    OperatorOutput {
        exit: 2,
        stderr: format!(
            "{usage}Try 'gobby mcp-proxy{verb} --help' for help.\n\nError: {message}\n"
        ),
        ..OperatorOutput::default()
    }
}
