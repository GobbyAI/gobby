//! Order-preserving text aliases of CLI stdout and stderr.
//!
//! The port of `tests/contracts/cli_text_aliases.py`; both replay
//! `tests/contracts/cli_text_alias_vectors.json`. A unit is one CLI response, its stdout then its
//! stderr, with one set of counters and ranks. The passes run in order, and a later pass never
//! scans text an earlier pass produced: declared run roots become `@root:<name>@` (longest first,
//! with no `[A-Za-z0-9._-]` directly before or after), the run database's name and then its hub
//! user, once `with_run_database` has read them from the run's database URL, become
//! `@run:database@` and `@run:hub_user@` where each stands as a whole word (no `[A-Za-z0-9_]`
//! directly before or after), the digits of `Response time: <digits>ms` with no ASCII letter or
//! digit after the `ms` become the constant `@elapsed@` (a constant mask: a duration differs
//! on every run and carries no identity), lowercase canonical UUIDs become
//! `@uuid:<n>@` by first appearance, runs of exactly 40 or 64 lowercase hex digits become
//! `@sha:<n>@` by first appearance, valid `YYYY-MM-DD[T ]HH:MM:SS[.f{1,6}][Z|±HH:MM]` timestamps
//! become `@ts:<r>@` by dense rank of their instant (no offset reads as UTC), maximal runs of
//! exactly 43 `[A-Za-z0-9_-]` characters (the hold token `gobby rollback hold set` prints) become
//! `@token:<n>@` by first appearance, and declared ports become `@port:<name>@`. The UUID, SHA,
//! timestamp and port passes match only where no ASCII letter or digit directly precedes or
//! follows the span; a token run is maximal when no `[A-Za-z0-9_-]` character touches it, or
//! when the characters before it end a JSON string escape (`\b`, `\f`, `\n`, `\r`, `\t` or
//! `\uXXXX`, behind an odd number of backslashes), so a token JSON output prints straight after an
//! escape is masked too.
//!
//! Each pass scans left to right and never backtracks: at each position it reads the longest span
//! of its shape, and a span whose boundary check or validation fails stays literal while the scan
//! moves on by one byte. Every span starts with an ASCII byte, so the scan only ever splits text
//! at a character boundary, and it aliases the same spans the Python scan does.
//!
//! Every boundary is judged on the text as printed, not on the literal fragment an earlier pass
//! left over: a span an earlier pass aliased still shows its own characters to its neighbours. So
//! a token run that starts right after, or ends right before, an aliased span is bounded by that
//! span's characters, and a run that would reach into an aliased span stays literal.
//!
//! A case's captured stub calls ([`alias_external_argv`]) are a unit of their own: every argv
//! string of every call, in call order, apart from the case's stdout and stderr. Before the passes
//! run, an argument that starts with launchctl's per-user domain `gui/<uid>` or `user/<uid>`,
//! whose maximal run of digits is the account uid in decimal and is followed by the argument's end
//! or a `/`, has those digits aliased as `@account:uid@`; the rest of that argument still goes
//! through the passes. The uid anywhere else stays literal, and tool names are kept.
//!
//! Three masks are constants: `@elapsed@`, `@account:uid@` and the two sizes of the pack pass.
//! The pack pass runs on stdout after the passes, and only when the run declares a `home` root
//! and stdout starts with `Pack contents (dry run):`. The first `  gobby/bootstrap.yaml (<size>)`
//! line, the sealed run's bootstrap whose bytes name the run's aliased roots, ports and database,
//! gets `@bytes:bootstrap@`, and the first `Estimated size: <size> (before compression)` line
//! after it gets `@bytes:pack_total@`. A size is `<digits>B` or `<digits>.<digit>` followed by
//! `KB`, `MB`, `GB` or `TB`; every other size, a total before the bootstrap row and a second
//! bootstrap row stay literal. Both ports replay `tests/contracts/cli_pack_size_vectors.json`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::ops::Range;

use serde_json::{Map, Value};

/// A run's roots or ports break the declaration rules. The message names the entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextAliasError(pub String);

impl fmt::Display for TextAliasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TextAliasError {}

/// What one run's text may name that differs per run: its roots and its ports, by name, and its
/// database's name and hub user once `with_run_database` has read them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunText {
    pub roots: Vec<(String, String)>,
    pub ports: Vec<(String, u16)>,
    pub database: Option<String>,
    pub hub_user: Option<String>,
}

/// The text before a printed duration whose digits the response time pass masks.
const RESPONSE_TIME: &[u8] = b"Response time: ";

const UUID_LENGTH: usize = 36;
const UUID_DASHES: [usize; 4] = [8, 13, 18, 23];
const SHA_LENGTHS: [usize; 2] = [40, 64];
/// The length of a printed token, `secrets.token_urlsafe(32)`'s 43 characters of `[A-Za-z0-9_-]`.
const TOKEN_LENGTH: usize = 43;
/// launchctl's per-user domains, whose uid an argv string's leading domain names.
const ACCOUNT_DOMAINS: [&str; 2] = ["gui/", "user/"];
const MAX_FRACTION_DIGITS: usize = 6;
const MICROS: i64 = 1_000_000;
/// Each field of `YYYY-MM-DD?HH:MM:SS`: its offset, its width, and the separators that may
/// follow it.
const TIMESTAMP_FIELDS: [(usize, usize, &[u8]); 6] = [
    (0, 4, b"-"),
    (5, 2, b"-"),
    (8, 2, b"T "),
    (11, 2, b":"),
    (14, 2, b":"),
    (17, 2, b""),
];

fn refused(detail: String) -> TextAliasError {
    TextAliasError(detail)
}

fn check_name(kind: &str, name: &str) -> Result<(), TextAliasError> {
    let mut bytes = name.bytes();
    let head = bytes.next().is_some_and(|b| b.is_ascii_lowercase());
    let tail = bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if head && tail {
        Ok(())
    } else {
        Err(refused(format!(
            "run {kind} name {name:?} is not a token name"
        )))
    }
}

/// Validate a run's declared roots (`{name: absolute path}`) and ports (`{name: 1..=65535}`).
/// A name must be a token name (`[a-z][a-z0-9_]*`); a root must be absolute, not `/` and not end
/// with `/`; no two names may share a root or a port.
pub fn run_text(roots: &Value, ports: &Value) -> Result<RunText, TextAliasError> {
    let roots = roots
        .as_object()
        .ok_or_else(|| refused(format!("roots {roots} are not an object")))?;
    let ports = ports
        .as_object()
        .ok_or_else(|| refused(format!("ports {ports} are not an object")))?;
    let mut run = RunText::default();
    let mut root_owner: HashMap<&str, &str> = HashMap::new();
    for (name, path) in roots {
        check_name("root", name)?;
        let path = path
            .as_str()
            .filter(|path| path.starts_with('/'))
            .ok_or_else(|| refused(format!("run root {name} ({path}) must be an absolute path")))?;
        if path == "/" {
            return Err(refused(format!(
                "run root {name} names the filesystem root"
            )));
        }
        if path.ends_with('/') {
            return Err(refused(format!(
                "run root {name} ({path:?}) ends with a slash"
            )));
        }
        if let Some(owner) = root_owner.insert(path, name) {
            return Err(refused(format!(
                "run roots {owner} and {name} share the root {path:?}"
            )));
        }
        run.roots.push((name.clone(), path.to_owned()));
    }
    let mut port_owner: HashMap<u16, &str> = HashMap::new();
    for (name, port) in ports {
        check_name("port", name)?;
        let number = port
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .filter(|n| *n >= 1)
            .ok_or_else(|| {
                refused(format!(
                    "run port {name} ({port}) is not a port from 1 to 65535"
                ))
            })?;
        if let Some(owner) = port_owner.insert(number, name) {
            return Err(refused(format!(
                "run ports {owner} and {name} share the port {number}"
            )));
        }
        run.ports.push((name.clone(), number));
    }
    Ok(run)
}

/// `run` with its database's name and its hub user, both read from `database_url`. A URL that is
/// not a PostgreSQL URL, names no database or no user, names one that is not a word of
/// `[A-Za-z0-9_]`, or names one word for both is refused, and the error never echoes the URL,
/// which may carry a password.
pub fn with_run_database(run: RunText, database_url: &str) -> Result<RunText, TextAliasError> {
    let (database, user) = split_database_url(database_url)?;
    if database.is_empty() {
        return Err(refused("run database URL names no database".to_owned()));
    }
    if user.is_empty() {
        return Err(refused("run database URL names no user".to_owned()));
    }
    if !is_word(database) {
        return Err(refused(
            "run database name is not a word of [A-Za-z0-9_]".to_owned(),
        ));
    }
    if !is_word(user) {
        return Err(refused(
            "run database URL's user is not a word of [A-Za-z0-9_]".to_owned(),
        ));
    }
    if database == user {
        return Err(refused(
            "run database and hub user share one name".to_owned(),
        ));
    }
    Ok(RunText {
        database: Some(database.to_owned()),
        hub_user: Some(user.to_owned()),
        ..run
    })
}

/// The database name and the user a PostgreSQL URL names, split the way Python's `urlsplit`
/// splits them (`path` without its leading `/`, `username`); either is empty when absent.
fn split_database_url(url: &str) -> Result<(&str, &str), TextAliasError> {
    let not_postgres = || refused("run database URL is not a PostgreSQL URL".to_owned());
    let (scheme, rest) = url.split_once(':').ok_or_else(not_postgres)?;
    if !matches!(
        scheme.to_ascii_lowercase().as_str(),
        "postgresql" | "postgres"
    ) {
        return Err(not_postgres());
    }
    let (netloc, rest) = match rest.strip_prefix("//") {
        Some(after) => after.split_at(after.find(['/', '?', '#']).unwrap_or(after.len())),
        None => ("", rest),
    };
    let path = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let database = path.strip_prefix('/').unwrap_or("");
    let user = netloc.rsplit_once('@').map_or("", |(userinfo, _host)| {
        userinfo.split(':').next().unwrap_or("")
    });
    Ok((database, user))
}

fn is_word(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(is_word_char)
}

fn is_word_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The end of `word` when it starts at `index` with no `[A-Za-z0-9_]` directly before or after.
fn word_at(text: &[u8], index: usize, word: &[u8]) -> Option<usize> {
    let end = index + word.len();
    let found = text.get(index..end) == Some(word);
    (found && !is_word_char(before(text, index)) && !is_word_char(at(text, end))).then_some(end)
}

/// The end of the digits of a printed `Response time: <digits>ms` that start at `index`.
fn elapsed_at(text: &[u8], index: usize) -> Option<usize> {
    if !text[..index].ends_with(RESPONSE_TIME) {
        return None;
    }
    let mut end = index;
    while at(text, end).is_ascii_digit() {
        end += 1;
    }
    let shaped = end > index && text.get(end..end + 2) == Some(b"ms".as_slice());
    (shaped && !at(text, end + 2).is_ascii_alphanumeric()).then_some(end)
}

/// One span of a unit's text: a byte range of the printed text that later passes still scan, a
/// finished alias, or a timestamp's instant (microseconds since the epoch) waiting for its rank.
enum Piece {
    Text(Range<usize>),
    Alias(String),
    Stamp(i64),
}

type Unit = Vec<Piece>;

/// The byte at `index`, or 0 (no class's member) past either end.
fn at(text: &[u8], index: usize) -> u8 {
    text.get(index).copied().unwrap_or(0)
}

/// The byte before `index`, or 0 at the start.
fn before(text: &[u8], index: usize) -> u8 {
    index.checked_sub(1).map_or(0, |prev| at(text, prev))
}

fn is_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn is_path_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
}

fn bounded(text: &[u8], start: usize, end: usize) -> bool {
    !before(text, start).is_ascii_alphanumeric() && !at(text, end).is_ascii_alphanumeric()
}

/// A pass's matcher: given the printed text, an index of a literal piece and that piece's end
/// (the limit), the end of the span it finds there, at or before the limit, and the piece that
/// replaces the span.
type Matcher<'a> = dyn FnMut(&[u8], usize, usize) -> Option<(usize, Piece)> + 'a;

/// Replace each span `matcher` finds in the literal pieces; finished pieces pass through. The
/// matcher reads the printed text, so an aliased neighbour still bounds a span, and a span must
/// end inside its literal piece.
fn scan(texts: &[String], units: Vec<Unit>, matcher: &mut Matcher<'_>) -> Vec<Unit> {
    let mut scanned = Vec::with_capacity(units.len());
    for (text, pieces) in texts.iter().zip(units) {
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        for piece in pieces {
            let Piece::Text(range) = piece else {
                out.push(piece);
                continue;
            };
            let (mut start, mut index) = (range.start, range.start);
            while index < range.end {
                match matcher(bytes, index, range.end) {
                    None => index += 1,
                    Some((end, alias)) => {
                        if index > start {
                            out.push(Piece::Text(start..index));
                        }
                        out.push(alias);
                        start = end;
                        index = end;
                    }
                }
            }
            if start < range.end {
                out.push(Piece::Text(start..range.end));
            }
        }
        scanned.push(out);
    }
    scanned
}

fn numbered(kind: &str, seen: &mut HashMap<Vec<u8>, usize>, value: &[u8]) -> Piece {
    let next = seen.len() + 1;
    let number = *seen.entry(value.to_vec()).or_insert(next);
    Piece::Alias(format!("@{kind}:{number}@"))
}

fn root_at(text: &[u8], index: usize, path: &[u8]) -> Option<usize> {
    let end = index + path.len();
    let found = text.get(index..end) == Some(path);
    (found && !is_path_char(before(text, index)) && !is_path_char(at(text, end))).then_some(end)
}

fn uuid_at(text: &[u8], index: usize) -> Option<usize> {
    let end = index + UUID_LENGTH;
    let span = text.get(index..end)?;
    let shaped = span.iter().enumerate().all(|(offset, &byte)| {
        if UUID_DASHES.contains(&offset) {
            byte == b'-'
        } else {
            is_hex(byte)
        }
    });
    (shaped && bounded(text, index, end)).then_some(end)
}

fn sha_at(text: &[u8], index: usize) -> Option<usize> {
    if before(text, index).is_ascii_alphanumeric() {
        return None;
    }
    let mut end = index;
    while is_hex(at(text, end)) {
        end += 1;
    }
    (SHA_LENGTHS.contains(&(end - index)) && !at(text, end).is_ascii_alphanumeric()).then_some(end)
}

fn is_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// Whether an odd number of backslashes ends just before `index`.
fn escaped(text: &[u8], index: usize) -> bool {
    text[..index]
        .iter()
        .rev()
        .take_while(|&&byte| byte == b'\\')
        .count()
        % 2
        == 1
}

/// Whether a JSON string escape (`\b \f \n \r \t` or `\uXXXX`) ends at `index`.
fn json_escape_ends_at(text: &[u8], index: usize) -> bool {
    let letter = index.checked_sub(1);
    if letter.is_some_and(|at| b"bfnrt".contains(&text[at]) && escaped(text, at)) {
        return true;
    }
    index.checked_sub(5).is_some_and(|at| {
        text[at] == b'u'
            && text[at + 1..index].iter().all(u8::is_ascii_hexdigit)
            && escaped(text, at)
    })
}

fn token_at(text: &[u8], index: usize) -> Option<usize> {
    if is_token_char(before(text, index)) && !json_escape_ends_at(text, index) {
        return None;
    }
    let mut end = index;
    while is_token_char(at(text, end)) {
        end += 1;
    }
    (end - index == TOKEN_LENGTH).then_some(end)
}

fn digits(text: &[u8], index: usize, count: usize) -> Option<i64> {
    let span = text.get(index..index + count)?;
    span.iter().try_fold(0_i64, |value, &byte| {
        byte.is_ascii_digit()
            .then(|| value * 10 + i64::from(byte - b'0'))
    })
}

/// Days from 1970-01-01 to a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// The timestamp that starts at `index`: its end and its instant.
fn timestamp_at(text: &[u8], index: usize) -> Option<(usize, i64)> {
    if before(text, index).is_ascii_alphanumeric() {
        return None;
    }
    let mut fields = [0_i64; 6];
    for (slot, (offset, width, separators)) in fields.iter_mut().zip(TIMESTAMP_FIELDS) {
        *slot = digits(text, index + offset, width)?;
        if !separators.is_empty() && !separators.contains(&at(text, index + offset + width)) {
            return None;
        }
    }
    let [year, month, day, hour, minute, second] = fields;
    let mut end = index + 19;
    let mut micros = 0_i64;
    if at(text, end) == b'.' && at(text, end + 1).is_ascii_digit() {
        let mut count = 0;
        while count < MAX_FRACTION_DIGITS && at(text, end + 1 + count).is_ascii_digit() {
            count += 1;
        }
        let fraction = digits(text, end + 1, count)?;
        let scale = 10_i64.pow(u32::try_from(MAX_FRACTION_DIGITS - count).ok()?);
        micros = fraction * scale;
        end += 1 + count;
    }
    let mut offset_seconds = 0_i64;
    let sign = at(text, end);
    if sign == b'Z' {
        end += 1;
    } else if matches!(sign, b'+' | b'-')
        && at(text, end + 3) == b':'
        && let (Some(hours), Some(minutes)) = (digits(text, end + 1, 2), digits(text, end + 4, 2))
    {
        if hours >= 24 || minutes >= 60 {
            return None;
        }
        let direction = if sign == b'+' { 1 } else { -1 };
        offset_seconds = direction * (hours * 3600 + minutes * 60);
        end += 6;
    }
    if at(text, end).is_ascii_alphanumeric() {
        return None;
    }
    if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    if hour >= 24 || minute >= 60 || second >= 60 {
        return None;
    }
    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second;
    Some((end, (seconds - offset_seconds) * MICROS + micros))
}

fn port_at<'a>(
    text: &[u8],
    index: usize,
    names: &'a HashMap<String, &str>,
) -> Option<(usize, &'a str)> {
    if before(text, index).is_ascii_alphanumeric() {
        return None;
    }
    let mut end = index;
    while at(text, end).is_ascii_digit() {
        end += 1;
    }
    let digits = std::str::from_utf8(&text[index..end]).ok()?;
    let name = names.get(digits)?;
    (!at(text, end).is_ascii_alphanumeric()).then_some((end, *name))
}

/// Each timestamp replaced by its dense rank among the unit's instants.
fn ranked(units: Vec<Unit>) -> Vec<Unit> {
    let instants: BTreeSet<i64> = units
        .iter()
        .flatten()
        .filter_map(|piece| match piece {
            Piece::Stamp(instant) => Some(*instant),
            _ => None,
        })
        .collect();
    let ranks: BTreeMap<i64, usize> = instants.into_iter().zip(1..).collect();
    units
        .into_iter()
        .map(|pieces| {
            pieces
                .into_iter()
                .map(|piece| match piece {
                    Piece::Stamp(instant) => Piece::Alias(format!("@ts:{}@", ranks[&instant])),
                    other => other,
                })
                .collect()
        })
        .collect()
}

fn joined(text: &str, pieces: Unit) -> String {
    pieces
        .into_iter()
        .map(|piece| match piece {
            Piece::Text(range) => text[range].to_owned(),
            Piece::Alias(alias) => alias,
            Piece::Stamp(instant) => unreachable!("the timestamp at {instant} was ranked"),
        })
        .collect()
}

/// Alias one unit's texts, in order, with one set of counters and ranks.
pub fn alias_texts(texts: &[String], run: &RunText) -> Vec<String> {
    let units: Vec<Unit> = texts.iter().map(|text| literal(text, 0)).collect();
    alias_units(texts, units, run)
}

/// The rest of `text` from `start` as one literal piece, or no piece when nothing is left.
fn literal(text: &str, start: usize) -> Unit {
    if start < text.len() {
        vec![Piece::Text(start..text.len())]
    } else {
        Vec::new()
    }
}

/// Run every pass over `units`, the pieces each text starts with, and join the results.
fn alias_units(texts: &[String], mut units: Vec<Unit>, run: &RunText) -> Vec<String> {
    let mut roots: Vec<&(String, String)> = run.roots.iter().collect();
    roots.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    for (name, path) in roots {
        let token = format!("@root:{name}@");
        units = scan(texts, units, &mut |text, index, limit| {
            root_at(text, index, path.as_bytes())
                .filter(|&end| end <= limit)
                .map(|end| (end, Piece::Alias(token.clone())))
        });
    }
    let words = [
        (run.database.as_deref(), "@run:database@"),
        (run.hub_user.as_deref(), "@run:hub_user@"),
    ];
    for (word, alias) in words {
        let Some(word) = word else { continue };
        units = scan(texts, units, &mut |text, index, limit| {
            word_at(text, index, word.as_bytes())
                .filter(|&end| end <= limit)
                .map(|end| (end, Piece::Alias(alias.to_owned())))
        });
    }
    units = scan(texts, units, &mut |text, index, limit| {
        elapsed_at(text, index)
            .filter(|&end| end <= limit)
            .map(|end| (end, Piece::Alias("@elapsed@".to_owned())))
    });
    let mut uuids = HashMap::new();
    units = scan(texts, units, &mut |text, index, limit| {
        uuid_at(text, index)
            .filter(|&end| end <= limit)
            .map(|end| (end, numbered("uuid", &mut uuids, &text[index..end])))
    });
    let mut shas = HashMap::new();
    units = scan(texts, units, &mut |text, index, limit| {
        sha_at(text, index)
            .filter(|&end| end <= limit)
            .map(|end| (end, numbered("sha", &mut shas, &text[index..end])))
    });
    units = ranked(scan(texts, units, &mut |text, index, limit| {
        timestamp_at(text, index)
            .filter(|&(end, _)| end <= limit)
            .map(|(end, instant)| (end, Piece::Stamp(instant)))
    }));
    let mut tokens = HashMap::new();
    units = scan(texts, units, &mut |text, index, limit| {
        token_at(text, index)
            .filter(|&end| end <= limit)
            .map(|end| (end, numbered("token", &mut tokens, &text[index..end])))
    });
    let names: HashMap<String, &str> = run
        .ports
        .iter()
        .map(|(name, port)| (port.to_string(), name.as_str()))
        .collect();
    units = scan(texts, units, &mut |text, index, limit| {
        port_at(text, index, &names)
            .filter(|&(end, _)| end <= limit)
            .map(|(end, name)| (end, Piece::Alias(format!("@port:{name}@"))))
    });
    texts
        .iter()
        .zip(units)
        .map(|(text, pieces)| joined(text, pieces))
        .collect()
}

fn pack_size_field<'a>(line: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let size = line.strip_prefix(prefix)?.strip_suffix(suffix)?;
    let amount = size.strip_suffix('B')?;
    let is_digits = |value: &str| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    let valid = match amount.strip_suffix(['K', 'M', 'G', 'T']) {
        None => is_digits(amount),
        Some(decimal) => decimal.split_once('.').is_some_and(|(whole, fraction)| {
            is_digits(whole) && fraction.len() == 1 && is_digits(fraction)
        }),
    };
    valid.then_some(size)
}

fn alias_pack_sizes(stdout: String, run: &RunText) -> String {
    if !stdout.starts_with("Pack contents (dry run):\n")
        || !run.roots.iter().any(|(name, _)| name == "home")
    {
        return stdout;
    }
    // The archive-relative bootstrap member holds the sealed run's aliased configuration.
    let bootstrap_prefix = "  gobby/bootstrap.yaml (";
    let total_prefix = "Estimated size: ";
    let total_suffix = " (before compression)";
    let mut aliased = String::with_capacity(stdout.len());
    let mut saw_bootstrap = false;
    let mut saw_total = false;
    for line in stdout.split_inclusive('\n') {
        let (body, end) = line
            .strip_suffix('\n')
            .map_or((line, ""), |body| (body, "\n"));
        if !saw_bootstrap && pack_size_field(body, bootstrap_prefix, ")").is_some() {
            aliased.push_str("  gobby/bootstrap.yaml (@bytes:bootstrap@)");
            saw_bootstrap = true;
        } else if saw_bootstrap
            && !saw_total
            && pack_size_field(body, total_prefix, total_suffix).is_some()
        {
            aliased.push_str("Estimated size: @bytes:pack_total@ (before compression)");
            saw_total = true;
        } else {
            aliased.push_str(body);
        }
        aliased.push_str(end);
    }
    aliased
}

/// Alias a CLI response's stdout then stderr as one unit; its exit code is kept.
pub fn alias_response(response: &Value, run: &RunText) -> Value {
    let Some(object) = response.as_object() else {
        return response.clone();
    };
    let keys: Vec<&str> = ["stdout", "stderr"]
        .into_iter()
        .filter(|key| object.get(*key).is_some_and(Value::is_string))
        .collect();
    let texts: Vec<String> = keys
        .iter()
        .filter_map(|key| object[*key].as_str().map(str::to_owned))
        .collect();
    let mut aliased: Map<String, Value> = object.clone();
    for (key, text) in keys.into_iter().zip(alias_texts(&texts, run)) {
        let text = if key == "stdout" {
            alias_pack_sizes(text, run)
        } else {
            text
        };
        aliased.insert(key.to_owned(), Value::String(text));
    }
    Value::Object(aliased)
}

/// The account uid a declaration names, which must be a non-negative integer (a `u32`).
pub fn account_uid(value: &Value) -> Result<u32, TextAliasError> {
    value
        .as_u64()
        .and_then(|uid| u32::try_from(uid).ok())
        .ok_or_else(|| TextAliasError("account uid must be a non-negative integer".to_owned()))
}

/// The pieces an argv string starts with: the uid of a leading launchctl per-user domain
/// (`gui/<uid>` or `user/<uid>`, its maximal digit run exactly the uid, then the end or a `/`)
/// already aliased as `@account:uid@`, and the rest literal.
fn argv_pieces(text: &str, uid: &str) -> Unit {
    let bytes = text.as_bytes();
    for prefix in ACCOUNT_DOMAINS {
        if !text.starts_with(prefix) {
            continue;
        }
        let start = prefix.len();
        let end = start
            + bytes[start..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
        if &text[start..end] == uid && matches!(at(bytes, end), 0 | b'/') {
            let mut pieces = vec![
                Piece::Text(0..start),
                Piece::Alias("@account:uid@".to_owned()),
            ];
            pieces.extend(literal(text, end));
            return pieces;
        }
    }
    literal(text, 0)
}

/// Alias one case's captured stub calls (`{"tool", "argv"}`) for `run`, as one unit: every
/// string of every call's argv, in call order, with one set of counters and ranks, and the
/// account uid of a leading launchctl per-user domain as `@account:uid@`. Other keys, and argv
/// items that are not strings, are kept as they are.
pub fn alias_external_argv(calls: &[Value], run: &RunText, account_uid: u32) -> Vec<Value> {
    let uid = account_uid.to_string();
    let mut out = calls.to_vec();
    let texts: Vec<String> = out
        .iter()
        .filter_map(|call| call["argv"].as_array())
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect();
    let units = texts.iter().map(|text| argv_pieces(text, &uid)).collect();
    let mut aliased = alias_units(&texts, units, run).into_iter();
    for call in &mut out {
        let Some(argv) = call.get_mut("argv").and_then(Value::as_array_mut) else {
            continue;
        };
        for item in argv.iter_mut().filter(|item| item.is_string()) {
            if let Some(text) = aliased.next() {
                *item = Value::String(text);
            }
        }
    }
    out
}
