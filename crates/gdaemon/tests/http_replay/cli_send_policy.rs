//! The CLI send policy, applied before the sealed CLI observer spawns a cli case.
//!
//! The policy is `tests/contracts/cli_send_policy.json`, the file the Python recorder's
//! `tests/contracts/cli_send_policy.py` reads; there is no second copy. [`check_cli_send`] applies
//! the same rules in the same order, so a replay runs exactly the argv recording ran, and refuses
//! what recording refuses:
//!
//! - the invocation gives only `argv`, `stdin`, `timeout_s`, `sandbox`, `cwd`, `archive`,
//!   `plan`, `reset_service_start`, `transcript_archive`, `aged_build_cache` and
//!   `uninstalled_home`, a boolean `reset_service_start`, an `uninstalled_home` that is `true`
//!   and names no path, a `transcript_archive` that selects a listed external ID,
//!   an `aged_build_cache` that selects a listed build folder, a `cwd` that names a fixture
//!   `tests/contracts/cli_cwd_fixtures.json` lists, an
//!   `archive` (beside the `archive` cwd only) that names an archive variant that file lists, a
//!   `plan` (beside the `plan` cwd only) that names a plan variant that file lists, and a
//!   `sandbox` mode that is a name the policy defines and, when the policy lists the case's ledger row, one that
//!   row declares;
//! - a `ledger_key`, when given, is a string, and the argv is a list of strings;
//! - the mode's rules hold: `external_argv` (must, may or must not declare that side effect) and
//!   `help_flag` (`--help` in the argv);
//! - after `@root:home@`, `@root:cwd@` and `@run:database_url@` expand to the sealed home, the
//!   sealed cwd and the run database, no argument holds a placeholder;
//! - no short option carries a path-like, URL or DSN value attached to it (`-o/etc/hosts`);
//! - a URL argument (one holding `://`, or whose `urlsplit` scheme the policy lists) uses a listed
//!   scheme: `http` and `https` name a loopback host on no reserved port, and `postgres` and
//!   `postgresql` are exactly the run database, in a mode whose `database_url_argv` is true;
//! - a keyword-style DSN argument (a `dbname=`, `host=`, `port=`, `user=` or `password=` token) is
//!   likewise exactly the run database in such a mode;
//! - the text after the first `=` of a positional `key=value` argument takes the URL and DSN rules
//!   as well;
//! - an argv names `@run:database_url@` only when the run has a database URL, so the placeholder
//!   never expands to an empty argument;
//! - any other path-like argument resolves, symlinks followed, under the sealed home or cwd, with
//!   no `..` segment and no `~` prefix.
//!
//! The URL split is a port of CPython's `urllib.parse.urlsplit` for the parts the rules read
//! (scheme, netloc, bracketed host, hostname and port). Where it cannot match CPython exactly (an
//! IPv6 zone, a non-ASCII netloc), it refuses. A refusal masks a URL's userinfo and never shows a
//! DSN's text.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value, json};

use super::corpus::Case;

#[cfg(test)]
#[path = "cli_send_policy/spawn_tests.rs"]
mod spawn_tests;
#[cfg(test)]
#[path = "cli_send_policy/tests.rs"]
mod tests;

/// The policy file both recorders read.
pub(super) const POLICY_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/cli_send_policy.json"
);

/// The shared cwd fixture file, which the Python recorder reads too; a case's `cwd` names one of
/// its `fixtures`.
pub(super) const CWD_FIXTURES_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/cli_cwd_fixtures.json"
);

const MODE_KEY: &str = "sandbox";
const CWD_KEY: &str = "cwd";
/// The archive variant an `archive` cwd case runs beside, one the shared fixture file lists.
pub(super) const ARCHIVE_KEY: &str = "archive";
/// The plan file variant a `plan` cwd case runs beside, one the shared fixture file lists.
pub(super) const PLAN_KEY: &str = "plan";
pub(super) const RESET_SERVICE_START_KEY: &str = "reset_service_start";
pub(super) const TRANSCRIPT_ARCHIVE_KEY: &str = "transcript_archive";
pub(super) const AGED_BUILD_CACHE_KEY: &str = "aged_build_cache";
/// Runs the case in its own sealed home with no install: no `bootstrap.yaml` and no `bin/gdaemon`.
pub(super) const UNINSTALLED_HOME_KEY: &str = "uninstalled_home";
/// The keys a cli invocation may give. Any other key, a misspelled mode key among them, is refused.
const INVOCATION_KEYS: [&str; 11] = [
    "argv",
    "stdin",
    "timeout_s",
    MODE_KEY,
    CWD_KEY,
    ARCHIVE_KEY,
    PLAN_KEY,
    RESET_SERVICE_START_KEY,
    TRANSCRIPT_ARCHIVE_KEY,
    AGED_BUILD_CACHE_KEY,
    UNINSTALLED_HOME_KEY,
];
/// The cwd fixture an `archive` variant goes with.
const ARCHIVE_CWD: &str = "archive";
/// The cwd fixture a `plan` variant goes with.
const PLAN_CWD: &str = "plan";
/// Each fixture variant key and the cwd fixture it requires, if any.
const VARIANT_KEYS: [(&str, Option<&str>); 4] = [
    (ARCHIVE_KEY, Some(ARCHIVE_CWD)),
    (PLAN_KEY, Some(PLAN_CWD)),
    (TRANSCRIPT_ARCHIVE_KEY, None),
    (AGED_BUILD_CACHE_KEY, None),
];
const POLICY_KEYS: [&str; 6] = [
    "default_mode",
    "modes",
    "placeholders",
    "reserved_ports",
    "url_schemes",
    "rows",
];
const MODE_RULES: [&str; 3] = ["external_argv", "database_url_argv", "help_flag"];
const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];
/// The keywords whose `<keyword>=` token makes an argument a keyword-style libpq DSN.
const DSN_KEYWORDS: [&str; 5] = ["dbname", "host", "port", "user", "password"];
/// A refusal shows a URL's userinfo, everything between its scheme and its last `@`, as this.
pub(super) const MASKED_USERINFO: &str = "***";

/// The policy file is unreadable or malformed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CliSendPolicyError(pub String);

impl fmt::Display for CliSendPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the CLI send policy: {}", self.0)
    }
}

/// A cli case the policy refuses: the case's name and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CliSendRefused {
    pub case: String,
    pub reason: String,
}

impl fmt::Display for CliSendRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cli case {:?} {}", self.case, self.reason)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExternalArgv {
    Required,
    Optional,
    Forbidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModeRules {
    external_argv: ExternalArgv,
    database_url_argv: bool,
    help_flag: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunValue {
    Home,
    Cwd,
    DatabaseUrl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SchemeRule {
    Loopback,
    RunDatabase,
}

/// The shape-checked policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CliPolicy {
    default_mode: String,
    modes: BTreeMap<String, ModeRules>,
    /// In file order, the order Python expands them in.
    placeholders: Vec<(String, RunValue)>,
    reserved_ports: Vec<i128>,
    url_schemes: BTreeMap<String, SchemeRule>,
    rows: BTreeMap<String, Vec<String>>,
}

/// The run values a case's placeholders expand to.
pub(super) struct SendRoots<'a> {
    pub home: &'a Path,
    pub cwd: &'a Path,
    /// The run's own database URL; empty when the run has none.
    pub database_url: &'a str,
}

/// An admitted cli case: the argv its child runs, placeholders expanded, and its mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CliSend {
    pub argv: Vec<String>,
    pub mode: String,
}

fn policy_error(detail: impl Into<String>) -> CliSendPolicyError {
    CliSendPolicyError(detail.into())
}

/// Load and shape-check the policy at `path`.
pub(super) fn load_cli_policy(path: &Path) -> Result<CliPolicy, CliSendPolicyError> {
    let unreadable =
        |error: String| policy_error(format!("{} cannot be read: {error}", path.display()));
    let bytes = std::fs::read(path).map_err(|error| unreadable(error.to_string()))?;
    let text = String::from_utf8(bytes).map_err(|error| unreadable(error.to_string()))?;
    let document: Value =
        serde_json::from_str(&text).map_err(|error| unreadable(error.to_string()))?;
    parse_cli_policy(&document)
}

fn has_exactly(object: &Map<String, Value>, keys: &[&str]) -> bool {
    object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))
}

/// `document` as a policy once its shape is proven, else the first fault.
pub(super) fn parse_cli_policy(document: &Value) -> Result<CliPolicy, CliSendPolicyError> {
    let top = document
        .as_object()
        .filter(|top| has_exactly(top, &POLICY_KEYS))
        .ok_or_else(|| policy_error(format!("the keys are not {POLICY_KEYS:?}")))?;
    let mut modes = BTreeMap::new();
    let mode_objects = top["modes"]
        .as_object()
        .filter(|modes| !modes.is_empty())
        .ok_or_else(|| policy_error("it defines no modes"))?;
    for (mode, rules) in mode_objects {
        let rules = rules
            .as_object()
            .filter(|rules| has_exactly(rules, &MODE_RULES))
            .ok_or_else(|| policy_error(format!("mode {mode:?} does not give {MODE_RULES:?}")))?;
        let external_argv = match rules["external_argv"].as_str() {
            Some("required") => ExternalArgv::Required,
            Some("optional") => ExternalArgv::Optional,
            Some("forbidden") => ExternalArgv::Forbidden,
            _ => {
                return Err(policy_error(format!(
                    "mode {mode:?} has a bad external_argv"
                )));
            }
        };
        let flag = |rule: &str| {
            rules[rule]
                .as_bool()
                .ok_or_else(|| policy_error(format!("mode {mode:?} rule {rule} is not a boolean")))
        };
        let rules = ModeRules {
            external_argv,
            database_url_argv: flag("database_url_argv")?,
            help_flag: flag("help_flag")?,
        };
        modes.insert(mode.clone(), rules);
    }
    let default_mode = top["default_mode"]
        .as_str()
        .filter(|mode| modes.contains_key(*mode))
        .ok_or_else(|| policy_error("the default mode is not defined"))?
        .to_owned();
    let mut placeholders = Vec::new();
    let named = top["placeholders"]
        .as_object()
        .ok_or_else(|| policy_error("the placeholders are not an object"))?;
    for (name, value) in named {
        let run_value = match value.as_str() {
            Some("home") => RunValue::Home,
            Some("cwd") => RunValue::Cwd,
            Some("database_url") => RunValue::DatabaseUrl,
            _ => return Err(policy_error(format!("{name:?} names an unknown run value"))),
        };
        if placeholder_len(name) != Some(name.len()) {
            return Err(policy_error(format!("{name:?} is not a placeholder")));
        }
        placeholders.push((name.clone(), run_value));
    }
    let reserved_ports = top["reserved_ports"]
        .as_array()
        .and_then(|ports| {
            ports
                .iter()
                .map(|port| {
                    port.as_i64()
                        .map(i128::from)
                        .or_else(|| port.as_u64().map(i128::from))
                })
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| policy_error("the reserved ports are not a port list"))?;
    let mut url_schemes = BTreeMap::new();
    let schemes = top["url_schemes"]
        .as_object()
        .ok_or_else(|| policy_error("the URL schemes are not an object"))?;
    for (scheme, rule) in schemes {
        let rule = match rule.as_str() {
            Some("loopback") => SchemeRule::Loopback,
            Some("run_database") => SchemeRule::RunDatabase,
            _ => {
                return Err(policy_error(format!(
                    "scheme {scheme:?} names an unknown rule"
                )));
            }
        };
        url_schemes.insert(scheme.clone(), rule);
    }
    let mut rows = BTreeMap::new();
    let row_objects = top["rows"]
        .as_object()
        .ok_or_else(|| policy_error("the rows are not an object"))?;
    for (key, declared) in row_objects {
        if !is_cli_key(key) {
            return Err(policy_error(format!(
                "the row {key:?} is not a CLI ledger key"
            )));
        }
        let declared = declared
            .as_array()
            .filter(|declared| !declared.is_empty())
            .ok_or_else(|| policy_error(format!("the row {key:?} declares no mode")))?;
        let names = declared
            .iter()
            .map(|mode| mode.as_str().filter(|mode| modes.contains_key(*mode)))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| policy_error(format!("the row {key:?} names an undefined mode")))?;
        rows.insert(key.clone(), names.into_iter().map(str::to_owned).collect());
    }
    Ok(CliPolicy {
        default_mode,
        modes,
        placeholders,
        reserved_ports,
        url_schemes,
        rows,
    })
}

/// Python's `str.isspace`, which its `\s` and `\S` follow: Unicode whitespace plus the
/// information separators U+001C to U+001F.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `CLI gobby <word> [<word> ...]`, the words separated by single spaces.
fn is_cli_key(key: &str) -> bool {
    key.strip_prefix("CLI gobby ").is_some_and(|words| {
        words
            .split(' ')
            .all(|word| !word.is_empty() && !word.chars().any(is_py_space))
    })
}

/// The length of the `@[a-z_]+:[a-z_]+@` placeholder at the start of `text`, if one is there.
fn placeholder_len(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let word = |from: usize| {
        bytes[from..]
            .iter()
            .take_while(|b| b.is_ascii_lowercase() || **b == b'_')
            .count()
    };
    if bytes.first() != Some(&b'@') {
        return None;
    }
    let first = word(1);
    let colon = 1 + first;
    if first == 0 || bytes.get(colon) != Some(&b':') {
        return None;
    }
    let second = word(colon + 1);
    let close = colon + 1 + second;
    (second > 0 && bytes.get(close) == Some(&b'@')).then_some(close + 1)
}

/// The first placeholder anywhere in `text`.
fn find_placeholder(text: &str) -> Option<&str> {
    text.match_indices('@')
        .find_map(|(at, _)| placeholder_len(&text[at..]).map(|len| &text[at..at + len]))
}

/// `value` holds a `<keyword>=` DSN token: a keyword at the start or after whitespace, then
/// optional whitespace, then `=`.
fn is_dsn(value: &str) -> bool {
    DSN_KEYWORDS.iter().any(|keyword| {
        value.match_indices(keyword).any(|(at, _)| {
            let starts = value[..at].chars().next_back().is_none_or(is_py_space);
            let after = value[at + keyword.len()..].trim_start_matches(is_py_space);
            starts && after.starts_with('=')
        })
    })
}

fn is_path_like(value: &str) -> bool {
    value.starts_with(['/', '~', '.']) || value.contains('/')
}

/// The parts of a URL the rules read, split as CPython's `urlsplit` splits them.
struct UrlParts {
    scheme: String,
    netloc: String,
}

/// A value CPython's `urlsplit` raises on, or one this port cannot split exactly.
struct Unsplittable;

fn urlsplit(value: &str) -> Result<UrlParts, Unsplittable> {
    let url: String = value
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let scheme_end = url.find(':').filter(|end| {
        *end > 0
            && url.as_bytes()[0].is_ascii_alphabetic()
            && url[..*end]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    let (scheme, rest) = match scheme_end {
        Some(end) => (url[..end].to_ascii_lowercase(), &url[end + 1..]),
        None => (String::new(), url.as_str()),
    };
    let mut netloc = String::new();
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = after[..end].to_owned();
        let (open, close) = (netloc.contains('['), netloc.contains(']'));
        if open != close || !netloc.is_ascii() {
            return Err(Unsplittable);
        }
        if open {
            check_bracketed_netloc(&netloc)?;
        }
    }
    Ok(UrlParts { scheme, netloc })
}

fn host_info(netloc: &str) -> &str {
    netloc.rsplit_once('@').map_or(netloc, |(_, host)| host)
}

/// CPython's `_check_bracketed_netloc` and `_check_bracketed_host`.
fn check_bracketed_netloc(netloc: &str) -> Result<(), Unsplittable> {
    let hostport = host_info(netloc);
    let host = match hostport.split_once('[') {
        Some((before, bracketed)) => {
            let (host, port) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            if !before.is_empty() || (!port.is_empty() && !port.starts_with(':')) {
                return Err(Unsplittable);
            }
            host
        }
        None => hostport.split_once(':').map_or(hostport, |(host, _)| host),
    };
    if let Some(future) = host.strip_prefix('v') {
        let hex = future.chars().take_while(char::is_ascii_hexdigit).count();
        let tail = future.get(hex..).and_then(|rest| rest.strip_prefix('.'));
        return match tail {
            Some(tail) if hex > 0 && !tail.is_empty() => Ok(()),
            _ => Err(Unsplittable),
        };
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V6(_)) => Ok(()),
        _ => Err(Unsplittable),
    }
}

/// The netloc's hostname (lowercased) and port text, as CPython's `_hostinfo` reads them.
fn hostname_and_port(netloc: &str) -> (Option<String>, Option<&str>) {
    let info = host_info(netloc);
    let (host, port) = match info.split_once('[') {
        Some((_, bracketed)) => {
            let (host, rest) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            (host, rest.split_once(':').map_or("", |(_, port)| port))
        }
        None => info.split_once(':').unwrap_or((info, "")),
    };
    let hostname = (!host.is_empty()).then(|| match host.split_once('%') {
        Some((address, zone)) => format!("{}%{zone}", address.to_lowercase()),
        None => host.to_lowercase(),
    });
    (hostname, (!port.is_empty()).then_some(port))
}

/// `url` with everything between its scheme (and any `//`) and its last `@` masked.
pub(super) fn masked(url: &str) -> String {
    let Some(at) = url.rfind('@') else {
        return url.to_owned();
    };
    let start = match url.find("://") {
        Some(marker) => marker + 3,
        None => url.find(':').map_or(0, |colon| colon + 1),
    };
    if at < start {
        return url.to_owned();
    }
    format!("{}{MASKED_USERINFO}{}", &url[..start], &url[at..])
}

impl CliPolicy {
    /// `value` takes the URL rule: it holds `://`, `urlsplit` cannot split it, or its scheme is
    /// one the policy lists.
    fn is_url(&self, value: &str) -> bool {
        value.contains("://")
            || urlsplit(value).map_or(true, |parts| self.url_schemes.contains_key(&parts.scheme))
    }

    fn check_url(&self, url: &str, rules: ModeRules, database_url: &str) -> Result<(), String> {
        let shown = masked(url);
        let parts = urlsplit(url).map_err(|_| "names a URL that does not parse".to_owned())?;
        let rule = self.url_schemes.get(&parts.scheme).ok_or_else(|| {
            format!("names the URL {shown:?}, whose scheme the policy does not list")
        })?;
        if *rule == SchemeRule::RunDatabase {
            if !rules.database_url_argv {
                return Err(format!(
                    "names the database URL {shown:?} outside a mode that admits one"
                ));
            }
            if url != database_url {
                return Err(format!(
                    "names the database URL {shown:?}, which is not the run's own database"
                ));
            }
            return Ok(());
        }
        let (hostname, port) = hostname_and_port(&parts.netloc);
        let invalid_port = || format!("names the URL {shown:?}, which has no valid port");
        let port = match port {
            None => None,
            Some(text) if text.bytes().all(|b| b.is_ascii_digit()) => {
                Some(text.parse::<u16>().map_err(|_| invalid_port())?)
            }
            Some(_) => return Err(invalid_port()),
        };
        if !hostname
            .as_deref()
            .is_some_and(|host| LOOPBACK_HOSTS.contains(&host))
        {
            return Err(format!(
                "names the URL {shown:?}, which is not on a loopback host"
            ));
        }
        if let Some(port) = port.filter(|port| self.reserved_ports.contains(&i128::from(*port))) {
            return Err(format!(
                "names the URL {shown:?}, which is on the reserved port {port}"
            ));
        }
        Ok(())
    }

    /// Apply the URL rule or the DSN rule to `text` when it takes one; whether it took one.
    fn check_url_or_dsn(
        &self,
        text: &str,
        rules: ModeRules,
        database_url: &str,
    ) -> Result<bool, String> {
        if self.is_url(text) {
            self.check_url(text, rules, database_url)?;
        } else if is_dsn(text) {
            check_dsn(text, rules, database_url)?;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    fn attaches_a_value(&self, arg: &str) -> bool {
        if !arg.starts_with('-') || arg.starts_with("--") {
            return false;
        }
        match arg.char_indices().nth(2) {
            Some((at, _)) => {
                let attached = &arg[at..];
                self.is_url(attached) || is_dsn(attached) || is_path_like(attached)
            }
            None => false,
        }
    }

    fn expand(&self, arg: &str, roots: &SendRoots<'_>) -> String {
        let home = roots.home.to_string_lossy();
        let cwd = roots.cwd.to_string_lossy();
        self.placeholders
            .iter()
            .fold(arg.to_owned(), |arg, (placeholder, value)| {
                let value: &str = match value {
                    RunValue::Home => &home,
                    RunValue::Cwd => &cwd,
                    RunValue::DatabaseUrl => roots.database_url,
                };
                arg.replace(placeholder.as_str(), value)
            })
    }
}

fn check_dsn(dsn: &str, rules: ModeRules, database_url: &str) -> Result<(), String> {
    if !rules.database_url_argv {
        return Err(
            "names a keyword-style database DSN outside a mode that admits a database URL"
                .to_owned(),
        );
    }
    if dsn != database_url {
        return Err(
            "names a keyword-style database DSN, which is not the run's own database URL"
                .to_owned(),
        );
    }
    Ok(())
}

/// `path` with symlinks followed, as Python's non-strict `Path.resolve`: the longest existing
/// ancestor is canonicalized and the rest appended. A component that exists but cannot be
/// resolved (a dangling or looping link) gives `None`, which the caller refuses.
fn resolve_lenient(path: &Path) -> Option<PathBuf> {
    let mut existing = path.to_path_buf();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        if let Ok(mut resolved) = existing.canonicalize() {
            resolved.extend(tail.iter().rev());
            return Some(resolved);
        }
        if existing.symlink_metadata().is_ok() {
            return None;
        }
        tail.push(existing.file_name()?.to_owned());
        existing = existing.parent()?.to_path_buf();
    }
}

fn check_path(value: &str, roots: &SendRoots<'_>) -> Result<(), String> {
    if value.starts_with('~') {
        return Err(format!(
            "names the path {value:?}, outside the run home and cwd behind a ~ prefix"
        ));
    }
    if Path::new(value)
        .components()
        .any(|part| part == Component::ParentDir)
    {
        return Err(format!(
            "names the path {value:?}, which leaves through a .. segment"
        ));
    }
    let candidate = if value.starts_with('/') {
        PathBuf::from(value)
    } else {
        roots.cwd.join(value)
    };
    let resolved = resolve_lenient(&candidate)
        .ok_or_else(|| format!("names the path {value:?}, which cannot be resolved"))?;
    let inside = [roots.home, roots.cwd]
        .iter()
        .any(|root| resolve_lenient(root).is_some_and(|root| resolved.starts_with(root)));
    if !inside {
        return Err(format!(
            "names the path {value:?}, which resolves to {}, outside the run home",
            resolved.display()
        ));
    }
    Ok(())
}

/// The fields of `case` the policy reads, as the case document Python checks.
pub(super) fn case_document(case: &Case) -> Value {
    json!({
        "name": case.name,
        "ledger_key": case.ledger_key,
        "invocation": case.invocation,
        "side_effects": case.side_effects,
    })
}

/// The cwd fixture names the shared fixture file lists, in file order.
pub(super) fn cwd_fixture_names() -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(CWD_FIXTURES_PATH)
        .map_err(|error| format!("cannot read the cwd fixture file: {error}"))?;
    let document: Value = serde_json::from_str(&text)
        .map_err(|error| format!("the cwd fixture file is not JSON: {error}"))?;
    document["fixtures"]
        .as_array()
        .and_then(|names| {
            names
                .iter()
                .map(|name| name.as_str().map(str::to_owned))
                .collect()
        })
        .ok_or_else(|| "the cwd fixture file lists no fixture names".to_owned())
}

/// The archive variant names the shared fixture file lists, in name order.
pub(super) fn archive_variant_names() -> Result<Vec<String>, String> {
    variant_names(ARCHIVE_CWD)
}

/// The plan variant names the shared fixture file lists, in name order.
pub(super) fn plan_variant_names() -> Result<Vec<String>, String> {
    variant_names(PLAN_CWD)
}

/// The variant names the shared fixture file lists for the cwd fixture `fixture`, in name order.
fn variant_names(fixture: &str) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(CWD_FIXTURES_PATH)
        .map_err(|error| format!("cannot read the cwd fixture file: {error}"))?;
    let document: Value = serde_json::from_str(&text)
        .map_err(|error| format!("the cwd fixture file is not JSON: {error}"))?;
    let mut names: Vec<String> = document[fixture]["variants"]
        .as_object()
        .ok_or_else(|| format!("the cwd fixture file lists no {fixture} variants"))?
        .keys()
        .cloned()
        .collect();
    names.sort_unstable();
    Ok(names)
}

/// Refuse `case` (a case document) unless `policy` admits it; else the argv its child runs.
pub(super) fn check_cli_send(
    case: &Value,
    roots: &SendRoots<'_>,
    policy: &CliPolicy,
) -> Result<CliSend, CliSendRefused> {
    let name = case
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("<unnamed>");
    check_case(case, roots, policy).map_err(|reason| CliSendRefused {
        case: name.to_owned(),
        reason,
    })
}

fn check_case(case: &Value, roots: &SendRoots<'_>, policy: &CliPolicy) -> Result<CliSend, String> {
    let empty = Map::new();
    let invocation = match case.get("invocation") {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(invocation)) => invocation,
        Some(_) => return Err("gives an invocation that is not an object".to_owned()),
    };
    let mut unknown: Vec<&str> = invocation
        .keys()
        .map(String::as_str)
        .filter(|key| !INVOCATION_KEYS.contains(key))
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        return Err(format!(
            "gives the invocation keys {unknown:?}, which a cli invocation does not have"
        ));
    }
    if invocation
        .get(RESET_SERVICE_START_KEY)
        .is_some_and(|value| !value.is_boolean())
    {
        return Err(format!("{RESET_SERVICE_START_KEY} must be a boolean"));
    }
    if invocation
        .get(UNINSTALLED_HOME_KEY)
        .is_some_and(|value| value != &Value::Bool(true))
    {
        return Err(format!(
            "{UNINSTALLED_HOME_KEY} must be true; it names no path"
        ));
    }
    if let Some(cwd) = invocation.get(CWD_KEY) {
        let fixtures = cwd_fixture_names()?;
        if !cwd
            .as_str()
            .is_some_and(|cwd| fixtures.iter().any(|name| name == cwd))
        {
            return Err(format!(
                "names the cwd {cwd}, which is not a cwd fixture ({fixtures:?})"
            ));
        }
    }
    for (key, fixture) in VARIANT_KEYS {
        let Some(variant) = invocation.get(key) else {
            continue;
        };
        let variants = variant_names(key)?;
        let listed = variant
            .as_str()
            .is_some_and(|variant| variants.iter().any(|name| name == variant));
        if let Some(fixture) = fixture {
            let cwd = invocation.get(CWD_KEY).unwrap_or(&Value::Null);
            if cwd.as_str() != Some(fixture) || !listed {
                return Err(format!(
                    "names the {key} variant {variant} with the cwd {cwd}; that variant goes only with the {fixture:?} cwd and is one of {variants:?}"
                ));
            }
        } else if !listed {
            return Err(format!(
                "names the {key} variant {variant}, which must be one of {variants:?}"
            ));
        }
    }
    let mode = match invocation.get(MODE_KEY) {
        None => policy.default_mode.as_str(),
        Some(Value::String(mode)) => mode.as_str(),
        Some(other) => {
            return Err(format!(
                "declares the sandbox mode {other}, which is not a mode name"
            ));
        }
    };
    let rules = *policy.modes.get(mode).ok_or_else(|| {
        format!("declares the sandbox mode {mode:?}, which the policy does not define")
    })?;
    let ledger_key = match case.get("ledger_key") {
        None | Some(Value::Null) => None,
        Some(Value::String(key)) => Some(key.as_str()),
        Some(_) => return Err("gives a ledger_key that is not a string".to_owned()),
    };
    if let Some((key, declared)) =
        ledger_key.and_then(|key| policy.rows.get(key).map(|declared| (key, declared)))
        && !declared.iter().any(|declared| declared == mode)
    {
        return Err(format!(
            "runs in mode {mode:?}, but its row {key:?} declares {declared:?}"
        ));
    }
    let argv = invocation
        .get("argv")
        .and_then(Value::as_array)
        .and_then(|argv| argv.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
        .ok_or_else(|| "gives an argv that is not a list of strings".to_owned())?;
    if roots.database_url.is_empty()
        && let Some((placeholder, _)) = policy.placeholders.iter().find(|(placeholder, value)| {
            *value == RunValue::DatabaseUrl
                && argv.iter().any(|arg| arg.contains(placeholder.as_str()))
        })
    {
        return Err(format!(
            "names the placeholder {placeholder:?}, but the run has no database URL"
        ));
    }
    let argv: Vec<String> = argv.iter().map(|arg| policy.expand(arg, roots)).collect();
    let captures = case
        .get("side_effects")
        .and_then(Value::as_array)
        .is_some_and(|effects| {
            effects.iter().any(|effect| {
                effect.get("channel").and_then(Value::as_str) == Some("external_argv")
            })
        });
    if rules.external_argv == ExternalArgv::Required && !captures {
        return Err(format!(
            "runs in mode {mode:?}, which needs an external_argv side effect"
        ));
    }
    if rules.external_argv == ExternalArgv::Forbidden && captures {
        return Err(format!(
            "runs in mode {mode:?}, which admits no external_argv side effect"
        ));
    }
    if rules.help_flag && !argv.iter().any(|arg| arg == "--help") {
        return Err(format!(
            "runs in mode {mode:?}, which needs --help in its argv"
        ));
    }
    for arg in &argv {
        if let Some(leftover) = find_placeholder(arg) {
            return Err(format!(
                "names the placeholder {leftover:?}, which the policy does not declare"
            ));
        }
        if policy.attaches_a_value(arg) {
            let option: String = arg.chars().take(2).collect();
            return Err(format!(
                "attaches a path, URL or DSN value to the short option {option:?}; a case gives \
                 that value as its own argument"
            ));
        }
        let tail = arg.split_once('=').map(|(_, tail)| tail);
        let positional = !arg.starts_with('-');
        let value = match tail {
            Some(tail) if !positional => tail,
            _ => arg.as_str(),
        };
        if !policy.check_url_or_dsn(value, rules, roots.database_url)? && is_path_like(value) {
            check_path(value, roots)?;
        }
        if let Some(tail) = tail.filter(|_| positional) {
            // A positional key=value argument's value takes the URL and DSN rules as well.
            policy.check_url_or_dsn(tail, rules, roots.database_url)?;
        }
    }
    Ok(CliSend {
        argv,
        mode: mode.to_owned(),
    })
}
