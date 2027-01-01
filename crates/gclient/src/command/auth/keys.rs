//! Use the enrolled bootstrap key against the hub's existing auth endpoints.

use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Result};
use gobby_core::api_key_format;
use gobby_core::bootstrap::{parse_hub_database_bootstrap, HubDatabaseBootstrap};
use gobby_core::durable_file::exclusive_file_lock;
use gobby_core::hub_identity::local_hostname;
use gobby_core::local_api_key::{is_local, publish_bootstrap_expecting, read_regular_bootstrap};
use gobby_core::machine::read_machine_id_from_home;
use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::{Client, ClientBuilder, Method, Response, StatusCode, Url};
use serde_json::{json, Value};
use serde_yaml::Mapping;
use uuid::Uuid;

use super::{escape_terminal_text, Operation, OperatorContext, OperatorOutput};

const KEYS: &str = "/api/auth/keys";
const STATUS: &str = "/api/auth/status";
const KEY_CLEANUP: &str = "`gobby auth key list` or the hub UI";
const ENROLL: &str = "run `gobby node enroll` first.";
pub(in crate::command) fn node_upload_request(
    context: &OperatorContext,
    path: &str,
) -> Result<Option<reqwest::RequestBuilder>> {
    let data = read_regular_bootstrap(&context.gobby_home.join("bootstrap.yaml"))
        .map_err(|_| anyhow!("could not read bootstrap.yaml for memory restore"))?;
    if is_local(&data) {
        return Ok(None);
    }
    let hub = node_bootstrap(&data)?;
    let origin = hub
        .hub_daemon_url
        .as_deref()
        .ok_or_else(|| anyhow!("no hub_daemon_url is configured"))?;
    ensure!(
        origin.starts_with("https://"),
        "Node memory restore requires an HTTPS hub URL"
    );
    let client = KeyClient::new_node(
        hub,
        KeyClient::builder(Duration::from_secs(300))
            .connect_timeout(Duration::from_secs(10))
            .https_only(true)
            .retry(reqwest::retry::never()),
    )?;
    let key = Key::from_bootstrap(&data)
        .filter(|key| api_key_format::parse(&key.secret).is_some())
        .ok_or_else(|| anyhow!("no valid API key is enrolled; {ENROLL}"))?;
    client
        .request_builder(&key, Method::POST, path, None)
        .map(Some)
}

fn node_bootstrap(data: &Mapping) -> Result<HubDatabaseBootstrap> {
    let yaml = serde_yaml::to_string(data).map_err(|_| anyhow!("invalid bootstrap.yaml"))?;
    parse_hub_database_bootstrap(&yaml)
        .map_err(|_| anyhow!("invalid hub configuration in bootstrap.yaml"))?
        .ok_or_else(|| anyhow!("invalid bootstrap.yaml"))
}

struct Key {
    secret: String,
    id: String,
}

impl Key {
    fn from_bootstrap(data: &Mapping) -> Option<Self> {
        Some(Self {
            secret: data.get("api_key")?.as_str()?.to_owned(),
            id: data.get("api_key_id")?.as_str()?.to_owned(),
        })
    }

    fn update(&self, data: &mut Mapping) {
        data.insert("api_key".into(), self.secret.as_str().into());
        data.insert("api_key_id".into(), self.id.as_str().into());
    }

    fn is_current(&self, data: &Mapping) -> bool {
        data.get("api_key_id").and_then(serde_yaml::Value::as_str) == Some(&self.id)
            && data.get("api_key").and_then(serde_yaml::Value::as_str) == Some(&self.secret)
    }

    fn summary(&self) -> Result<String> {
        ensure!(
            api_key_format::parse(&self.secret).is_some(),
            "invalid enrolled API key"
        );
        Ok(format!(
            "API key {} (id {})\n",
            escape_terminal_text(api_key_format::hint(&self.secret)),
            escape_terminal_text(&self.id)
        ))
    }
}

pub(super) async fn run(
    operation: Operation<'_>,
    context: &OperatorContext,
) -> Result<OperatorOutput> {
    let path = context.gobby_home.join("bootstrap.yaml");
    let data = read_regular_bootstrap(&path)?;
    let key =
        Key::from_bootstrap(&data).ok_or_else(|| anyhow!("no API key is enrolled; {ENROLL}"))?;
    let key_id = Uuid::parse_str(&key.id).map_err(|_| anyhow!("invalid enrolled API key id"))?;
    if matches!(operation, Operation::Show) {
        return Ok(output(key.summary()?));
    }
    if let Operation::Revoke(id) = operation {
        ensure!(
            key_id != id,
            "cannot revoke the bootstrap's own key; use `gobby auth key --rotate`."
        );
    }
    let client = KeyClient::new(context, &data)?;
    match operation {
        Operation::Show => Ok(output(key.summary()?)),
        Operation::List => Ok(output(client.list(&key).await?)),
        Operation::Revoke(id) => {
            client.revoke(&key, &id.to_string()).await?;
            Ok(output(format!("Revoked key id {id}.\n")))
        }
        Operation::Mint(label) => {
            let minted = client.mint(context, &key, label).await?;
            Ok(output(format!(
                "API key: {}\nHint: {} (id {})\nSave this key securely; it is not shown again.\n",
                minted.secret,
                api_key_format::hint(&minted.secret),
                minted.id,
            )))
        }
        Operation::Rotate => {
            let label =
                local_hostname().ok_or_else(|| anyhow!("cannot read the local hostname"))?;
            let minted = client.mint(context, &key, &label).await?;
            rotate(&client, &path, &key, &minted).await
        }
    }
}

fn output(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

struct KeyClient {
    http: Client,
    origin: Url,
}

impl KeyClient {
    fn builder(timeout: Duration) -> ClientBuilder {
        Client::builder()
            .timeout(timeout)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
    }

    fn new(context: &OperatorContext, data: &Mapping) -> Result<Self> {
        let builder = Self::builder(Duration::from_secs(10));
        if is_local(data) {
            let origin = context
                .daemon_url()
                .map_err(|_| anyhow!("cannot determine the daemon URL"))?;
            Self::with_origin(builder, &origin)
        } else {
            Self::new_node(node_bootstrap(data)?, builder)
        }
    }

    fn new_node(hub: HubDatabaseBootstrap, mut builder: ClientBuilder) -> Result<Self> {
        let origin = hub
            .hub_daemon_url
            .ok_or_else(|| anyhow!("no hub_daemon_url is configured"))?;
        if origin.starts_with("https://") {
            let path = hub
                .hub_cert
                .ok_or_else(|| anyhow!("no hub_cert is pinned; {ENROLL}"))?;
            let pem = std::fs::read(path)
                .map_err(|_| anyhow!("cannot read the pinned hub certificate"))?;
            let certificates = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|_| anyhow!("invalid pinned hub certificate"))?;
            ensure!(!certificates.is_empty(), "invalid pinned hub certificate");
            builder = builder.tls_built_in_root_certs(false);
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        Self::with_origin(builder, &origin)
    }

    fn with_origin(builder: ClientBuilder, origin: &str) -> Result<Self> {
        let origin = Url::parse(origin).map_err(|_| anyhow!("invalid daemon URL"))?;
        ensure!(
            matches!(origin.scheme(), "http" | "https")
                && origin.host().is_some()
                && origin.username().is_empty()
                && origin.password().is_none()
                && origin.path() == "/"
                && origin.query().is_none()
                && origin.fragment().is_none(),
            "daemon URL must be an http(s) origin with no credentials or path"
        );
        let http = builder
            .build()
            .map_err(|_| anyhow!("could not start key management HTTP client"))?;
        Ok(Self { http, origin })
    }

    fn request_builder(
        &self,
        key: &Key,
        method: Method,
        path: &str,
        id: Option<&str>,
    ) -> Result<reqwest::RequestBuilder> {
        let mut url = self.origin.clone();
        url.set_path(path);
        if let Some(id) = id {
            url.path_segments_mut()
                .map_err(|_| anyhow!("invalid daemon URL"))?
                .push(id);
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", key.secret))
            .map_err(|_| anyhow!("invalid enrolled API key"))?;
        authorization.set_sensitive(true);
        Ok(self
            .http
            .request(method, url)
            .header(AUTHORIZATION, authorization))
    }

    async fn request(
        &self,
        key: &Key,
        method: Method,
        path: &str,
        id: Option<&str>,
        label: Option<&str>,
    ) -> Result<Response> {
        let mut request = self.request_builder(key, method.clone(), path, id)?;
        if let Some(label) = label {
            request = request.json(&json!({"label": label}));
        }
        let response = request.send().await.map_err(|error| {
            let reason = if error.is_timeout() {
                "request timed out"
            } else {
                "connection failed"
            };
            anyhow!("key management request failed: {reason}")
        })?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND && id.is_some() && method == Method::DELETE {
            bail!("not found among your keys");
        }
        let display_id = id
            .and_then(|id| Uuid::parse_str(id).ok())
            .map(|id| format!("/{id}"))
            .unwrap_or_default();
        ensure!(
            status.is_success(),
            "{method} {path}{display_id} refused (HTTP {})",
            status.as_u16()
        );
        Ok(response)
    }

    async fn mint(&self, context: &OperatorContext, prior: &Key, label: &str) -> Result<Key> {
        let machine = read_machine_id_from_home(&context.gobby_home)?;
        let body = self
            .request(prior, Method::POST, KEYS, None, Some(label))
            .await?
            .json::<Value>()
            .await
            .unwrap_or(Value::Null);
        let id = body["key_id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok());
        match (id, body["key"].as_str()) {
            (Some(id), Some(secret))
                if api_key_format::parse(secret).is_some()
                    && body["hint"].as_str() == Some(api_key_format::hint(secret))
                    && uuid_field(&body, "user_id").is_some()
                    && uuid_field(&body, "machine_id")
                        .is_some_and(|id| machine.parse() == Ok(id))
                    && prior.id.parse() != Ok(id) =>
            {
                return Ok(Key {
                    secret: secret.to_owned(),
                    id: id.to_string(),
                });
            }
            _ => {}
        }
        let reported = id
            .map(|id| format!(": key id {id} (unverified)"))
            .unwrap_or_default();
        bail!("the hub's API-key response failed verification, so nothing was saved and nothing was revoked. An unverified key may have been minted{reported}. Review it with {KEY_CLEANUP}.");
    }

    async fn list(&self, key: &Key) -> Result<String> {
        let body: Value = self
            .request(key, Method::GET, KEYS, None, None)
            .await?
            .json()
            .await
            .map_err(|_| anyhow!("invalid key list response"))?;
        let keys = body["keys"]
            .as_array()
            .ok_or_else(|| anyhow!("invalid key list response"))?;
        let mut rows = String::new();
        for row in keys {
            ensure!(row.is_object(), "invalid key list response");
            let fields = [
                "id",
                "hint",
                "label",
                "machine_id",
                "created_at",
                "last_used_at",
                "revoked_at",
            ];
            let columns = fields.map(|field| {
                let value = row[field]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .unwrap_or("-");
                escape_terminal_text(value)
            });
            rows.push_str(&columns.join("\t"));
            if row["id"].as_str() == Some(&key.id) {
                rows.push_str("\tcurrent");
            }
            rows.push('\n');
        }
        Ok(rows)
    }

    async fn revoke(&self, key: &Key, id: &str) -> Result<()> {
        self.request(key, Method::DELETE, KEYS, Some(id), None)
            .await?;
        Ok(())
    }

    async fn verify(&self, key: &Key) -> Result<()> {
        let response = self.request(key, Method::GET, STATUS, None, None).await?;
        let body: Value = response
            .json()
            .await
            .map_err(|_| anyhow!("invalid auth status response"))?;
        ensure!(
            body["authenticated"].as_bool() == Some(true),
            "the new key did not authenticate"
        );
        Ok(())
    }
}

fn uuid_field(body: &Value, field: &str) -> Option<Uuid> {
    Uuid::parse_str(body[field].as_str()?).ok()
}

enum PublicationFailure {
    RolledBack(anyhow::Error),
    Unresolved(anyhow::Error),
    Committed(anyhow::Error),
}

fn publish(path: &Path, prior: &Key, minted: &Key) -> Result<(), PublicationFailure> {
    let rollback = PublicationFailure::RolledBack;
    let lock = exclusive_file_lock(path).map_err(|error| rollback(error.into()))?;
    let previous = read_regular_bootstrap(path).map_err(|error| rollback(error.into()))?;
    if !prior.is_current(&previous) {
        return Err(rollback(anyhow!(
            "another writer changed the bootstrap key before publication"
        )));
    }
    let mut current = previous.clone();
    minted.update(&mut current);
    let Err(error) = publish_bootstrap_expecting(&lock, path, &current, &previous) else {
        return Ok(());
    };
    match read_regular_bootstrap(path) {
        Ok(data)
            if data.get("api_key_id").and_then(serde_yaml::Value::as_str) == Some(&minted.id) =>
        {
            Err(PublicationFailure::Committed(error.into()))
        }
        Ok(_) => Err(rollback(error.into())),
        Err(error) => Err(PublicationFailure::Unresolved(error.into())),
    }
}

fn restore(path: &Path, prior: &Key, minted: &Key) -> Result<bool> {
    let lock = exclusive_file_lock(path)?;
    let current = read_regular_bootstrap(path)?;
    if !minted.is_current(&current) {
        return Ok(false);
    }
    let mut restored = current.clone();
    prior.update(&mut restored);
    publish_bootstrap_expecting(&lock, path, &restored, &current)?;
    Ok(true)
}

async fn cleanup(client: &KeyClient, prior: &Key, minted: &Key, success: &str) -> String {
    match client.revoke(prior, &minted.id).await {
        Ok(()) => success.to_owned(),
        Err(error) => format!(
            "revoking new key id {} failed: {error}; use {KEY_CLEANUP}",
            minted.id
        ),
    }
}

async fn rotate(
    client: &KeyClient,
    path: &Path,
    prior: &Key,
    minted: &Key,
) -> Result<OperatorOutput> {
    let new_id = &minted.id;
    match publish(path, prior, minted) {
        Ok(()) => {}
        Err(PublicationFailure::RolledBack(error)) => {
            let detail = cleanup(client, prior, minted, "the unpublished new key was revoked").await;
            bail!("rotation publication failed: {error}; {detail}.");
        }
        Err(PublicationFailure::Unresolved(error)) => bail!(
            "rotation publication failed and could not be settled: {error}. The bootstrap key state is unknown; check {} with `gobby auth key --show`. New key id {new_id} and the old key were left live. Revoke the new key with {KEY_CLEANUP} only if bootstrap.yaml does not name it.",
            path.display(),
        ),
        Err(PublicationFailure::Committed(error)) => bail!(
            "rotation publication could not be verified durable: {error}. New key id {new_id} and the old key were left live. Check `gobby auth key --show` and {KEY_CLEANUP}."
        ),
    }
    if let Err(error) = client.verify(minted).await {
        match restore(path, prior, minted) {
            Ok(true) => {
                let detail = cleanup(client, prior, minted, "the new key was revoked").await;
                bail!("new key verification failed: {error}; old key restored; {detail}.");
            }
            Ok(false) => bail!(
                "new key verification failed: {error}; another writer replaced the key. Bootstrap and both keys were left alone; new key id {new_id}. Use {KEY_CLEANUP}."
            ),
            Err(restore_error) => bail!(
                "new key verification failed: {error}; restoring bootstrap failed: {restore_error}. Both keys were left live; new key id {new_id}. Use {KEY_CLEANUP}."
            ),
        }
    }
    let current = (|| {
        let _lock = exclusive_file_lock(path)?;
        read_regular_bootstrap(path).map_err(anyhow::Error::from)
    })().map_err(|error| anyhow!(
        "cannot check bootstrap after verification: {error}; both keys were left live. New key id {new_id}; use {KEY_CLEANUP}."
    ))?;
    ensure!(minted.is_current(&current), "another writer replaced the key; both keys were left live. New key id {new_id}; use {KEY_CLEANUP}.");
    let mut output = output(minted.summary()?);
    if let Err(error) = client.revoke(minted, &prior.id).await {
        output.stderr = format!(
            "Old key id {} could not be revoked: {error}. Use {KEY_CLEANUP}.\n",
            prior.id
        );
    }
    Ok(output)
}
