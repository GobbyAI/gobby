use std::io::{self, Write as _};

use super::{click_error, field, invalid_response, lookup, stdout, tool, DAYS_OPTION};
use crate::command::{
    click::{Arguments, Click, ValueOption},
    operator::{
        escape_terminal_text, project_json_id,
        tasks::{resolve_task, Resolution},
        OperatorClient, OperatorOutput,
    },
    operator_dispatch::OperatorContext,
    CommandError,
};
use reqwest::Method;
use serde_json::json;
use uuid::Uuid;

const CREATE_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--base",
        short: Some("-b"),
    },
    ValueOption {
        long: "--task",
        short: Some("-t"),
    },
];
const DELETE_OPTIONS: &[ValueOption] = &[ValueOption {
    long: "--merged-into",
    short: None,
}];
const SYNC_OPTIONS: &[ValueOption] = &[ValueOption {
    long: "--source",
    short: Some("-s"),
}];

const CLAIM_HELP: &str = "\n  Claim a worktree for a session (UUID or prefix).\n\nOptions:\n  --help  Show this message and exit.\n";
const CLEANUP_HELP: &str = "\n  Clean up stale worktrees.\n\nOptions:\n  -d, --days INTEGER  Days of inactivity to consider stale\n  --dry-run           Show what would be cleaned up\n  -y, --yes           Skip confirmation prompt\n  --help              Show this message and exit.\n";
const CREATE_HELP: &str = "\n  Create a new worktree for parallel development.\n\n  Examples:\n\n      gobby worktrees create feature/my-feature\n\n      gobby worktrees create bugfix/fix-123 --base develop --task #47\n\nOptions:\n  -b, --base TEXT  Base ref (default: caller HEAD)\n  -t, --task TEXT  Link worktree to a task\n  --json           Output as JSON\n  --help           Show this message and exit.\n";
const DELETE_HELP: &str = "\n  Delete a worktree (UUID or prefix).\n\nOptions:\n  -f, --force         Force delete even if active\n  -y, --yes           Skip confirmation prompt\n  --merged-into TEXT  Verify merge into this local branch instead of the stored\n                      base\n  --help              Show this message and exit.\n";
const RELEASE_HELP: &str =
    "\n  Release a worktree (UUID or prefix).\n\nOptions:\n  --help  Show this message and exit.\n";
const SYNC_HELP: &str = "\n  Sync worktree with its base branch (UUID or prefix).\n\nOptions:\n  -s, --source TEXT  Source branch to sync from (default: base branch)\n  --json             Output as JSON\n  --help             Show this message and exit.\n";

pub(super) async fn run(
    leaf: &str,
    arguments: &[String],
    context: &OperatorContext,
) -> OperatorOutput {
    let (tail, help, flags, options, positions) = match leaf {
        "claim" => (
            " WORKTREE_REF SESSION_ID",
            CLAIM_HELP,
            &[][..],
            &[][..],
            &["WORKTREE_REF", "SESSION_ID"][..],
        ),
        "cleanup" => (
            "",
            CLEANUP_HELP,
            &["--dry-run", "--yes", "-y"][..],
            DAYS_OPTION,
            &[][..],
        ),
        "create" => (
            " BRANCH_NAME",
            CREATE_HELP,
            &["--json"][..],
            CREATE_OPTIONS,
            &["BRANCH_NAME"][..],
        ),
        "delete" => (
            " WORKTREE_REF",
            DELETE_HELP,
            &["--force", "-f", "--yes", "-y"][..],
            DELETE_OPTIONS,
            &["WORKTREE_REF"][..],
        ),
        "release" => (
            " WORKTREE_REF",
            RELEASE_HELP,
            &[][..],
            &[][..],
            &["WORKTREE_REF"][..],
        ),
        "sync" => (
            " WORKTREE_REF",
            SYNC_HELP,
            &["--json"][..],
            SYNC_OPTIONS,
            &["WORKTREE_REF"][..],
        ),
        _ => unreachable!("worktree mutation routed by command group"),
    };
    let command = format!("worktrees {leaf}");
    let usage = format!("Usage: gobby {command} [OPTIONS]{tail}\n");
    let click = Click {
        command: &command,
        usage: &usage,
    };
    let parsed = match click.parse(arguments, flags, options) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return click.help(help);
    }
    if let Err(output) = click.exact_positions(&parsed.positions, positions) {
        return output;
    }
    let days = parsed.value("--days").unwrap_or("7");
    let Ok(days) = days.trim().parse::<i64>() else {
        return click.usage_error(&format!(
            "Invalid value for '-d' / '--days': '{}' is not a valid integer.",
            escape_terminal_text(days)
        ));
    };
    if !parsed.has("--yes") && !parsed.has("-y") {
        let question = match leaf {
            "delete" => Some("Are you sure you want to delete this worktree?"),
            "cleanup" if !parsed.has("--dry-run") => {
                Some("Are you sure you want to cleanup stale worktrees?")
            }
            _ => None,
        };
        if question.is_some_and(|question| !confirm(question)) {
            return OperatorOutput::from_error(CommandError {
                code: 1,
                message: "Aborted!".into(),
            });
        }
    }
    let result = async {
        let client = OperatorClient::for_local_listener(
            &context.daemon_url()?,
            &context.gobby_home,
            &context.bootstrap_path(),
        )?;
        match leaf {
            "claim" => claim(&client, context, parsed.positions[0], parsed.positions[1]).await,
            "create" => create(&client, context, &parsed).await,
            "cleanup" => cleanup(&client, days, parsed.has("--dry-run")).await,
            _ => mutate_existing(&client, leaf, &parsed).await,
        }
    }
    .await;
    result.unwrap_or_else(OperatorOutput::from_error)
}

async fn claim(
    client: &OperatorClient,
    context: &OperatorContext,
    worktree: &str,
    reference: &str,
) -> Result<OperatorOutput, CommandError> {
    let project = project_json_id(&context.cwd);
    let mut query = vec![("reference", reference)];
    if let Some(project) = project.as_deref() {
        query.push(("project_id", project));
    }
    let resolved = client
        .request(
            Method::GET,
            &[
                "api",
                "source-control",
                "worktrees",
                "operator",
                "claim-session",
            ],
            &query,
            None,
            None,
        )
        .await?
        .into_json()?;
    if let Some(error) = resolved["error"].as_str() {
        return Err(click_error(error));
    }
    let session = field(&resolved, "session_id")?
        .parse::<Uuid>()
        .map_err(|_| invalid_response())?;
    let row = lookup(client, worktree).await?;
    let id = field(&row, "id")?;
    tool(
        client,
        "claim_worktree",
        json!({"worktree_id": id, "session_id": session}),
        30,
    )
    .await?;
    Ok(stdout(format!(
        "Claimed worktree {} for session {session}\n",
        escape_terminal_text(id)
    )))
}

async fn create(
    client: &OperatorClient,
    context: &OperatorContext,
    parsed: &Arguments<'_>,
) -> Result<OperatorOutput, CommandError> {
    let mut body = json!({
        "branch_name": parsed.positions[0],
        "base_branch": parsed.value("--base"),
        "project_path": context.cwd,
    });
    if let Some(reference) = parsed
        .value("--task")
        .filter(|reference| !reference.is_empty())
    {
        match resolve_task(reference, &context.cwd, client).await? {
            Resolution::Found { task, .. } => body["task_id"] = json!(field(&task, "id")?),
            Resolution::Unresolved(output) => return Ok(output),
        }
    }
    let reply = tool(client, "create_worktree", body, 60).await?;
    if parsed.has("--json") {
        return OperatorOutput::json(&reply);
    }
    let get = |key: &str| escape_terminal_text(reply[key].as_str().unwrap_or("unknown"));
    Ok(stdout(format!(
        "Created worktree: {}\n  Path: {}\n  Branch: {}\n",
        get("worktree_id"),
        get("worktree_path"),
        get("branch_name")
    )))
}

async fn cleanup(
    client: &OperatorClient,
    days: i64,
    dry_run: bool,
) -> Result<OperatorOutput, CommandError> {
    use std::fmt::Write as _;

    let hours = days
        .checked_mul(24)
        .ok_or_else(|| click_error("Days of inactivity is too large"))?;
    if dry_run {
        let reply = tool(
            client,
            "detect_stale_worktrees",
            json!({"hours": hours}),
            30,
        )
        .await?;
        let rows = match reply.get("stale_worktrees") {
            Some(rows) => rows.as_array().ok_or_else(invalid_response)?.as_slice(),
            None => &[],
        };
        let mut output = format!("Would cleanup {} stale worktree(s)\n", rows.len());
        for row in rows {
            let id = escape_terminal_text(field(row, "id")?);
            let branch = escape_terminal_text(field(row, "branch_name")?);
            let _ = writeln!(output, "  {id}: {branch}");
        }
        return Ok(stdout(output));
    }
    let reply = tool(
        client,
        "cleanup_stale_worktrees",
        json!({"hours": hours, "dry_run": false}),
        120,
    )
    .await?;
    let count = reply["count"].as_u64().unwrap_or(0);
    Ok(stdout(format!("Cleaned up {count} stale worktree(s)\n")))
}

async fn mutate_existing(
    client: &OperatorClient,
    leaf: &str,
    parsed: &Arguments<'_>,
) -> Result<OperatorOutput, CommandError> {
    let row = lookup(client, parsed.positions[0]).await?;
    let id = field(&row, "id")?;
    let shown_id = escape_terminal_text(id);
    let mut body = json!({"worktree_id": id});
    match leaf {
        "delete" => {
            body["force"] = json!(parsed.has("--force") || parsed.has("-f"));
            if let Some(branch) = parsed.value("--merged-into") {
                body["merged_into"] = json!(branch);
            }
            tool(client, "delete_worktree", body, 30).await?;
            Ok(stdout(format!("Deleted worktree: {shown_id}\n")))
        }
        "release" => {
            tool(client, "release_worktree", body, 30).await?;
            Ok(stdout(format!("Released worktree {shown_id}\n")))
        }
        "sync" => {
            if let Some(source) = parsed.value("--source").filter(|source| !source.is_empty()) {
                body["source_branch"] = json!(source);
            }
            let reply = tool(client, "sync_worktree", body, 60).await?;
            if parsed.has("--json") {
                return OperatorOutput::json(&reply);
            }
            let mut output = format!("Synced worktree {shown_id}\n");
            if let Some(count) = reply["commits_behind"].as_i64().filter(|count| *count != 0) {
                output.push_str(&format!("  Commits merged: {count}\n"));
            }
            Ok(stdout(output))
        }
        _ => unreachable!("existing worktree mutation routed by command group"),
    }
}

fn confirm(question: &str) -> bool {
    let mut output = io::stdout().lock();
    loop {
        if write!(output, "{question} [y/N]: ")
            .and_then(|()| output.flush())
            .is_err()
        {
            return false;
        }
        let mut answer = String::new();
        match io::stdin().read_line(&mut answer) {
            Ok(0) | Err(_) => return false,
            Ok(_) => match answer.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => return true,
                "" | "n" | "no" => return false,
                _ => {
                    if writeln!(output, "Error: invalid input").is_err() {
                        return false;
                    }
                }
            },
        }
    }
}
