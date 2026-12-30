use crate::command::click::{Click, ValueOption};
use crate::command::operator::{escape_terminal_text, OperatorOutput};

use super::{audit, Command, LedgerOptions, Scope};

const TOKENS: Click<'static> = Click {
    command: "tokens",
    usage: "Usage: gobby tokens [OPTIONS] COMMAND [ARGS]...\n",
};
const LEDGER: Click<'static> = Click {
    command: "tokens ledger",
    usage: "Usage: gobby tokens ledger [OPTIONS]\n",
};
const QUOTA: Click<'static> = Click {
    command: "tokens quota",
    usage: "Usage: gobby tokens quota [OPTIONS] [PROVIDERS]...\n",
};
const STATS: Click<'static> = Click {
    command: "tokens stats",
    usage: "Usage: gobby tokens stats [OPTIONS]\n",
};
const AUDIT: Click<'static> = Click {
    command: "tokens audit",
    usage: "Usage: gobby tokens audit [OPTIONS]\n",
};

const AUDIT_HELP: &str = "\n  Audit transcript-derived token usage against token_events and sessions.\n\n\
Options:\n  --session TEXT  Session UUID/#ref/prefix to audit.\n  --all           Audit all sessions with transcripts.\n  --fix           Rebuild token_events from the transcript.\n  --project TEXT  Project name or UUID for #ref resolution.\n  --help          Show this message and exit.\n";

const AUDIT_VALUES: &[ValueOption] = &[
    ValueOption {
        long: "--session",
        short: None,
    },
    ValueOption {
        long: "--project",
        short: None,
    },
];

const TOKENS_HELP: &str = "\n  Inspect and repair token usage ledgers.\n\n\
Options:\n  --help  Show this message and exit.\n\n\
Commands:\n  audit   Audit transcript-derived token usage against token_events and...\n  ledger  Show the token ledger for one session or task.\n  quota   Show provider capacity from the running daemon.\n  stats   Show token event ledger statistics.\n";

const LEDGER_HELP: &str = "\n  Show the token ledger for one session or task.\n\n  Text output omits rows; use --json for the row page.\n\n\
Options:\n  --session TEXT         Scope to a session (#N, UUID or prefix).\n  --task TEXT            Scope to a task (#N or UUID).\n  --cursor TEXT          Continue from a previous next_cursor.\n  --limit INTEGER RANGE  Rows per page.  [default: 200; x>=1]\n  --json                 Print the whole page as JSON, rows included.\n  --help                 Show this message and exit.\n";

const QUOTA_HELP: &str = "\n  Show provider capacity from the running daemon.\n\n  With no PROVIDERS, prints every known provider.\n\n\
Options:\n  --help  Show this message and exit.\n";

const STATS_HELP: &str = "\n  Show token event ledger statistics.\n\n\
Options:\n  --project TEXT  Filter to a project.\n  --help          Show this message and exit.\n";
const STATS_VALUES: &[ValueOption] = &[ValueOption {
    long: "--project",
    short: None,
}];

const LEDGER_VALUES: &[ValueOption] = &[
    ValueOption {
        long: "--session",
        short: None,
    },
    ValueOption {
        long: "--task",
        short: None,
    },
    ValueOption {
        long: "--cursor",
        short: None,
    },
    ValueOption {
        long: "--limit",
        short: None,
    },
];

pub(super) fn command(arguments: &[String]) -> Result<Command<'_>, OperatorOutput> {
    let (name, rest) = TOKENS.subcommand(arguments, TOKENS_HELP)?;
    match name {
        "ledger" => ledger(rest).map(Command::Ledger),
        "quota" => {
            let parsed = QUOTA.parse(rest, &[], &[])?;
            if parsed.has("--help") {
                return Err(QUOTA.help(QUOTA_HELP));
            }
            Ok(Command::Quota(parsed.positions))
        }
        "stats" => {
            let parsed = STATS.parse(rest, &[], STATS_VALUES)?;
            if parsed.has("--help") {
                return Err(STATS.help(STATS_HELP));
            }
            STATS.exact_positions(&parsed.positions, &[])?;
            Ok(Command::Stats(
                parsed.value("--project").filter(|value| !value.is_empty()),
            ))
        }
        "audit" => audit_options(rest).map(Command::Audit),
        _ => Err(TOKENS.unknown_command(name)),
    }
}

fn audit_options(arguments: &[String]) -> Result<audit::Options<'_>, OperatorOutput> {
    let parsed = AUDIT.parse(arguments, &["--all", "--fix"], AUDIT_VALUES)?;
    if parsed.has("--help") {
        return Err(AUDIT.help(AUDIT_HELP));
    }
    AUDIT.exact_positions(&parsed.positions, &[])?;
    let scope = match (
        parsed.has("--all"),
        parsed.value("--session").filter(|value| !value.is_empty()),
    ) {
        (true, _) => audit::Scope::All,
        (false, Some(session)) => audit::Scope::Session(session),
        (false, None) => return Err(AUDIT.usage_error("Provide --session or --all")),
    };
    Ok(audit::Options {
        scope,
        project: parsed.value("--project").filter(|value| !value.is_empty()),
        fix: parsed.has("--fix"),
    })
}

fn ledger(arguments: &[String]) -> Result<LedgerOptions<'_>, OperatorOutput> {
    let parsed = LEDGER.parse(arguments, &["--json"], LEDGER_VALUES)?;
    if parsed.has("--help") {
        return Err(LEDGER.help(LEDGER_HELP));
    }
    LEDGER.exact_positions(&parsed.positions, &[])?;
    let limit = limit(parsed.value("--limit").unwrap_or("200"))?;
    let scope = match (parsed.value("--session"), parsed.value("--task")) {
        (Some(session), None) => Scope::Session(session),
        (None, Some(task)) => Scope::Task(task),
        _ => return Err(LEDGER.usage_error("Pass exactly one of --session or --task.")),
    };
    Ok(LedgerOptions {
        scope,
        cursor: parsed.value("--cursor"),
        limit,
        json: parsed.has("--json"),
    })
}

fn limit(raw: &str) -> Result<String, OperatorOutput> {
    let value = raw.trim().parse::<i64>().map_err(|_| {
        LEDGER.usage_error(&format!(
            "Invalid value for '--limit': '{}' is not a valid integer.",
            escape_terminal_text(raw)
        ))
    })?;
    if value < 1 {
        return Err(LEDGER.usage_error(&format!(
            "Invalid value for '--limit': {value} is not in the range x>=1."
        )));
    }
    Ok(value.to_string())
}
