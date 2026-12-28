use std::{collections::BTreeSet, fs, io, path::Path, time::Duration};

use flate2::read::GzDecoder;
use gobby_core::child::CancelSignal;
use serde_json::{Map, Value, json};
use tar::EntryType;
use tokio::time::{Instant, sleep};

use super::{StagedArtifacts, VerifyContext, check_cancel, containers::Container, field, invalid};
use crate::hub_backup::{
    integrity::{open_exclusive_binary, open_regular_binary},
    inventory::archive_inventory,
};

const REDIS_LIMIT: Duration = Duration::from_secs(60);
const FALKOR_DUMP: &str = "/var/lib/falkordb/data/dump.rdb";

pub(super) async fn falkor(
    context: &VerifyContext<'_>,
    artifacts: &StagedArtifacts,
    details: &Map<String, Value>,
) -> io::Result<Map<String, Value>> {
    let expected = field(details, "graph_inventory")?
        .as_object()
        .ok_or_else(|| invalid("invalid FalkorDB graph inventory"))?;
    let mount = readonly_mount(artifacts.get("falkordb/dump.rdb")?, FALKOR_DUMP)?;
    let container = Container::start(
        context,
        "falkordb",
        &[
            "--mount",
            &mount,
            "--user",
            "0",
            "--entrypoint",
            "redis-server",
        ],
        &[
            "--loadmodule",
            "/var/lib/falkordb/bin/falkordb.so",
            "--dir",
            "/var/lib/falkordb/data",
            "--dbfilename",
            "dump.rdb",
            "--bind",
            "127.0.0.1",
            "--save",
            "",
            "--appendonly",
            "no",
        ],
    )
    .await?;
    let result = check_graphs(&container, expected).await;
    container.finish(result).await
}

async fn check_graphs(
    container: &Container<'_>,
    expected: &Map<String, Value>,
) -> io::Result<Map<String, Value>> {
    let deadline = Instant::now() + REDIS_LIMIT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "scratch FalkorDB did not start",
            ));
        }
        match redis(container, &["PING"], remaining).await {
            Ok(reply) if reply.trim() == "PONG" => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            _ => sleep(Duration::from_millis(250)).await,
        }
    }
    let graphs = redis(container, &["GRAPH.LIST"], REDIS_LIMIT).await?;
    let mut observed = BTreeSet::new();
    for graph in graphs.lines() {
        if !observed.insert(graph) {
            return Err(invalid(
                "FalkorDB restore content verification failed: duplicate graph",
            ));
        }
    }
    if observed != expected.keys().map(String::as_str).collect() {
        return Err(invalid(
            "FalkorDB restore content verification failed: graph set differs",
        ));
    }
    for (graph, inventory) in expected {
        if graph.starts_with('-') || graph.contains('\0') {
            return Err(invalid("unsafe FalkorDB graph name"));
        }
        for (field, query) in [
            ("nodes", "MATCH (n) RETURN count(n)"),
            ("edges", "MATCH ()-[r]->() RETURN count(r)"),
        ] {
            let count = inventory[field]
                .as_u64()
                .ok_or_else(|| invalid("invalid FalkorDB graph inventory"))?;
            let reply = redis(
                container,
                &["GRAPH.QUERY", graph, query, "--compact"],
                REDIS_LIMIT,
            )
            .await?;
            let actual = reply
                .lines()
                .rev()
                .find_map(|line| line.trim().parse::<u64>().ok())
                .ok_or_else(|| invalid("invalid scratch FalkorDB graph count"))?;
            if actual != count {
                return Err(invalid(format!(
                    "FalkorDB restore content verification failed: {graph} {field} (expected {count}, got {actual})"
                )));
            }
        }
    }
    Ok(Map::from_iter([
        ("graphs_verified".into(), json!(expected.len())),
        (
            "graph_inventory_verified".into(),
            Value::Object(expected.clone()),
        ),
    ]))
}

async fn redis(
    container: &Container<'_>,
    arguments: &[&str],
    limit: Duration,
) -> io::Result<String> {
    let mut command = vec!["redis-cli", "--raw", "-h", "127.0.0.1"];
    command.extend_from_slice(arguments);
    let output = container.exec(&command, limit).await?;
    if output.code != 0 || output.stdout_cut || !output.stderr.is_empty() {
        return Err(io::Error::other("scratch FalkorDB command failed"));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| invalid("invalid scratch FalkorDB response"))?;
    if text.lines().any(|line| {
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
        .any(|prefix| line.trim_start().starts_with(prefix))
    }) {
        return Err(io::Error::other("scratch FalkorDB command failed"));
    }
    Ok(text)
}

pub(super) fn volumes(
    artifacts: &StagedArtifacts,
    details: &Map<String, Value>,
    cancel: &CancelSignal,
) -> io::Result<Map<String, Value>> {
    let names = field(details, "volumes")?
        .as_array()
        .ok_or_else(|| invalid("invalid volume list"))?;
    let expected = field(details, "source_inventories")?
        .as_object()
        .ok_or_else(|| invalid("invalid source volume inventories"))?;
    let mut proof = Map::new();
    let mut archives = Map::new();
    for name in names {
        let name = name
            .as_str()
            .filter(|name| safe_name(name))
            .ok_or_else(|| invalid("invalid volume name"))?;
        if proof.contains_key(name) {
            return Err(invalid("duplicate volume name"));
        }
        let copy = artifacts.get(&format!("volumes/{name}.tar.gz"))?;
        let scratch = super::private_directory(artifacts.directory.path())?;
        extract_volume(copy, scratch.path(), cancel)?;
        let inventory = json!(archive_inventory(copy, "volume archive")?);
        if expected.get(name) != Some(&inventory) {
            return Err(invalid(format!(
                "Volume archive {name} content inventory differs from source"
            )));
        }
        archives.insert(name.to_owned(), inventory["members"].clone());
        proof.insert(name.to_owned(), inventory);
    }
    if expected.len() != proof.len() {
        return Err(invalid("source volume inventory has unexpected entries"));
    }
    Ok(Map::from_iter([
        ("archives".into(), Value::Object(archives)),
        ("source_inventories_verified".into(), Value::Object(proof)),
    ]))
}

fn extract_volume(copy: &Path, scratch: &Path, cancel: &CancelSignal) -> io::Result<()> {
    let input = GzDecoder::new(open_regular_binary(copy)?);
    let mut archive = tar::Archive::new(input);
    #[cfg(unix)]
    let mut available = {
        let stats = rustix::fs::statvfs(scratch)?;
        stats
            .f_bavail
            .saturating_mul(stats.f_frsize)
            .saturating_sub(64 * 1024 * 1024)
    };
    #[cfg(not(unix))]
    let mut available = 0_u64;
    for entry in archive.entries()? {
        check_cancel(cancel)?;
        let mut entry = entry?;
        let path = entry.path()?;
        if path.components().any(|component| {
            !matches!(
                component,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        }) {
            return Err(invalid("volume archive has an unsafe member path"));
        }
        let destination = scratch.join(path);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            fs::create_dir_all(destination)?;
        } else if matches!(
            kind,
            EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse
        ) {
            let size = entry.size();
            available = available
                .checked_sub(size)
                .ok_or_else(|| io::Error::other("insufficient scratch space for volume archive"))?;
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut file = open_exclusive_binary(&destination)?;
            if io::copy(&mut entry, &mut file)? != size {
                return Err(invalid("volume archive member is truncated"));
            }
        } else {
            return Err(invalid("volume archive has a linked or special member"));
        }
    }
    Ok(())
}

pub(super) fn readonly_mount(path: &Path, destination: &str) -> io::Result<String> {
    let path = path
        .to_str()
        .filter(|path| !path.contains([',', '"', '\n', '\r']))
        .ok_or_else(|| invalid("scratch path cannot be mounted safely"))?;
    Ok(format!("type=bind,src={path},dst={destination},readonly"))
}

pub(super) fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}
