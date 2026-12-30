use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

use super::super::daemon_probe::HEALTH_PATH;
use super::{
    escape_terminal_text, items, printed, reply_body, shown, status_error, Arguments, CommandError,
    OperatorClient, OperatorOutput, ValueOption,
};

// Match the Python budget for embedding generation and model recommendations.
const DISCOVERY_DEADLINE: Duration = Duration::from_secs(120);
pub(super) const TOP_K: ValueOption = ValueOption {
    long: "--top-k",
    short: Some("-k"),
};

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Search,
    Recommend,
}

pub(super) struct Request<'a> {
    kind: Kind,
    query: &'a str,
    body: Value,
    json: bool,
}

impl<'a> Request<'a> {
    pub(super) fn parse(kind: Kind, call: &Arguments<'a>) -> Result<Self, String> {
        let query = call.positions[0];
        let top_k = match call.value(TOP_K.long) {
            Some(value) => value.trim().parse::<i64>().map_err(|_| {
                format!(
                    "Invalid value for '--top-k' / '-k': '{}' is not a valid integer.",
                    escape_terminal_text(value),
                )
            })?,
            None => 10,
        };
        let body = match kind {
            Kind::Search => {
                let similarity = match call.value("--min-similarity") {
                    Some(value) => value
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|value| value.is_finite())
                        .ok_or_else(|| {
                            format!(
                                "Invalid value for '--min-similarity' / '-s': '{}' is not a valid float.",
                                escape_terminal_text(value),
                            )
                        })?,
                    None => 0.0,
                };
                json!({
                    "query": query,
                    "top_k": top_k,
                    "min_similarity": similarity,
                    "server": call.value("--server"),
                })
            }
            Kind::Recommend => {
                let mode = call.value("--mode").unwrap_or("llm");
                if !matches!(mode, "llm" | "semantic" | "hybrid") {
                    return Err(format!(
                        "Invalid value for '--mode' / '-m': '{}' is not one of 'llm', 'semantic', 'hybrid'.",
                        escape_terminal_text(mode),
                    ));
                }
                json!({
                    "task_description": query,
                    "agent_id": call.value("--agent"),
                    "search_mode": mode,
                    "top_k": top_k,
                })
            }
        };
        Ok(Self {
            kind,
            query,
            body,
            json: call.has("--json"),
        })
    }

    pub(super) async fn run(
        mut self,
        cwd: &Path,
        client: &OperatorClient,
    ) -> Result<OperatorOutput, CommandError> {
        let health = client
            .request(Method::GET, HEALTH_PATH, &[], None, None)
            .await?;
        if health.status != StatusCode::OK {
            return Err(CommandError {
                code: 1,
                message: status_error(health.status),
            });
        }
        let endpoint = match self.kind {
            Kind::Search => "search",
            Kind::Recommend => "recommend",
        };
        self.body["cwd"] = json!(cwd.to_string_lossy());
        let reply = client
            .request_with_deadline(
                Method::POST,
                &["api", "mcp", "tools", endpoint],
                &[],
                None,
                Some(&self.body),
                DISCOVERY_DEADLINE,
            )
            .await?;
        let body = reply_body(reply)?;
        if self.json {
            return OperatorOutput::json(&body);
        }
        let stdout = match self.kind {
            Kind::Search => render_search(&body, self.query),
            Kind::Recommend => render_recommendations(&body),
        };
        Ok(printed(stdout))
    }
}

fn render_search(body: &Value, query: &str) -> String {
    let results = items(body.get("results"));
    if results.is_empty() {
        return "No matching tools found.\n".to_owned();
    }
    let mut stdout = format!(
        "Found {} tools matching '{}':\n",
        results.len(),
        escape_terminal_text(query),
    );
    for result in results {
        let percent = result
            .get("similarity")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            * 100.0;
        let _ = writeln!(
            stdout,
            "  • {}/{} (similarity: {percent:.2}%)",
            shown(result.get("server_name"), "unknown"),
            shown(result.get("tool_name"), "unknown"),
        );
        if let Some(description) = result
            .get("description")
            .and_then(Value::as_str)
            .filter(|description| !description.is_empty())
        {
            if description.chars().nth(80).is_some() {
                let prefix: String = description.chars().take(77).collect();
                let _ = writeln!(stdout, "    {}...", escape_terminal_text(&prefix));
            } else {
                let _ = writeln!(stdout, "    {}", escape_terminal_text(description));
            }
        }
    }
    stdout
}

fn render_recommendations(body: &Value) -> String {
    let recommendations = items(body.get("recommendations"));
    if recommendations.is_empty() {
        return "No tool recommendations found.\n".to_owned();
    }
    let mut stdout = String::from("Recommended tools:\n");
    for result in recommendations {
        let _ = writeln!(
            stdout,
            "  • {}/{}",
            shown(result.get("server"), "unknown"),
            shown(result.get("tool"), "unknown"),
        );
        let reason = shown(result.get("reason"), "");
        if !reason.is_empty() {
            let _ = writeln!(stdout, "    {reason}");
        }
    }
    stdout
}
