//! libpq connection strings as Python's psycopg reads and writes them: a `postgresql://` URL or a
//! keyword-form string parsed into libpq keywords (`psycopg.conninfo.conninfo_to_dict`) and
//! keywords rendered back into a connection string (`make_conninfo`). The interactive handshake
//! DSN and the managed scoped DSN are built from these, so their bytes equal Python's
//! `_interactive_dsn` (src/gobby/storage/interactive_credentials.py:431) and `_scoped_dsn`
//! (src/gobby/storage/managed_credentials.py:846-853).
//!
//! Errors name what was refused, never a value: the string carries a password.
//!
//! A string that starts with a URI prefix is split the way libpq's `conninfo_uri_parse_options`
//! (fe-connect.c) splits it, byte for byte, not by a generic URL parser: libpq keeps a port's text
//! as written, reads a comma-separated host list with a port element per host, and has no
//! fragment. Any other string is keyword form (`host=h port=5432`), read as libpq's
//! `conninfo_parse` reads it; Python's `HubDatabase.conninfo` is that form.

/// The URI prefixes libpq recognizes, compared case-sensitively as `uri_prefix_length` does.
const URI_PREFIXES: [&str; 2] = ["postgresql://", "postgres://"];

/// libpq's connection keywords in its option table order (`PQconndefaults`), which is the order
/// `conninfo_to_dict` returns them in. Taken from libpq 18.0 as psycopg 3.3.4 (binary) bundles it.
const LIBPQ_KEYWORDS: [&str; 50] = [
    "service",
    "user",
    "password",
    "passfile",
    "channel_binding",
    "connect_timeout",
    "dbname",
    "host",
    "hostaddr",
    "port",
    "client_encoding",
    "options",
    "application_name",
    "fallback_application_name",
    "keepalives",
    "keepalives_idle",
    "keepalives_interval",
    "keepalives_count",
    "tcp_user_timeout",
    "sslmode",
    "sslnegotiation",
    "sslcompression",
    "sslcert",
    "sslkey",
    "sslcertmode",
    "sslpassword",
    "sslrootcert",
    "sslcrl",
    "sslcrldir",
    "sslsni",
    "requirepeer",
    "require_auth",
    "min_protocol_version",
    "max_protocol_version",
    "ssl_min_protocol_version",
    "ssl_max_protocol_version",
    "gssencmode",
    "krbsrvname",
    "gsslib",
    "gssdelegation",
    "replication",
    "target_session_attrs",
    "load_balance_hosts",
    "scram_client_key",
    "scram_server_key",
    "oauth_issuer",
    "oauth_client_id",
    "oauth_client_secret",
    "oauth_scope",
    "sslkeylogfile",
];

/// Why a connection string was refused. It never carries a value from the string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConninfoError {
    MissingEquals,
    UnterminatedQuote,
    Ipv6Host,
    PercentEncoding,
    QueryParameter,
    UnknownKeyword,
    SslValue,
}

/// A parsed connection: libpq keywords with their values, kept in the order a Python `dict`
/// would hold them. It holds the password, so it has no `Debug`.
#[derive(Default)]
pub(crate) struct Conninfo {
    entries: Vec<(&'static str, String)>,
}

impl Conninfo {
    /// `conninfo_to_dict(conninfo)`: a `postgresql://` or `postgres://` URL (the prefix compared
    /// case-sensitively, as `uri_prefix_length` does), or else keyword form, as libpq reads it,
    /// in libpq's keyword order.
    pub(crate) fn from_url(conninfo: &str) -> Result<Self, ConninfoError> {
        match URI_PREFIXES
            .iter()
            .find_map(|prefix| conninfo.strip_prefix(prefix))
        {
            Some(rest) => Self::from_uri(rest),
            None => Self::from_keywords(conninfo),
        }
    }

    /// The URL after its prefix: user, password, hosts, ports, database and query parameters as
    /// libpq reads them. A query parameter overrides the URL part of the same keyword; `ssl=true`
    /// reads as `sslmode=require`, as in libpq.
    fn from_uri(rest: &str) -> Result<Self, ConninfoError> {
        let mut parsed = Self::default();

        // Credentials: present when an `@` comes before the first `/`.
        let rest = match rest.find(['@', '/']) {
            Some(at) if rest.as_bytes()[at] == b'@' => {
                let credentials = &rest[..at];
                let (user, password) = match credentials.split_once(':') {
                    Some((user, password)) => (user, Some(password)),
                    None => (credentials, None),
                };
                if !user.is_empty() {
                    parsed.set("user", percent_decode(user)?);
                }
                if let Some(password) = password.filter(|password| !password.is_empty()) {
                    parsed.set("password", percent_decode(password)?);
                }
                &rest[at + 1..]
            }
            _ => rest,
        };

        // Hosts and ports: one element of each per comma, joined back with commas.
        let Authority {
            hosts,
            ports,
            terminator,
            tail,
        } = split_authority(rest)?;
        if !hosts.is_empty() {
            parsed.set("host", percent_decode(&hosts)?);
        }
        if !ports.is_empty() {
            parsed.set("port", percent_decode(&ports)?);
        }

        // The database name runs from the `/` to the first `?`; then the query.
        let query = match terminator {
            Some(b'/') => {
                let (dbname, query) = match tail.split_once('?') {
                    Some((dbname, query)) => (dbname, Some(query)),
                    None => (tail, None),
                };
                if !dbname.is_empty() {
                    parsed.set("dbname", percent_decode(dbname)?);
                }
                query
            }
            Some(_) => Some(tail),
            None => None,
        };
        for parameter in query_parameters(query.unwrap_or_default())? {
            let (key, value) = parameter
                .split_once('=')
                .ok_or(ConninfoError::QueryParameter)?;
            if value.contains('=') {
                return Err(ConninfoError::QueryParameter);
            }
            let (key, value) = (percent_decode(key)?, percent_decode(value)?);
            if key == "ssl" {
                if value != "true" {
                    return Err(ConninfoError::SslValue);
                }
                parsed.set("sslmode", "require".to_owned());
                continue;
            }
            parsed.store(&key, value)?;
        }
        Ok(parsed.reparsed())
    }

    /// libpq's `conninfo_parse`: `keyword=value` pairs separated by whitespace, with optional
    /// whitespace around `=`. A value is either single-quoted, ending at the next unescaped
    /// quote, or runs to the next whitespace; in both a backslash takes the next byte literally,
    /// and a trailing backslash is dropped. An empty value is kept. A keyword without `=` and an
    /// unterminated quote are refused, and a repeated keyword keeps its last value.
    fn from_keywords(conninfo: &str) -> Result<Self, ConninfoError> {
        let bytes = conninfo.as_bytes();
        let skip_space = |mut index: usize| {
            while bytes.get(index).copied().is_some_and(libpq_space) {
                index += 1;
            }
            index
        };
        let mut parsed = Self::default();
        let mut index = skip_space(0);
        while index < bytes.len() {
            let start = index;
            while bytes
                .get(index)
                .is_some_and(|byte| *byte != b'=' && !libpq_space(*byte))
            {
                index += 1;
            }
            let keyword = &conninfo[start..index];
            index = skip_space(index);
            if bytes.get(index) != Some(&b'=') {
                return Err(ConninfoError::MissingEquals);
            }
            index = skip_space(index + 1);
            let mut value = Vec::new();
            if bytes.get(index) == Some(&b'\'') {
                index += 1;
                loop {
                    let byte = *bytes.get(index).ok_or(ConninfoError::UnterminatedQuote)?;
                    index += 1;
                    match byte {
                        b'\'' => break,
                        b'\\' => {
                            if let Some(escaped) = bytes.get(index) {
                                value.push(*escaped);
                                index += 1;
                            }
                        }
                        _ => value.push(byte),
                    }
                }
            } else {
                while let Some(byte) = bytes.get(index).copied() {
                    index += 1;
                    if libpq_space(byte) {
                        break;
                    }
                    if byte == b'\\' {
                        if let Some(escaped) = bytes.get(index) {
                            value.push(*escaped);
                            index += 1;
                        }
                    } else {
                        value.push(byte);
                    }
                }
            }
            // Every split and escape boundary is an ASCII byte, so the value stays whole UTF-8.
            let value = String::from_utf8(value).map_err(|_| ConninfoError::PercentEncoding)?;
            parsed.store(keyword, value)?;
            index = skip_space(index);
        }
        Ok(parsed.reparsed())
    }

    /// libpq's `conninfo_storeval`: `requiressl` stores `sslmode` (`require` when its value
    /// starts with `1`, else `prefer`); any other keyword must be one of libpq's.
    fn store(&mut self, keyword: &str, value: String) -> Result<(), ConninfoError> {
        let (keyword, value) = match keyword {
            "requiressl" if value.starts_with('1') => ("sslmode", "require".to_owned()),
            "requiressl" => ("sslmode", "prefer".to_owned()),
            _ => (keyword, value),
        };
        let keyword = LIBPQ_KEYWORDS
            .iter()
            .find(|known| **known == keyword)
            .ok_or(ConninfoError::UnknownKeyword)?;
        self.set(keyword, value);
        Ok(())
    }

    /// Python's `==` between two `conninfo_to_dict` results: the same keywords with the same
    /// values, in any order.
    pub(crate) fn dict_eq(&self, other: &Self) -> bool {
        self.entries.len() == other.entries.len()
            && self
                .entries
                .iter()
                .all(|(keyword, value)| other.get(keyword) == Some(value.as_str()))
    }

    pub(crate) fn get(&self, keyword: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(known, _)| *known == keyword)
            .map(|(_, value)| value.as_str())
    }

    /// `dict.update`: a present keyword keeps its place, an absent one is appended.
    pub(crate) fn set(&mut self, keyword: &'static str, value: String) {
        match self.entries.iter_mut().find(|(known, _)| *known == keyword) {
            Some(entry) => entry.1 = value,
            None => self.entries.push((keyword, value)),
        }
    }

    /// `conninfo_to_dict(make_conninfo("", **self))`: the entries back in libpq's keyword order.
    pub(crate) fn reparsed(mut self) -> Self {
        self.entries.sort_by_key(|(keyword, _)| {
            LIBPQ_KEYWORDS
                .iter()
                .position(|known| known == keyword)
                .unwrap_or(LIBPQ_KEYWORDS.len())
        });
        self
    }

    /// `make_conninfo("", **self)`: `keyword=value` pairs joined by spaces, each value escaped as
    /// psycopg's `_param_escape` does.
    pub(crate) fn render(&self) -> String {
        self.entries
            .iter()
            .map(|(keyword, value)| format!("{keyword}={}", param_escape(value)))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// What libpq reads from a URL's authority.
struct Authority<'a> {
    /// The hosts, still percent-encoded, joined with commas.
    hosts: String,
    /// One port element per host, still percent-encoded, joined with commas.
    ports: String,
    /// The byte that ended the authority: `/`, `?`, or none at the end.
    terminator: Option<u8>,
    /// The text after the terminator.
    tail: &'a str,
}

/// The authority as libpq splits it. A bracketed IPv6 host loses its brackets, must not be
/// empty, and must be followed by `:`, `/`, `?`, `,` or the end.
fn split_authority(text: &str) -> Result<Authority<'_>, ConninfoError> {
    let bytes = text.as_bytes();
    let (mut hosts, mut ports) = (String::new(), String::new());
    let mut index = 0;
    loop {
        if bytes.get(index) == Some(&b'[') {
            let start = index + 1;
            let close = text[start..]
                .find(']')
                .map(|offset| start + offset)
                .ok_or(ConninfoError::Ipv6Host)?;
            if close == start {
                return Err(ConninfoError::Ipv6Host);
            }
            hosts.push_str(&text[start..close]);
            index = close + 1;
            if !matches!(bytes.get(index), None | Some(b':' | b'/' | b'?' | b',')) {
                return Err(ConninfoError::Ipv6Host);
            }
        } else {
            let end = element_end(text, index, b":/?,");
            hosts.push_str(&text[index..end]);
            index = end;
        }
        if bytes.get(index) == Some(&b':') {
            let end = element_end(text, index + 1, b"/?,");
            ports.push_str(&text[index + 1..end]);
            index = end;
        }
        if bytes.get(index) != Some(&b',') {
            break;
        }
        hosts.push(',');
        ports.push(',');
        index += 1;
    }
    let terminator = bytes.get(index).copied();
    let tail = if terminator.is_some() {
        &text[index + 1..]
    } else {
        ""
    };
    Ok(Authority {
        hosts,
        ports,
        terminator,
        tail,
    })
}

/// The index of the first of `stops` at or after `from`, or the end of `text`.
fn element_end(text: &str, from: usize, stops: &[u8]) -> usize {
    text.as_bytes()[from..]
        .iter()
        .position(|byte| stops.contains(byte))
        .map_or(text.len(), |offset| from + offset)
}

/// The `key=value` parameters of a URL query as libpq splits them: an empty query has none, one
/// trailing `&` ends the list, and any other empty parameter is refused.
fn query_parameters(query: &str) -> Result<Vec<&str>, ConninfoError> {
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let mut parameters: Vec<&str> = query.split('&').collect();
    if parameters.len() > 1 && parameters.last() == Some(&"") {
        parameters.pop();
    }
    if parameters.iter().any(|parameter| parameter.is_empty()) {
        return Err(ConninfoError::QueryParameter);
    }
    Ok(parameters)
}

/// psycopg's `_param_escape`: an empty value is `''`; a backslash or quote gains a backslash;
/// a value holding whitespace (Python's `\s`) is quoted.
fn param_escape(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
    if escaped.chars().any(python_whitespace) {
        format!("'{escaped}'")
    } else {
        escaped
    }
}

/// The bytes C's `isspace` accepts in the C locale, which libpq's `conninfo_parse` splits on.
/// Some libc locales also accept a non-ASCII byte (macOS's UTF-8 locales take 0xA0); that
/// locale-dependent split is not ported.
fn libpq_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

/// Python's `str.isspace`: Unicode whitespace plus the ASCII separators U+001C to U+001F.
fn python_whitespace(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

/// libpq's URI percent-decoding: `%XX` with two hex digits, never `%00`, and UTF-8 text, as
/// psycopg decodes it. `+` stays `+`.
fn percent_decode(text: &str) -> Result<String, ConninfoError> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let byte = bytes
                .get(index + 1..index + 3)
                .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .filter(|byte| *byte != 0)
                .ok_or(ConninfoError::PercentEncoding)?;
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| ConninfoError::PercentEncoding)
}

#[cfg(test)]
mod tests {
    use super::Conninfo;

    /// `make_conninfo("", **conninfo_to_dict(conninfo))` from psycopg 3.3.4 over libpq 18.0.
    const KEYWORD_VECTORS: [(&str, &str); 20] = [
        (
            "host=127.0.0.1 port=60892 dbname=gobby_test user=gobby_test",
            "user=gobby_test dbname=gobby_test host=127.0.0.1 port=60892",
        ),
        ("", ""),
        (" \t\n\x0b\x0c\r ", ""),
        ("  host = h  port= 5 ", "host=h port=5"),
        ("host=", "host=''"),
        ("host= port=5", "host=port=5"),
        ("host='' dbname=d", "dbname=d host=''"),
        (
            "host='a b' dbname='it\\'s' user=x\\ y",
            "user='x y' dbname=it\\'s host='a b'",
        ),
        ("password='a\\\\b'", "password=a\\\\b"),
        ("password=a\\", "password=a"),
        ("host='a'port=5", "host=a port=5"),
        ("host=a=b", "host=a=b"),
        ("host=h host=k", "host=k"),
        ("host=h\x0bport=5\x0cdbname=d", "dbname=d host=h port=5"),
        ("requiressl=1", "sslmode=require"),
        ("requiressl=0 host=h", "host=h sslmode=prefer"),
        ("sslmode=disable requiressl=1", "sslmode=require"),
        ("dbname=postgresql://u@h/db", "dbname=postgresql://u@h/db"),
        ("host=\u{e9}", "host=\u{e9}"),
        (
            "postgresql://h/db?requiressl=1",
            "dbname=db host=h sslmode=require",
        ),
    ];

    #[test]
    fn keyword_form_renders_pythons_conninfo_bytes() {
        let mismatches: Vec<&str> = KEYWORD_VECTORS
            .iter()
            .filter(|(conninfo, expected)| {
                Conninfo::from_url(conninfo)
                    .ok()
                    .map(|parsed| parsed.render())
                    .as_deref()
                    != Some(*expected)
            })
            .map(|(_, expected)| *expected)
            .collect();
        assert!(
            mismatches.is_empty(),
            "renders differ from Python's for: {mismatches:?}"
        );
    }

    /// Each raises `ProgrammingError` from psycopg's `conninfo_to_dict`.
    #[test]
    fn keyword_form_refuses_what_libpq_refuses() {
        for conninfo in [
            "host='h",
            "host='h\\'",
            "host=127.0.0.1 port=60892 dbname gobby_test user=gobby_test",
            "host",
            "=x",
            "host=h not_a_keyword=1",
            "ssl=true",
            "POSTGRESQL://h/db",
            "not a url",
        ] {
            assert!(
                Conninfo::from_url(conninfo).is_err(),
                "{conninfo} must be refused"
            );
        }
    }
}
