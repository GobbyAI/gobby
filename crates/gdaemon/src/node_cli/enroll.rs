mod local;
#[cfg(test)]
mod tests;
mod tls;

use std::io::{self, IsTerminal, Write};
use std::net::IpAddr;
use std::num::NonZeroU64;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use gobby_core::api_key_format;
use gobby_daemon::front_door::tls::machine_hostname;
use gobby_daemon::node_setup::config::positive_limit;
use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};
use reqwest::header::{CONTENT_TYPE, COOKIE, SET_COOKIE};
use reqwest::{Client, Response, StatusCode, Url};
use serde_json::{Value, json};
use uuid::Uuid;

use self::local::{LocalEnrollment, Publication};

const NETWORK_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_KEY: &str = "node.enrollment_max_response_bytes";
const KEY_CLEANUP: &str = "the hub UI";
const SESSION_COOKIE: &str = "gobby_session";

#[derive(Debug, Args)]
pub(crate) struct Options {
    #[arg(long)]
    hub: String,
    #[arg(long)]
    email: String,
    #[arg(long)]
    fingerprint: Option<String>,
    #[arg(long)]
    label: Option<String>,
    #[arg(long)]
    insecure: bool,
}

struct MintedKey {
    key: String,
    id: Uuid,
}

pub(super) fn run(options: Options) -> Result<()> {
    let local = LocalEnrollment::open(&options.hub)?;
    check_transport(&local.hub, options.fingerprint.as_deref(), options.insecure)?;
    let max_response_bytes = positive_limit(None, MAX_RESPONSE_KEY)?;
    let machine_id = local.machine_id()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("start the node enrollment runtime")?
        .block_on(enroll(&local, options, machine_id, max_response_bytes))
}

fn check_transport(hub: &Url, fingerprint: Option<&str>, insecure: bool) -> Result<()> {
    if hub.scheme() == "http" {
        ensure!(fingerprint.is_none(), "--fingerprint requires an HTTPS hub");
        let host = hub.host_str().context("hub must name a host")?;
        let ip = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>();
        let loopback =
            host.eq_ignore_ascii_case("localhost") || ip.is_ok_and(|ip| ip.is_loopback());
        ensure!(
            loopback || insecure,
            "plain HTTP to a non-loopback hub requires --insecure"
        );
    }
    Ok(())
}

async fn enroll(
    local: &LocalEnrollment,
    options: Options,
    machine_id: Uuid,
    max_response_bytes: NonZeroU64,
) -> Result<()> {
    let mut client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(NETWORK_TIMEOUT);
    let pin = if local.hub.scheme() == "https" {
        let (pin, config) =
            tls::approved_pin(&local.hub, options.fingerprint.as_deref(), NETWORK_TIMEOUT).await?;
        client = client.use_preconfigured_tls(config);
        Some(pin)
    } else {
        None
    };
    let client = client.build().context("build the hub enrollment client")?;
    let password = read_password()?;
    let hostname = machine_hostname().context("cannot read the machine hostname")?;
    let os = if cfg!(target_os = "macos") {
        "Darwin"
    } else {
        "Linux"
    };
    let response = post_json(
        &client,
        &local.hub,
        "/api/auth/keys/bootstrap",
        json!({
            "email": options.email,
            "password": password,
            "machine_id": machine_id,
            "hostname": hostname,
            "os": os,
            "label": options.label.as_deref().unwrap_or(&hostname),
        }),
    )
    .await?;
    let minted = verified(response, machine_id, local.prior_key_id, max_response_bytes).await?;
    match local.publish(pin.as_deref(), &minted) {
        Publication::Published => println!(
            "Enrolled with {}: API key {} (id {}).",
            local.hub.origin().ascii_serialization(),
            api_key_format::hint(&minted.key),
            minted.id
        ),
        Publication::Committed(error) => bail!(
            "bootstrap.yaml selects enrolled key id {} after a publication error: {error}",
            minted.id
        ),
        Publication::Unresolved(error) => bail!(
            "enrollment publication failed and could not be settled: {error}. The hub minted key id {}, which was not revoked. Check `api_key_id` in bootstrap.yaml and the hub certificate. Revoke the key in {KEY_CLEANUP} if bootstrap.yaml does not name it.",
            minted.id
        ),
        Publication::RolledBack(error) => {
            if let Err(revoke_error) =
                revoke(&client, &local.hub, &options.email, &password, minted.id).await
            {
                bail!(
                    "enrollment publication failed: {error}. The prior enrollment is intact, but revoking new key id {} failed: {revoke_error}. Revoke it in {KEY_CLEANUP}.",
                    minted.id
                );
            }
            bail!(
                "enrollment publication failed: {error}. The prior enrollment is intact and the new key was revoked."
            );
        }
    }
    Ok(())
}

async fn post_json(client: &Client, hub: &Url, path: &str, body: Value) -> Result<Response> {
    client
        .post(hub.join(path)?)
        .header(CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&body)?)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("cannot reach the hub")
}

async fn verified(
    response: Response,
    machine_id: Uuid,
    prior: Option<Uuid>,
    max_response_bytes: NonZeroU64,
) -> Result<MintedKey> {
    let status = response.status();
    ensure!(
        status != StatusCode::UNAUTHORIZED,
        "the hub rejected the email or password."
    );
    ensure!(
        status.is_success(),
        "the hub refused enrollment (HTTP {}).",
        status.as_u16()
    );
    let bytes = read_reply(response, max_response_bytes)
        .await
        .with_context(|| {
            format!(
                "the hub may have minted an API key. Review recently minted keys in {KEY_CLEANUP}"
            )
        })?;
    let body = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    verified_body(&body, machine_id, prior)
}

async fn read_reply(mut response: Response, limit: NonZeroU64) -> Result<Vec<u8>> {
    let limit = usize::try_from(limit.get()).unwrap_or(usize::MAX);
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .context("read hub enrollment reply")?
    {
        ensure!(
            chunk.len() <= limit - body.len(),
            "hub enrollment reply exceeded its {limit}-byte limit"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn verified_body(body: &Value, machine_id: Uuid, prior: Option<Uuid>) -> Result<MintedKey> {
    let id = reply_id(body, "key_id");
    if let Some((id, key)) = id.zip(body.get("key").and_then(Value::as_str))
        && api_key_format::parse(key).is_some()
        && reply_id(body, "user_id").is_some()
        && reply_id(body, "machine_id") == Some(machine_id)
        && body.get("hint").and_then(Value::as_str) == Some(api_key_format::hint(key))
        && prior != Some(id)
    {
        return Ok(MintedKey {
            key: key.to_owned(),
            id,
        });
    }
    let reported = id
        .map(|id| format!(": key id {id} (unverified)"))
        .unwrap_or_default();
    bail!(
        "the hub's API-key response failed verification, so nothing was saved and nothing was revoked. An unverified key may have been minted{reported}. Review it in {KEY_CLEANUP}."
    )
}

fn reply_id(body: &Value, field: &str) -> Option<Uuid> {
    Uuid::parse_str(body.get(field)?.as_str()?).ok()
}

async fn revoke(
    client: &Client,
    hub: &Url,
    email: &str,
    password: &str,
    key_id: Uuid,
) -> Result<()> {
    let response = post_json(
        client,
        hub,
        "/api/auth/login",
        json!({"email": email, "password": password}),
    )
    .await?;
    let status = response.status();
    ensure!(
        status.is_success(),
        "hub login returned HTTP {}",
        status.as_u16()
    );
    let session = response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|text| text.split(';').next()?.trim().split_once('='))
        .filter(|(name, _)| *name == SESSION_COOKIE)
        .map(|(_, value)| value)
        .next_back()
        .context("hub login set no session cookie")?;
    let response = client
        .delete(hub.join(&format!("/api/auth/keys/{key_id}"))?)
        .header(COOKIE, format!("{SESSION_COOKIE}={session}"))
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("cannot revoke the new hub key")?;
    let status = response.status();
    ensure!(
        status.is_success(),
        "hub revoke returned HTTP {}",
        status.as_u16()
    );
    Ok(())
}

fn read_password() -> Result<String> {
    let stdin = io::stdin();
    let mut value = String::new();
    if stdin.is_terminal() {
        {
            let mut stderr = io::stderr().lock();
            write!(stderr, "Password: ")?;
            stderr.flush()?;
        }
        let original = tcgetattr(&stdin).context("read terminal echo state")?;
        let mut hidden = original.clone();
        hidden.local_flags.remove(LocalFlags::ECHO);
        tcsetattr(&stdin, SetArg::TCSANOW, &hidden).context("disable terminal echo")?;
        let read = stdin.read_line(&mut value);
        let restore = tcsetattr(&stdin, SetArg::TCSANOW, &original);
        restore.context("restore terminal echo")?;
        writeln!(io::stderr().lock())?;
        read?;
    } else {
        stdin.read_line(&mut value)?;
    }
    value.truncate(value.trim_end_matches(['\r', '\n']).len());
    Ok(value)
}
