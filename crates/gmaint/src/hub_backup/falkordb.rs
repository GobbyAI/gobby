//! FalkorDB backup capture.

use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::{fs, io, path::Path, time::Duration};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::integrity::{file_digest, open_exclusive_binary, open_regular_binary};
use super::manifest::ArtifactRecord;
use crate::services::docker_guard::{Docker, DockerError, Invocation, Output};

const DUMP_PATH: &str = "falkordb/dump.rdb";
const CONTAINER_DUMP_PATH: &str = "/var/lib/falkordb/data/dump.rdb";
const REDIS_LIMIT: Duration = Duration::from_secs(60);
const COPY_LIMIT: Duration = Duration::from_secs(600);
const SAVE_POLL: Duration = Duration::from_millis(500);
const REDIS_COMMAND: &str =
    r#"export REDISCLI_AUTH="${GOBBY_FALKORDB_PASSWORD:?missing password}"; exec redis-cli "$@""#;

/// Force a fresh background save and capture the verified dump in private staging.
pub async fn capture(
    docker: &Docker,
    environment: &ProviderEnvironment,
    root: &Path,
    container: &str,
    save_limit: Duration,
    cancel: &CancelSignal,
) -> io::Result<(Vec<ArtifactRecord>, Map<String, Value>)> {
    if !container.starts_with(|ch: char| ch.is_ascii_alphanumeric())
        || !container
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid FalkorDB container name",
        ));
    }
    let environment = environment
        .iter()
        .filter(|(name, _)| *name != "REDISCLI_AUTH" && *name != "GOBBY_FALKORDB_PASSWORD")
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let capture = Capture {
        docker,
        environment,
        root,
        container,
        cancel,
    };
    let before = capture
        .redis(&["INFO"], Instant::now() + REDIS_LIMIT)
        .await?;
    let run_id = field(&before, "run_id")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing FalkorDB run ID"))?;
    let save_number = field(&before, "rdb_saves")
        .and_then(|value| value.parse::<u64>().ok())
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid FalkorDB save count"))?
        .to_string();
    if save_in_progress(&before)? {
        return Err(io::Error::other("FalkorDB BGSAVE already in progress"));
    }
    capture.save(save_limit).await.map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut {
            io::Error::new(io::ErrorKind::TimedOut, "FalkorDB BGSAVE timed out")
        } else {
            error
        }
    })?;
    let details = capture.inventory().await?;
    let artifact = capture.copy_dump().await?;
    // Only this save may reset the dirty counter or publish an RDB during the copy.
    let after = capture
        .redis(&["INFO"], Instant::now() + REDIS_LIMIT)
        .await?;
    if field(&after, "run_id") != Some(run_id)
        || field(&after, "rdb_saves") != Some(save_number.as_str())
        || field(&after, "rdb_changes_since_last_save") != Some("0")
        || save_in_progress(&after)?
        || field(&after, "rdb_last_bgsave_status") != Some("ok")
    {
        return Err(io::Error::other(
            "FalkorDB changed during backup. Retry when writes stop.",
        ));
    }
    Ok((vec![artifact], details))
}

struct Capture<'a> {
    docker: &'a Docker,
    environment: ProviderEnvironment,
    root: &'a Path,
    container: &'a str,
    cancel: &'a CancelSignal,
}

impl Capture<'_> {
    async fn save(&self, limit: Duration) -> io::Result<()> {
        let deadline = Instant::now() + limit;
        let previous = loop {
            let previous = self.last_save(deadline).await?;
            let clock = self.redis(&["TIME"], deadline).await?;
            let seconds = integer(clock.lines().next().unwrap_or_default(), "TIME")?;
            if seconds > previous {
                break previous;
            }
            self.wait_for_save(deadline).await?;
        };
        let fields = self.redis(&["INFO", "persistence"], deadline).await?;
        if save_in_progress(&fields)? {
            return Err(io::Error::other("FalkorDB BGSAVE already in progress"));
        }
        let started = self.redis(&["BGSAVE"], deadline).await?;
        if started.trim() != "Background saving started" {
            return Err(io::Error::other("FalkorDB BGSAVE did not start"));
        }
        loop {
            let saved = self.last_save(deadline).await?;
            let fields = self.redis(&["INFO", "persistence"], deadline).await?;
            if !save_in_progress(&fields)? {
                if field(&fields, "rdb_last_bgsave_status") != Some("ok") {
                    return Err(io::Error::other(
                        "FalkorDB BGSAVE reported unsuccessful status",
                    ));
                }
                if saved > previous {
                    return Ok(());
                }
            }
            self.wait_for_save(deadline).await?;
        }
    }

    async fn wait_for_save(&self, deadline: Instant) -> io::Result<()> {
        let delay = save_time_left(deadline)?.min(SAVE_POLL);
        tokio::time::sleep(delay).await;
        if self.cancel.is_cancelled() {
            return Err(interrupted("BGSAVE"));
        }
        Ok(())
    }

    async fn last_save(&self, deadline: Instant) -> io::Result<u64> {
        integer(
            self.redis(&["LASTSAVE"], deadline).await?.trim(),
            "LASTSAVE",
        )
    }

    async fn inventory(&self) -> io::Result<Map<String, Value>> {
        let list = self
            .redis(&["GRAPH.LIST"], Instant::now() + REDIS_LIMIT)
            .await?;
        let mut graphs: Vec<_> = list
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        graphs.sort_unstable();
        let mut records = Map::new();
        for graph in &graphs {
            let nodes = self.graph_count(graph, "MATCH (n) RETURN count(n)").await?;
            let edges = self
                .graph_count(graph, "MATCH ()-[r]->() RETURN count(r)")
                .await?;
            records.insert((*graph).into(), json!({"nodes": nodes, "edges": edges}));
        }
        let size = self
            .redis(&["DBSIZE"], Instant::now() + REDIS_LIMIT)
            .await?;
        let dbsize = integer(size.trim(), "DBSIZE")?;
        Ok(Map::from_iter([
            ("graphs".into(), json!(graphs)),
            ("graph_inventory".into(), Value::Object(records)),
            ("dbsize".into(), json!(dbsize)),
        ]))
    }

    async fn graph_count(&self, graph: &str, query: &str) -> io::Result<u64> {
        let reply = self
            .redis_with_format(
                "--json",
                &["GRAPH.RO_QUERY", graph, query],
                Instant::now() + REDIS_LIMIT,
            )
            .await?;
        parse_graph_count(&reply).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid FalkorDB graph count")
        })
    }

    async fn redis(&self, command: &[&str], deadline: Instant) -> io::Result<String> {
        self.redis_with_format("--raw", command, deadline).await
    }

    async fn redis_with_format(
        &self,
        format: &str,
        command: &[&str],
        deadline: Instant,
    ) -> io::Result<String> {
        let operation = command[0];
        let args = [
            "exec",
            self.container,
            "sh",
            "-c",
            REDIS_COMMAND,
            "falkordb-capture",
            format,
        ]
        .into_iter()
        .chain(command.iter().copied())
        .map(OsString::from)
        .collect();
        let limit = save_time_left(deadline)?.min(REDIS_LIMIT);
        let output = self.docker_run(args, operation, limit).await?;
        let reply = String::from_utf8(output.stdout).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid FalkorDB {operation} output"),
            )
        })?;
        if reply.lines().any(redis_error) {
            return Err(io::Error::other(format!(
                "FalkorDB {operation} returned an error reply"
            )));
        }
        Ok(reply)
    }

    async fn copy_dump(&self) -> io::Result<ArtifactRecord> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(".falkordb-");
        #[cfg(unix)]
        builder.permissions(fs::Permissions::from_mode(0o700));
        let temporary = builder.tempdir_in(self.root)?;
        let source = temporary.path().join("dump.rdb");
        self.docker_run(
            vec![
                "cp".into(),
                format!("{}:{CONTAINER_DUMP_PATH}", self.container).into(),
                source.as_os_str().into(),
            ],
            "RDB copy",
            COPY_LIMIT,
        )
        .await?;
        if self.cancel.is_cancelled() {
            return Err(interrupted("RDB copy"));
        }
        let destination = self.root.join(DUMP_PATH);
        let cancel = self.cancel.clone();
        tokio::task::spawn_blocking(move || {
            let _temporary = temporary;
            write_dump(&source, &destination, &cancel)
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn docker_run(
        &self,
        args: Vec<OsString>,
        operation: &str,
        limit: Duration,
    ) -> io::Result<Output> {
        let output = self
            .docker
            .run(Invocation {
                context: "hub backup FalkorDB capture",
                args,
                directory: self.root,
                environment: &self.environment,
                overlay: ProviderEnvironment::default(),
                limit,
                cancel: self.cancel,
            })
            .await
            .map_err(|error| match error {
                DockerError::TimedOut => io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("FalkorDB {operation} timed out"),
                ),
                DockerError::Interrupted => interrupted(operation),
                _ => io::Error::other(format!("FalkorDB {operation} could not run")),
            })?;
        if output.code != 0 || output.stdout_cut {
            return Err(io::Error::other(format!(
                "FalkorDB {operation} failed or returned incomplete output"
            )));
        }
        Ok(output)
    }
}

fn write_dump(
    source: &Path,
    destination: &Path,
    cancel: &CancelSignal,
) -> io::Result<ArtifactRecord> {
    let mut input = open_regular_binary(source)?;
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut output = open_exclusive_binary(destination)?;
    let result = (|| {
        let size_bytes = io::copy(&mut input, &mut output)?;
        if size_bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "FalkorDB dump is empty",
            ));
        }
        output.sync_all()?;
        let (sha256, _) = file_digest(destination)?;
        if cancel.is_cancelled() {
            return Err(interrupted("RDB copy"));
        }
        Ok(ArtifactRecord {
            name: "falkordb-rdb".into(),
            path: DUMP_PATH.into(),
            sha256,
            size_bytes,
        })
    })();
    if result.is_err() {
        fs::remove_file(destination)?;
    }
    result
}

pub(super) fn parse_graph_count(reply: &str) -> Option<u64> {
    let (_, [[count]], _): ([String; 1], [[u64; 1]; 1], Vec<String>) =
        serde_json::from_str(reply).ok()?;
    Some(count)
}

fn redis_error(line: &str) -> bool {
    let line = line.trim_start();
    [
        "ERR ",
        "(error)",
        "NOAUTH ",
        "WRONGPASS ",
        "NOPERM ",
        "BUSY ",
        "LOADING ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

fn field<'a>(info: &'a str, key: &str) -> Option<&'a str> {
    info.lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(name, value)| (name == key).then_some(value.trim()))
}

fn save_in_progress(info: &str) -> io::Result<bool> {
    match field(info, "rdb_bgsave_in_progress") {
        Some("0") => Ok(false),
        Some("1") => Ok(true),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid FalkorDB BGSAVE progress field",
        )),
    }
}

fn integer(text: &str, operation: &str) -> io::Result<u64> {
    text.parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid FalkorDB {operation} integer"),
        )
    })
}

fn save_time_left(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "FalkorDB BGSAVE timed out"))
}

fn interrupted(operation: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        format!("FalkorDB {operation} interrupted"),
    )
}
