/// The context a connect error carries when its database URL does not parse, so a caller can
/// tell a URL no retry can make connectable from an unreachable server. Its text is the one the
/// error always showed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidDatabaseUrl;

impl std::fmt::Display for InvalidDatabaseUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("failed to parse PostgreSQL connection URL")
    }
}

/// The context a connect error carries when the TLS connector cannot be built, a failure no retry
/// can clear: the OpenSSL connector builder fails, or its default verify paths cannot be loaded.
/// Both display as this text, with the underlying error beneath it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TlsConnectorUnavailable;

impl std::fmt::Display for TlsConnectorUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("failed to build PostgreSQL TLS connector")
    }
}

pub(crate) fn split_keyword_dsn_tokens(database_url: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = None;
    let mut in_single_quote = false;
    let mut escaped = false;

    for (index, ch) in database_url.char_indices() {
        if start.is_none() {
            if ch.is_whitespace() {
                continue;
            }
            start = Some(index);
        }

        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '\'' {
            in_single_quote = !in_single_quote;
            continue;
        }
        if ch.is_whitespace()
            && !in_single_quote
            && let Some(token_start) = start.take()
        {
            tokens.push(&database_url[token_start..index]);
        }
    }

    if let Some(token_start) = start {
        tokens.push(&database_url[token_start..]);
    }
    tokens
}
