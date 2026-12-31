//! Native `gobby rollback` verbs, with arguments and diagnostics matching the Python CLI.
//!
//! Arguments are read as Click reads them: options in the order given, then the argument,
//! then the options not given in declaration order, the first failure printed as a usage
//! error. Every value read from the store is terminal-escaped before it is printed.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::time::SystemTime;

use chrono::{DateTime, Datelike, Utc};
use gobby_core::installed_set::promotion::generations::{
    burn_version, extend_hold, extend_pin, find_generation, hold_status, installed_digest,
    list_generations, list_pins, pin_generation, set_hold, unpin_generation,
};
use gobby_core::json::{self, Json};
use serde_json::{json, Value};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use super::operator::{escape_terminal_text, OperatorOutput};
use until::{fromisoformat, isoformat, microseconds, relative_until};

mod hold_clear;
#[cfg(test)]
mod hold_clear_tests;
mod restore;
#[cfg(test)]
mod tests;
mod until;

const GROUP_HELP: &str = "Usage: gobby rollback [OPTIONS] COMMAND [ARGS]...

  List, pin and hold retained binary generations, and restore one as the
  installed set.

Options:
  --help  Show this message and exit.

Commands:
  burn     Forbid promoting the version GENERATION records for a binary...
  hold     Keep the retained generations of a window from pruning, so a...
  list     List the retained generations, oldest first.
  pin      Pin a generation until a time; `pin extend` moves the expiry...
  restore  Put a retained generation back as the installed binaries and...
  unpin    Remove GENERATION's pin, if it has one.
";
const LIST_HELP: &str = "Usage: gobby rollback list [OPTIONS]

  List the retained generations, oldest first.

Options:
  --json  Print a JSON array, oldest first.
  --help  Show this message and exit.
";
const PIN_GROUP_HELP: &str = "Usage: gobby rollback pin [OPTIONS] COMMAND [ARGS]...

  Pin a generation until a time; `pin extend` moves the expiry of an existing
  pin.

Options:
  --help  Show this message and exit.

Commands:
  extend  Move the expiry of GENERATION's pin to a time.
";
const PIN_HELP: &str = "Usage: gobby rollback pin pin [OPTIONS] GENERATION

  Pin GENERATION (id or sequence number) until a time, so pruning keeps it.

Options:
  --until TIME  ISO-8601 time (naive is local), or +<N>m / +<N>h from now.
                [required]
  --task TEXT   Task that holds the pin, by reference.
  --help        Show this message and exit.
";
const PIN_EXTEND_HELP: &str = "Usage: gobby rollback pin extend [OPTIONS] GENERATION

  Move the expiry of GENERATION's pin to a time.

Options:
  --until TIME  ISO-8601 time (naive is local), or +<N>m / +<N>h from now.
                [required]
  --help        Show this message and exit.
";
const UNPIN_HELP: &str = "Usage: gobby rollback unpin [OPTIONS] GENERATION

  Remove GENERATION's pin, if it has one.

Options:
  --help  Show this message and exit.
";
const HOLD_GROUP_HELP: &str = "Usage: gobby rollback hold [OPTIONS] COMMAND [ARGS]...

  Keep the retained generations of a window from pruning, so a rollback can
  reach them.

Options:
  --help  Show this message and exit.

Commands:
  clear   Clear the stored hold and any task-bound landing freeze of the...
  extend  Move the expiry of the stored hold for the holder of its token.
  set     Hold the generations until a time; prints the token that...
  status  Show the stored hold.
";
const HOLD_SET_HELP: &str = "Usage: gobby rollback hold set [OPTIONS]

  Hold the generations until a time; prints the token that extends or ends it.

Options:
  --task TEXT     Task that owns the hold, by reference.  [required]
  --session TEXT  Session that owns the hold (default: $GOBBY_SESSION_ID, else
                  operator).
  --until TIME    ISO-8601 time (naive is local), or +<N>m / +<N>h from now.
                  [required]
  --help          Show this message and exit.
";
const HOLD_EXTEND_HELP: &str = "Usage: gobby rollback hold extend [OPTIONS]

  Move the expiry of the stored hold for the holder of its token.

Options:
  --hold-token TEXT  Token printed by hold set.  [required]
  --until TIME       ISO-8601 time (naive is local), or +<N>m / +<N>h from
                     now.  [required]
  --help             Show this message and exit.
";
const HOLD_STATUS_HELP: &str = "Usage: gobby rollback hold status [OPTIONS]

  Show the stored hold. The token is never printed.

Options:
  --json  Print the hold as a JSON object.
  --help  Show this message and exit.
";
const BURN_HELP: &str = "Usage: gobby rollback burn [OPTIONS] GENERATION

  Forbid promoting the version GENERATION records for a binary again.

Options:
  --bin [gcode|gdaemon|ghook|gclient|gmcp|gterm]
                                  Managed binary whose recorded version is
                                  burned.  [default: gdaemon]
  --help                          Show this message and exit.
";

/// `click.Choice(MANAGED_BINARIES)` for `burn --bin`, in Python's order.
const MANAGED_BINARIES: [&str; 6] = ["gcode", "gdaemon", "ghook", "gclient", "gmcp", "gterm"];
const OPERATOR_SESSION: &str = "operator";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Flag,
    Text,
    Until,
    Bin,
    Bins,
}

struct Opt {
    name: &'static str,
    kind: Kind,
    required: bool,
}

/// One command's parameters in declaration order, the argument `GENERATION` first when taken.
struct Spec {
    help: &'static str,
    argument: bool,
    options: &'static [Opt],
}

const fn opt(name: &'static str, kind: Kind, required: bool) -> Opt {
    Opt {
        name,
        kind,
        required,
    }
}

const UNTIL: Opt = opt("--until", Kind::Until, true);
const JSON: Opt = opt("--json", Kind::Flag, false);

const LIST: Spec = Spec {
    help: LIST_HELP,
    argument: false,
    options: &[JSON],
};
const PIN: Spec = Spec {
    help: PIN_HELP,
    argument: true,
    options: &[UNTIL, opt("--task", Kind::Text, false)],
};
const PIN_EXTEND: Spec = Spec {
    help: PIN_EXTEND_HELP,
    argument: true,
    options: &[UNTIL],
};
const UNPIN: Spec = Spec {
    help: UNPIN_HELP,
    argument: true,
    options: &[],
};
const HOLD_SET: Spec = Spec {
    help: HOLD_SET_HELP,
    argument: false,
    options: &[
        opt("--task", Kind::Text, true),
        opt("--session", Kind::Text, false),
        UNTIL,
    ],
};
const HOLD_EXTEND: Spec = Spec {
    help: HOLD_EXTEND_HELP,
    argument: false,
    options: &[opt("--hold-token", Kind::Text, true), UNTIL],
};
const HOLD_STATUS: Spec = Spec {
    help: HOLD_STATUS_HELP,
    argument: false,
    options: &[JSON],
};
const BURN: Spec = Spec {
    help: BURN_HELP,
    argument: true,
    options: &[opt("--bin", Kind::Bin, false)],
};

/// The values a command was given, each converted as Click converts it.
#[derive(Default)]
struct Parsed {
    argument: String,
    texts: BTreeMap<&'static str, String>,
    until: Option<DateTime<Utc>>,
    flags: Vec<&'static str>,
    members: Vec<&'static str>,
}

impl Parsed {
    fn flag(&self, name: &str) -> bool {
        self.flags.contains(&name)
    }

    fn text(&self, name: &str) -> Option<&str> {
        self.texts.get(name).map(String::as_str)
    }

    /// `--until`, which every command that declares it requires.
    fn until(&self) -> DateTime<Utc> {
        self.until.unwrap_or_default()
    }
}

pub(super) async fn run_operator(
    arguments: &[String],
    context: &super::operator_dispatch::OperatorContext,
) -> OperatorOutput {
    let now = SystemTime::now();
    match arguments.split_first() {
        Some((verb, rest)) if verb == "restore" => restore::run(rest, context, now).await,
        _ => run(arguments, &context.bin_dir, context.session.as_deref(), now),
    }
}

/// Runs `gobby rollback ARGUMENTS` against the generation store under `bin_dir`.
///
/// `session_env` is `$GOBBY_SESSION_ID` and `now` is the current time.
pub fn run(
    arguments: &[String],
    bin_dir: &Path,
    session_env: Option<&str>,
    now: SystemTime,
) -> OperatorOutput {
    run_with_hold_clear_admission(arguments, bin_dir, session_env, now, || {
        gobby_core::activation::refusal("hold clear", false)
    })
}

fn run_with_hold_clear_admission(
    arguments: &[String],
    bin_dir: &Path,
    session_env: Option<&str>,
    now: SystemTime,
    admission: impl FnOnce() -> Option<&'static str>,
) -> OperatorOutput {
    let context = Context {
        bin_dir,
        session: session_env
            .filter(|session| !session.is_empty())
            .unwrap_or(OPERATOR_SESSION),
        now: microseconds(DateTime::from(now)),
    };
    let Some((verb, rest)) = arguments.split_first() else {
        return refused(GROUP_HELP.into());
    };
    match verb.as_str() {
        "--help" => printed(GROUP_HELP.into()),
        "list" => context.command(&LIST, rest, Context::list),
        "pin" => context.pin_group(rest),
        "unpin" => context.command(&UNPIN, rest, Context::unpin),
        "hold" => context.hold_group(rest, admission),
        "burn" => context.command(&BURN, rest, Context::burn),
        option if is_option(option) => misused(GROUP_HELP, &no_such_option(option)),
        other => misused(GROUP_HELP, &no_such_command(other)),
    }
}

struct Context<'a> {
    bin_dir: &'a Path,
    session: &'a str,
    now: DateTime<Utc>,
}

impl Context<'_> {
    fn command(
        &self,
        spec: &Spec,
        arguments: &[String],
        verb: impl Fn(&Self, &Parsed) -> io::Result<OperatorOutput>,
    ) -> OperatorOutput {
        match parse(spec, arguments, self.now) {
            Ok(parsed) => verb(self, &parsed).unwrap_or_else(|error| {
                failed(format!(
                    "Error: {}\n",
                    escape_terminal_text(&error.to_string())
                ))
            }),
            Err(output) => output,
        }
    }

    /// `pin GENERATION ...` pins and `pin extend ...` moves a pin (`_PinGroup`), with
    /// unknown options passed on to the subcommand.
    fn pin_group(&self, arguments: &[String]) -> OperatorOutput {
        let leading = arguments
            .iter()
            .take_while(|word| word.as_str() != "--" && is_option(word));
        if arguments.is_empty() {
            return refused(PIN_GROUP_HELP.into());
        }
        if leading.into_iter().any(|word| word == "--help") {
            return printed(PIN_GROUP_HELP.into());
        }
        match arguments[0].as_str() {
            "extend" => self.command(&PIN_EXTEND, &arguments[1..], Context::pin_extend),
            _ => self.command(&PIN, arguments, Context::pin),
        }
    }

    fn hold_group(
        &self,
        arguments: &[String],
        admission: impl FnOnce() -> Option<&'static str>,
    ) -> OperatorOutput {
        let Some((verb, rest)) = arguments.split_first() else {
            return refused(HOLD_GROUP_HELP.into());
        };
        match verb.as_str() {
            "--help" => printed(HOLD_GROUP_HELP.into()),
            "set" => self.command(&HOLD_SET, rest, Context::hold_set),
            "extend" => self.command(&HOLD_EXTEND, rest, Context::hold_extend),
            "status" => self.command(&HOLD_STATUS, rest, Context::hold_status),
            "clear" => hold_clear::run(self, rest, admission),
            option if is_option(option) => misused(HOLD_GROUP_HELP, &no_such_option(option)),
            other => misused(HOLD_GROUP_HELP, &no_such_command(other)),
        }
    }

    fn list(&self, parsed: &Parsed) -> io::Result<OperatorOutput> {
        let now = SystemTime::from(self.now);
        let pins = list_pins(self.bin_dir, now)?;
        let hold = hold_status(self.bin_dir, now)?;
        let held_from = hold
            .filter(|hold| hold["expired"] == false)
            .and_then(|hold| hold["first_seq"].as_u64());
        let installed = installed_digest(self.bin_dir, "gdaemon")?;
        let rows: Vec<Value> = list_generations(self.bin_dir)?
            .into_iter()
            .map(|generation| {
                let members: serde_json::Map<String, Value> = generation
                    .members
                    .iter()
                    .map(|(name, record)| (name.clone(), record.get("version").cloned().unwrap_or(Value::Null)))
                    .collect();
                let recorded = generation.members.get("gdaemon").and_then(|record| record.get("sha256"));
                json!({
                    "id": generation.id,
                    "seq": generation.seq,
                    "created_at": generation.created_at,
                    "members": members,
                    "pinned": pins.get(&generation.id).is_some_and(|pin| pin["expired"] == false),
                    "held": held_from.is_some_and(|first| generation.seq >= first),
                    "installed": installed.as_deref().is_some_and(|digest| recorded.and_then(Value::as_str) == Some(digest)),
                })
            })
            .collect();
        if parsed.flag("--json") {
            return OperatorOutput::json(&Value::Array(rows))
                .map_err(|error| io::Error::other(error.message));
        }
        if rows.is_empty() {
            return Ok(printed("No generations are retained.\n".into()));
        }
        Ok(printed(rows.iter().map(describe).collect()))
    }

    fn pin(&self, parsed: &Parsed) -> io::Result<OperatorOutput> {
        let id = find_generation(self.bin_dir, &parsed.argument)?;
        let until = parsed.until();
        pin_generation(
            self.bin_dir,
            &id,
            until.into(),
            parsed.text("--task"),
            Some(self.session),
            self.now.into(),
        )?;
        Ok(said(format!(
            "Pinned generation {id} until {}.",
            isoformat(until)
        )))
    }

    fn pin_extend(&self, parsed: &Parsed) -> io::Result<OperatorOutput> {
        let id = find_generation(self.bin_dir, &parsed.argument)?;
        let until = parsed.until();
        extend_pin(self.bin_dir, &id, until.into(), self.now.into())?;
        Ok(said(format!(
            "Extended the pin on generation {id} until {}.",
            isoformat(until)
        )))
    }

    fn unpin(&self, parsed: &Parsed) -> io::Result<OperatorOutput> {
        let id = find_generation(self.bin_dir, &parsed.argument)?;
        Ok(said(if unpin_generation(self.bin_dir, &id)? {
            format!("Unpinned generation {id}.")
        } else {
            format!("Generation {id} was not pinned.")
        }))
    }

    fn hold_set(&self, parsed: &Parsed) -> io::Result<OperatorOutput> {
        let task = parsed.text("--task").unwrap_or_default();
        let session = parsed
            .text("--session")
            .filter(|session| !session.is_empty())
            .unwrap_or(self.session);
        let until = parsed.until();
        let token = set_hold(self.bin_dir, task, session, until.into(), self.now.into())?;
        let mut output = said(format!(
            "Hold set for task {task} until {}.",
            isoformat(until)
        ));
        output.stdout.push_str(&format!("hold token: {token}\n"));
        Ok(output)
    }

    fn hold_extend(&self, parsed: &Parsed) -> io::Result<OperatorOutput> {
        let until = parsed.until();
        let token = parsed.text("--hold-token").unwrap_or_default();
        extend_hold(self.bin_dir, token, until.into(), self.now.into())?;
        Ok(said(format!("Hold extended until {}.", isoformat(until))))
    }

    fn hold_status(&self, parsed: &Parsed) -> io::Result<OperatorOutput> {
        let hold = hold_status(self.bin_dir, self.now.into())?;
        if parsed.flag("--json") {
            let value = hold.unwrap_or(Value::Null);
            let mut text = json::dumps(&Json::from(&value), json::PYTHON)
                .map_err(|error| io::Error::other(format!("{error:?}")))?;
            text.push('\n');
            return Ok(printed(text));
        }
        let Some(hold) = hold else {
            return Ok(printed("No generation hold is set.\n".into()));
        };
        let state = if hold["expired"] == true {
            "expired"
        } else {
            "active"
        };
        Ok(said(format!(
            "Hold ({state}) for task {} by session {}, set {}, expires {}.",
            python_str(&hold["task_id"]),
            python_str(&hold["session_id"]),
            python_str(&hold["set_at"]),
            python_str(&hold["expires_at"]),
        )))
    }

    fn burn(&self, parsed: &Parsed) -> io::Result<OperatorOutput> {
        let id = find_generation(self.bin_dir, &parsed.argument)?;
        let name = parsed.text("--bin").unwrap_or("gdaemon");
        let generation = list_generations(self.bin_dir)?
            .into_iter()
            .find(|generation| generation.id == id)
            .ok_or_else(|| refusal(format!("no generation matches '{id}'")))?;
        let Some(record) = generation.members.get(name) else {
            return Err(refusal(format!("generation {id} does not record {name}")));
        };
        let version = record
            .get("version")
            .and_then(Value::as_str)
            .filter(|version| !version.is_empty())
            .ok_or_else(|| refusal(format!("generation {id} records no version for {name}")))?;
        burn_version(self.bin_dir, name, version, Some(&id), self.now.into())?;
        Ok(said(format!(
            "Burned {name} {version} from generation {id}."
        )))
    }
}

/// One `list` line: `#SEQ ID  NAME VERSION, ...  [MARKERS]`.
fn describe(row: &Value) -> String {
    let members = row["members"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, version)| {
            let version = match version {
                Value::Null | Value::Bool(false) => "unversioned".to_owned(),
                Value::String(text) if text.is_empty() => "unversioned".to_owned(),
                other => python_str(other),
            };
            format!("{name} {version}")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let markers: Vec<&str> = ["pinned", "held", "installed"]
        .into_iter()
        .filter(|label| row[*label] == true)
        .collect();
    let suffix = if markers.is_empty() {
        String::new()
    } else {
        format!("  [{}]", markers.join(", "))
    };
    let line = format!(
        "#{} {}  {members}{suffix}",
        row["seq"],
        python_str(&row["id"])
    );
    format!("{}\n", escape_terminal_text(&line))
}

/// Reads `arguments` against `spec` as Click does, or returns the help or error to print.
fn parse(spec: &Spec, arguments: &[String], now: DateTime<Utc>) -> Result<Parsed, OperatorOutput> {
    let mut given: Vec<(&'static Opt, Option<String>)> = Vec::new();
    let mut positional: Vec<&str> = Vec::new();
    let mut help = false;
    let mut words = arguments.iter();
    while let Some(word) = words.next() {
        if word == "--" {
            positional.extend(words.by_ref().map(String::as_str));
            break;
        }
        if !is_option(word) {
            positional.push(word);
            continue;
        }
        let (name, attached) = word
            .split_once('=')
            .map_or((word.as_str(), None), |(name, value)| (name, Some(value)));
        if name == "--help" {
            if attached.is_some() {
                return Err(refused(
                    "Error: Option '--help' does not take a value.\n".into(),
                ));
            }
            help = true;
            continue;
        }
        let Some(option) = spec.options.iter().find(|option| option.name == name) else {
            return Err(misused(spec.help, &no_such_option(name)));
        };
        let value = if option.kind == Kind::Flag {
            if attached.is_some() {
                return Err(refused(format!(
                    "Error: Option '{name}' does not take a value.\n"
                )));
            }
            None
        } else {
            match attached
                .map(str::to_owned)
                .or_else(|| words.next().cloned())
            {
                Some(value) => Some(value),
                None => {
                    return Err(refused(format!(
                        "Error: Option '{name}' requires an argument.\n"
                    )));
                }
            }
        };
        let existing = given
            .iter_mut()
            .find(|(seen, _)| option.kind != Kind::Bins && seen.name == option.name);
        match existing {
            Some(entry) => entry.1 = value,
            None => given.push((option, value)),
        }
    }
    if help {
        return Err(printed(spec.help.into()));
    }
    let mut parsed = Parsed::default();
    for (option, value) in &given {
        convert(spec, option, value.as_deref(), now, &mut parsed)?;
    }
    if spec.argument {
        let Some(argument) = positional.first() else {
            return Err(misused(spec.help, "Missing argument 'GENERATION'."));
        };
        parsed.argument = (*argument).to_owned();
    }
    for option in spec.options {
        if given.iter().all(|(seen, _)| seen.name != option.name) && option.required {
            return Err(misused(
                spec.help,
                &format!("Missing option '{}'.", option.name),
            ));
        }
    }
    let extra = &positional[usize::from(spec.argument).min(positional.len())..];
    if !extra.is_empty() {
        let plural = if extra.len() == 1 { "" } else { "s" };
        return Err(misused(
            spec.help,
            &format!(
                "Got unexpected extra argument{plural} ({})",
                extra.join(" ")
            ),
        ));
    }
    Ok(parsed)
}

fn convert(
    spec: &Spec,
    option: &Opt,
    value: Option<&str>,
    now: DateTime<Utc>,
    parsed: &mut Parsed,
) -> Result<(), OperatorOutput> {
    let invalid = |message: String| {
        misused(
            spec.help,
            &format!("Invalid value for '{}': {message}", option.name),
        )
    };
    match (option.kind, value) {
        (Kind::Flag, _) => parsed.flags.push(option.name),
        (_, None) => {}
        (Kind::Text, Some(value)) => {
            parsed.texts.insert(option.name, value.to_owned());
        }
        (Kind::Bin | Kind::Bins, Some(value)) => {
            let Some(&member) = MANAGED_BINARIES.iter().find(|&&member| member == value) else {
                let choices: Vec<String> = MANAGED_BINARIES
                    .iter()
                    .map(|name| python_repr(name))
                    .collect();
                return Err(invalid(format!(
                    "{} is not one of {}.",
                    python_repr(value),
                    choices.join(", ")
                )));
            };
            if option.kind == Kind::Bins {
                parsed.members.push(member);
            } else {
                parsed.texts.insert(option.name, member.to_owned());
            }
        }
        (Kind::Until, Some(value)) => {
            let Some(until) = relative_until(value, now).or_else(|| fromisoformat(value)) else {
                return Err(invalid(format!(
                    "{} is not an ISO-8601 time or +<N>m / +<N>h",
                    python_repr(value)
                )));
            };
            // The store uses Python's calendar range. Check the converted UTC value
            // before handing it to a store API that converts SystemTime to a date.
            if !(1..=9999).contains(&until.year()) {
                return Err(failed("Error: date value out of range\n".into()));
            }
            parsed.until = Some(until);
        }
    }
    Ok(())
}

/// Python's `str()` of a stored JSON value.
fn python_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

/// Python's `repr()` of a string, which Click puts in its error messages.
pub(super) fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut output = String::with_capacity(text.len() + 2);
    output.push(quote);
    for character in text.chars() {
        match character {
            '\\' => output.push_str("\\\\"),
            '\t' => output.push_str("\\t"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            character if character == quote => {
                output.push('\\');
                output.push(character);
            }
            character if !printable(character) => {
                let code = u32::from(character);
                output.push_str(&match code {
                    0..0x100 => format!("\\x{code:02x}"),
                    0x100..0x10000 => format!("\\u{code:04x}"),
                    _ => format!("\\U{code:08x}"),
                });
            }
            character => output.push(character),
        }
    }
    output.push(quote);
    output
}

/// Python's `str.isprintable()` for one character.
fn printable(character: char) -> bool {
    character == ' '
        || !matches!(
            character.general_category(),
            GeneralCategory::Control
                | GeneralCategory::Format
                | GeneralCategory::Surrogate
                | GeneralCategory::PrivateUse
                | GeneralCategory::Unassigned
                | GeneralCategory::LineSeparator
                | GeneralCategory::ParagraphSeparator
                | GeneralCategory::SpaceSeparator
        )
}

fn is_option(word: &str) -> bool {
    word.starts_with('-') && word != "-"
}

fn refusal(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn printed(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

/// One line built from stored values, escaped for the terminal.
fn said(line: String) -> OperatorOutput {
    printed(format!("{}\n", escape_terminal_text(&line)))
}

fn refused(stderr: String) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr,
        ..OperatorOutput::default()
    }
}

fn failed(stderr: String) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr,
        ..OperatorOutput::default()
    }
}

fn no_such_option(option: &str) -> String {
    format!("No such option {}.", python_repr(option))
}

fn no_such_command(command: &str) -> String {
    format!("No such command {}.", python_repr(command))
}

/// A usage error as Click prints it, under the usage line that starts `help`.
fn misused(help: &str, message: &str) -> OperatorOutput {
    let usage = help.lines().next().unwrap_or_default();
    let command = usage
        .trim_start_matches("Usage: ")
        .split(" [OPTIONS]")
        .next()
        .unwrap_or_default();
    refused(format!(
        "{usage}\nTry '{command} --help' for help.\n\nError: {}\n",
        escape_terminal_text(message)
    ))
}
