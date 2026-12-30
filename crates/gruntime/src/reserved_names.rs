//! Names that belong to Gobby: users may not create them, and an MCP server's settings may not read
//! the daemon's credentials. Every refusal names the setting and never its value.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;

const PREFIX: &str = "GOBBY_";
pub(crate) const RESERVED: &str = "names that start with GOBBY_ are reserved for Gobby";
const CREDENTIALS: &str = "may not use DATABASE_URL or a variable that starts with GOBBY_";

/// `${NAME}` and `${NAME:-default}`, as the start of an MCP server expands them.
pub static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}").expect("a valid pattern")
});

/// Whether only Gobby may create `name`. Case does not matter.
pub fn is_reserved(name: &str) -> bool {
    name.get(..PREFIX.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(PREFIX))
}

/// Whether `name` can hold one of the daemon's own credentials.
pub fn is_daemon_credential(name: &str) -> bool {
    name.eq_ignore_ascii_case("DATABASE_URL") || is_reserved(name)
}

/// How often `text` reads each of the daemon's own credentials. Case does not matter for what
/// counts as one, but a name in another case is another variable to the host.
fn credential_references(text: &str) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for capture in REFERENCE.captures_iter(text) {
        if is_daemon_credential(&capture[1]) {
            *found.entry(capture[1].to_owned()).or_default() += 1;
        }
    }
    found
}

/// Why an MCP server may not be saved with these settings.
pub fn mcp_refusal<'a>(
    args: impl IntoIterator<Item = &'a str>,
    env: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<String> {
    let reads_credentials = |text: &str| !credential_references(text).is_empty();
    for (key, value) in env {
        if is_reserved(key) {
            return Some(format!("MCP env \"{key}\": {RESERVED}"));
        }
        if reads_credentials(value) {
            return Some(format!("MCP env \"{key}\" {CREDENTIALS}"));
        }
    }
    args.into_iter()
        .any(reads_credentials)
        .then(|| format!("MCP args {CREDENTIALS}"))
}

/// Whether filling in secrets made `stored` read more of the daemon's credentials.
pub fn secrets_add_credentials(stored: &str, resolved: &str) -> bool {
    let before = credential_references(stored);
    credential_references(resolved)
        .iter()
        .any(|(name, count)| *count > before.get(name).copied().unwrap_or_default())
}
