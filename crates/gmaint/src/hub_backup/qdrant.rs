//! Qdrant snapshot capture.

use std::collections::BTreeSet;
use std::{io, path::Path, time::Duration};

use gobby_core::child::CancelSignal;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Client, Method, RequestBuilder, Response, Url};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;

use super::integrity::{hex_digest, open_exclusive_binary};
use super::inventory::{aggregate_digest, qdrant_point_digest};
use super::manifest::ArtifactRecord;

const JSON_LIMIT: usize = 16 * 1024 * 1024;
const PAGE_SIZE: usize = 256;
const SNAPSHOT_LIMIT: u64 = 32 * 1024 * 1024 * 1024;
const CODE_PREFIX: &str = "code_symbols_";

/// Capture bounds and, when available, the authoritative code-index owners.
pub struct CaptureOptions {
    pub request_timeout: Duration,
    pub max_snapshot_bytes: u64,
    pub max_json_bytes: usize,
    pub code_owners: Option<CollectionOwners>,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(120),
            max_snapshot_bytes: SNAPSHOT_LIMIT,
            max_json_bytes: JSON_LIMIT,
            code_owners: None,
        }
    }
}

/// Authoritative identifiers from the hub, resolved by the backup caller.
pub struct CollectionOwners {
    pub projects: BTreeSet<String>,
    pub worktrees: BTreeSet<String>,
}

/// Capture one snapshot per retained collection, as recorded by the v3 manifest.
pub async fn capture(
    url: &str,
    api_key: Option<&str>,
    root: &Path,
    options: Option<&CaptureOptions>,
    cancel: &CancelSignal,
) -> io::Result<(Vec<ArtifactRecord>, Map<String, Value>)> {
    let defaults = CaptureOptions::default();
    let options = options.unwrap_or(&defaults);
    if options.request_timeout.is_zero()
        || options.max_snapshot_bytes == 0
        || options.max_json_bytes == 0
    {
        return Err(invalid("Qdrant capture bounds must be positive"));
    }
    let session = SnapshotClient::new(url, api_key, options, cancel)?;
    let mut list: CollectionList = session
        .json_reply(session.request(Method::GET, &["collections"])?)
        .await?;
    list.collections
        .sort_unstable_by(|left, right| left.name.cmp(&right.name));
    for collection in &list.collections {
        path_part(&collection.name, "collection name")?;
    }
    if list
        .collections
        .windows(2)
        .any(|pair| pair[0].name == pair[1].name)
    {
        return Err(invalid("duplicate Qdrant collection name"));
    }
    let mut artifacts = Vec::new();
    let mut collections = Map::new();
    let mut skipped = Map::new();
    let mut unresolved = Vec::new();
    for collection in list.collections {
        let name = collection.name;
        if let Some((owners, id)) = options
            .code_owners
            .as_ref()
            .zip(name.strip_prefix(CODE_PREFIX))
        {
            if owners.worktrees.contains(id) {
                skipped.insert(name, json!("registered worktree code index"));
                continue;
            }
            if !owners.projects.contains(id) {
                unresolved.push(name.clone());
            }
        }
        let (artifact, details) = session.capture_collection(root, &name).await?;
        collections.insert(name, details);
        artifacts.push(artifact);
    }
    let mut details = Map::from_iter([("collections".into(), Value::Object(collections))]);
    if !skipped.is_empty() {
        details.insert("skipped_collections".into(), Value::Object(skipped));
    }
    if !unresolved.is_empty() {
        details.insert("unresolved_code_collections".into(), json!(unresolved));
    }
    Ok((artifacts, details))
}

struct SnapshotClient<'a> {
    client: Client,
    base: Url,
    api_key: Option<&'a str>,
    limit: u64,
    json_limit: usize,
    request_timeout: Duration,
    cancel: &'a CancelSignal,
}

#[derive(Deserialize)]
struct Envelope<T> {
    result: T,
}

#[derive(Deserialize)]
struct CollectionList {
    collections: Vec<Collection>,
}

#[derive(Deserialize)]
struct Collection {
    name: String,
}

#[derive(Deserialize)]
struct PointCount {
    count: u64,
}

#[derive(Deserialize)]
struct Page {
    points: Vec<Value>,
    next_page_offset: Value,
}

// Qdrant orders numeric point IDs before UUIDs.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum PointOffset {
    Numeric(u64),
    Uuid(uuid::Uuid),
}

impl PointOffset {
    fn parse(value: &Value) -> io::Result<Option<Self>> {
        match value {
            Value::Null => Ok(None),
            Value::Number(number) => number
                .as_u64()
                .map(Self::Numeric)
                .map(Some)
                .ok_or_else(|| invalid("invalid Qdrant collection scroll offset")),
            Value::String(string) => uuid::Uuid::parse_str(string)
                .map(Self::Uuid)
                .map(Some)
                .map_err(|_| invalid("invalid Qdrant collection scroll offset")),
            _ => Err(invalid("invalid Qdrant collection scroll offset")),
        }
    }
}

impl<'a> SnapshotClient<'a> {
    fn new(
        url: &str,
        api_key: Option<&'a str>,
        options: &CaptureOptions,
        cancel: &'a CancelSignal,
    ) -> io::Result<Self> {
        let base = Url::parse(url).map_err(|_| invalid("invalid Qdrant endpoint"))?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(invalid("invalid Qdrant endpoint"));
        }
        let mut headers = HeaderMap::new();
        if let Some(key) = api_key.filter(|key| !key.is_empty()) {
            let mut key =
                HeaderValue::from_str(key).map_err(|_| invalid("invalid Qdrant API key header"))?;
            key.set_sensitive(true);
            headers.insert("api-key", key);
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(options.request_timeout)
            .read_timeout(options.request_timeout)
            .default_headers(headers)
            .build()
            .map_err(|_| io::Error::other("could not initialize Qdrant client"))?;
        Ok(Self {
            client,
            base,
            api_key,
            limit: options.max_snapshot_bytes,
            json_limit: options.max_json_bytes,
            request_timeout: options.request_timeout,
            cancel,
        })
    }

    fn request(&self, method: Method, segments: &[&str]) -> io::Result<RequestBuilder> {
        let mut endpoint = self.base.clone();
        endpoint
            .path_segments_mut()
            .map_err(|_| invalid("invalid Qdrant endpoint path"))?
            .pop_if_empty()
            .extend(segments);
        Ok(self.client.request(method, endpoint))
    }

    async fn capture_collection(
        &self,
        root: &Path,
        name: &str,
    ) -> io::Result<(ArtifactRecord, Value)> {
        check_cancel(self.cancel)?;
        let points = self.point_count(name).await?;
        let digest = self.content_digest(name, points).await?;
        let relative = format!("qdrant/{name}.snapshot");
        tokio::fs::create_dir_all(root.join("qdrant")).await?;
        let destination = root.join(&relative);
        let output = open_exclusive_binary(&destination).map_err(|error| {
            io::Error::new(
                error.kind(),
                "could not create Qdrant snapshot destination exclusively",
            )
        })?;
        let result = self.download_and_remove(name, output).await;
        let (sha256, size_bytes) = match result {
            Ok(inventory) => inventory,
            Err(error) => {
                if tokio::fs::remove_file(&destination).await.is_err() {
                    return Err(io::Error::new(
                        error.kind(),
                        format!("{error}; local snapshot cleanup failed"),
                    ));
                }
                return Err(error);
            }
        };
        let details = json!({"points": points, "snapshot": relative, "content_sha256": digest});
        Ok((
            ArtifactRecord {
                name: format!("qdrant-{name}"),
                path: relative,
                sha256,
                size_bytes,
            },
            details,
        ))
    }

    async fn point_count(&self, name: &str) -> io::Result<u64> {
        check_cancel(self.cancel)?;
        let request = self
            .request(Method::POST, &["collections", name, "points", "count"])?
            .json(&json!({"exact": true}));
        let points: PointCount = self.json_reply(request).await?;
        Ok(points.count)
    }

    async fn content_digest(&self, name: &str, expected_points: u64) -> io::Result<String> {
        let mut offset = Value::Null;
        let mut previous = None;
        let mut hashes = Vec::new();
        loop {
            check_cancel(self.cancel)?;
            let request = self.request(Method::POST, &["collections", name, "points", "scroll"])?
                .json(&json!({"limit": PAGE_SIZE, "offset": offset, "with_payload": true, "with_vector": true}));
            let page: Page = self.json_reply(request).await?;
            if page.points.len() > PAGE_SIZE {
                return Err(invalid("Qdrant collection scroll exceeded its page size"));
            }
            let next = PointOffset::parse(&page.next_page_offset)?;
            if next.is_some() && (page.points.is_empty() || next <= previous) {
                return Err(invalid("Qdrant collection scroll did not advance"));
            }
            if page.points.len() as u64 > expected_points - hashes.len() as u64 {
                return Err(invalid("Qdrant collection count changed during capture"));
            }
            hashes
                .try_reserve(page.points.len())
                .map_err(|_| io::Error::other("could not reserve Qdrant point hashes"))?;
            for point in &page.points {
                hashes.push(qdrant_point_digest(point)?);
            }
            offset = page.next_page_offset;
            previous = next;
            if previous.is_none() {
                break;
            }
        }
        if hashes.len() as u64 != expected_points
            || self.point_count(name).await? != expected_points
        {
            return Err(invalid("Qdrant collection count changed during capture"));
        }
        Ok(aggregate_digest(&mut hashes))
    }

    async fn download_and_remove(
        &self,
        collection: &str,
        output: std::fs::File,
    ) -> io::Result<(String, u64)> {
        check_cancel(self.cancel)?;
        let snapshots = ["collections", collection, "snapshots"];
        let create = self
            .request(Method::POST, &snapshots)?
            .query(&[("wait", true)]);
        let snapshot: Collection = self.json_reply(create).await?;
        path_part(&snapshot.name, "snapshot name")?;
        let endpoint = ["collections", collection, "snapshots", &snapshot.name];
        let capture = self.download(&endpoint, output).await;
        let remove = self
            .request(Method::DELETE, &endpoint)?
            .query(&[("wait", true)]);
        match self.json_reply::<bool>(remove).await {
            Ok(true) => capture,
            _ => {
                let name = if self
                    .api_key
                    .is_some_and(|key| !key.is_empty() && snapshot.name.contains(key))
                {
                    "[redacted]"
                } else {
                    &snapshot.name
                };
                let message = format!("could not remove Qdrant snapshot {name}");
                match capture {
                    Ok(_) => Err(io::Error::other(message)),
                    Err(error) => Err(io::Error::new(error.kind(), format!("{error}; {message}"))),
                }
            }
        }
    }

    async fn download(
        &self,
        endpoint: &[&str],
        output: std::fs::File,
    ) -> io::Result<(String, u64)> {
        check_cancel(self.cancel)?;
        let download = response(self.request(Method::GET, endpoint)?).await;
        check_cancel(self.cancel)?;
        let mut response = download?;
        if response
            .content_length()
            .is_some_and(|bytes| bytes > self.limit)
        {
            return Err(invalid("Qdrant snapshot exceeded its byte limit"));
        }
        let mut output = tokio::fs::File::from_std(output);
        let mut size_bytes = 0u64;
        let mut digest = Sha256::new();
        loop {
            check_cancel(self.cancel)?;
            let chunk = response.chunk().await;
            check_cancel(self.cancel)?;
            let Some(chunk) = chunk.map_err(transport_error)? else {
                break;
            };
            size_bytes = size_bytes.saturating_add(chunk.len() as u64);
            if size_bytes > self.limit {
                return Err(invalid("Qdrant snapshot exceeded its byte limit"));
            }
            output.write_all(&chunk).await?;
            digest.update(chunk);
        }
        check_cancel(self.cancel)?;
        if size_bytes == 0 {
            return Err(invalid("Qdrant snapshot is empty"));
        }
        output.sync_all().await?;
        Ok((hex_digest(&digest.finalize()), size_bytes))
    }
    async fn json_reply<T: serde::de::DeserializeOwned>(
        &self,
        request: RequestBuilder,
    ) -> io::Result<T> {
        let limit = self.json_limit;
        let exceeded = || invalid(format!("Qdrant JSON exceeded its {limit} byte limit"));
        let mut response = response(request.timeout(self.request_timeout)).await?;
        if response
            .content_length()
            .is_some_and(|bytes| bytes > limit as u64)
        {
            return Err(exceeded());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            if chunk.len() > limit - body.len() {
                return Err(exceeded());
            }
            body.extend_from_slice(&chunk);
        }
        let parsed: Envelope<T> =
            serde_json::from_slice(&body).map_err(|_| invalid("invalid Qdrant JSON response"))?;
        Ok(parsed.result)
    }
}

async fn response(request: RequestBuilder) -> io::Result<Response> {
    let response = request.send().await.map_err(transport_error)?;
    if !response.status().is_success() {
        return Err(io::Error::other(format!(
            "Qdrant returned HTTP {}",
            response.status().as_u16()
        )));
    }
    Ok(response)
}

fn path_part(name: &str, label: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 200
        || matches!(name, "." | "..")
        || name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\'))
    {
        return Err(invalid(format!("invalid Qdrant {label}")));
    }
    Ok(())
}

fn transport_error(error: reqwest::Error) -> io::Error {
    if error.is_timeout() {
        return io::Error::new(io::ErrorKind::TimedOut, "Qdrant request timed out");
    }
    io::Error::other("Qdrant request failed")
}

fn check_cancel(cancel: &CancelSignal) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Qdrant capture interrupted",
        ));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
