//! libpq connection strings as Python's psycopg reads and writes them: a `postgresql://` URL
//! parsed into libpq keywords (`psycopg.conninfo.conninfo_to_dict`) and keywords rendered back
//! into a connection string (`make_conninfo`). The interactive handshake DSN is built from these,
//! so its bytes equal Python's `_interactive_dsn`
//! (src/gobby/storage/interactive_credentials.py:431).
//!
//! Errors name what was refused, never a value: the URL carries the bootstrap password.
//!
//! The URL is split the way libpq's `conninfo_uri_parse_options` (fe-connect.c) splits it, byte
//! for byte, not by a generic URL parser: libpq keeps a port's text as written, reads a
//! comma-separated host list with a port element per host, and has no fragment. Only the URL form
//! is read, since the bootstrap accepts only `postgresql://` and `postgres://` database URLs
//! (src/gobby/config/bootstrap.py, `_validate_managed_database_url`).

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

/// Why a URL was refused. It never carries a value from the URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConninfoError {
    NotAUrl,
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
    /// `conninfo_to_dict(url)`: the URL's user, password, hosts, ports, database and query
    /// parameters as libpq reads them, in libpq's keyword order. A query parameter overrides the
    /// URL part of the same keyword; `ssl=true` reads as `sslmode=require`, as in libpq.
    pub(crate) fn from_url(database_url: &str) -> Result<Self, ConninfoError> {
        let rest = URI_PREFIXES
            .iter()
            .find_map(|prefix| database_url.strip_prefix(prefix))
            .ok_or(ConninfoError::NotAUrl)?;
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
            let keyword = LIBPQ_KEYWORDS
                .iter()
                .find(|keyword| **keyword == key)
                .ok_or(ConninfoError::UnknownKeyword)?;
            parsed.set(keyword, value);
        }
        Ok(parsed.reparsed())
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
