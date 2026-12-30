use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use gobby_core::bootstrap::{RunMode, bootstrap_path, parse_hub_database_bootstrap};
use gobby_core::durable_file::{durable_replace, exclusive_file_lock};
use reqwest::Url;
use serde_yaml::{Mapping, Value};
use uuid::Uuid;

use super::MintedKey;

#[cfg(test)]
mod tests;

pub(super) struct LocalEnrollment {
    bootstrap: PathBuf,
    tls: PathBuf,
    pub(super) hub: Url,
    pub(super) prior_key_id: Option<Uuid>,
}

pub(super) enum Publication {
    Published,
    RolledBack(anyhow::Error),
    Committed(anyhow::Error),
    Unresolved(anyhow::Error),
}

impl LocalEnrollment {
    pub(super) fn open(hub: &str) -> Result<Self> {
        let bootstrap = bootstrap_path().context("cannot locate bootstrap.yaml")?;
        let home = bootstrap
            .parent()
            .context("bootstrap.yaml has no home directory")?;
        private_dir(home)?;
        let mut enrollment = Self {
            tls: home.join("tls"),
            bootstrap,
            hub: Url::parse(hub)
                .map_err(|_| anyhow::anyhow!("--hub must be an HTTP or HTTPS URL"))?,
            prior_key_id: None,
        };
        ensure!(
            enrollment.hub.username().is_empty() && enrollment.hub.password().is_none(),
            "--hub must not contain credentials"
        );
        // Reuse the daemon's normalization and own-origin checks, including the
        // local ports saved in an existing bootstrap.
        let prior = read_mapping(&enrollment.bootstrap)?;
        let prior_hub = prior_origin(&prior)?;
        let mut candidate = prior.clone();
        insert(&mut candidate, "datastore_mode", "remote");
        insert(&mut candidate, "hub_daemon_url", hub);
        let normalized = parsed(&candidate)?
            .and_then(|value| value.hub_daemon_url)
            .context("could not normalize --hub")?;
        enrollment.hub = Url::parse(&normalized).context("invalid normalized hub origin")?;
        enrollment.check_prior(prior_hub.as_deref())?;
        enrollment.prior_key_id = key_id(&prior);
        Ok(enrollment)
    }

    fn check_prior(&self, prior_hub: Option<&str>) -> Result<()> {
        if let Some(previous) = prior_hub {
            ensure!(
                Url::parse(previous).ok().as_ref() == Some(&self.hub),
                "this node is enrolled with {previous}; enroll never re-homes a node"
            );
        }
        Ok(())
    }

    pub(super) fn machine_id(&self) -> Result<Uuid> {
        let path = self.bootstrap.with_file_name("machine_id");
        if let Some(id) = read_machine_id(&path)? {
            return Ok(id);
        }
        let _lock = exclusive_file_lock(&path).context("lock machine_id")?;
        if let Some(id) = read_machine_id(&path)? {
            return Ok(id);
        }
        let id = Uuid::new_v4();
        durable_replace(&path, id.to_string().as_bytes(), 0o600).context("write machine_id")?;
        Ok(id)
    }

    pub(super) fn publish(&self, pin: Option<&[u8]>, minted: &MintedKey) -> Publication {
        let _lock = match exclusive_file_lock(&self.bootstrap).context("lock bootstrap.yaml") {
            Ok(lock) => lock,
            Err(error) => return Publication::RolledBack(error),
        };
        let (document, previous_pin) = match self.publication_inputs(pin, minted) {
            Ok(inputs) => inputs,
            Err(error) => return Publication::RolledBack(error),
        };
        let pem = self.tls.join("hub.pem");
        let write = || -> Result<()> {
            if let Some(pin) = pin {
                private_dir(&self.tls)?;
                durable_replace(&pem, pin, 0o600).context("write hub certificate")?;
            }
            durable_replace(&self.bootstrap, document.as_bytes(), 0o600)
                .context("write bootstrap.yaml")
        };
        match write() {
            Ok(()) => Publication::Published,
            Err(error) => self.settle(
                minted.id,
                pin.map(|_| pem.as_path()),
                previous_pin.as_deref(),
                error,
            ),
        }
    }

    fn publication_inputs(
        &self,
        pin: Option<&[u8]>,
        minted: &MintedKey,
    ) -> Result<(String, Option<Vec<u8>>)> {
        let mut current = read_mapping(&self.bootstrap)?;
        self.check_prior(prior_origin(&current)?.as_deref())?;
        ensure!(
            key_id(&current) == self.prior_key_id,
            "the prior enrollment changed during this request"
        );
        let pem = self.tls.join("hub.pem");
        let previous_pin = if pin.is_some() {
            let previous = optional_read(&pem).context("read prior hub certificate")?;
            if let Some(bytes) = previous.as_deref() {
                std::str::from_utf8(bytes).context("prior hub certificate is not UTF-8")?;
            }
            previous
        } else {
            None
        };
        if current.is_empty() {
            insert(&mut current, "datastore_mode", "remote");
            insert(
                &mut current,
                "hub_daemon_url",
                &self.hub.origin().ascii_serialization(),
            );
        }
        insert(&mut current, "api_key", &minted.key);
        insert(&mut current, "api_key_id", &minted.id.to_string());
        if pin.is_some() {
            insert(
                &mut current,
                "hub_cert",
                pem.to_str().context("hub pin path is not UTF-8")?,
            );
        } else {
            current.shift_remove("hub_cert");
        }
        Ok((yaml(&current)?, previous_pin))
    }

    fn settle(
        &self,
        minted_id: Uuid,
        pending_pin: Option<&Path>,
        previous_pin: Option<&[u8]>,
        error: anyhow::Error,
    ) -> Publication {
        let current = match read_mapping(&self.bootstrap) {
            Ok(current) => current,
            Err(settlement) => return Publication::Unresolved(settlement),
        };
        if key_id(&current) == Some(minted_id) {
            return Publication::Committed(error);
        }
        if pending_pin.is_some() {
            let pem = self.tls.join("hub.pem");
            let restored = match previous_pin {
                Some(previous) => durable_replace(&pem, previous, 0o600),
                None => remove_pin(&pem),
            };
            if let Err(settlement) = restored.context("restore prior hub certificate") {
                return Publication::Unresolved(settlement);
            }
        }
        Publication::RolledBack(error)
    }
}

fn read_machine_id(path: &Path) -> Result<Option<Uuid>> {
    let Some(bytes) = optional_read(path).context("read machine_id")? else {
        return Ok(None);
    };
    let id = std::str::from_utf8(&bytes).context("machine_id is not UTF-8")?;
    Ok(Some(
        Uuid::parse_str(id.trim()).context("machine_id is not a UUID")?,
    ))
}

fn read_mapping(path: &Path) -> Result<Mapping> {
    let Some(bytes) = optional_read(path).context("read bootstrap.yaml")? else {
        return Ok(Mapping::new());
    };
    match serde_yaml::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("cannot parse bootstrap.yaml"))?
    {
        Value::Mapping(mapping) => Ok(mapping),
        Value::Null => Ok(Mapping::new()),
        _ => bail!("bootstrap.yaml must be a mapping"),
    }
}

fn parsed(mapping: &Mapping) -> Result<Option<gobby_core::bootstrap::HubDatabaseBootstrap>> {
    if mapping.is_empty() {
        return Ok(None);
    }
    parse_hub_database_bootstrap(&yaml(mapping)?)
}

fn prior_origin(mapping: &Mapping) -> Result<Option<String>> {
    let Some(existing) = parsed(mapping)? else {
        return Ok(None);
    };
    match existing.mode {
        RunMode::Node => Ok(Some(
            existing
                .hub_daemon_url
                .context("remote bootstrap has no hub")?,
        )),
        RunMode::Hub => bail!("bootstrap is in hub mode; node enroll needs a fresh GOBBY_HOME"),
        RunMode::Standalone => {
            bail!("bootstrap is in local mode; node enroll needs a fresh GOBBY_HOME")
        }
    }
}

fn yaml(mapping: &Mapping) -> Result<String> {
    serde_yaml::to_string(mapping).map_err(|_| anyhow::anyhow!("cannot serialize bootstrap.yaml"))
}

fn insert(mapping: &mut Mapping, key: &str, value: &str) {
    mapping.insert(
        Value::String(key.to_owned()),
        Value::String(value.to_owned()),
    );
}

fn key_id(mapping: &Mapping) -> Option<Uuid> {
    Uuid::parse_str(mapping.get("api_key_id")?.as_str()?).ok()
}

fn private_dir(path: &Path) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("cannot create {}", path.display()))
}

fn optional_read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn remove_pin(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => File::open(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?.sync_all(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}
