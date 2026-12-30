use std::{collections::BTreeMap, io, path::Path, time::Duration};

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use reqwest::{Client, StatusCode, header::HeaderValue, redirect::Policy};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::{Instant, sleep_until};
use uuid::Uuid;

use super::{
    ProofFailure, ProofStage, StagedArtifacts, VerifyContext, check_cancel,
    containers::{
        CONTROL_LIMIT, Container, DISPOSABLE, RUN_ID, absent, complete_id, run, settled,
        verify_image,
    },
    field, invalid,
    stores::{readonly_mount, safe_name},
};
use crate::hub_backup::inventory::{aggregate_digest, qdrant_point_digest};

const KEY: &str = "QDRANT__SERVICE__API_KEY";
const TELEMETRY: &str = "QDRANT__TELEMETRY_DISABLED";
const JSON_LIMIT: usize = 16 * 1024 * 1024;
const PAGE_SIZE: usize = 256;
const HTTP_LIMIT: Duration = Duration::from_secs(10);
const COLLECTION_LIMIT: Duration = Duration::from_secs(600);

pub(super) async fn verify(
    context: &VerifyContext<'_>,
    artifacts: &StagedArtifacts,
    details: &Map<String, Value>,
) -> io::Result<Map<String, Value>> {
    verify_image(context.image)?;
    let collections = field(details, "collections")?
        .as_object()
        .ok_or_else(|| invalid("invalid Qdrant collection inventory"))?;
    let mut counts = Map::new();
    let mut digests = Map::new();
    for (name, inventory) in collections {
        if !safe_name(name) {
            return Err(invalid("invalid Qdrant collection name"));
        }
        let snapshot = inventory["snapshot"]
            .as_str()
            .filter(|path| path.starts_with("qdrant/"));
        let (Some(snapshot), Some(count), Some(digest)) = (
            snapshot,
            inventory["points"].as_u64(),
            inventory["content_sha256"].as_str(),
        ) else {
            return Err(invalid("invalid Qdrant collection inventory"));
        };
        let result = restore(context, artifacts.get(snapshot)?, name, count, digest).await;
        if let Err(error) = result {
            let message =
                format!("Qdrant restore verification failed for collection {name}: {error}");
            return Err(ProofFailure::with_context(error, message));
        }
        counts.insert(name.clone(), json!(count));
        digests.insert(name.clone(), json!(digest));
    }
    Ok(Map::from_iter([
        ("collections_checked".into(), json!(counts.len())),
        ("points_verified".into(), Value::Object(counts)),
        ("content_digests_verified".into(), Value::Object(digests)),
    ]))
}

async fn restore(
    context: &VerifyContext<'_>,
    file: &Path,
    name: &str,
    count: u64,
    digest: &str,
) -> io::Result<()> {
    let mount = readonly_mount(file, "/gobby-verify.snapshot")?;
    let snapshot = format!("/gobby-verify.snapshot:{name}");
    let key = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let env = ProviderEnvironment::from_iter([
        (KEY.into(), key.clone().into()),
        (TELEMETRY.into(), "true".into()),
    ]);
    let network = Network::start(context)
        .await
        .map_err(|error| ProofFailure::at(ProofStage::Start, error))?;
    if let Err(error) = check_cancel(context.cancel) {
        return settled(Err(error), network.remove().await);
    }
    let launch = Container::launch(
        context,
        "qdrant",
        &network.id,
        &[
            "--publish",
            "127.0.0.1::6333",
            "--mount",
            &mount,
            "--env",
            KEY,
            "--env",
            TELEMETRY,
            "--user",
            "0",
            "--entrypoint",
            "/qdrant/qdrant",
        ],
        &["--snapshot", &snapshot],
        env,
    )
    .await;
    let (container, started) = launch.map_err(|error| {
        let message = format!(
            "{error}; scratch network {} may remain because container absence is unconfirmed",
            network.name,
        );
        ProofFailure::at(
            ProofStage::Start,
            ProofFailure::with_context(error, message),
        )
    })?;
    let result = async {
        started.map_err(|error| ProofFailure::at(ProofStage::Start, error))?;
        let port = verified_port(&container, &network, CONTROL_LIMIT).await?;
        let endpoint = Endpoint::new(port, &key, context.cancel)
            .map_err(|error| ProofFailure::at(ProofStage::Readiness, error))?;
        endpoint
            .ready(async |limit| {
                let current = verified_port(&container, &network, limit).await?;
                if current != port {
                    return Err(ProofFailure::at(
                        ProofStage::Binding,
                        invalid("scratch Qdrant binding changed during readiness"),
                    ));
                }
                Ok(())
            })
            .await
            .map_err(|error| ProofFailure::at(ProofStage::Readiness, error))?;
        endpoint.compare(name, count, digest).await
    }
    .await;
    let cleanup = match container.remove().await {
        Ok(()) => network.remove().await,
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!(
                "{error}; scratch network {} may remain because container absence is unconfirmed",
                network.name,
            ),
        )),
    };
    settled(result, cleanup)
}

async fn verified_port(
    container: &Container<'_>,
    network: &Network<'_>,
    limit: Duration,
) -> io::Result<u16> {
    let settings = container
        .network_settings(limit)
        .await
        .map_err(|error| ProofFailure::at(ProofStage::Binding, error))?;
    checked_port(&settings, network).map_err(|error| ProofFailure::at(ProofStage::Binding, error))
}

fn checked_port(settings: &Value, network: &Network<'_>) -> io::Result<u16> {
    let refusal =
        || invalid("scratch Qdrant binding differs from the requested loopback port and network");
    let networks = settings["Networks"].as_object().ok_or_else(refusal)?;
    if networks.len() != 1
        || networks
            .get(&network.name)
            .and_then(|record| record["NetworkID"].as_str())
            != Some(&network.id)
    {
        return Err(refusal());
    }
    let ports = settings["Ports"].as_object().ok_or_else(refusal)?;
    if ports
        .iter()
        .any(|(port, bindings)| port != "6333/tcp" && !bindings.is_null())
    {
        return Err(refusal());
    }
    let bindings = ports
        .get("6333/tcp")
        .and_then(Value::as_array)
        .ok_or_else(refusal)?;
    let [binding] = bindings.as_slice() else {
        return Err(refusal());
    };
    if binding["HostIp"].as_str() != Some("127.0.0.1") {
        return Err(refusal());
    }
    binding["HostPort"]
        .as_str()
        .and_then(|port| port.parse().ok())
        .filter(|port| *port != 0)
        .ok_or_else(refusal)
}

struct Network<'a> {
    context: &'a VerifyContext<'a>,
    id: String,
    name: String,
    nonce: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct NetworkInspection {
    id: String,
    name: String,
    driver: String,
    internal: bool,
    labels: BTreeMap<String, String>,
}

impl<'a> Network<'a> {
    async fn start(context: &'a VerifyContext<'a>) -> io::Result<Self> {
        check_cancel(context.cancel)?;
        let nonce = Uuid::new_v4().simple().to_string();
        let name = format!("gobby-verify-qdrant-{nonce}");
        let missing = |kind| {
            io::Error::new(
                kind,
                format!("scratch network {name} may remain without a confirmed ID"),
            )
        };
        let output = run(
            context,
            [
                "network",
                "create",
                "--driver",
                "bridge",
                "--label",
                &format!("{DISPOSABLE}=true"),
                "--label",
                &format!("{RUN_ID}={nonce}"),
                &name,
            ],
            CONTROL_LIMIT,
            context.cancel,
        )
        .await
        .map_err(|error| missing(error.kind()))?;
        let id = complete_id(&output).ok_or_else(|| missing(io::ErrorKind::Other))?;
        let network = Self {
            context,
            id,
            name,
            nonce,
        };
        if output.code != 0 {
            return settled(
                Err(io::Error::other("scratch network failed to start")),
                network.remove().await,
            );
        }
        if network.inspect(context.cancel).await != Some(true) {
            return settled(
                Err(invalid("scratch network ownership was not confirmed")),
                network.remove().await,
            );
        }
        Ok(network)
    }

    async fn inspect(&self, cancel: &CancelSignal) -> Option<bool> {
        let output = run(
            self.context,
            ["network", "inspect", &self.id],
            CONTROL_LIMIT,
            cancel,
        )
        .await
        .ok()?;
        if absent(
            &output,
            &format!("Error response from daemon: network {} not found", self.id),
        ) {
            return Some(false);
        }
        if output.code != 0 || output.stdout_cut {
            return None;
        }
        let [record]: [NetworkInspection; 1] = serde_json::from_slice(&output.stdout).ok()?;
        (record.id == self.id
            && record.name == self.name
            && record.driver == "bridge"
            && !record.internal
            && record
                .labels
                .get(DISPOSABLE)
                .is_some_and(|label| label == "true")
            && record.labels.get(RUN_ID) == Some(&self.nonce)
            && !record
                .labels
                .keys()
                .any(|label| label.starts_with("com.docker.compose.")))
        .then_some(true)
    }

    async fn remove(&self) -> io::Result<()> {
        let cancel = CancelSignal::new();
        match self.inspect(&cancel).await {
            Some(false) => return Ok(()),
            Some(true) => {}
            None => {
                return Err(io::Error::other(format!(
                    "refusing to remove scratch network {}: identity or disposal labels did not match",
                    self.name
                )));
            }
        }
        let _ = run(
            self.context,
            ["network", "rm", &self.id],
            CONTROL_LIMIT,
            &cancel,
        )
        .await;
        if self.inspect(&cancel).await == Some(false) {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "could not confirm removal of scratch network {}",
            self.name
        )))
    }
}

struct Endpoint<'a> {
    client: Client,
    base: String,
    key: HeaderValue,
    cancel: &'a CancelSignal,
    deadline: Instant,
}

#[derive(Deserialize)]
struct Page {
    points: Vec<Value>,
    next_page_offset: Value,
}

#[derive(PartialOrd, Ord, PartialEq, Eq)]
enum Offset {
    Numeric(u64),
    Uuid(Uuid),
}

impl Offset {
    fn parse(value: &Value) -> io::Result<Option<Self>> {
        if value.is_null() {
            return Ok(None);
        }
        value
            .as_u64()
            .map(Self::Numeric)
            .or_else(|| {
                value
                    .as_str()
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .map(Self::Uuid)
            })
            .map(Some)
            .ok_or_else(|| invalid("invalid scratch Qdrant scroll offset"))
    }
}

impl<'a> Endpoint<'a> {
    fn new(port: u16, key: &str, cancel: &'a CancelSignal) -> io::Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(HTTP_LIMIT)
            .build()
            .map_err(|_| io::Error::other("could not initialize scratch Qdrant HTTP client"))?;
        let mut key =
            HeaderValue::from_str(key).map_err(|_| invalid("invalid scratch Qdrant key"))?;
        key.set_sensitive(true);
        Ok(Self {
            client,
            base: format!("http://127.0.0.1:{port}"),
            key,
            cancel,
            deadline: Instant::now() + COLLECTION_LIMIT,
        })
    }

    async fn ready(
        &self,
        mut check_binding: impl AsyncFnMut(Duration) -> io::Result<()>,
    ) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            check_cancel(self.cancel)?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let response = self
                .client
                .get(format!("{}/readyz", self.base))
                .header("api-key", &self.key)
                .timeout(remaining.min(HTTP_LIMIT))
                .send()
                .await;
            match response {
                Ok(response) if response.status().is_success() => return Ok(()),
                Ok(response) if response.status() == StatusCode::SERVICE_UNAVAILABLE => {}
                Ok(response) => {
                    return Err(ProofFailure::http(
                        ProofStage::Readiness,
                        response.status(),
                        "scratch Qdrant readiness request failed",
                    ));
                }
                Err(error) if error.is_connect() || error.is_timeout() || error.is_request() => {}
                Err(_) => return Err(io::Error::other("scratch Qdrant readiness request failed")),
            }
            sleep_until(deadline.min(Instant::now() + Duration::from_millis(250))).await;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            check_cancel(self.cancel)?;
            check_binding(remaining.min(HTTP_LIMIT)).await?;
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "scratch Qdrant did not start",
        ))
    }

    async fn count(&self, name: &str) -> io::Result<u64> {
        let result = self.post(name, "count", json!({"exact": true})).await?;
        result["count"]
            .as_u64()
            .ok_or_else(|| invalid("invalid scratch Qdrant count"))
    }

    async fn compare(&self, name: &str, count: u64, expected_digest: &str) -> io::Result<()> {
        let count_error = |error| ProofFailure::at(ProofStage::Count, error);
        let scroll_error = |error| ProofFailure::at(ProofStage::Scroll, error);
        let actual = self.count(name).await.map_err(count_error)?;
        if actual != count {
            return Err(count_error(invalid(format!(
                "expected {count} points, got {actual}"
            ))));
        }
        let mut hashes = Vec::new();
        let mut offset = Value::Null;
        let mut previous = None;
        loop {
            let page = self.post(name, "scroll", json!({"limit": PAGE_SIZE, "offset": offset, "with_payload": true, "with_vector": true})).await.map_err(scroll_error)?;
            let page: Page = serde_json::from_value(page)
                .map_err(|_| scroll_error(invalid("invalid scratch Qdrant scroll page")))?;
            let next = Offset::parse(&page.next_page_offset).map_err(scroll_error)?;
            if page.points.len() > PAGE_SIZE
                || page.points.len() as u64 > count - hashes.len() as u64
                || next.is_some() && (page.points.is_empty() || next <= previous)
            {
                return Err(scroll_error(invalid(
                    "scratch Qdrant scroll exceeded its bounds or did not advance",
                )));
            }
            hashes.try_reserve(page.points.len()).map_err(|_| {
                scroll_error(io::Error::other(
                    "could not reserve scratch Qdrant point hashes",
                ))
            })?;
            for point in &page.points {
                hashes.push(qdrant_point_digest(point).map_err(scroll_error)?);
            }
            offset = page.next_page_offset;
            previous = next;
            if previous.is_none() {
                break;
            }
        }
        if hashes.len() as u64 != count || self.count(name).await.map_err(count_error)? != count {
            return Err(count_error(invalid(
                "scratch Qdrant count changed during verification",
            )));
        }
        if aggregate_digest(&mut hashes) != expected_digest {
            return Err(ProofFailure::at(
                ProofStage::Digest,
                invalid("source content digest differs from scratch Qdrant inventory"),
            ));
        }
        Ok(())
    }

    async fn post(&self, name: &str, operation: &str, body: Value) -> io::Result<Value> {
        check_cancel(self.cancel)?;
        let limit = self
            .deadline
            .saturating_duration_since(Instant::now())
            .min(HTTP_LIMIT);
        if limit.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "scratch Qdrant verification timed out",
            ));
        }
        let mut response = self
            .client
            .post(format!(
                "{}/collections/{name}/points/{operation}",
                self.base
            ))
            .header("api-key", &self.key)
            .timeout(limit)
            .json(&body)
            .send()
            .await
            .map_err(|_| io::Error::other("scratch Qdrant request failed"))?;
        if !response.status().is_success() {
            return Err(io::Error::other("scratch Qdrant request failed"));
        }
        let mut data = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| io::Error::other("scratch Qdrant response failed"))?
        {
            check_cancel(self.cancel)?;
            if chunk.len() > JSON_LIMIT - data.len() {
                return Err(invalid("scratch Qdrant response exceeded its byte limit"));
            }
            data.extend_from_slice(&chunk);
        }
        let mut envelope: Value = serde_json::from_slice(&data)
            .map_err(|_| invalid("invalid scratch Qdrant response"))?;
        if envelope["status"] != "ok" {
            return Err(invalid("invalid scratch Qdrant response status"));
        }
        envelope
            .as_object_mut()
            .and_then(|envelope| envelope.remove("result"))
            .ok_or_else(|| invalid("missing scratch Qdrant response result"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::net::TcpListener;

    #[tokio::test(start_paused = true)]
    async fn readiness_stops_at_the_deadline_without_a_response() -> io::Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let cancel = CancelSignal::new();
        let endpoint = Endpoint::new(listener.local_addr()?.port(), "fixture-key", &cancel)?;
        let started = Instant::now();
        let ready = endpoint.ready(async |_| Ok(()));
        tokio::pin!(ready);
        let (_silent_peer, _) = tokio::select! {
            accepted = listener.accept() => accepted?,
            result = &mut ready => panic!("readiness finished before connecting: {result:?}"),
        };
        let error = tokio::time::timeout(Duration::from_secs(121), ready)
            .await
            .expect("one request cannot extend the readiness deadline")
            .expect_err("a silent peer cannot become ready");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= Duration::from_secs(120));
        Ok(())
    }
}
