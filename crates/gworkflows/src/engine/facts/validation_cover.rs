//! Pure command, source-tree and selector comparison for validation outcomes.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

use gobby_runtime::classifier::shlex;
use regex::Regex;
use time::OffsetDateTime;

use crate::evidence::command_equivalence::{
    canonical_command, classify_validation_command_equivalence, target_covers,
};
use crate::normalize::paths::normpath;
use crate::normalize::pyre::{py_isspace, py_splitlines, py_strip};

const SHELL_SEPARATORS: [&str; 4] = ["&&", "||", ";", "|"];
const SCOPE_OPTIONS: [&str; 5] = ["-k", "-m", "--filter", "--run", "-run"];

static PYTHON_LAUNCHER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^python(?:\d+(?:\.\d+)?)?$").expect("valid launcher pattern"));
static NO_TESTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^=+ no tests (?:collected|ran) in ").expect("valid no-tests pattern")
});
static COLLECTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?m)\bcollected [1-9]|\[[1-9]\d* items?\]|^[\s\x1c-\x1f]*(?:FAILED|PASSED)\b",
        r"|\b[1-9]\d* (?:passed|failed|errors?|skipped|xfailed|xpassed|deselected|selected)\b",
    ))
    .expect("valid collection pattern")
});
static ERROR_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[\s\x1c-\x1f]*ERROR\b.*$").expect("valid pytest error-line pattern")
});
static MISSING_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\AERROR: file or directory not found: ([^\s\x1c-\x1f]+)\z")
        .expect("valid missing-path pattern")
});
static CARGO_MISSING_PACKAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\Aerror: package ID specification `([^`]+)` did not match any packages\z")
        .expect("valid Cargo package diagnostic")
});
static CARGO_NEXTEST_WRAPPER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\Aerror: command `([^`]+)` exited with code 101\z")
        .expect("valid nextest wrapper diagnostic")
});
static CARGO_EXECUTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?m)^[\s\x1c-\x1f]*(?:Compiling|Checking|Finished|Running)\b|\brunning \d+ tests?\b|test result:",
        r"|^[\s\x1c-\x1f]*(?:PASS|FAIL|Summary)\b",
    ))
    .expect("valid Cargo execution pattern")
});

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ValidationOutcome {
    Success,
    Failure,
    Unknown,
}

#[derive(Clone)]
pub(super) struct ValidationSegment {
    pub command: String,
    pub categories: Vec<String>,
}

#[derive(Clone)]
pub(super) struct ValidationRun {
    pub command: String,
    pub order: u64,
    pub outcome: ValidationOutcome,
    pub started_at: OffsetDateTime,
    pub categories: Vec<String>,
    pub output: Option<String>,
    pub output_truncated: bool,
    pub exit_code: Option<i32>,
    pub validation_segments: Vec<ValidationSegment>,
}

impl ValidationRun {
    fn segments(&self) -> impl Iterator<Item = (&str, &[String])> {
        self.validation_segments
            .iter()
            .map(|segment| (segment.command.as_str(), segment.categories.as_slice()))
            .chain(
                self.validation_segments
                    .is_empty()
                    .then_some((self.command.as_str(), self.categories.as_slice())),
            )
    }
}

pub(super) fn shares_category(left: &[String], right: &[String]) -> bool {
    left.iter().any(|category| right.contains(category))
}

pub(super) fn run_covers(success: &ValidationRun, failure: &ValidationRun) -> bool {
    failure.segments().all(|(red_command, red_categories)| {
        let red_targets = command_targets(red_command);
        let (red_selectors, red_paths): (Vec<_>, Vec<_>) = red_targets
            .iter()
            .partition(|target| target.starts_with('-'));
        success.segments().any(|(green_command, green_categories)| {
            if !shares_category(green_categories, red_categories) {
                return false;
            }
            let green_targets = command_targets(green_command);
            let (green_selectors, green_paths): (Vec<_>, Vec<_>) = green_targets
                .iter()
                .partition(|target| target.starts_with('-'));
            green_selectors
                .iter()
                .all(|target| red_selectors.contains(target))
                && (green_paths.is_empty()
                    || (!red_paths.is_empty()
                        && red_paths
                            .iter()
                            .all(|red| green_paths.iter().any(|green| target_covers(green, red)))))
        })
    })
}

pub(super) fn run_targets(run: &ValidationRun) -> Vec<String> {
    let mut seen = BTreeSet::new();
    run.segments()
        .flat_map(|(command, _)| command_targets(command))
        .filter(|target| seen.insert(target.clone()))
        .collect()
}

fn command_targets(command: &str) -> Vec<String> {
    let Ok(tokens) = shlex::split(command) else {
        return Vec::new();
    };
    let mut words = tokens.into_iter().peekable();
    let mut tokens = Vec::new();
    while let Some(token) = words.next() {
        if PYTHON_LAUNCHER.is_match(&token) && words.peek().is_some_and(|word| word == "-m") {
            let marker = words.next().expect("peeked module marker");
            if words.next().is_some() {
                continue;
            }
            tokens.extend([token, marker]);
            break;
        }
        tokens.push(token);
    }
    let cargo = tokens
        .iter()
        .find(|token| !token.contains('='))
        .is_some_and(|token| token == "cargo");
    let mut targets = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let scoped = SCOPE_OPTIONS.contains(&token.as_str())
            || (cargo && matches!(token.as_str(), "-p" | "--package"));
        if scoped && let Some(value) = tokens.get(index + 1) {
            if value.contains('/') || has_suffix(value) {
                let value = normalized_target(value);
                if is_cover_target(value) {
                    targets.push(value.to_owned());
                }
            } else {
                targets.push(format!("{token}:{value}"));
            }
            continue;
        }
        if token.starts_with('-')
            || token.contains('=')
            || matches!(token.as_str(), "&&" | "||" | ";")
        {
            continue;
        }
        let value = normalized_target(token);
        if is_cover_target(value) {
            targets.push(value.to_owned());
        }
    }
    targets
}

fn normalized_target(target: &str) -> &str {
    target
        .strip_prefix("./")
        .unwrap_or(target)
        .trim_end_matches('/')
}

pub(super) fn node_path(target: &str) -> &str {
    target.split_once("::").map_or(target, |(path, _)| path)
}

pub(super) fn has_suffix(value: &str) -> bool {
    path_suffix(value).is_some()
}

// Python 3.14 ignores leading dots and counts a trailing dot as a suffix.
fn path_suffix(value: &str) -> Option<&str> {
    let name = Path::new(value).file_name()?.to_str()?;
    let (_, suffix) = name.trim_start_matches('.').rsplit_once('.')?;
    Some(suffix)
}

fn is_cover_target(target: &str) -> bool {
    let path = node_path(target);
    path_suffix(path).is_some_and(|suffix| {
        matches!(
            suffix.to_ascii_lowercase().as_str(),
            "py" | "pyi" | "rs" | "ts" | "tsx" | "js" | "mjs" | "cjs" | "go"
        )
    }) || path
        .replace('\\', "/")
        .split('/')
        .any(|component| matches!(component, "tests" | "src" | "crates"))
}

pub(super) fn cargo_package_selection_failed(failure: &ValidationRun) -> bool {
    if failure.exit_code != Some(101)
        || failure.output_truncated
        || !failure.categories.iter().any(|category| category == "test")
        || classify_validation_command_equivalence(&failure.command).wrapped
    {
        return false;
    }
    let Some(output) = failure
        .output
        .as_deref()
        .filter(|output| !output.is_empty())
    else {
        return false;
    };
    let Some(command) = canonical_command(&failure.command) else {
        return false;
    };
    let Ok(tokens) = shlex::split(&command) else {
        return false;
    };
    if tokens.iter().any(|token| token == "&&") {
        return false;
    }
    let tokens = match tokens.as_slice() {
        [uv, run, rest @ ..] if uv == "uv" && run == "run" => rest,
        tokens => tokens,
    };
    let nextest = matches!(tokens, [cargo, nextest, run, ..]
        if cargo == "cargo" && nextest == "nextest" && run == "run");
    if !nextest && !matches!(tokens, [cargo, test, ..] if cargo == "cargo" && test == "test") {
        return false;
    }
    let args = before_forwarded(tokens);
    let lines: Vec<_> = py_splitlines(output)
        .into_iter()
        .map(py_strip)
        .filter(|line| !line.is_empty())
        .collect();
    let mut missing = lines
        .iter()
        .filter_map(|line| CARGO_MISSING_PACKAGE.captures(line));
    let Some(capture) = missing.next() else {
        return false;
    };
    let package = &capture[1];
    if missing.next().is_some()
        || !selects_package(args, package)
        || CARGO_EXECUTION.is_match(output)
        || COLLECTED.is_match(output)
    {
        return false;
    }
    lines.into_iter().all(|line| {
        !line.starts_with("error:")
            || CARGO_MISSING_PACKAGE.is_match(line)
            || (nextest && matching_nextest_wrapper(line, package))
    })
}

fn matching_nextest_wrapper(line: &str, package: &str) -> bool {
    let Some(capture) = CARGO_NEXTEST_WRAPPER.captures(line) else {
        return false;
    };
    let Some(command) = canonical_command(&capture[1]) else {
        return false;
    };
    let Ok(tokens) = shlex::split(&command) else {
        return false;
    };
    if !matches!(tokens.as_slice(), [cargo, test, _, ..]
        if Path::new(cargo).file_name().is_some_and(|name| name == "cargo") && test == "test")
        || tokens.iter().any(|token| token == "&&")
    {
        return false;
    }
    let args = before_forwarded(&tokens);
    args.iter().any(|arg| arg == "--no-run") && selects_package(args, package)
}

fn before_forwarded(tokens: &[String]) -> &[String] {
    &tokens[..tokens
        .iter()
        .position(|token| token == "--")
        .unwrap_or(tokens.len())]
}

fn selects_package(args: &[String], package: &str) -> bool {
    args.windows(2)
        .any(|pair| pair[0] == "--package" && pair[1] == package)
}

pub(super) fn missing_targets(failure: &ValidationRun) -> Option<BTreeSet<String>> {
    let output = failure
        .output
        .as_deref()
        .filter(|output| !output.is_empty())?;
    if failure.output_truncated
        || !(failure.exit_code == Some(4) || NO_TESTS.is_match(output))
        || COLLECTED.is_match(output)
    {
        return None;
    }
    let missing: BTreeSet<_> = ERROR_LINE
        .find_iter(output)
        .map(|line| {
            let capture = MISSING_PATH.captures(py_strip(line.as_str()))?;
            Some(normalized_target(&capture[1]).to_owned())
        })
        .collect::<Option<_>>()?;
    let original = run_targets(failure);
    (!missing.is_empty() && missing.iter().all(|target| original.contains(target)))
        .then_some(missing)
}

pub(super) fn remove_missing_targets(
    failure: &ValidationRun,
    missing: &BTreeSet<String>,
) -> Option<ValidationRun> {
    let remove = |command: &str| {
        let Ok(tokens) = shlex::split(command) else {
            return command.to_owned();
        };
        shlex::join(
            tokens
                .into_iter()
                .filter(|token| !missing.contains(normalized_target(token))),
        )
    };
    let mut narrowed = failure.clone();
    narrowed.command = remove(&narrowed.command);
    for segment in &mut narrowed.validation_segments {
        segment.command = remove(&segment.command);
    }
    let has_survivor = narrowed
        .segments()
        .any(|(command, _)| !command_targets(command).is_empty());
    has_survivor.then_some(narrowed)
}

#[derive(PartialEq, Eq)]
pub(super) struct SourceTree {
    pub directory: Option<String>,
    pub pythonpath: Vec<String>,
}

pub(super) fn source_tree(
    command: &str,
    base: Option<&str>,
    home: Option<&str>,
) -> Option<SourceTree> {
    let mut tree = SourceTree {
        directory: base.map(str::to_owned),
        pythonpath: Vec::new(),
    };
    let Ok(tokens) = shlex::split(command) else {
        return Some(tree);
    };
    for (index, token) in tokens.iter().enumerate() {
        let next = tokens.get(index + 1).map(String::as_str);
        let (option, inline) = token.split_once('=').unwrap_or((token, ""));
        if token == "cd" && (index == 0 || is_separator(&tokens[index - 1])) {
            if let Some(next) = next {
                tree.directory = Some(resolve(tree.directory.as_deref(), next, home)?);
            }
        } else if matches!(option, "--directory" | "--project") {
            let value = if inline.is_empty() {
                next
            } else {
                Some(inline)
            };
            if let Some(value) = value
                && (option == "--directory" || !segment_passes_directory(&tokens, index))
            {
                tree.directory = Some(resolve(tree.directory.as_deref(), value, home)?);
            }
        } else if option == "PYTHONPATH" && !inline.is_empty() {
            tree.pythonpath = inline
                .split(':')
                .map(|part| {
                    resolve(
                        tree.directory.as_deref(),
                        if part.is_empty() { "." } else { part },
                        home,
                    )
                })
                .collect::<Option<_>>()?;
        } else {
            let override_ini = match token.as_str() {
                "-o" | "--override-ini" => next,
                _ => token.strip_prefix("--override-ini=").or_else(|| {
                    token
                        .strip_prefix("-o")
                        .filter(|value| value.starts_with("pythonpath="))
                }),
            };
            if let Some(value) = override_ini
                && let Some((key, paths)) = value.split_once('=')
                && py_strip(key) == "pythonpath"
            {
                let paths: Vec<_> = paths
                    .split(py_isspace)
                    .filter(|part| !part.is_empty())
                    .map(|part| resolve(tree.directory.as_deref(), part, home))
                    .collect::<Option<_>>()?;
                if !paths.is_empty() {
                    tree.pythonpath = paths;
                }
            }
        }
    }
    Some(tree)
}

fn is_separator(token: &str) -> bool {
    SHELL_SEPARATORS.contains(&token)
}

fn segment_passes_directory(tokens: &[String], index: usize) -> bool {
    let start = tokens[..index]
        .iter()
        .rposition(|token| is_separator(token))
        .map_or(0, |at| at + 1);
    tokens[start..]
        .iter()
        .take_while(|token| !is_separator(token))
        .any(|token| {
            token
                .split_once('=')
                .map_or(token.as_str(), |(option, _)| option)
                == "--directory"
        })
}

fn resolve(directory: Option<&str>, value: &str, home: Option<&str>) -> Option<String> {
    let expanded;
    let value = if value == "~" || value.starts_with("~/") {
        let home = home?.trim_end_matches('/');
        let remainder = &value[1..];
        if home.is_empty() && remainder.is_empty() {
            "/"
        } else {
            expanded = format!("{home}{remainder}");
            &expanded
        }
    } else if value.starts_with('~') {
        return None;
    } else {
        value
    };
    let joined =
        directory.map_or_else(|| value.to_owned(), |directory| join_path(directory, value));
    Some(normpath(&joined))
}

pub(super) fn join_path(directory: &str, value: &str) -> String {
    Path::new(directory)
        .join(value)
        .to_string_lossy()
        .into_owned()
}
