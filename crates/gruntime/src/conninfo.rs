//! libpq connection strings as Python's psycopg reads and writes them: a `postgresql://` URL
//! parsed into libpq keywords (`psycopg.conninfo.conninfo_to_dict`) and keywords rendered back
//! into a connection string (`make_conninfo`). The interactive handshake DSN is built from these,
//! so its bytes equal Python's `_interactive_dsn`
//! (src/gobby/storage/interactive_credentials.py:431).
//!
//! Errors name what was refused, never a value: the URL carries the bootstrap password.

use url::Url;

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
    Scheme,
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
    /// `conninfo_to_dict(url)`: the URL's user, password, host, port, database and query
    /// parameters as libpq reads them, in libpq's keyword order. A query parameter overrides the
    /// URL part of the same keyword; `ssl=true` reads as `sslmode=require`, as in libpq.
    pub(crate) fn from_url(database_url: &str) -> Result<Self, ConninfoError> {
        let url = Url::parse(database_url).map_err(|_| ConninfoError::NotAUrl)?;
        if !matches!(url.scheme(), "postgresql" | "postgres") {
            return Err(ConninfoError::Scheme);
        }
        let mut parsed = Self::default();
        if !url.username().is_empty() {
            parsed.set("user", percent_decode(url.username())?);
        }
        if let Some(password) = url.password().filter(|password| !password.is_empty()) {
            parsed.set("password", percent_decode(password)?);
        }
        if let Some(host) = url.host_str().filter(|host| !host.is_empty()) {
            let host = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
                Some(address) => address.to_owned(),
                None => percent_decode(host)?,
            };
            parsed.set("host", host);
        }
        if let Some(port) = url.port() {
            parsed.set("port", port.to_string());
        }
        let path = url.path().strip_prefix('/').unwrap_or(url.path());
        if !path.is_empty() {
            parsed.set("dbname", percent_decode(path)?);
        }
        for parameter in query_parameters(url.query().unwrap_or_default())? {
            let (key, value) = parameter
                .split_once('=')
                .ok_or(ConninfoError::QueryParameter)?;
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
