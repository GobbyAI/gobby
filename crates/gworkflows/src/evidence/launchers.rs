//! Shell structure for validation evidence: exit-preserving prefix normalization, the
//! literal-preserving validation shell parser, and launcher resolution down to the first
//! executable.
//!
//! Ports `gobby.config.validation_detection.normalize_validation_evidence_command`
//! (validation_detection.py:674-790), `gobby.tasks.command_equivalence.parse_validation_shell`
//! (command_equivalence.py:18-78) and `gobby.tasks.validation_launchers`
//! (validation_launchers.py:1-301).

use std::sync::LazyLock;

use gobby_runtime::classifier::shlex::{self, ParsedShellCommand};
use gobby_runtime::classifier::{
    VALIDATION_LAUNCHER_HEADS, unwrap_env_tokens, unwrap_nice_tokens,
    unwrap_validation_launcher_tokens,
};
use gobby_runtime::pystr::{isspace, lower, strip};
use regex::Regex;

/// `SHELL_COMMAND_WRAPPERS` (validation_launchers.py:16-28).
pub const SHELL_COMMAND_WRAPPERS: [&str; 11] = [
    "bash", "fish", "sh", "zsh", "dash", "ksh", "mksh", "ash", "yash", "csh", "tcsh",
];

/// The wrapper nesting depth after which normalization stops (validation_detection.py:26).
const MAX_WRAPPER_NORMALIZATION_DEPTH: usize = 8;

const UV_DIRECT_COMMANDS: [&str; 8] = [
    "pip", "lock", "sync", "tree", "version", "build", "export", "format",
];

const UV_VALUE_OPTIONS: [&str; 38] = [
    "--allow-insecure-host",
    "--cache-dir",
    "--color",
    "--config-file",
    "--config-setting",
    "--directory",
    "--env-file",
    "--extra",
    "--no-extra",
    "--group",
    "--no-group",
    "--only-group",
    "--package",
    "--project",
    "--python",
    "--python-preference",
    "--python-platform",
    "--with",
    "--with-editable",
    "--with-requirements",
    "--from",
    "--index",
    "--default-index",
    "--index-url",
    "--extra-index-url",
    "--index-strategy",
    "--find-links",
    "--keyring-provider",
    "--link-mode",
    "--prerelease",
    "--exclude-newer",
    "--no-binary-package",
    "--resolution",
    "-C",
    "-p",
    "-w",
    "-i",
    "-f",
];

fn is_uv_value_option(option: &str) -> bool {
    UV_VALUE_OPTIONS.contains(&option)
}

const UV_FLAG_OPTIONS: [&str; 30] = [
    "--no-sync",
    "--reinstall",
    "--frozen",
    "--locked",
    "--offline",
    "--no-progress",
    "--no-config",
    "--isolated",
    "--no-project",
    "--no-env-file",
    "--active",
    "--all-packages",
    "--all-extras",
    "--all-groups",
    "--no-default-groups",
    "--no-dev",
    "--only-dev",
    "--no-editable",
    "--exact",
    "--no-index",
    "--no-python-downloads",
    "--managed-python",
    "--no-managed-python",
    "--no-cache",
    "--quiet",
    "--verbose",
    "--system-certs",
    "-n",
    "-q",
    "-v",
];

/// `directory_options` also skips the operand of these sudo-style options
/// (validation_launchers.py:194-210).
const SUDO_VALUE_OPTIONS: [&str; 13] = [
    "-u",
    "-g",
    "-h",
    "-p",
    "-C",
    "-T",
    "--user",
    "--group",
    "--host",
    "--prompt",
    "--close-from",
    "--command-timeout",
    "--preserve-env",
];

const PREFIX_LAUNCHERS: [&str; 9] = [
    "timeout",
    "gtimeout",
    "time",
    "exec",
    "command",
    "xargs",
    "stdbuf",
    "sudo",
    "caffeinate",
];

/// Python `\s` in a `str` pattern: Unicode whitespace plus U+001C to U+001F.
const PY_SPACE: &str = r"[\s\x1c-\x1f]";

static RTK_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"\A(uv{PY_SPACE}+run{PY_SPACE}+)?rtk{PY_SPACE}+(?:(?:proxy|bypass){PY_SPACE}+)?(?:--{PY_SPACE}+)?"
    ))
    .expect("rtk prefix pattern compiles")
});

/// `command_equivalence._TOKEN` (command_equivalence.py:20-24), anchored for slicing.
static VALIDATION_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\A(?:(?P<redirect>\d*(?:>>|>\||>&|>)|&>>?)|(?P<operator>&&|\|\||\|&|[;&|\n])|(?P<word>(?:[^\s\x1c-\x1f;&|<>()'"\\]+|\\.|'[^']*'|"(?:\\.|[^"\\])*")+))"#,
    )
    .expect("validation token pattern compiles")
});

/// `ENV_ASSIGNMENT_PREFIX.match(token)`: `[A-Za-z_][A-Za-z0-9_]*=` at the start
/// (validation_launchers.py:15; the same pattern as validation_detection.py:28).
pub fn env_assignment_prefix(token: &str) -> bool {
    env_assignment_at(&token.chars().collect::<Vec<_>>(), 0)
}

fn env_assignment_at(chars: &[char], start: usize) -> bool {
    match chars.get(start) {
        Some(first) if first.is_ascii_alphabetic() || *first == '_' => {}
        _ => return false,
    }
    for ch in chars.iter().skip(start + 1) {
        if *ch == '=' {
            return true;
        }
        if !(ch.is_ascii_alphanumeric() || *ch == '_') {
            return false;
        }
    }
    false
}

/// `os.path.basename` on POSIX: the text after the last `/` (empty after a trailing slash).
pub fn basename(token: &str) -> &str {
    token.rsplit_once('/').map_or(token, |(_, name)| name)
}

/// `normalize_validation_evidence_command` (validation_detection.py:674-723): remove
/// exit-preserving prefixes (`cd ... &&`, `export A=1 &&`, `env A=1`, assignments, `rtk`),
/// then unwrap `nice`, `env` and the validation launchers in any order and nesting.
///
/// `env -C` directories of a successful unwrap are pushed to `directories`.
pub fn normalize_validation_evidence_command(
    command: &str,
    mut directories: Option<&mut Vec<String>>,
) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut cursor = skip_whitespace(&chars, 0);
    loop {
        let next =
            consume_cd_prefix(&chars, cursor).or_else(|| consume_export_prefix(&chars, cursor));
        let Some(next) = next else { break };
        cursor = skip_whitespace(&chars, next);
    }
    let env_start = cursor;
    let env_command = env_command_prefix_end(&chars, cursor);
    if let Some(end) = env_command {
        cursor = end;
    }
    while env_assignment_at(&chars, cursor) {
        let Some(word_end) = shell_word_end(&chars, cursor) else {
            break;
        };
        if !chars.get(word_end).is_some_and(|ch| isspace(*ch)) {
            break;
        }
        cursor = skip_whitespace(&chars, word_end);
    }
    if env_command.is_some() && chars.get(cursor) == Some(&'-') {
        let delimiter_end = cursor + 2;
        if chars.get(cursor + 1) == Some(&'-')
            && chars.get(delimiter_end).is_some_and(|ch| isspace(*ch))
        {
            cursor = skip_whitespace(&chars, delimiter_end);
        } else {
            // An env option after the assignments: leave the whole form as written.
            cursor = env_start;
        }
    }
    let rest: String = chars.get(cursor..).unwrap_or_default().iter().collect();
    let core = RTK_PREFIX.replacen(strip(&rest), 1, "${1}").into_owned();
    let parsed = shlex::parse_shell_command(&core);
    if parsed.segments.len() == 1 && parsed.operators.is_empty() {
        let mut tokens = parsed.segments[0].clone();
        let mut changed = false;
        for _ in 0..MAX_WRAPPER_NORMALIZATION_DEPTH {
            let inner = unwrap_nice_tokens(&tokens)
                .or_else(|| unwrap_env_tokens(&tokens, directories.as_deref_mut()))
                .or_else(|| unwrap_validation_launcher_tokens(&tokens));
            let Some(inner) = inner else { break };
            tokens = inner;
            changed = true;
        }
        if changed {
            // Native execution can insert RTK inside uv after the wrapper prefix.
            return RTK_PREFIX
                .replacen(&shlex::join(&tokens), 1, "${1}")
                .into_owned();
        }
    }
    core
}

/// `_EVIDENCE_ENV_COMMAND_PREFIX.match(command, cursor)`:
/// `(?:\S*/)?env\s+(?=[A-Za-z_][A-Za-z0-9_]*=)`. The non-space run at `cursor` must be
/// `env` or end in `/env`; the end is after all following whitespace.
fn env_command_prefix_end(chars: &[char], cursor: usize) -> Option<usize> {
    let mut run_end = cursor;
    while chars.get(run_end).is_some_and(|ch| !isspace(*ch)) {
        run_end += 1;
    }
    let run = chars.get(cursor..run_end)?;
    let is_env = run.ends_with(&['e', 'n', 'v']) && (run.len() == 3 || run[run.len() - 4] == '/');
    if !is_env || run_end >= chars.len() {
        return None;
    }
    let end = skip_whitespace(chars, run_end);
    env_assignment_at(chars, end).then_some(end)
}

/// `_evidence_consume_cd_prefix` (validation_detection.py:726-743).
fn consume_cd_prefix(chars: &[char], cursor: usize) -> Option<usize> {
    if chars.get(cursor..cursor + 2) != Some(&['c', 'd'][..]) {
        return None;
    }
    let name_end = cursor + 2;
    if !chars.get(name_end).is_some_and(|ch| isspace(*ch)) {
        return None;
    }
    let path_start = skip_whitespace(chars, name_end);
    let mut operator_start = shell_word_end(chars, path_start)?;
    while chars
        .get(operator_start)
        .is_some_and(|ch| matches!(ch, ' ' | '\t' | '\r'))
    {
        operator_start += 1;
    }
    match chars.get(operator_start..) {
        Some(['\n', ..]) => Some(operator_start + 1),
        Some(['&', '&', ..]) => Some(operator_start + 2),
        _ => None,
    }
}

/// `_evidence_consume_export_prefix` (validation_detection.py:746-764).
fn consume_export_prefix(chars: &[char], cursor: usize) -> Option<usize> {
    let export = ['e', 'x', 'p', 'o', 'r', 't'];
    if chars.get(cursor..cursor + export.len()) != Some(&export[..]) {
        return None;
    }
    let mut cursor = cursor + export.len();
    if !chars.get(cursor).is_some_and(|ch| isspace(*ch)) {
        return None;
    }
    let mut consumed_assignment = false;
    while cursor < chars.len() {
        cursor = skip_whitespace(chars, cursor);
        if matches!(chars.get(cursor..), Some(['&', '&', ..])) {
            return consumed_assignment.then_some(cursor + 2);
        }
        if !env_assignment_at(chars, cursor) {
            return None;
        }
        cursor = shell_word_end(chars, cursor)?;
        consumed_assignment = true;
    }
    None
}

/// `_evidence_shell_word_end` (validation_detection.py:767-786).
fn shell_word_end(chars: &[char], start: usize) -> Option<usize> {
    let mut cursor = start;
    let mut quote: Option<char> = None;
    while let Some(&ch) = chars.get(cursor) {
        if let Some(open) = quote {
            if ch == open {
                quote = None;
            } else if ch == '\\' && open == '"' && cursor + 1 < chars.len() {
                cursor += 1;
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch == '\\' && cursor + 1 < chars.len() {
            cursor += 1;
        } else if isspace(ch) || ";&|()".contains(ch) {
            break;
        }
        cursor += 1;
    }
    (cursor != start && quote.is_none()).then_some(cursor)
}

/// `_evidence_skip_whitespace` (validation_detection.py:789-792).
fn skip_whitespace(chars: &[char], mut cursor: usize) -> usize {
    while chars.get(cursor).is_some_and(|ch| isspace(*ch)) {
        cursor += 1;
    }
    cursor
}

/// `parse_validation_shell` (command_equivalence.py:29-78): parse the supported
/// exit-preserving shell subset, keeping quoted literals. Input redirects, substitutions
/// and compound constructs yield an empty parse.
pub fn parse_validation_shell(command: &str) -> ParsedShellCommand {
    let empty = ParsedShellCommand::default;
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut operators: Vec<String> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut cursor = 0;
    let mut redirect: Option<String> = None;
    while let Some(ch) = command.get(cursor..).and_then(|rest| rest.chars().next()) {
        if matches!(ch, ' ' | '\t' | '\r') {
            cursor += ch.len_utf8();
            continue;
        }
        let Some(captures) = VALIDATION_TOKEN.captures(&command[cursor..]) else {
            return empty();
        };
        let Some(whole) = captures.get(0) else {
            return empty();
        };
        cursor += whole.end();
        let raw = whole.as_str();
        if captures.name("redirect").is_some() {
            if redirect.is_some() {
                return empty();
            }
            redirect = Some(raw.to_owned());
        } else if captures.name("operator").is_some() {
            if redirect.is_some() || current.is_empty() {
                return empty();
            }
            segments.push(std::mem::take(&mut current));
            operators.push(raw.to_owned());
        } else {
            // Reject expansion outside single quotes, including inside double quotes.
            if shlex::has_shell_expansion(raw) {
                return empty();
            }
            let Ok(mut words) = shlex::split(raw) else {
                return empty();
            };
            if words.len() != 1 {
                return empty();
            }
            let word = words.remove(0);
            if let Some(open) = redirect.take() {
                if open.ends_with(">&") && word != "1" && word != "2" {
                    return empty();
                }
            } else {
                current.push(word);
            }
        }
    }
    if redirect.is_some() {
        return empty();
    }
    if !current.is_empty() {
        segments.push(current);
    }
    ParsedShellCommand {
        segments,
        operators,
        ..ParsedShellCommand::default()
    }
}

/// `first_executable` (validation_launchers.py:110-177): resolve the first segment through
/// assignments, `busybox <shell>`, uv, prefix launchers, `env`, `rtk` and the validation
/// launchers to `(executable lowercased basename, arguments)`. `None` when a launcher's
/// grammar is not proven, or for `nice`.
///
/// Directory-changing options met on the way are pushed to `directories`, `None` for a
/// form that cannot prove repository ownership.
pub fn first_executable(
    parsed: &ParsedShellCommand,
    mut directories: Option<&mut Vec<Option<String>>>,
) -> Option<(String, Vec<String>)> {
    let mut tokens: Vec<String> = parsed.segments.first()?.clone();
    while let Some(head) = tokens.first() {
        if env_assignment_prefix(head) {
            tokens.remove(0);
            continue;
        }
        let executable = lower(basename(head));
        let arguments: Vec<String> = tokens[1..].to_vec();
        if executable == "busybox"
            && arguments
                .first()
                .is_some_and(|shell| SHELL_COMMAND_WRAPPERS.contains(&lower(shell).as_str()))
        {
            tokens = arguments;
            continue;
        }
        if executable == "uv" || executable == "uvx" {
            let uv_arguments = if executable == "uv" {
                arguments
            } else {
                std::iter::once("run".to_owned()).chain(arguments).collect()
            };
            let inner = uv_run_arguments(&uv_arguments, directories.as_deref_mut())?;
            if inner.first().is_some_and(|head| head == "uv")
                && inner
                    .get(1)
                    .is_some_and(|command| UV_DIRECT_COMMANDS.contains(&command.as_str()))
            {
                return Some(("uv".to_owned(), inner[1..].to_vec())); // Proven direct uv subcommand.
            }
            tokens = inner;
        } else if PREFIX_LAUNCHERS.contains(&executable.as_str()) {
            let inner = launcher_arguments(&executable, &arguments)?;
            if executable == "sudo"
                && let Some(directories) = directories.as_deref_mut()
            {
                directory_options(&arguments[..arguments.len() - inner.len()], directories);
            }
            tokens = inner;
        } else if executable == "env" {
            let mut env_directories: Vec<String> = Vec::new();
            let inner = unwrap_env_tokens(&tokens, Some(&mut env_directories))?;
            if let Some(directories) = directories.as_deref_mut() {
                directories.extend(env_directories.into_iter().map(Some));
            }
            tokens = inner;
        } else if executable == "rtk" {
            let mut rest: &[String] = &arguments;
            if rest
                .first()
                .is_some_and(|word| word == "proxy" || word == "bypass")
            {
                rest = &rest[1..];
            }
            if rest.first().is_some_and(|word| word == "--") {
                rest = &rest[1..];
            }
            if rest.first().is_some_and(|word| word.starts_with('-')) {
                return None;
            }
            tokens = rest.to_vec();
        } else if VALIDATION_LAUNCHER_HEADS.contains(&executable.as_str()) {
            tokens = unwrap_validation_launcher_tokens(&tokens)?;
        } else if executable == "nice" {
            return None; // Normalization already removed every proven nice prefix.
        } else {
            return Some((executable, arguments));
        }
    }
    None
}

/// `directory_options` (validation_launchers.py:180-210).
pub fn directory_options(arguments: &[String], directories: &mut Vec<Option<String>>) {
    let mut options = arguments.iter();
    while let Some(token) = options.next() {
        let (option, value) = match token.split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None => (token.as_str(), None),
        };
        if matches!(option, "--directory" | "--chdir" | "-D") {
            let directory = match value {
                Some(value) => Some(value.to_owned()),
                None => options.next().cloned(),
            };
            directories.push(directory);
        } else if let Some(attached) = token.strip_prefix("-D") {
            directories.push((!attached.is_empty()).then(|| attached.to_owned()));
        } else if matches!(option, "--chroot" | "-R") || token.starts_with("-R") {
            // A different filesystem cannot prove repository ownership.
            directories.push(None);
        } else if value.is_none()
            && (is_uv_value_option(option) || SUDO_VALUE_OPTIONS.contains(&option))
        {
            options.next();
        }
    }
}

/// `_uv_run_arguments` (validation_launchers.py:213-257): resolve only known uv options,
/// stopping at the child command boundary.
fn uv_run_arguments(
    arguments: &[String],
    directories: Option<&mut Vec<Option<String>>>,
) -> Option<Vec<String>> {
    let mut index = 0;
    let mut seen_run = false;
    let mut module = false;
    while let Some(token) = arguments.get(index) {
        if !seen_run && token == "run" {
            seen_run = true;
            index += 1;
            continue;
        }
        if seen_run && token == "--" {
            index += 1;
            break;
        }
        if !token.starts_with('-') {
            if seen_run {
                break;
            }
            if UV_DIRECT_COMMANDS.contains(&token.as_str()) {
                let mut child = vec!["uv".to_owned()];
                child.extend_from_slice(&arguments[index..]);
                return Some(child);
            }
            return None;
        }
        if seen_run && (token == "-m" || token == "--module") {
            module = true;
            index += 1;
            continue;
        }
        let (option, value) = match token.split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None => (token.as_str(), None),
        };
        if is_uv_value_option(option) {
            match value {
                Some("") => return None,
                Some(_) => index += 1,
                None if index + 1 < arguments.len() => index += 2,
                None => return None,
            }
        } else if UV_FLAG_OPTIONS.contains(&token.as_str()) || quiet_verbose_run(token) {
            index += 1;
        } else if token.chars().count() > 2 && is_uv_value_option(&first_chars(token, 2)) {
            index += 1; // Attached short-option operand, e.g. -p3.14.
        } else {
            return None;
        }
    }
    let child = arguments.get(index..).unwrap_or_default();
    if !seen_run || child.is_empty() {
        return None;
    }
    if let Some(directories) = directories {
        directory_options(&arguments[..index], directories);
    }
    if module {
        let mut inner = vec!["python".to_owned(), "-m".to_owned()];
        inner.extend_from_slice(child);
        return Some(inner);
    }
    Some(child.to_vec())
}

/// `re.fullmatch(r"-[qv]+", token)`.
fn quiet_verbose_run(token: &str) -> bool {
    token
        .strip_prefix('-')
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|ch| ch == 'q' || ch == 'v'))
}

/// `token[:count]` in code points.
fn first_chars(token: &str, count: usize) -> String {
    token.chars().take(count).collect()
}

/// `_launcher_arguments` (validation_launchers.py:260-301): resolve bounded prefix options;
/// unknown options never hide the child.
fn launcher_arguments(executable: &str, arguments: &[String]) -> Option<Vec<String>> {
    let executable = if executable == "gtimeout" {
        "timeout"
    } else {
        executable
    };
    let (flags, values): (&[&str], &[&str]) = match executable {
        "timeout" => (
            &["--foreground", "--preserve-status", "--verbose", "-v"],
            &["-s", "--signal", "-k", "--kill-after"],
        ),
        "time" => (&["-p"], &[]),
        "exec" => (&["-c", "-l"], &["-a"]),
        "command" => (&["-p"], &[]),
        "stdbuf" => (&[], &["-i", "-o", "-e", "--input", "--output", "--error"]),
        "sudo" => (
            &[
                "-n",
                "-E",
                "-H",
                "-S",
                "-k",
                "--non-interactive",
                "--preserve-env",
                "--set-home",
            ],
            &[
                "-u",
                "-g",
                "-h",
                "-p",
                "-C",
                "-T",
                "-R",
                "-D",
                "--user",
                "--group",
                "--host",
                "--prompt",
                "--close-from",
                "--command-timeout",
                "--chroot",
                "--chdir",
                "--preserve-env",
            ],
        ),
        "caffeinate" => (&["-d", "-i", "-m", "-s", "-u"], &["-t", "-w"]),
        "xargs" => (
            &[
                "-0",
                "-r",
                "-t",
                "-x",
                "--null",
                "--no-run-if-empty",
                "--verbose",
            ],
            &[
                "-n",
                "-P",
                "-E",
                "-L",
                "-s",
                "--max-args",
                "--max-procs",
                "--eof",
                "--max-lines",
                "--max-chars",
                "-d",
                "--delimiter",
            ],
        ),
        _ => return None,
    };
    let mut index = 0;
    while let Some(token) = arguments.get(index).filter(|token| token.starts_with('-')) {
        if token == "--" {
            index += 1;
            break;
        }
        let (option, value) = match token.split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None => (token.as_str(), None),
        };
        if flags.contains(&token.as_str()) {
            index += 1;
        } else if values.contains(&option) {
            match value {
                Some("") => return None,
                Some(_) => index += 1,
                None if index + 1 < arguments.len() => index += 2,
                None => return None,
            }
        } else if token.chars().count() > 2 && values.contains(&first_chars(token, 2).as_str()) {
            index += 1;
        } else {
            return None;
        }
    }
    if executable == "timeout" {
        index += 1; // Duration is a launcher operand, never the child executable.
    }
    arguments
        .get(index..)
        .filter(|child| !child.is_empty())
        .map(<[String]>::to_vec)
}
