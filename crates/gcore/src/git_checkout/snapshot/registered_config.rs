use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use sha2::{Digest as _, Sha256};
use tokio::process::Command;
use tokio::time::Instant;

use super::{
    CARRIED_BOOLEANS, CONFIG_CAP, Carried, HeldCheckoutGit, Metadata, open_regular, refused,
};
use crate::git_checkout::{REF_TIMEOUT, clean_git};
use crate::git_child::run_git_in_held_directory_capped;

impl HeldCheckoutGit {
    /// Write supported settings into a new config file in the caller's private Git view.
    /// Callers must establish fetch authority before enabling lazy fetch.
    pub async fn write_effective_config(&self, destination: &Path) -> io::Result<()> {
        let home = std::env::var_os("HOME");
        self.write_effective_config_inner(
            destination,
            home.as_deref(),
            #[cfg(test)]
            || Ok(()),
        )
        .await
    }

    #[cfg(test)]
    pub(in crate::git_checkout) async fn write_effective_config_after_layout(
        &self,
        destination: &Path,
        home: Option<&Path>,
        after_layout: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.write_effective_config_inner(destination, home.map(Path::as_os_str), after_layout)
            .await
    }

    async fn write_effective_config_inner(
        &self,
        destination: &Path,
        home: Option<&OsStr>,
        #[cfg(test)] after_layout: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.confirm()?;
        let deadline = Instant::now() + REF_TIMEOUT;
        let common = read_common_config(&self.metadata)?;
        let stamp = common.as_ref().map(CommonConfig::stamp);
        let common_settings = read_common_settings(common.as_ref(), deadline).await?;
        let mut carried = parse_layout(&common_settings)?;
        #[cfg(test)]
        after_layout()?;

        let root: OwnedFd = self.root.try_clone()?.into();
        let mut command = clean_git();
        if let Some(home) = home {
            command.env("HOME", home);
        }
        let keys = format!(r"^core\.({})$", CARRIED_BOOLEANS.join("|"));
        let effective = config_query(
            &root,
            deadline,
            command,
            &["--includes", "--type=bool", "--get-regexp", &keys],
        )
        .await?;
        if read_common_config(&self.metadata)?
            .as_ref()
            .map(CommonConfig::stamp)
            != stamp
        {
            return Err(refused());
        }
        self.confirm()?;
        for (key, value) in settings(&effective)? {
            let key = key.strip_prefix("core.").ok_or_else(refused)?;
            let &name = CARRIED_BOOLEANS
                .iter()
                .find(|name| **name == key)
                .ok_or_else(refused)?;
            let flag = match value {
                Some("true") => true,
                Some("false") => false,
                _ => return Err(refused()),
            };
            carried.set_boolean(name, flag);
        }
        let mut config = carried.render();
        append_common_fetch_settings(&mut config, &common_settings)?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(destination)?
            .write_all(config.as_bytes())
    }
}

async fn read_common_settings(
    common: Option<&CommonConfig>,
    deadline: Instant,
) -> io::Result<Vec<u8>> {
    // Git can load checkout config during repository setup, even with --no-includes.
    let directory = tempfile::Builder::new()
        .prefix("gobby-git-layout-")
        .tempdir()?;
    let path = directory.path().canonicalize()?;
    let ceiling = path.parent().ok_or_else(refused)?;
    let bytes = common.map_or(&[][..], |config| config.bytes.as_slice());
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path.join("held-config"))?
        .write_all(bytes)?;
    let root: OwnedFd = crate::held_directory::open(&path)?.into();
    let mut command = clean_git();
    command.env("GIT_CEILING_DIRECTORIES", ceiling);
    config_query(
        &root,
        deadline,
        command,
        &[
            "--file",
            "held-config",
            "--no-includes",
            "--get-regexp",
            concat!(
                r"^(core\.(repositoryformatversion|sshcommand|gitproxy|askpass)$",
                r"|extensions\.|remote\.|promisor\.|protocol\.|url\.|http\.|credential\.|ssh\.)",
            ),
        ],
    )
    .await
}

async fn config_query(
    root: &OwnedFd,
    deadline: Instant,
    mut command: Command,
    args: &[&str],
) -> io::Result<Vec<u8>> {
    command.args(["config", "--null"]).args(args);
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or(ErrorKind::TimedOut)?;
    let output = run_git_in_held_directory_capped(root, command, remaining, CONFIG_CAP).await?;
    if output.status.success()
        || (output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty())
    {
        return Ok(output.stdout);
    }
    // Git diagnostics can contain included paths and values.
    Err(refused())
}

fn settings(output: &[u8]) -> io::Result<impl Iterator<Item = (&str, Option<&str>)>> {
    let output = std::str::from_utf8(output).map_err(|_| refused())?;
    if !output.is_empty() && !output.ends_with('\0') {
        return Err(refused());
    }
    Ok(output.split_terminator('\0').map(|record| {
        record
            .split_once('\n')
            .map_or((record, None), |(key, value)| (key, Some(value)))
    }))
}

fn parse_layout(output: &[u8]) -> io::Result<Carried> {
    let entries: BTreeMap<_, _> = settings(output)?
        .filter(|(key, _)| *key == "core.repositoryformatversion" || key.starts_with("extensions."))
        .collect();
    let version = match entries.get("core.repositoryformatversion") {
        Some(value) => parse_version(value.ok_or_else(refused)?).ok_or_else(refused)?,
        None => 0,
    };
    let mut sha256 = false;
    for (key, value) in entries {
        match (key, value) {
            (
                "core.repositoryformatversion"
                | "extensions.worktreeconfig"
                | "extensions.partialclone",
                _,
            ) => {}
            // These extensions need no settings in the private read-only view.
            (
                "extensions.noop"
                | "extensions.noop-v1"
                | "extensions.preciousobjects"
                | "extensions.relativeworktrees",
                _,
            ) => {}
            ("extensions.objectformat", Some(value)) if value.eq_ignore_ascii_case("sha1") => {}
            ("extensions.objectformat", Some(value)) if value.eq_ignore_ascii_case("sha256") => {
                sha256 = version == 1;
            }
            ("extensions.refstorage", Some(value)) if value.eq_ignore_ascii_case("files") => {}
            _ if version == 0 => {}
            _ => return Err(refused()),
        }
    }
    Ok(Carried {
        version,
        sha256,
        booleans: Vec::new(),
    })
}

fn append_common_fetch_settings(config: &mut String, output: &[u8]) -> io::Result<()> {
    let entries = settings(output)?.collect::<Vec<_>>();
    if !entries.iter().any(|(key, _)| {
        *key == "extensions.partialclone"
            || (key.starts_with("remote.") && key.ends_with(".promisor"))
    }) {
        return Ok(());
    }
    // Only values from the held common config enter this projection. Effective
    // settings from other origins need a fetch trust decision before launch.
    for (key, value) in entries {
        if key == "core.repositoryformatversion"
            || (key.starts_with("extensions.") && key != "extensions.partialclone")
        {
            continue;
        }
        let (section, rest) = key.split_once('.').ok_or_else(refused)?;
        config.push('[');
        config.push_str(section);
        let name = if let Some((subsection, name)) = rest.rsplit_once('.') {
            if subsection.contains(['\n', '\r']) {
                return Err(refused());
            }
            config.push_str(" \"");
            for character in subsection.chars() {
                if matches!(character, '\\' | '"') {
                    config.push('\\');
                }
                config.push(character);
            }
            config.push('"');
            name
        } else {
            rest
        };
        config.push_str("]\n\t");
        config.push_str(name);
        if let Some(value) = value {
            config.push_str(" = \"");
            for character in value.chars() {
                match character {
                    '\\' => config.push_str("\\\\"),
                    '"' => config.push_str("\\\""),
                    '\n' => config.push_str("\\n"),
                    '\t' => config.push_str("\\t"),
                    '\u{0008}' => config.push_str("\\b"),
                    _ => config.push(character),
                }
            }
            config.push('"');
        }
        config.push('\n');
    }
    Ok(())
}

fn parse_version(value: &str) -> Option<u32> {
    let value = value.trim_start_matches(|ch: char| ch.is_ascii_whitespace());
    let negative = value.starts_with('-');
    let value = value.strip_prefix(['+', '-']).unwrap_or(value);
    let unscaled = value.strip_suffix(['k', 'K', 'm', 'M', 'g', 'G']);
    let number = unscaled.unwrap_or(value);
    let number = match number
        .strip_prefix("0x")
        .or_else(|| number.strip_prefix("0X"))
    {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => number.parse::<u32>().ok()?,
    };
    match number {
        0 => Some(0),
        1 if !negative && unscaled.is_none() => Some(1),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ConfigFileVersion {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<fs::Metadata> for ConfigFileVersion {
    fn from(file: fs::Metadata) -> Self {
        Self {
            device: file.dev(),
            inode: file.ino(),
            len: file.len(),
            modified: (file.mtime(), file.mtime_nsec()),
            changed: (file.ctime(), file.ctime_nsec()),
        }
    }
}

struct CommonConfig {
    version: ConfigFileVersion,
    bytes: Vec<u8>,
}

impl CommonConfig {
    fn stamp(&self) -> (ConfigFileVersion, [u8; 32]) {
        (self.version, Sha256::digest(&self.bytes).into())
    }
}

fn read_common_config(metadata: &Metadata) -> io::Result<Option<CommonConfig>> {
    let (file, _) = match open_regular(&metadata.common, c"config") {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let version = ConfigFileVersion::from(file.metadata()?);
    let mut bytes = Vec::new();
    (&file).take(CONFIG_CAP + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > CONFIG_CAP || version != ConfigFileVersion::from(file.metadata()?) {
        return Err(refused());
    }
    Ok(Some(CommonConfig { version, bytes }))
}
