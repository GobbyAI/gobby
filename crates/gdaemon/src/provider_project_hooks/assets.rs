use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{InstallPaths, Provider};

const CATALOG: &str = "provider-hook-assets.json";

pub(super) type Fingerprint = [u8; 32];

pub(super) struct RouterAsset {
    pub name: OsString,
    pub bytes: Cow<'static, [u8]>,
    pub current_digests: Vec<Fingerprint>,
    pub retired: Vec<(OsString, Vec<Fingerprint>)>,
}

pub(super) struct EmbeddedAssets {
    pub files: Vec<(PathBuf, &'static [u8])>,
    pub router: RouterAsset,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    router: String,
    current_digests: Vec<String>,
    retired: BTreeMap<String, Vec<String>>,
}

pub(super) fn read_explicit_router(paths: &InstallPaths<'_>) -> Result<Option<RouterAsset>> {
    let Some(source) = paths.router_skill else {
        return Ok(None);
    };
    let name = source
        .parent()
        .and_then(Path::file_name)
        .with_context(|| format!("router asset has no named directory: {}", source.display()))?;
    let bytes = fs::read(source)
        .with_context(|| format!("read required router asset {}", source.display()))?;
    let mut current_digests = paths.router_history.to_vec();
    current_digests.push(Sha256::digest(&bytes).into());
    let retired = paths
        .retired_router_names
        .iter()
        .copied()
        .map(|name| (OsString::from(name), current_digests.clone()))
        .collect();
    Ok(Some(RouterAsset {
        name: name.to_owned(),
        bytes: Cow::Owned(bytes),
        current_digests,
        retired,
    }))
}

impl EmbeddedAssets {
    pub fn prepare(
        provider: Provider,
        entries: impl Iterator<Item = (&'static str, &'static [u8])>,
    ) -> Result<Self> {
        let entries: Vec<_> = entries.collect();
        let require = |key: &str| {
            entries
                .iter()
                .find_map(|(path, bytes)| (*path == key).then_some(*bytes))
                .with_context(|| format!("missing embedded provider asset {key}"))
        };
        let catalog: Catalog = serde_json::from_slice(require(CATALOG)?)
            .with_context(|| format!("parse embedded provider asset {CATALOG}"))?;
        let raw = require(&catalog.router)?;
        let router = catalog
            .load_router(raw)
            .with_context(|| format!("prepare embedded provider asset {}", catalog.router))?;
        let files = entries
            .into_iter()
            .filter_map(|(key, bytes)| destination(provider, key).map(|path| (path, bytes)))
            .collect();
        Ok(Self { files, router })
    }
}

impl Catalog {
    fn load_router(&self, raw: &'static [u8]) -> Result<RouterAsset> {
        let mut key = Path::new(&self.router).components();
        let base = key.next();
        let name = key.next();
        let file = key.next();
        ensure!(
            base == Some(Component::Normal(OsStr::new("skills")))
                && file == Some(Component::Normal(OsStr::new("SKILL.md")))
                && key.next().is_none(),
            "router must identify a skill carrier"
        );
        let Some(Component::Normal(name)) = name else {
            anyhow::bail!("router asset has no named directory");
        };
        let text = std::str::from_utf8(raw).context("router asset must be UTF-8")?;
        let bytes = if text.contains('\r') {
            Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n").into_bytes())
        } else {
            Cow::Borrowed(raw)
        };
        let mut current_digests = fingerprints(&self.current_digests)?;
        current_digests.push(Sha256::digest(raw).into());
        let retired = self
            .retired
            .iter()
            .map(|(name, digests)| {
                let mut parts = Path::new(name).components();
                ensure!(
                    parts.next() == Some(Component::Normal(OsStr::new(name)))
                        && parts.next().is_none(),
                    "invalid retired router name {name}"
                );
                Ok((OsString::from(name), fingerprints(digests)?))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(RouterAsset {
            name: name.to_owned(),
            bytes,
            current_digests,
            retired,
        })
    }
}

fn fingerprints(values: &[String]) -> Result<Vec<Fingerprint>> {
    values
        .iter()
        .map(|hex| {
            ensure!(
                hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "invalid SHA-256 fingerprint in {CATALOG}"
            );
            let mut digest = [0; 32];
            for (index, byte) in digest.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)?;
            }
            Ok(digest)
        })
        .collect()
}

fn destination(provider: Provider, key: &str) -> Option<PathBuf> {
    let (directory, tail) = key.split_once('/')?;
    let tail = Path::new(tail);
    if matches!(directory, "docs" | "plugins") {
        let name = tail.file_name()?;
        if tail != Path::new(name)
            || (directory == "plugins" && tail.extension() != Some(OsStr::new("py")))
        {
            return None;
        }
        return Some(Path::new(".gobby").join(directory).join(name));
    }
    if directory != provider.name() || !tail.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return None;
    }
    let (group, _) = tail.to_str()?.split_once('/')?;
    matches!(group, "commands" | "prompts").then(|| provider.hook_file().with_file_name(tail))
}
