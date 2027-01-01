//! Skill installation and removal through the daemon's existing CLI tool entry point.

use std::fmt::Write;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

use crate::command::click::Click;
use crate::command::operator::{escape_terminal_text, OperatorClient, OperatorOutput};

const INSTALL: Click<'static> = Click {
    command: "gobby skills install",
    usage: "Usage: gobby skills install [OPTIONS] SOURCE",
};
const REMOVE: Click<'static> = Click {
    command: "gobby skills remove",
    usage: "Usage: gobby skills remove [OPTIONS] NAME",
};
const UPDATE: Click<'static> = Click {
    command: "gobby skills update",
    usage: "Usage: gobby skills update [OPTIONS] [NAME]",
};
const INSTALL_HELP: &str = concat!(
    "\n\n",
    "  Install a skill from a source.\n\n",
    "  SOURCE can be: - A hub reference (e.g., clawdhub:commit-message,\n",
    "  skillsmp:code-review) - A local directory path (e.g., ./my-skill or\n",
    "  /path/to/skill) - A path to a SKILL.md file (e.g., ./SKILL.md) - A GitHub URL\n",
    "  (owner/repo, github:owner/repo, https://github.com/owner/repo) - A ZIP archive\n",
    "  path (e.g., ./skills.zip)\n\n",
    "  Use 'gobby skills hub list' to see available hubs. Use 'gobby skills search\n",
    "  <query>' to find skills.\n\n",
    "  Use --project to scope the skill to the current project.\n\n",
    "  Requires daemon to be running.\n\nOptions:\n",
    "  -p, --project  Install scoped to project\n",
    "  --help         Show this message and exit.\n",
);
const REMOVE_HELP: &str = concat!(
    "\n\n",
    "  Remove an installed skill.\n\n",
    "  NAME is the skill name to remove (e.g., 'commit-message').\n\n",
    "  Requires daemon to be running.\n\nOptions:\n",
    "  --help  Show this message and exit.\n",
);
const UPDATE_HELP: &str = concat!(
    "\n\n",
    "  Update an installed skill from its source.\n\n",
    "  NAME is the skill name to update (e.g., 'commit-message'). Use --all to update\n",
    "  all skills that have remote sources.\n\n",
    "  Only skills installed from GitHub can be updated (re-fetched from source).\n",
    "  Local skills are skipped.\n\n",
    "  Requires daemon to be running.\n\nOptions:\n",
    "  --all   Update all installed skills\n",
    "  --help  Show this message and exit.\n",
);

pub(super) async fn run(
    verb: &str,
    arguments: &[String],
    client: &OperatorClient,
) -> OperatorOutput {
    let (spec, help, switches, required) = match verb {
        "install" => (
            &INSTALL,
            INSTALL_HELP,
            &["--project", "-p"][..],
            &["SOURCE"][..],
        ),
        "remove" => (&REMOVE, REMOVE_HELP, &[][..], &["NAME"][..]),
        _ => (&UPDATE, UPDATE_HELP, &["--all"][..], &[][..]),
    };
    let parsed = match spec.parse(arguments, switches, &[]) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return spec.help(help);
    }
    if verb == "update" {
        if parsed.positions.len() > 1 {
            return spec.extra_arguments(&parsed.positions[1..]);
        }
    } else if let Err(output) = spec.exact_positions(&parsed.positions, required) {
        return output;
    }
    if !client
        .request(Method::GET, &["api", "health"], &[], None, None)
        .await
        .is_ok_and(|reply| reply.status == StatusCode::OK)
    {
        return failed("Error: Daemon not running. Start with: gobby start\n".into());
    }

    let name = parsed.positions.first().copied();
    match verb {
        "install" => {
            let arguments = json!({"source": name, "project_scoped": parsed.has("--project") || parsed.has("-p")});
            single(client, "install_skill", arguments, |result| {
                format!(
                    "Installed skill: {} ({})\n",
                    field(result, "skill_name", "<unknown>"),
                    field(result, "source_type", "unknown")
                )
            })
            .await
        }
        "remove" => {
            let name = name.unwrap_or_default();
            single(client, "remove_skill", json!({"name": name}), |result| {
                format!("Removed skill: {}\n", field(result, "skill_name", name))
            })
            .await
        }
        _ if parsed.has("--all") => update_all(client).await,
        _ => match name.filter(|name| !name.is_empty()) {
            Some(name) => {
                single(client, "update_skill", json!({"name": name}), |result| {
                    if updated(result) {
                        format!("Updated skill: {}\n", escape_terminal_text(name))
                    } else {
                        format!("Skipped: {}\n", reason(result, "already up to date"))
                    }
                })
                .await
            }
            None => OperatorOutput {
                exit: 1,
                stdout: "Error: Provide a skill name or use --all to update all skills\n".into(),
                ..OperatorOutput::default()
            },
        },
    }
}

async fn single(
    client: &OperatorClient,
    tool: &str,
    arguments: Value,
    render: impl FnOnce(&Value) -> String,
) -> OperatorOutput {
    match invoke(client, tool, &arguments).await {
        Ok(result) => super::stdout(render(&result)),
        Err(error) => failed(error.render("Failed to communicate with daemon")),
    }
}

async fn update_all(client: &OperatorClient) -> OperatorOutput {
    let listed = match invoke(client, "list_skills", &json!({"limit": 1000})).await {
        Ok(listed) => listed,
        Err(error) => return failed(error.render("No response")),
    };
    let mut output = OperatorOutput::default();
    let mut count = 0;
    let mut skipped = 0;
    for skill in listed["skills"].as_array().into_iter().flatten() {
        let Some(name) = skill["name"].as_str() else {
            continue;
        };
        let result = invoke(client, "update_skill", &json!({"name": name})).await;
        let name = escape_terminal_text(name);
        match result {
            Ok(result) if updated(&result) => {
                let _ = writeln!(output.stdout, "Updated: {name}");
                count += 1;
            }
            Ok(result) => {
                let _ = writeln!(
                    output.stdout,
                    "Skipped: {name} ({})",
                    reason(&result, "up to date")
                );
                skipped += 1;
            }
            Err(error) => {
                output.stderr.push_str(&error.diagnostic);
                let _ = writeln!(output.stdout, "Failed: {name}");
                skipped += 1;
            }
        }
    }
    let _ = writeln!(
        output.stdout,
        "\nUpdated {count} skill(s), skipped {skipped}"
    );
    output
}

struct ToolFailure {
    diagnostic: String,
    error: Option<String>,
}

impl ToolFailure {
    fn render(self, fallback: &str) -> String {
        format!(
            "{}Error: {}\n",
            self.diagnostic,
            self.error.as_deref().unwrap_or(fallback)
        )
    }
}

async fn invoke(
    client: &OperatorClient,
    tool: &str,
    arguments: &Value,
) -> Result<Value, ToolFailure> {
    let reply = client
        .request_with_deadline(
            Method::POST,
            &["api", "mcp", "gobby-skills", "tools", tool],
            &[],
            None,
            Some(arguments),
            Duration::from_secs(30),
        )
        .await
        .map_err(|error| ToolFailure {
            diagnostic: format!("Error: {}\n", escape_terminal_text(&error.message)),
            error: None,
        })?;
    if !reply.status.is_success() {
        return Err(ToolFailure {
            diagnostic: format!("Error: HTTP {}\n", reply.status.as_u16()),
            error: None,
        });
    }
    let envelope = reply.body.ok_or_else(|| ToolFailure {
        diagnostic: "Error: Invalid response from daemon\n".into(),
        error: None,
    })?;
    if let Some(result) = envelope
        .get("result")
        .filter(|_| envelope["success"] == true)
    {
        return if result["success"] == false {
            Err(ToolFailure {
                diagnostic: String::new(),
                error: Some(field(result, "error", "Unknown error")),
            })
        } else {
            Ok(result.clone())
        };
    }
    let error = envelope["error"].as_str();
    let diagnostic = error
        .or_else(|| envelope["message"].as_str())
        .unwrap_or("MCP call failed");
    Err(ToolFailure {
        diagnostic: format!("Error: {}\n", escape_terminal_text(diagnostic)),
        error: Some(escape_terminal_text(error.unwrap_or("Unknown error")).into_owned()),
    })
}

fn field(result: &Value, key: &str, fallback: &str) -> String {
    escape_terminal_text(result[key].as_str().unwrap_or(fallback)).into_owned()
}

fn reason(result: &Value, fallback: &str) -> String {
    escape_terminal_text(
        result["skip_reason"]
            .as_str()
            .filter(|value| !value.is_empty())
            .unwrap_or(fallback),
    )
    .into_owned()
}

fn updated(result: &Value) -> bool {
    result["updated"] == true
}

fn failed(stderr: String) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr,
        ..OperatorOutput::default()
    }
}
