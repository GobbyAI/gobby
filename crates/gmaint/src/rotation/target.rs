//! The one role, database and endpoint that a database URL names.

use gobby_core::child::ProviderEnvironment;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use reqwest::Url;
use tokio_postgres::Config;
use tokio_postgres::config::Host;

use crate::services::docker_guard::value;

pub(super) const INVALID: &str = "phase=validate invalid PostgreSQL connection URI";
const ENDPOINT: &str = "phase=validate database_url must name one endpoint host and port directly";
const DIRECT: &str =
    "phase=validate database_url must name the role, password and database directly";

/// libpq reads these, so Python's rotation refuses them, and the file has to work for both.
const VARIABLES: [&str; 6] = [
    "PGHOSTADDR",
    "PGSERVICE",
    "PGSERVICEFILE",
    "PGPASSFILE",
    "PGOPTIONS",
    "PGSYSCONFDIR",
];

/// Query keys that would replace a part of the address.
const ALIASES: [&str; 10] = [
    "user",
    "dbname",
    "password",
    "host",
    "hostaddr",
    "port",
    "service",
    "servicefile",
    "passfile",
    "options",
];

pub(super) struct Target {
    pub(super) role: String,
    pub(super) password: String,
    pub(super) config: Config,
    url: Url,
}

impl Target {
    /// Refuses a URL that two parsers could read as two different targets.
    pub(super) fn parse(
        database_url: &str,
        environment: &ProviderEnvironment,
    ) -> Result<Self, String> {
        let refused = |message: &str| Err(message.to_owned());
        if VARIABLES
            .iter()
            .any(|name| value(environment, name).is_some_and(|value| !value.is_empty()))
        {
            return refused(
                "phase=validate unset libpq environment indirection before rotating credentials",
            );
        }
        if database_url.contains('#') || database_url.chars().any(char::is_control) {
            return refused("phase=validate database_url contains ambiguous URI characters");
        }
        if !["postgres://", "postgresql://"]
            .iter()
            .any(|scheme| database_url.starts_with(scheme))
        {
            return refused(INVALID);
        }
        let aliases = aliases(database_url);
        if !aliases.is_empty() {
            return Err(format!(
                "phase=validate database_url uses indirection ({}); address the role, database \
                 and endpoint directly",
                aliases.join(", ")
            ));
        }
        let config: Config = database_url.parse().map_err(|_| INVALID.to_owned())?;
        let named = |text: Option<&str>| text.filter(|text| !text.is_empty()).map(str::to_owned);
        let password = config
            .get_password()
            .and_then(|password| std::str::from_utf8(password).ok());
        let (Some(role), Some(password), Some(database)) = (
            named(config.get_user()),
            named(password),
            named(config.get_dbname()),
        ) else {
            return refused(DIRECT);
        };
        let ([Host::Tcp(host)], [port @ (1..)]) = (config.get_hosts(), config.get_ports()) else {
            return refused(ENDPOINT);
        };
        let Ok(url) = Url::parse(database_url) else {
            return refused(ENDPOINT);
        };
        let Some(named_port) = url.port() else {
            return refused(ENDPOINT);
        };
        let decoded = |text: &str| {
            percent_decode_str(text)
                .decode_utf8()
                .ok()
                .map(String::from)
        };
        let url_host = url
            .host_str()
            .map(|host| host.trim_start_matches('[').trim_end_matches(']'))
            .and_then(decoded);
        let same = decoded(url.username()).as_ref() == Some(&role)
            && url.password().and_then(decoded).as_ref() == Some(&password)
            && decoded(url.path().trim_start_matches('/')).as_ref() == Some(&database)
            && url_host.is_some_and(|name| name.eq_ignore_ascii_case(host))
            && named_port == *port;
        if !same {
            return refused(
                "phase=validate database_url is ambiguous between URI and libpq parsing",
            );
        }
        Ok(Self {
            role,
            password,
            config,
            url,
        })
    }

    /// The same URL with another password, and what the driver reads from it.
    pub(super) fn with_password(&self, password: &str) -> Result<(String, Config), String> {
        let mut url = self.url.clone();
        // The setter keeps a `%` as it is, so the password is encoded first.
        let encoded = utf8_percent_encode(password, NON_ALPHANUMERIC).to_string();
        url.set_password(Some(&encoded))
            .map_err(|()| INVALID.to_owned())?;
        let url = String::from(url);
        let config = url.parse().map_err(|_| INVALID.to_owned())?;
        Ok((url, config))
    }
}

/// The refused keys in the query, sorted.
fn aliases(database_url: &str) -> Vec<String> {
    let query = database_url.split_once('?').map_or("", |(_, query)| query);
    let mut url = Url::parse("postgresql://query").expect("a constant URL");
    url.set_query(Some(query));
    let mut found: Vec<String> = url
        .query_pairs()
        .map(|(key, _)| key.to_lowercase())
        .filter(|key| ALIASES.contains(&key.as_str()))
        .collect();
    found.sort();
    found
}
