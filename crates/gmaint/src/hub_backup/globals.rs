//! The cluster globals: what `pg_dumpall` prints becomes a script without managed roles and
//! without passwords, and a restore replays it over the roles that exist.

use std::io::{Read as _, Seek as _, Write as _};
use std::path::Path;
use std::sync::LazyLock;

use gobby_core::child::CancelSignal;
use regex::{Captures, NoExpand, Regex};

use super::integrity::{digest_reader, open_regular_binary};
use crate::postgres_backup::target::Target;
use crate::postgres_backup::{PostgresBackup, account};

/// Logins of agent runs, interactive sessions and maintenance, which belong to one hub. The
/// schema's own drains match the same names.
pub(super) const MANAGED_ROLE: &str = "^(gobby_agent_[0-9a-f]{32}\
    |gobby_ix_([0-9a-f]{16}|[A-Za-z0-9]{1,8}_[0-9a-f]{8}_[0-9a-f]{8})\
    |gobby_mnt_[0-9a-f]{32})_[1-9][0-9]*$";
const UNREADABLE: &str = "PostgreSQL globals cannot be read";

static MANAGED: LazyLock<Regex> = LazyLock::new(|| pattern(MANAGED_ROLE));
/// Strings, quoted names and comments come first: each can hold a role's name or a semicolon.
/// `E'` alone is a string that never closes: its backslashes must not be read as plain text.
static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?P<string>[Ee]'(?:[^'\\]|''|\\.)*'|'(?:[^']|'')*')|(?P<open>[Ee]')|(?P<identifier>"(?:[^"]|"")*")|(?P<comment>--[^\n]*|/\*(?s:.*?)\*/)|(?P<word>[A-Za-z_][A-Za-z0-9_$]*)|(?P<end>;)"#,
    )
});
/// `pg_dumpall` writes the attributes of a role as one line.
static ATTRIBUTES: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r#"(?m)^(ALTER ROLE (?:"(?:[^"]|"")*"|[A-Za-z_][A-Za-z0-9_$]*) WITH)(.*;)$"#)
});
static PASSWORD: LazyLock<Regex> =
    LazyLock::new(|| pattern(r" PASSWORD (?:NULL|E'(?:[^'\\]|''|\\.)*'|'(?:[^']|'')*')"));
static GRANTOR: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"(?m) GRANTED BY (?:"(?:[^"]|"")*"|[A-Za-z_][A-Za-z0-9_$]*);$"#));
static CREATE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?m)^CREATE ROLE .+;$"));

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("a constant pattern")
}

/// What a backup keeps of the script that `pg_dumpall` printed.
pub(super) fn archived(script: &str) -> Result<String, String> {
    refuse_open_end(script)?;
    without_passwords(&without_managed_roles(script))
}

/// A script that stops inside a string or a comment hides where its statements end, so the
/// filters below cannot be trusted with it.
fn refuse_open_end(script: &str) -> Result<(), String> {
    let mut end = 0;
    let mut open = false;
    let unclosed = |text: &str| text.contains(['\'', '"']) || text.contains("/*");
    for token in TOKEN.captures_iter(script) {
        let whole = token.get_match();
        open |= token.name("open").is_some() || unclosed(&script[end..whole.start()]);
        end = whole.end();
    }
    if open || unclosed(&script[end..]) {
        return Err("PostgreSQL globals end inside a quoted string or a comment".into());
    }
    Ok(())
}

/// Leaves out every statement that names a managed role.
fn without_managed_roles(script: &str) -> String {
    let mut kept = String::with_capacity(script.len());
    let (mut start, mut managed) = (0, false);
    for token in TOKEN.captures_iter(script) {
        if let Some(name) = token.name("identifier") {
            let name = name.as_str();
            managed |= MANAGED.is_match(&name[1..name.len() - 1].replace("\"\"", "\""));
        } else if let Some(name) = token.name("word") {
            managed |= MANAGED.is_match(name.as_str());
        } else if let Some(semicolon) = token.name("end") {
            if !managed {
                kept.push_str(&script[start..semicolon.end()]);
            }
            (start, managed) = (semicolon.end(), false);
        }
    }
    kept.push_str(&script[start..]);
    kept
}

/// Drops the password of every role, so that each keeps the one it has at the destination.
fn without_passwords(script: &str) -> Result<String, String> {
    let script = ATTRIBUTES.replace_all(script, |role: &Captures| {
        format!(
            "{}{}",
            &role[1],
            PASSWORD.replace_all(&role[2], NoExpand(""))
        )
    });
    // A password that is written in another way must not pass unseen.
    let left = TOKEN.captures_iter(&script).any(|token| {
        token
            .name("word")
            .is_some_and(|word| word.as_str().eq_ignore_ascii_case("PASSWORD"))
    });
    if left {
        return Err("PostgreSQL globals still set a role password".into());
    }
    Ok(script.into_owned())
}

/// Lets the script run where some of its roles exist already.
fn replayable(script: &str) -> String {
    let script = GRANTOR.replace_all(script, NoExpand(";"));
    let mut tag = "$gobby_role_0$".to_owned();
    let mut number = 0;
    while script.contains(&tag) {
        number += 1;
        tag = format!("$gobby_role_{number}$");
    }
    CREATE
        .replace_all(&script, |create: &Captures| {
            format!(
                "DO {tag}\nBEGIN\n    {}\nEXCEPTION WHEN duplicate_object THEN\n    NULL;\nEND\n{tag};",
                &create[0]
            )
        })
        .into_owned()
}

/// Replays captured globals into the target's cluster. Roles that exist stay, and every role
/// keeps the password that it has there.
pub async fn replay(
    runner: &PostgresBackup,
    target: &Target,
    globals: &Path,
    expected_sha256: &str,
    cancel: &CancelSignal,
) -> Result<(), String> {
    apply(runner, target, prepare(globals, expected_sha256)?, cancel).await
}

pub(super) struct PreparedGlobals(std::fs::File);

pub(super) fn prepare(globals: &Path, expected_sha256: &str) -> Result<PreparedGlobals, String> {
    let mut script = Vec::new();
    open_regular_binary(globals)
        .and_then(|mut file| file.read_to_end(&mut script))
        .map_err(|_| UNREADABLE)?;
    let (sha256, _) = digest_reader(script.as_slice()).map_err(|_| UNREADABLE)?;
    if sha256 != expected_sha256 {
        return Err(format!(
            "PostgreSQL globals checksum mismatch: expected {expected_sha256}, got {sha256}"
        ));
    }
    let script = String::from_utf8(script).map_err(|_| UNREADABLE)?;
    refuse_open_end(&script)?;
    let script = replayable(&without_passwords(&script)?);

    // Without a name, and the passwords are gone already.
    tempfile::tempfile()
        .and_then(|mut file| {
            file.write_all(script.as_bytes())?;
            file.rewind()?;
            Ok(file)
        })
        .map(PreparedGlobals)
        .map_err(|error| format!("PostgreSQL globals cannot be prepared: {error}"))
}

pub(super) async fn apply(
    runner: &PostgresBackup,
    target: &Target,
    prepared: PreparedGlobals,
    cancel: &CancelSignal,
) -> Result<(), String> {
    let (user, _) = account(target)?;
    let args = [
        "exec",
        "-i",
        &target.container,
        "psql",
        "-U",
        &user,
        "-d",
        "postgres",
        "-v",
        "ON_ERROR_STOP=1",
    ];
    let limit = runner.dump_limit()?;
    runner
        .exec(
            &runner.docker()?,
            &args,
            limit,
            cancel,
            Some(prepared.0),
            None,
        )
        .await
        .map_err(|failure| {
            failure.shown_for_database("Docker psql globals restore", &target.database_url)
        })
}
