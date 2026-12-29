//! Dormant operator mcp-proxy verbs, as `gobby mcp-proxy` prints them
//! (`src/gobby/cli/mcp_proxy.py` and `src/gobby/cli/mcp_proxy_templates.py`).

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::click::{Arguments, Click, ValueOption};
use super::comms::Console;
use super::operator::{
    escape_terminal_text, status_error, OperatorClient, OperatorOutput, OperatorReply,
};
use super::operator_dispatch::OperatorContext;
use super::CommandError;

mod call;
mod discovery;
mod oauth;
mod registry;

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
// Python gives MCP operations that can connect to a server or fetch schemas 30 seconds.
const MCP_OPERATION_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum Kind {
    ListServers,
    ListTools,
    GetSchema,
    CallTool,
    Discovery(discovery::Kind),
    Status,
    ListTemplates,
    ShowTemplate,
    Auth,
    OAuthShape,
    ImportServer,
    RemoveServer,
}

/// One subcommand's Click contract.
struct Verb {
    name: &'static str,
    kind: Kind,
    synopsis: &'static str,
    /// The help text after the usage line.
    help: &'static str,
    switches: &'static [&'static str],
    /// Options that take a value.
    values: &'static [ValueOption],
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
        values: &[],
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
        values: &[ValueOption {
            long: "--server",
            short: Some("-s"),
        }],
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
        values: &[],
        arguments: &["SERVER_NAME", "TOOL_NAME"],
    },
    Verb {
        name: "call-tool",
        kind: Kind::CallTool,
        synopsis: "[OPTIONS] SERVER_NAME TOOL_NAME",
        help: "
  Execute a tool on an MCP server.

Options:
  -a, --arg TEXT        Tool argument in key=value format
  -j, --json-args TEXT  Tool arguments as JSON string
  --raw                 Output raw result without formatting
  --help                Show this message and exit.
",
        switches: &["--raw"],
        values: &[
            ValueOption {
                long: "--arg",
                short: Some("-a"),
            },
            ValueOption {
                long: "--json-args",
                short: Some("-j"),
            },
        ],
        arguments: &["SERVER_NAME", "TOOL_NAME"],
    },
    Verb {
        name: "search-tools",
        kind: Kind::Discovery(discovery::Kind::Search),
        synopsis: "[OPTIONS] QUERY",
        help: "
  Search for tools using semantic similarity.

  Examples:     gobby mcp-proxy search-tools \"query a database\"     gobby mcp-
  proxy search-tools \"search files\" --top-k 5

Options:
  -k, --top-k INTEGER         Max results to return
  -s, --min-similarity FLOAT  Min similarity threshold
  -S, --server TEXT           Filter by server name
  --json                      Output as JSON
  --help                      Show this message and exit.
",
        switches: &["--json"],
        values: &[
            discovery::TOP_K,
            ValueOption {
                long: "--min-similarity",
                short: Some("-s"),
            },
            ValueOption {
                long: "--server",
                short: Some("-S"),
            },
        ],
        arguments: &["QUERY"],
    },
    Verb {
        name: "recommend-tools",
        kind: Kind::Discovery(discovery::Kind::Recommend),
        synopsis: "[OPTIONS] TASK_DESCRIPTION",
        help: "
  Get AI-powered tool recommendations for a task.

  Examples:     gobby mcp-proxy recommend-tools \"I need to query a database\"
  gobby mcp-proxy recommend-tools \"Search for files\" --mode semantic     gobby
  mcp-proxy recommend-tools \"Search for documentation\" --agent my-agent

Options:
  -a, --agent TEXT                Agent ID for filtered recommendations
  -m, --mode [llm|semantic|hybrid]
                                  Search mode: llm (default), semantic, or
                                  hybrid
  -k, --top-k INTEGER             Max results (semantic/hybrid)
  --json                          Output as JSON
  --help                          Show this message and exit.
",
        switches: &["--json"],
        values: &[
            ValueOption {
                long: "--agent",
                short: Some("-a"),
            },
            ValueOption {
                long: "--mode",
                short: Some("-m"),
            },
            discovery::TOP_K,
        ],
        arguments: &["TASK_DESCRIPTION"],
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
        values: &[],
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
        values: &[],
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
        values: &[],
        arguments: &["NAME"],
    },
    Verb {
        name: "auth",
        kind: Kind::Auth,
        synopsis: "[OPTIONS] NAME",
        help: "
  Sign in to an HTTP/SSE MCP server in your browser.

Options:
  --global               Authorize a machine-wide instance
  --timeout FLOAT RANGE  [default: 300; x>=1]
  --help                 Show this message and exit.
",
        switches: &["--global"],
        values: &[ValueOption {
            long: "--timeout",
            short: None,
        }],
        arguments: &["NAME"],
    },
    Verb {
        name: "oauth-shape",
        kind: Kind::OAuthShape,
        synopsis: "[OPTIONS] NAME",
        help: "
  Print which stored OAuth fields exist, as types, never as values.

Options:
  --global  Inspect a machine-wide instance
  --help    Show this message and exit.
",
        switches: &["--global"],
        values: &[],
        arguments: &["NAME"],
    },
    Verb {
        name: "import-server",
        kind: Kind::ImportServer,
        synopsis: "[OPTIONS]",
        help: "
  Import MCP server(s) from various sources.

  Examples:     gobby mcp-proxy import-server --from-project my-other-project
  gobby mcp-proxy import-server --from-project prod -s context7 -s exa
  gobby mcp-proxy import-server --github https://github.com/user/mcp-server
  gobby mcp-proxy import-server --query \"supabase mcp server\"

Options:
  -p, --from-project TEXT  Import from another Gobby project
  -g, --github TEXT        Import from GitHub repository URL
  -q, --query TEXT         Search for MCP server by name/description
  -s, --server TEXT        Specific servers to import
  --json                   Output as JSON
  --global                 Import as machine-wide (global) server instances
  --help                   Show this message and exit.
",
        switches: &["--json", "--global"],
        values: &[
            ValueOption {
                long: "--from-project",
                short: Some("-p"),
            },
            ValueOption {
                long: "--github",
                short: Some("-g"),
            },
            ValueOption {
                long: "--query",
                short: Some("-q"),
            },
            ValueOption {
                long: "--server",
                short: Some("-s"),
            },
        ],
        arguments: &[],
    },
    Verb {
        name: "remove-server",
        kind: Kind::RemoveServer,
        synopsis: "[OPTIONS] NAME",
        help: "
  Remove an MCP server configuration.

Options:
  --global  Remove a machine-wide (global) server instance
  --yes     Confirm the action without prompting.
  --help    Show this message and exit.
",
        switches: &["--global", "--yes"],
        values: &[],
        arguments: &["NAME"],
    },
];

impl Verb {
    fn confirm(
        &self,
        call: &Arguments<'_>,
        open_console: impl FnOnce() -> std::io::Result<Console>,
    ) -> Result<(), OperatorOutput> {
        if matches!(self.kind, Kind::RemoveServer) && !call.has("--yes") {
            registry::confirm_removal(open_console)?;
        }
        Ok(())
    }

    fn parse<'a>(&self, arguments: &'a [String]) -> Result<Arguments<'a>, OperatorOutput> {
        let click = Click {
            command: &format!("mcp-proxy {}", self.name),
            usage: &format!("Usage: gobby mcp-proxy {} {}\n", self.name, self.synopsis),
        };
        let call = click.parse(arguments, self.switches, self.values)?;
        if call.has("--help") {
            return Err(click.help(self.help));
        }
        click.exact_positions(&call.positions, self.arguments)?;
        Ok(call)
    }
}

/// Run the words after `mcp-proxy`. Local shape inspection needs no HTTP client.
pub async fn run_operator(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    run_with_relay(arguments, context, &mut |message| {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(message.as_bytes());
        let _ = stdout.flush();
    })
    .await
}

async fn run_with_relay(
    arguments: &[String],
    context: &OperatorContext,
    emit_relay: &mut (dyn FnMut(&str) + Send),
) -> OperatorOutput {
    let (verb, call) = match parse(arguments) {
        Ok(command) => command,
        Err(output) => return output,
    };
    if let Err(output) = verb.confirm(&call, Console::stdin) {
        return output;
    }
    let global = call.has("--global");
    let result = match verb.kind {
        Kind::Auth => {
            let timeout = match call.value("--timeout").map(oauth::timeout).transpose() {
                Ok(timeout) => timeout.unwrap_or(300.0),
                Err(message) => {
                    return Click {
                        command: "mcp-proxy auth",
                        usage: "Usage: gobby mcp-proxy auth [OPTIONS] NAME\n",
                    }
                    .usage_error(&message);
                }
            };
            oauth::auth(context, call.positions[0], global, timeout, emit_relay).await
        }
        Kind::OAuthShape => oauth::shape(context, call.positions[0], global).await,
        _ => match context.client() {
            Ok(client) => dispatch(verb, &call, &context.cwd, &client).await,
            Err(error) => return OperatorOutput::from_error(error),
        },
    };
    result.unwrap_or_else(failure)
}

#[cfg(test)]
pub(super) async fn run(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    run_with_input(arguments, cwd, client, "").await
}

#[cfg(test)]
async fn run_with_input(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
    input: &str,
) -> OperatorOutput {
    let (verb, call) = match parse(arguments) {
        Ok(command) => command,
        Err(output) => return output,
    };
    if let Err(output) = verb.confirm(&call, || Ok(Console::scripted(input))) {
        return output;
    }
    dispatch(verb, &call, cwd, client)
        .await
        .unwrap_or_else(failure)
}

fn parse(arguments: &[String]) -> Result<(&'static Verb, Arguments<'_>), OperatorOutput> {
    let click = Click {
        command: "mcp-proxy",
        usage: GROUP_USAGE,
    };
    let (name, rest) = click.subcommand(arguments, GROUP_HELP)?;
    let verb = VERBS
        .iter()
        .find(|verb| verb.name == name)
        .ok_or_else(|| click.unknown_command(name))?;
    Ok((verb, verb.parse(rest)?))
}

async fn dispatch(
    verb: &Verb,
    call: &Arguments<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let json = call.has("--json");
    let global = call.has("--global");
    match verb.kind {
        Kind::ListServers => list_servers(cwd, client, json).await,
        Kind::ListTools => list_tools(cwd, client, call.value("--server"), json).await,
        Kind::GetSchema => get_schema(cwd, client, call.positions[0], call.positions[1]).await,
        Kind::CallTool => call::run(cwd, client, call).await,
        Kind::Discovery(kind) => {
            let request = match discovery::Request::parse(kind, call) {
                Ok(request) => request,
                Err(message) => {
                    return Ok(Click {
                        command: &format!("mcp-proxy {}", verb.name),
                        usage: &format!("Usage: gobby mcp-proxy {} {}\n", verb.name, verb.synopsis),
                    }
                    .usage_error(&message));
                }
            };
            request.run(cwd, client).await
        }
        Kind::Status => status(client, json).await,
        Kind::ListTemplates => list_templates(cwd, client, global, json).await,
        Kind::ShowTemplate => show_template(cwd, client, global, call.positions[0]).await,
        Kind::ImportServer => registry::import(cwd, client, call).await,
        Kind::RemoveServer => registry::remove(cwd, client, global, call.positions[0]).await,
        Kind::Auth | Kind::OAuthShape => {
            Err(CommandError::usage("OAuth requires an operator context"))
        }
    }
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
    let result = get_inventory(client, &["api", "mcp", "servers"], &query).await?;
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
    let result = get_inventory(client, &["api", "mcp", "tools"], &query).await?;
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
        .request_with_deadline(
            Method::POST,
            &["api", "mcp", "tools", "schema"],
            &[],
            None,
            Some(&Value::Object(body)),
            MCP_OPERATION_DEADLINE,
        )
        .await?;
    OperatorOutput::json(&reply_body(reply)?)
}

async fn status(client: &OperatorClient, json: bool) -> Result<OperatorOutput, CommandError> {
    let result = get_inventory(client, &["api", "mcp", "status"], &[]).await?;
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

async fn get_inventory(
    client: &OperatorClient,
    path: &[&str],
    query: &[(&str, &str)],
) -> Result<Value, CommandError> {
    let reply = client
        .request_with_deadline(Method::GET, path, query, None, None, MCP_OPERATION_DEADLINE)
        .await?;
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
