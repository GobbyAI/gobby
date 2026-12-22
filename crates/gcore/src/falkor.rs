//! FalkorDB foundation adapter boundary.
//!
//! This module is available with the `falkor` feature. The feature enables the
//! direct Redis client used to execute FalkorDB `GRAPH.QUERY` commands with
//! socket-level timeouts.
//! Duplicate-index suppression is based on observed FalkorDB/driver message
//! fragments because FalkorDB does not expose a stable typed duplicate-index
//! error through Redis. Live tests are env-gated against the caller-provided
//! service image; this adapter intentionally does not claim a tested FalkorDB
//! version range.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::thread;
use std::time::Duration;

use redis::Value as RedisValue;
use redis::{Client, Cmd, Connection, ConnectionAddr, ConnectionInfo, RedisConnectionInfo};
use serde_json::{Map, Number, Value};

use crate::config::FalkorConfig;
use crate::degradation::ServiceState;

pub mod suspension;

/// Row from a FalkorDB query response.
pub type Row = HashMap<String, Value>;

/// Blocking FalkorDB graph client.
///
/// Owns a connection to a named graph. Domain crates supply Cypher queries;
/// this adapter handles connection lifecycle and result parsing.
pub struct GraphClient {
    connection: Connection,
    graph_name: String,
    query_timeout: Duration,
}

/// Handshake and socket I/O share the same bound so AUTH can wait out an
/// in-flight `GRAPH.QUERY` on single-threaded Redis. Connection refused still
/// fails immediately; a busy server no longer AUTH-times-out at 5s.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
const HANDSHAKE_ATTEMPTS: usize = 3;
const HANDSHAKE_RETRY_BACKOFF: [Duration; 2] =
    [Duration::from_millis(100), Duration::from_millis(200)];

impl GraphClient {
    /// Build a client for a consumer-selected graph.
    pub fn from_config(config: &FalkorConfig, graph_name: &str) -> anyhow::Result<Self> {
        Self::from_config_with_timeouts(
            config,
            graph_name,
            DEFAULT_CONNECT_TIMEOUT,
            DEFAULT_SOCKET_TIMEOUT,
        )
    }

    /// Build a client with explicit timeouts. Intended for tests and internal
    /// callers that need a shorter bound than the production defaults.
    pub fn from_config_with_timeouts(
        config: &FalkorConfig,
        graph_name: &str,
        connect_timeout: Duration,
        socket_timeout: Duration,
    ) -> anyhow::Result<Self> {
        let connection_info = ConnectionInfo {
            addr: ConnectionAddr::Tcp(
                crate::loopback::numeric_loopback_host(&config.host).to_string(),
                config.port,
            ),
            redis: RedisConnectionInfo {
                db: 0,
                username: None,
                password: config
                    .password
                    .clone()
                    .filter(|password| !password.is_empty()),
                ..RedisConnectionInfo::default()
            },
        };
        let client = Client::open(connection_info)?;
        let connection = client.get_connection_with_timeout(connect_timeout)?;
        connection.set_read_timeout(Some(socket_timeout))?;
        connection.set_write_timeout(Some(socket_timeout))?;

        Ok(Self {
            connection,
            graph_name: graph_name.to_string(),
            query_timeout: query_timeout_from_socket(socket_timeout),
        })
    }

    /// Execute a Cypher query and return parsed rows.
    pub fn query(
        &mut self,
        cypher: &str,
        params: Option<HashMap<String, String>>,
    ) -> anyhow::Result<Vec<Row>> {
        self.query_with_timeout(cypher, params, self.query_timeout)
    }

    fn query_with_timeout(
        &mut self,
        cypher: &str,
        params: Option<HashMap<String, String>>,
        timeout: Duration,
    ) -> anyhow::Result<Vec<Row>> {
        let query = construct_query(cypher, params.as_ref());
        let response = graph_query_cmd(&self.graph_name, &query, timeout)
            .query::<RedisValue>(&mut self.connection)?;
        parse_compact_response(response)
    }

    /// Set the connection's I/O budget while keeping its configured server query timeout.
    pub fn query_with_socket_budget(
        &mut self,
        cypher: &str,
        params: Option<HashMap<String, String>>,
        socket_budget: Duration,
    ) -> anyhow::Result<Vec<Row>> {
        self.connection.set_read_timeout(Some(socket_budget))?;
        self.connection.set_write_timeout(Some(socket_budget))?;
        self.query(cypher, params)
    }

    /// Bound both the transport and the server query before sending a command.
    pub fn query_with_budget(
        &mut self,
        cypher: &str,
        params: Option<HashMap<String, String>>,
        budget: Duration,
    ) -> anyhow::Result<Vec<Row>> {
        let timeout = bounded_query_timeout(self.query_timeout, budget)?;
        self.connection.set_read_timeout(Some(budget))?;
        self.connection.set_write_timeout(Some(budget))?;
        self.query_with_timeout(cypher, params, timeout)
    }

    /// The underlying Redis connection, for store commands outside `GRAPH.QUERY`.
    pub(crate) fn redis(&mut self) -> &mut Connection {
        &mut self.connection
    }

    /// Whether the store holds this client's graph. `GRAPH.QUERY` creates an absent graph, so a
    /// read that must not create one asks first.
    pub fn graph_exists(&mut self) -> anyhow::Result<bool> {
        Ok(redis::cmd("EXISTS")
            .arg(&self.graph_name)
            .query::<bool>(&mut self.connection)?)
    }

    /// Drop this client's whole graph with `GRAPH.DELETE`. Live tests use it to remove the
    /// uniquely named graph they created.
    pub fn delete_graph(&mut self) -> anyhow::Result<()> {
        redis::cmd("GRAPH.DELETE")
            .arg(&self.graph_name)
            .query::<RedisValue>(&mut self.connection)?;
        Ok(())
    }

    /// Ensure an exact node index exists for a label/property pair.
    pub fn ensure_exact_node_index(&mut self, label: &str, property: &str) -> anyhow::Result<()> {
        let cypher = format!(
            "CREATE INDEX ON :{}({})",
            escape_label(label),
            escape_property(property)
        );
        self.ensure_index(&cypher, &format!(":{label}({property})"))
    }

    /// Ensure an exact relationship index exists for a type/property pair.
    pub fn ensure_exact_relationship_index(
        &mut self,
        rel_type: &str,
        property: &str,
    ) -> anyhow::Result<()> {
        let cypher = format!(
            "CREATE INDEX FOR ()-[r:{}]-() ON (r.{})",
            escape_rel_type(rel_type),
            escape_property(property)
        );
        self.ensure_index(&cypher, &format!("()-[:{rel_type}]->().{property}"))
    }

    fn ensure_index(&mut self, cypher: &str, index_name: &str) -> anyhow::Result<()> {
        match self.query(cypher, None) {
            Ok(_) => Ok(()),
            Err(error) if is_existing_index_error(&error) => {
                log::debug!(
                    "FalkorDB index {index_name} already exists; suppressing duplicate-index error: {error}"
                );
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

/// Run a closure with a FalkorDB client, with typed degradation.
///
/// Degradation contract:
/// - missing config returns the caller default with `ServiceState::NotConfigured`
/// - connection failure returns the caller default with `ServiceState::Unreachable`
/// - a successful closure returns its value with `ServiceState::Available`
/// - a closure error is propagated to the caller
pub fn with_graph<T>(
    config: Option<&FalkorConfig>,
    graph_name: &str,
    default: T,
    f: impl FnOnce(&mut GraphClient) -> anyhow::Result<T>,
) -> anyhow::Result<(T, ServiceState)> {
    with_graph_client(config, graph_name, default, GraphClient::from_config, f)
}

fn with_graph_client<T, C>(
    config: Option<&FalkorConfig>,
    graph_name: &str,
    default: T,
    mut make_client: impl FnMut(&FalkorConfig, &str) -> anyhow::Result<C>,
    f: impl FnOnce(&mut C) -> anyhow::Result<T>,
) -> anyhow::Result<(T, ServiceState)> {
    let Some(config) = config else {
        log::trace!("FalkorDB graph `{graph_name}` unavailable: missing config");
        return Ok((default, ServiceState::NotConfigured));
    };

    for attempt in 1..=HANDSHAKE_ATTEMPTS {
        match make_client(config, graph_name) {
            Ok(mut client) => {
                let value = f(&mut client)?;
                return Ok((value, ServiceState::Available));
            }
            Err(error) if is_transient_graph_io(&error) && attempt < HANDSHAKE_ATTEMPTS => {
                log::debug!(
                    "FalkorDB graph `{graph_name}` handshake attempt {attempt}/{HANDSHAKE_ATTEMPTS} \
                     transient: {error}"
                );
                thread::sleep(HANDSHAKE_RETRY_BACKOFF[attempt - 1]);
            }
            Err(error) => {
                log::debug!("FalkorDB graph `{graph_name}` unavailable: {error}");
                return Ok((
                    default,
                    ServiceState::Unreachable {
                        message: error.to_string(),
                    },
                ));
            }
        }
    }

    unreachable!("handshake retry loop returns on the final attempt");
}

fn query_timeout_from_socket(socket_timeout: Duration) -> Duration {
    socket_timeout
        .checked_sub(Duration::from_secs(1))
        .filter(|timeout| *timeout > Duration::ZERO)
        .unwrap_or(Duration::from_millis(1))
}

fn bounded_query_timeout(configured: Duration, budget: Duration) -> anyhow::Result<Duration> {
    anyhow::ensure!(budget.as_millis() > 0, "graph query budget expired");
    Ok(configured.min(query_timeout_from_socket(budget)))
}

fn graph_query_cmd(graph_name: &str, query: &str, timeout: Duration) -> Cmd {
    let timeout_ms = u64::try_from(timeout.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    let mut cmd = redis::cmd("GRAPH.QUERY");
    cmd.arg(graph_name)
        .arg(query)
        .arg("--compact")
        .arg("timeout")
        .arg(timeout_ms);
    cmd
}

fn is_transient_graph_io(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if let Some(io_error) = cause.downcast_ref::<std::io::Error>() {
            return matches!(
                io_error.kind(),
                ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
            );
        }
        let lowered = cause.to_string().to_ascii_lowercase();
        lowered.contains("os error 35")
            || lowered.contains("resource temporarily unavailable")
            || lowered.contains("would block")
    })
}

/// Escape a graph label for safe Cypher embedding.
pub fn escape_label(label: &str) -> String {
    escape_identifier(label)
}

/// Escape a relationship type for safe Cypher embedding.
pub fn escape_rel_type(rel: &str) -> String {
    escape_identifier(rel)
}

/// Escape a property key for safe Cypher embedding.
pub fn escape_property(key: &str) -> String {
    escape_identifier(key)
}

/// Escape a string parameter value for Cypher.
///
/// The quoting is load-bearing: falkordb 0.2 interpolates params as raw
/// `CYPHER k=v` text, so an unquoted value is a syntax error or an injection
/// vector. A previous regression removed these quotes (#670) — keep the
/// quotes even though typed param APIs elsewhere don't need them.
pub fn escape_string(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

fn escape_identifier(value: &str) -> String {
    format!("`{}`", value.replace('`', "``"))
}

const EXISTING_INDEX_ERROR_PATTERNS: &[&str] =
    &["already indexed", "already exists", "index already exists"];

fn is_existing_index_error(error: &anyhow::Error) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    // FalkorDB currently reports duplicate-index creation through version- and
    // driver-specific message strings instead of a stable typed error code.
    // TODO: replace these exact message patterns if the driver exposes a typed
    // duplicate-index error.
    let matched = EXISTING_INDEX_ERROR_PATTERNS
        .iter()
        .any(|pattern| message.contains(pattern));
    if !matched && message.contains("index") {
        log::debug!("unmatched FalkorDB index-like error: {error}");
    }
    matched
}

fn construct_query(query_str: &str, params: Option<&HashMap<String, String>>) -> String {
    let params = params
        .map(|params| {
            params
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|params| !params.is_empty())
        .map(|params| format!("CYPHER {params} "))
        .unwrap_or_default();
    format!("{params}{query_str}")
}

fn parse_compact_response(response: RedisValue) -> anyhow::Result<Vec<Row>> {
    if let RedisValue::ServerError(error) = response {
        anyhow::bail!("FalkorDB server error: {error:?}");
    }

    let sections = redis_array(response)?;
    match sections.as_slice() {
        [stats] => {
            parse_stats(stats.clone())?;
            Ok(Vec::new())
        }
        [headers, stats] => {
            parse_header(headers.clone())?;
            parse_stats(stats.clone())?;
            Ok(Vec::new())
        }
        [headers, data, stats] => {
            let headers = parse_header(headers.clone())?;
            parse_stats(stats.clone())?;
            parse_compact_records(headers, data.clone())
        }
        _ => anyhow::bail!(
            "invalid FalkorDB response: expected stats, header+stats, or header+data+stats"
        ),
    }
}

fn parse_header(header: RedisValue) -> anyhow::Result<Vec<String>> {
    redis_array(header)?
        .into_iter()
        .map(|item| {
            let mut item = redis_array(item)?;
            let key = if item.len() == 2 {
                item.remove(1)
            } else {
                item.into_iter()
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("invalid FalkorDB header: empty item"))?
            };
            redis_string(key)
        })
        .collect()
}

fn parse_stats(stats: RedisValue) -> anyhow::Result<Vec<String>> {
    redis_array(stats)?.into_iter().map(redis_string).collect()
}

fn parse_compact_records(headers: Vec<String>, data: RedisValue) -> anyhow::Result<Vec<Row>> {
    redis_array(data)?
        .into_iter()
        .map(|record| {
            let fields = redis_array(record)?;
            let mut row = HashMap::new();
            for (index, field) in headers.iter().enumerate() {
                let value = fields.get(index).cloned().unwrap_or(RedisValue::Nil);
                row.insert(field.clone(), compact_value_to_json(value)?);
            }
            Ok(row)
        })
        .collect()
}

fn compact_value_to_json(value: RedisValue) -> anyhow::Result<Value> {
    let (marker, value) = type_value(value)?;
    Ok(match marker {
        1 => Value::Null,
        2 => Value::String(redis_string(value)?),
        3 => Value::Number(Number::from(redis_i64(value)?)),
        4 => Value::Bool(redis_bool(value)?),
        5 => Number::from_f64(redis_f64(value)?)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        6 => Value::Array(
            redis_array(value)?
                .into_iter()
                .map(compact_value_to_json)
                .collect::<anyhow::Result<Vec<_>>>()?,
        ),
        10 => Value::Object(parse_map(value)?),
        7 => unsupported_marker("edge", marker, value),
        8 => unsupported_marker("node", marker, value),
        9 => unsupported_marker("path", marker, value),
        11 => unsupported_marker("point", marker, value),
        12 => Value::Array(
            redis_array(value)?
                .into_iter()
                .map(|element| {
                    Ok(Number::from_f64(redis_f64(element)?)
                        .map(Value::Number)
                        .unwrap_or(Value::Null))
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
        ),
        _ => unsupported_marker("unknown", marker, value),
    })
}

fn unsupported_marker(kind: &str, marker: i64, value: RedisValue) -> Value {
    Value::String(format!(
        "unsupported FalkorDB graph value marker {marker} ({kind}): {value:?}"
    ))
}

fn parse_map(value: RedisValue) -> anyhow::Result<Map<String, Value>> {
    let entries = match value {
        RedisValue::Map(entries) => entries,
        RedisValue::Array(values) => {
            if values.len() % 2 != 0 {
                anyhow::bail!("invalid FalkorDB map: odd number of array entries");
            }
            values
                .as_chunks::<2>()
                .0
                .iter()
                .map(|[key, value]| (key.clone(), value.clone()))
                .collect()
        }
        value => anyhow::bail!("invalid FalkorDB map value: {value:?}"),
    };

    entries
        .into_iter()
        .map(|(key, value)| Ok((redis_string(key)?, compact_value_to_json(value)?)))
        .collect()
}

fn type_value(value: RedisValue) -> anyhow::Result<(i64, RedisValue)> {
    if matches!(value, RedisValue::Nil) {
        return Ok((1, RedisValue::Nil));
    }

    let values = redis_array(value)?;
    let [marker, value]: [RedisValue; 2] = values
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid FalkorDB typed value"))?;
    Ok((redis_i64(marker)?, value))
}

fn redis_array(value: RedisValue) -> anyhow::Result<Vec<RedisValue>> {
    match value {
        RedisValue::Array(values) => Ok(values),
        value => anyhow::bail!("expected Redis array, got {value:?}"),
    }
}

fn redis_string(value: RedisValue) -> anyhow::Result<String> {
    match value {
        RedisValue::BulkString(value) => String::from_utf8(value).map_err(Into::into),
        RedisValue::SimpleString(value) => Ok(value),
        RedisValue::VerbatimString { text, .. } => Ok(text),
        RedisValue::Okay => Ok("OK".to_string()),
        value => anyhow::bail!("expected Redis string, got {value:?}"),
    }
}

fn redis_i64(value: RedisValue) -> anyhow::Result<i64> {
    match value {
        RedisValue::Int(value) => Ok(value),
        value => anyhow::bail!("expected Redis integer, got {value:?}"),
    }
}

fn redis_bool(value: RedisValue) -> anyhow::Result<bool> {
    match value {
        RedisValue::Boolean(value) => Ok(value),
        RedisValue::BulkString(value) => match String::from_utf8(value)?.as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            value => anyhow::bail!("expected FalkorDB boolean, got {value:?}"),
        },
        RedisValue::SimpleString(value) => match value.as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            value => anyhow::bail!("expected FalkorDB boolean, got {value:?}"),
        },
        value => anyhow::bail!("expected FalkorDB boolean, got {value:?}"),
    }
}

fn redis_f64(value: RedisValue) -> anyhow::Result<f64> {
    match value {
        RedisValue::Double(value) => Ok(value),
        RedisValue::Int(value) => Ok(value as f64),
        RedisValue::BulkString(value) => Ok(String::from_utf8(value)?.parse()?),
        RedisValue::SimpleString(value) => Ok(value.parse()?),
        value => anyhow::bail!("expected FalkorDB float, got {value:?}"),
    }
}

#[cfg(test)]
mod tests;
