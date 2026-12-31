use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use gobby_core::bootstrap::{RunMode, bootstrap_path, parse_hub_database_bootstrap};
use gobby_daemon::node_setup::operator_paths::{OperatorDirectory, resolve_or_create_home};
use reqwest::Url;
use serde_yaml::{Mapping, Value};
use uuid::Uuid;

use super::MintedKey;

#[cfg(test)]
mod tests;

pub(super) struct LocalEnrollment {
    home: OperatorDirectory,
    tls: Option<OperatorDirectory>,
    tls_path: PathBuf,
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
        let home = if home.is_absolute() {
            home.to_owned()
        } else {
            std::env::current_dir()?.join(home)
        };
        let home = resolve_or_create_home(&home).context("resolve enrollment home")?;
        let home_dir = OperatorDirectory::open(&home).context("open enrollment home")?;
        let input =
            Url::parse(hub).map_err(|_| anyhow::anyhow!("--hub must be an HTTP or HTTPS URL"))?;
        ensure!(
            input.username().is_empty() && input.password().is_none(),
            "--hub must not contain credentials"
        );
        // Reuse the daemon's normalization and own-origin checks, including the
        // local ports saved in an existing bootstrap.
        let prior = read_mapping(&home_dir)?;
        let prior_hub = prior_origin(&prior)?;
        let mut candidate = prior.clone();
        insert(&mut candidate, "datastore_mode", "remote");
        insert(&mut candidate, "hub_daemon_url", hub);
        let normalized = parsed(&candidate)?
            .and_then(|value| value.hub_daemon_url)
            .context("could not normalize --hub")?;
        let hub = Url::parse(&normalized).context("invalid normalized hub origin")?;
        let tls_path = home.join("tls");
        let tls = match OperatorDirectory::open(&tls_path) {
            Ok(dir) => Some(dir),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if hub.scheme() == "https" {
                    Some(
                        OperatorDirectory::create(&tls_path)
                            .context("create enrollment tls directory")?,
                    )
                } else {
                    None
                }
            }
            Err(error) => return Err(error).context("open enrollment tls directory"),
        };
        let enrollment = Self {
            home: home_dir,
            tls,
            tls_path,
            hub,
            prior_key_id: key_id(&prior),
        };
        enrollment.check_prior(prior_hub.as_deref())?;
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
        if let Some(id) = read_machine_id(&self.home)? {
            return Ok(id);
        }
        let _lock = self
            .home
            .lock(OsStr::new(".machine_id.lock"))
            .context("lock machine_id")?;
        if let Some(id) = read_machine_id(&self.home)? {
            return Ok(id);
        }
        let id = Uuid::new_v4();
        self.home
            .replace(OsStr::new("machine_id"), id.to_string().as_bytes(), 0o600)
            .context("write machine_id")?;
        Ok(id)
    }

    pub(super) fn publish(&self, pin: Option<&[u8]>, minted: &MintedKey) -> Publication {
        let _lock = match self
            .home
            .lock(OsStr::new(".bootstrap.yaml.lock"))
            .context("lock bootstrap.yaml")
        {
            Ok(lock) => lock,
            Err(error) => return Publication::RolledBack(error),
        };
        let pin_path = pin.map(|_| self.tls_path.join(format!("hub-{}.pem", minted.id)));
        let document = match self.publication_document(pin_path.as_deref(), minted) {
            Ok(inputs) => inputs,
            Err(error) => return Publication::RolledBack(error),
        };
        if let Some(pin) = pin {
            let location = self
                .tls
                .as_ref()
                .zip(pin_path.as_deref().and_then(Path::file_name));
            let Some((directory, name)) = location else {
                return Publication::RolledBack(anyhow::anyhow!("missing TLS pin directory"));
            };
            if let Err(outcome) = stage_pin(directory, name, pin) {
                return outcome;
            }
        }
        match self
            .home
            .replace(OsStr::new("bootstrap.yaml"), document.as_bytes(), 0o600)
            .context("write bootstrap.yaml")
        {
            Ok(()) => Publication::Published,
            Err(error) => self.settle(minted.id, pin_path.as_deref(), error),
        }
    }

    fn publication_document(&self, pin_path: Option<&Path>, minted: &MintedKey) -> Result<String> {
        let mut current = read_mapping(&self.home)?;
        self.check_prior(prior_origin(&current)?.as_deref())?;
        ensure!(
            key_id(&current) == self.prior_key_id,
            "the prior enrollment changed during this request"
        );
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
        if let Some(pin_path) = pin_path {
            insert(
                &mut current,
                "hub_cert",
                pin_path.to_str().context("hub pin path is not UTF-8")?,
            );
        } else {
            current.shift_remove("hub_cert");
        }
        yaml(&current)
    }

    fn settle(
        &self,
        minted_id: Uuid,
        pending_pin: Option<&Path>,
        error: anyhow::Error,
    ) -> Publication {
        let current = match read_mapping(&self.home) {
            Ok(current) => current,
            Err(settlement) => return Publication::Unresolved(settlement),
        };
        if let Err(settlement) = self.home.sync().context("sync bootstrap publication") {
            return Publication::Unresolved(settlement);
        }
        let referenced_pin = current
            .get("hub_cert")
            .and_then(Value::as_str)
            .map(Path::new);
        if key_id(&current) == Some(minted_id) {
            return if referenced_pin == pending_pin {
                Publication::Committed(error)
            } else {
                Publication::Unresolved(
                    error.context("published bootstrap has an unexpected hub certificate"),
                )
            };
        }
        if let Some(pin) = pending_pin {
            if referenced_pin == Some(pin) {
                return Publication::Unresolved(
                    error.context("bootstrap still references the staged hub certificate"),
                );
            }
            let cleanup = self
                .tls
                .as_ref()
                .zip(pin.file_name())
                .context("missing TLS pin directory")
                .and_then(|(directory, name)| {
                    directory
                        .remove_file(name)
                        .context("remove staged hub certificate")
                });
            if let Err(settlement) = cleanup {
                return Publication::Unresolved(settlement);
            }
        }
        Publication::RolledBack(error)
    }
}

fn stage_pin(
    directory: &OperatorDirectory,
    name: &OsStr,
    contents: &[u8],
) -> Result<(), Publication> {
    let existing = directory
        .open_file(name, true)
        .context("check the new hub certificate");
    match existing {
        Ok(None) => {}
        Ok(Some(_)) => {
            return Err(Publication::RolledBack(anyhow::anyhow!(
                "new hub certificate already exists"
            )));
        }
        Err(error) => return Err(Publication::RolledBack(error)),
    }
    let Err(error) = directory.create_file(name, contents, 0o600) else {
        return Ok(());
    };
    let collision = error.kind() == io::ErrorKind::AlreadyExists;
    let error = anyhow::Error::new(error).context("stage the new hub certificate");
    if collision {
        return Err(Publication::RolledBack(error));
    }
    let cleanup = (|| -> Result<()> {
        if let Some(file) = directory.open_file(name, true)? {
            let mut bytes = Vec::new();
            file.take(contents.len() as u64 + 1)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes == contents,
                "staged hub certificate differs from this enrollment"
            );
        }
        directory
            .remove_file(name)
            .context("remove staged hub certificate")
    })();
    match cleanup {
        Ok(()) => Err(Publication::RolledBack(error)),
        Err(settlement) => Err(Publication::Unresolved(settlement)),
    }
}

fn read_machine_id(home: &OperatorDirectory) -> Result<Option<Uuid>> {
    let Some(bytes) = optional_read(home, "machine_id")? else {
        return Ok(None);
    };
    let id = std::str::from_utf8(&bytes).context("machine_id is not UTF-8")?;
    Ok(Some(
        Uuid::parse_str(id.trim()).context("machine_id is not a UUID")?,
    ))
}

fn read_mapping(home: &OperatorDirectory) -> Result<Mapping> {
    let Some(bytes) = optional_read(home, "bootstrap.yaml")? else {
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

fn optional_read(home: &OperatorDirectory, name: &str) -> Result<Option<Vec<u8>>> {
    let Some(mut file) = home
        .open_file(OsStr::new(name), true)
        .with_context(|| format!("securely open {name}"))?
    else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .with_context(|| format!("read {name}"))?;
    Ok(Some(bytes))
}
