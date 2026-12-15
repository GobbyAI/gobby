//! The statement gates of `query_readonly`, ported from Python's
//! `mcp_proxy/tools/sessions/_readonly_query.py`.
//!
//! PostgreSQL enforces the boundary that matters: the statement runs READ ONLY as a role
//! with column-level SELECT on non-credential tables. These gates are the second layer.
//! They refuse statements that name a credential table or column, and calls that could
//! run SQL held in text, where the lexical checks would never see it.

use std::collections::{BTreeSet, HashSet};

use serde_json::Value;

/// LIKE patterns over column names. A column matching any of them is a credential column
/// wherever it lives.
pub(crate) const CREDENTIAL_COLUMN_PATTERNS: [&str; 7] = [
    "%secret%",
    "%encrypted%",
    "%wrapped_dek%",
    "%kek_%",
    "%key_hash%",
    "%token_hash%",
    "%password%",
];

/// Tables that hold credentials by design, refused even if the catalog scan finds nothing.
const CREDENTIAL_TABLES: [&str; 4] = [
    "secrets",
    "secret_key_material",
    "api_keys",
    "auth_sessions",
];

/// Built-ins that parse and run SQL held in text. `set_config` is one: in the same
/// statement it could reset the role. A future built-in of this kind must join the list.
const SQL_FROM_TEXT_FUNCTIONS: [&str; 18] = [
    "cursor_to_xml",
    "cursor_to_xmlschema",
    "database_to_xml",
    "database_to_xml_and_xmlschema",
    "database_to_xmlschema",
    "dblink",
    "query_to_xml",
    "query_to_xml_and_xmlschema",
    "query_to_xmlschema",
    "schema_to_xml",
    "schema_to_xml_and_xmlschema",
    "schema_to_xmlschema",
    "set_config",
    "table_to_xml",
    "table_to_xml_and_xmlschema",
    "table_to_xmlschema",
    "ts_rewrite",
    "ts_stat",
];

/// Catalogs and functions that expose password hashes or host files, and `pg_notify`:
/// READ ONLY admits a notification, which wakes listeners outside the query.
const DENIED_CATALOG_NAMES: [&str; 6] = [
    "pg_notify",
    "pg_authid",
    "pg_shadow",
    "pg_user_mapping",
    "pg_user_mappings",
    "pg_stat_file",
];

/// Functions that read files, signal backends, execute SQL held in text, or take advisory
/// locks. READ ONLY admits every advisory-lock call, and one can hold the deployment write
/// fence against its gate.
const DENIED_PREFIXES: [&str; 10] = [
    "dblink",
    "pg_advisory_",
    "pg_try_advisory_",
    "lo_",
    "pg_ls_",
    "pg_read_",
    "pg_terminate_",
    "pg_cancel_",
    "pg_reload_",
    "pg_rotate_",
];
const DENIED_FRAGMENT: &str = "to_xml";

/// The gate that needs no catalog: one ASCII SELECT or WITH.
#[derive(Debug, PartialEq, Eq)]
pub enum StatementDecision {
    Allowed,
    Refused(&'static str),
}

/// Names this database defines, lowercased, read inside the query's transaction.
pub(crate) struct Catalog {
    /// Credential columns, and every table that has one.
    credentials: HashSet<String>,
    /// Functions outside `pg_catalog`.
    functions: HashSet<String>,
    /// Reserved words: one followed by `(` is grammar, never a function call.
    keywords: HashSet<String>,
}

impl Catalog {
    pub(crate) fn new(
        credentials: Vec<String>,
        functions: Vec<String>,
        keywords: Vec<String>,
    ) -> Self {
        let lowered = |names: Vec<String>| names.iter().map(|name| name.to_lowercase()).collect();
        let mut catalog = Self {
            credentials: lowered(credentials),
            functions: lowered(functions),
            keywords: lowered(keywords),
        };
        catalog
            .credentials
            .extend(CREDENTIAL_TABLES.map(str::to_owned));
        // EXISTS is a column-name keyword, not a reserved one, but unqualified exists(...)
        // parses as the sublink and never reaches function lookup.
        catalog.keywords.insert("exists".to_owned());
        catalog
    }
}

/// Python's `str.isspace`, which also takes the four ASCII separators.
fn is_python_space(char: char) -> bool {
    char.is_whitespace() || ('\x1c'..='\x1f').contains(&char)
}

/// The statement without surrounding space and one trailing semicolon.
pub(crate) fn single_statement(sql: &str) -> &str {
    let statement = sql.trim_matches(is_python_space);
    match statement.strip_suffix(';') {
        Some(statement) => statement.trim_end_matches(is_python_space),
        None => statement,
    }
}

pub fn classify_statement(sql: &str) -> StatementDecision {
    let statement = single_statement(sql);
    // Non-ASCII text can fold to ASCII names in PostgreSQL, so it is refused outright.
    if !statement.is_ascii() {
        return StatementDecision::Refused("Only ASCII SQL is accepted.");
    }
    if has_unicode_escape(statement.as_bytes()) {
        return StatementDecision::Refused("U& escape syntax is refused.");
    }
    if statement.contains(';') {
        return StatementDecision::Refused("Send one statement per call.");
    }
    if !starts_a_read(statement.as_bytes()) {
        return StatementDecision::Refused("Only a single SELECT or WITH statement is accepted.");
    }
    StatementDecision::Allowed
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Whether `u&` appears at the start of a word, in either case.
fn has_unicode_escape(statement: &[u8]) -> bool {
    statement.windows(2).enumerate().any(|(at, pair)| {
        pair.eq_ignore_ascii_case(b"u&") && (at == 0 || !is_word(statement[at - 1]))
    })
}

fn starts_a_read(statement: &[u8]) -> bool {
    let word = statement.iter().position(|&byte| !is_word(byte));
    let word = &statement[..word.unwrap_or(statement.len())];
    word.eq_ignore_ascii_case(b"select") || word.eq_ignore_ascii_case(b"with")
}

/// Why the statement may not run, judged against this database's names.
///
/// Bind values count as names here, because a catalog query can look a name up by value.
pub(crate) fn name_refusal(statement: &str, params: &[Value], catalog: &Catalog) -> Option<String> {
    let mut names = BTreeSet::new();
    collect_names(statement, &mut names);
    for param in params.iter().filter_map(Value::as_str) {
        collect_names(param, &mut names);
    }
    let denied = |name: &str| {
        catalog.credentials.contains(name)
            || SQL_FROM_TEXT_FUNCTIONS.contains(&name)
            || DENIED_CATALOG_NAMES.contains(&name)
    };
    if names.iter().any(|name| denied(name)) {
        return Some(
            "That names a credential table or column, or a catalog that holds one. \
             Those are never readable through query_readonly."
                .to_owned(),
        );
    }
    let references = References::read(statement, &catalog.keywords);
    if !references.dotted.is_disjoint(&catalog.functions) {
        return Some(
            "That dotted name matches a function outside pg_catalog. Attribute notation can call \
             that function, so it is refused. Use a different alias for that column."
                .to_owned(),
        );
    }
    if !references.called.is_disjoint(&catalog.functions) {
        return Some(
            "That calls a function outside pg_catalog, which can run SQL held in text. \
             It is refused."
                .to_owned(),
        );
    }
    names
        .iter()
        .find(|name| {
            DENIED_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
                || name.contains(DENIED_FRAGMENT)
        })
        .map(|name| {
            format!(
                "{name} reads files, signals backends, runs SQL from text, or takes an advisory \
                 lock; it is refused."
            )
        })
}

/// Adds every run of `[a-z_][a-z0-9_$]*` in the lowercased text.
fn collect_names(text: &str, names: &mut BTreeSet<String>) {
    let text = text.to_lowercase();
    let bytes = text.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos].is_ascii_lowercase() || bytes[pos] == b'_' {
            let end = word_end(bytes, pos);
            names.insert(text[pos..end].to_owned());
            pos = end;
        } else {
            pos += 1;
        }
    }
}

/// Index past the name that starts at `pos`.
fn word_end(text: &[u8], pos: usize) -> usize {
    text[pos..]
        .iter()
        .position(|&byte| !is_word(byte) && byte != b'$')
        .map_or(text.len(), |length| pos + length)
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    /// A bare or quoted name, lowercased. Lowercasing a quoted name can only match more
    /// catalog names, never fewer, because catalog names are lowercased too.
    Name {
        text: String,
        quoted: bool,
    },
    Punct(u8),
    /// A string, E-string or dollar quote.
    Literal,
}

/// The names PostgreSQL may resolve to a function.
#[derive(Default)]
struct References {
    /// Names followed by `(`, except unquoted reserved words.
    called: HashSet<String>,
    /// Names after a `.`: schema-qualified calls and attribute notation both reach
    /// function lookup.
    dotted: HashSet<String>,
}

impl References {
    fn read(statement: &str, keywords: &HashSet<String>) -> Self {
        let tokens = tokens(statement);
        let mut references = Self::default();
        for (index, token) in tokens.iter().enumerate() {
            let Token::Name { text, quoted } = token else {
                continue;
            };
            if index > 0 && tokens[index - 1] == Token::Punct(b'.') {
                references.dotted.insert(text.clone());
            }
            if tokens.get(index + 1) == Some(&Token::Punct(b'('))
                && (*quoted || !keywords.contains(text))
            {
                references.called.insert(text.clone());
            }
        }
        references
    }
}

/// Splits an ASCII statement as PostgreSQL's scanner does with
/// `standard_conforming_strings` on, which the query pins before it runs.
///
/// Text in a comment, literal or quoted name is never code, and code is never text. One
/// that never closes is a syntax error, so it is read to the statement's end and nothing
/// runs.
fn tokens(statement: &str) -> Vec<Token> {
    let sql = statement.as_bytes();
    let mut tokens = Vec::new();
    let mut pos = 0;
    while let Some(&byte) = sql.get(pos) {
        let rest = &sql[pos..];
        if is_blank(byte) {
            pos += 1;
        } else if rest.starts_with(b"--") {
            pos = line_end(sql, pos);
        } else if rest.starts_with(b"/*") {
            pos = block_comment_end(sql, pos);
        } else if matches!(byte, b'e' | b'E') && rest.get(1) == Some(&b'\'') {
            pos = e_string_end(sql, pos + 1);
            tokens.push(Token::Literal);
        } else if byte == b'\'' {
            pos = quote_end(sql, pos, false);
            tokens.push(Token::Literal);
        } else if byte == b'"' {
            let end = quote_end(sql, pos, false);
            let name = &statement[pos + 1..end];
            let name = name.strip_suffix('"').unwrap_or(name);
            tokens.push(Token::Name {
                text: name.replace("\"\"", "\"").to_lowercase(),
                quoted: true,
            });
            pos = end;
        } else if let Some(length) = dollar_delimiter(rest) {
            // Dollar tags are case-sensitive and close at the first exact tag.
            let body = pos + length;
            pos = statement[body..]
                .find(&statement[pos..body])
                .map_or(sql.len(), |close| body + close + length);
            tokens.push(Token::Literal);
        } else if byte.is_ascii_alphabetic() || byte == b'_' {
            let end = word_end(sql, pos);
            tokens.push(Token::Name {
                text: statement[pos..end].to_lowercase(),
                quoted: false,
            });
            pos = end;
        } else {
            tokens.push(Token::Punct(byte));
            pos += 1;
        }
    }
    tokens
}

fn is_blank(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'\x0b')
}

fn line_end(sql: &[u8], start: usize) -> usize {
    sql[start..]
        .iter()
        .position(|byte| matches!(byte, b'\n' | b'\r'))
        .map_or(sql.len(), |length| start + length)
}

/// Index past the block comment opened at `start`. PostgreSQL nests block comments.
fn block_comment_end(sql: &[u8], start: usize) -> usize {
    let mut depth = 0;
    let mut pos = start;
    while pos < sql.len() {
        if sql[pos..].starts_with(b"/*") {
            depth += 1;
            pos += 2;
        } else if sql[pos..].starts_with(b"*/") {
            depth -= 1;
            pos += 2;
            if depth == 0 {
                return pos;
            }
        } else {
            pos += 1;
        }
    }
    sql.len()
}

/// Index past the quote that closes the one at `quote`, or the statement's end. A doubled
/// quote is an escaped quote. With `backslash`, a backslash escapes the byte after it.
fn quote_end(sql: &[u8], quote: usize, backslash: bool) -> usize {
    let mark = sql[quote];
    let mut pos = quote + 1;
    while let Some(&byte) = sql.get(pos) {
        if backslash && byte == b'\\' {
            pos += 2;
        } else if byte != mark {
            pos += 1;
        } else if sql.get(pos + 1) == Some(&mark) {
            pos += 2;
        } else {
            return pos + 1;
        }
    }
    sql.len()
}

/// Index past the E-string opened at `quote`, with each continuation PostgreSQL joins to
/// it. A joined literal keeps the escape rules of the one before it.
fn e_string_end(sql: &[u8], quote: usize) -> usize {
    let mut end = quote_end(sql, quote, true);
    while let Some(next) = continuation_quote(sql, end) {
        end = quote_end(sql, next, true);
    }
    end
}

/// The opening quote PostgreSQL joins to the literal that ends at `pos`: one separated
/// from it by whitespace that holds a newline. A line comment counts as whitespace.
fn continuation_quote(sql: &[u8], mut pos: usize) -> Option<usize> {
    let mut newline = false;
    while let Some(&byte) = sql.get(pos) {
        if sql[pos..].starts_with(b"--") {
            pos = line_end(sql, pos);
        } else if matches!(byte, b'\n' | b'\r') {
            newline = true;
            pos += 1;
        } else if matches!(byte, b' ' | b'\t' | b'\x0c') || (newline && is_blank(byte)) {
            pos += 1;
        } else {
            break;
        }
    }
    (newline && sql.get(pos) == Some(&b'\'')).then_some(pos)
}

/// The length of the `$tag$` that opens `text`, if one does.
fn dollar_delimiter(text: &[u8]) -> Option<usize> {
    let tag = text.strip_prefix(b"$")?;
    let length = tag.iter().position(|&byte| !is_word(byte))?;
    (tag[length] == b'$' && !tag[0].is_ascii_digit()).then_some(length + 2)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A database with one credential column and functions named as the Python fixtures
    /// name them: a plpgsql `run_text`, and the search extension's names.
    fn catalog() -> Catalog {
        let owned = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        Catalog::new(
            owned(&["Webhook_Secret", "webhooks"]),
            owned(&["Run_Text", "score", "term", "all", "exists"]),
            owned(&["ALL", "select", "where", "not"]),
        )
    }

    fn refusal(sql: &str) -> Option<String> {
        name_refusal(sql, &[], &catalog())
    }

    #[test]
    fn static_refusals_follow_pythons_order() {
        const ASCII: &str = "Only ASCII SQL is accepted.";
        const ESCAPE: &str = "U& escape syntax is refused.";
        const ONE: &str = "Send one statement per call.";
        const READ: &str = "Only a single SELECT or WITH statement is accepted.";
        for (sql, expected) in [
            ("SELECT '\u{212a}'; DROP TABLE t", Some(ASCII)),
            ("SELECT U&'\\0041'; SELECT 1", Some(ESCAPE)),
            ("select 1 where (u&1)", Some(ESCAPE)),
            ("SELECT gnu&1", None),
            ("SELECT 1;;", Some(ONE)),
            ("SELECT ';'", Some(ONE)),
            ("", Some(READ)),
            (";", Some(READ)),
            ("SELECTED 1", Some(READ)),
            ("(SELECT 1)", Some(READ)),
            ("-- c\nSELECT 1", Some(READ)),
            ("EXPLAIN SELECT 1", Some(READ)),
            ("SET ROLE none", Some(READ)),
            ("TABLE tasks", Some(READ)),
            ("\x1c\u{a0}with x as (select 1) select * from x ; \n", None),
            ("select(1)", None),
        ] {
            let expected = expected.map_or(StatementDecision::Allowed, StatementDecision::Refused);
            assert_eq!(classify_statement(sql), expected, "{sql:?}");
        }
    }

    #[test]
    fn harmless_shapes_pass_the_name_gate() {
        for sql in [
            "SELECT 1 AS v WHERE EXISTS (SELECT 1)",
            "SELECT 1 AS v WHERE NOT EXISTS (SELECT 1 WHERE false)",
            "SELECT 1 AS v WHERE 1 = ALL (SELECT 1)",
            "SELECT 2 AS score, 3 AS term",
            "SELECT 1 AS score /* ordinary comment */",
            "SELECT 1 AS term -- ordinary comment",
            "SELECT EXISTS (SELECT 1) AS v /* ordinary comment */",
            "SELECT '$' AS note, 1 AS score",
            "SELECT $$run_text('SELECT 1')$$ AS v",
            r"SELECT E'it\'s' AS note, 1 AS score",
            "SELECT $A$'$a$' $A$ AS v",
            "SELECT '' /* outer /* inner */ ' */ AS v",
            "SELECT 1 /* outer /* run_text('x') */ still comment */ AS v",
            "SELECT E'x'\n'y\\'' AS v",
            "SELECT E'x' -- c\n'y\\'' AS v",
        ] {
            assert_eq!(refusal(sql), None, "{sql}");
        }
    }

    #[test]
    fn every_call_form_of_an_outside_function_is_refused() {
        for sql in [
            "SELECT run_text('SELECT 1')::text AS v",
            "SELECT fn.run_text ('SELECT 1')::text AS v",
            "SELECT fn.run_text\n('SELECT 1')::text AS v",
            "SELECT fn.RUN_TEXT('SELECT 1')::text AS v",
            "SELECT fn.\"run_text\"('SELECT 1')::text AS v",
            "SELECT \"fn\".\"run_text\"('SELECT 1')::text AS v",
            "SELECT fn.run_text /*x*/ ('SELECT 1')::text AS v",
            "SELECT score(1)::text AS v",
            "SELECT pdb.score(1)::text AS v",
            "SELECT \"all\"(1)::text AS v",
            "SELECT \"exists\"(1)::text AS v",
            "SELECT \"pdb\".\"all\"(1)::text AS v",
            "SELECT run_text/**/('SELECT 1')::text AS v",
            "SELECT fn.run_text -- x\n('SELECT 1')::text AS v",
            "SELECT $$'$$ || fn.run_text('SELECT 1')::text AS v",
            "SELECT $a$'$a$ || run_text('SELECT 1')::text AS v",
            "SELECT $A$'$a$' $A$ || run_text('SELECT 1')::text AS v",
            "SELECT '' /* outer /* inner */ ' */ || run_text('SELECT 1')::text AS v",
            "SELECT E'x'\n'y\\'' || run_text('SELECT 1')::text AS v",
            "SELECT E'x' -- c\n'y\\'' || run_text('SELECT 1')::text AS v",
            r"SELECT E'\'' || fn.run_text('SELECT 1')::text AS v",
            r"SELECT E'\\' || run_text('SELECT 1')::text AS v",
            r"SELECT E'\'', pdb.score(1)::text AS v",
            "SELECT pdb.all(1)::text AS v",
            "SELECT ('SELECT 1').run_text::text AS v",
            "SELECT ('x').score::text AS v",
            "SELECT t.score FROM (SELECT 1 AS score) t",
            "SELECT (t).score FROM (SELECT 1 AS score) t",
        ] {
            let message = refusal(sql).unwrap_or_else(|| panic!("{sql} must be refused"));
            assert!(message.contains("outside pg_catalog"), "{sql}: {message}");
        }
        assert!(refusal("SELECT t.score FROM t").is_some_and(|text| text.contains("alias")));
    }

    #[test]
    fn credential_names_are_refused_in_the_statement_and_in_bind_values() {
        const CREDENTIAL: &str = "That names a credential table or column, or a catalog that \
             holds one. Those are never readable through query_readonly.";
        for sql in [
            "SELECT webhook_secret FROM x",
            "SELECT \"WEBHOOK_SECRET\" FROM x",
            "SELECT * FROM webhooks",
            "SELECT * FROM secrets",
            "SELECT * FROM secret_key_material",
            "SELECT * FROM api_keys",
            "SELECT * FROM auth_sessions",
            "SELECT 1 AS v -- secrets",
            "SELECT 'secrets' AS v",
        ] {
            assert_eq!(refusal(sql).as_deref(), Some(CREDENTIAL), "{sql}");
        }
        for name in SQL_FROM_TEXT_FUNCTIONS.iter().chain(&DENIED_CATALOG_NAMES) {
            let sql = format!("SELECT {name}()::text AS v");
            assert_eq!(refusal(&sql).as_deref(), Some(CREDENTIAL), "{sql}");
        }
        let bound = |value| name_refusal("SELECT %s", &[value], &catalog());
        assert_eq!(bound(json!("public.Secrets")).as_deref(), Some(CREDENTIAL));
        // The Kelvin sign lowercases to an ASCII k.
        assert_eq!(bound(json!("api_\u{212a}eys")).as_deref(), Some(CREDENTIAL));
        assert_eq!(bound(json!("ordinary text")), None);
        // Bind values reach the server as values, so a call inside one is only text.
        assert_eq!(bound(json!("run_text('x')")), None);
    }

    /// A READ ONLY transaction allows these effects.
    #[test]
    fn lock_and_notify_functions_are_refused_by_name() {
        for name in [
            "pg_advisory_lock",
            "pg_advisory_lock_shared",
            "pg_advisory_xact_lock",
            "pg_advisory_xact_lock_shared",
            "pg_try_advisory_lock",
            "pg_try_advisory_lock_shared",
            "pg_try_advisory_xact_lock",
            "pg_try_advisory_xact_lock_shared",
            "pg_advisory_unlock",
            "pg_advisory_unlock_shared",
            "pg_advisory_unlock_all",
            "pg_notify",
        ] {
            let expected = match name {
                "pg_notify" => "That names a credential table or column, or a catalog that \
                     holds one. Those are never readable through query_readonly."
                    .to_owned(),
                _ => format!(
                    "{name} reads files, signals backends, runs SQL from text, or takes an \
                     advisory lock; it is refused."
                ),
            };
            for spelling in [
                name.to_owned(),
                format!("pg_catalog.{name}"),
                format!("\"{name}\""),
                format!("pg_catalog.\"{name}\""),
            ] {
                let sql = format!("SELECT {spelling}(1) AS v");
                assert_eq!(refusal(&sql).as_ref(), Some(&expected), "{sql}");
            }
        }
    }

    #[test]
    fn denied_families_are_refused_by_name() {
        for name in [
            "dblink_exec",
            "lo_import",
            "pg_ls_dir",
            "pg_read_file",
            "pg_terminate_backend",
            "pg_cancel_backend",
            "pg_reload_conf",
            "pg_rotate_logfile",
            "my_to_xml_copy",
        ] {
            assert_eq!(
                refusal(&format!("SELECT {name}('x')")),
                Some(format!(
                    "{name} reads files, signals backends, runs SQL from text, or takes an \
                     advisory lock; it is refused."
                ))
            );
        }
    }
}
