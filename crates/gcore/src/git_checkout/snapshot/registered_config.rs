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
use crate::deployment::resolve_links_observing;
use crate::git_checkout::{REF_TIMEOUT, clean_git};
use crate::git_child::run_git_in_held_directory_capped;

type OriginPolicy<'a> = &'a (dyn Fn(&Path) -> bool + Sync);

impl HeldCheckoutGit {
    /// Write supported settings into a new config file in the caller's private Git view.
    /// The fetch origin policy checks reported paths, symlinks and resolved paths against the
    /// caller's actual writable paths and denies.
    pub async fn write_effective_config(
        &self,
        destination: &Path,
        fetch_origin_protected: Option<OriginPolicy<'_>>,
    ) -> io::Result<()> {
        let home = std::env::var_os("HOME");
        let fetch = fetch_origin_protected
            .map(|protected| (configured_git_command(home.as_deref()), protected));
        self.write_effective_config_inner(
            destination,
            home.as_deref(),
            fetch,
            false,
            #[cfg(test)]
            || Ok(()),
        )
        .await
    }

    pub(in crate::git_checkout) async fn write_checkpoint_config(
        &self,
        destination: &Path,
    ) -> io::Result<()> {
        let home = std::env::var_os("HOME");
        self.write_effective_config_inner(
            destination,
            home.as_deref(),
            None,
            true,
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
        fetch_origin_protected: Option<OriginPolicy<'_>>,
        after_layout: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let home = home.map(Path::as_os_str);
        let fetch = fetch_origin_protected.map(|protected| (config_command(home), protected));
        self.write_effective_config_inner(destination, home, fetch, false, after_layout)
            .await
    }

    async fn write_effective_config_inner(
        &self,
        destination: &Path,
        home: Option<&OsStr>,
        fetch: Option<(Command, OriginPolicy<'_>)>,
        checkpoint: bool,
        #[cfg(test)] after_layout: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.confirm()?;
        let deadline = Instant::now() + REF_TIMEOUT;
        let common = read_common_config(&self.metadata)?;
        let stamp = common.as_ref().map(CommonConfig::stamp);
        let layout = read_layout(common.as_ref(), deadline).await?;
        let mut carried = parse_layout(&layout)?;
        #[cfg(test)]
        after_layout()?;

        let root: OwnedFd = self.root.try_clone()?.into();
        let keys = format!(r"^core\.({})$", CARRIED_BOOLEANS.join("|"));
        let effective = config_query(
            &root,
            deadline,
            config_command(home),
            &["--includes", "--type=bool", "--get-regexp", &keys],
        )
        .await?;
        let extra_config = if checkpoint {
            Some(checkpoint_config(&root, home, deadline).await?)
        } else if let Some((command, protected)) = fetch {
            effective_fetch_config(
                &root,
                self.identity.root_path(),
                deadline,
                command,
                protected,
            )
            .await
        } else {
            None
        };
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
        if let Some(extra_config) = extra_config {
            config.push_str(&extra_config);
        }
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(destination)?
            .write_all(config.as_bytes())
    }
}

async fn checkpoint_config(
    root: &OwnedFd,
    home: Option<&OsStr>,
    deadline: Instant,
) -> io::Result<String> {
    // Read configured identity and passive status/staging preferences without projecting
    // the source config or its includes into the private repository.
    let output = config_query(
        root,
        deadline,
        configured_git_command(home),
        &[
            "--includes",
            "--get-regexp",
            r"^(core\.(trustctime|autocrlf)|status\.showuntrackedfiles|(user|author|committer)\.(name|email))$",
        ],
    )
    .await?;
    let entries: Vec<_> = settings(&output)?.collect();
    let mut config =
        String::from("[user]\n\tname = Gobby Coordinator\n\temail = gobby-coordinator@localhost\n");
    config.push_str(&render_settings(&entries).ok_or_else(refused)?);
    Ok(config)
}

fn configured_git_command(home: Option<&OsStr>) -> Command {
    let mut command = config_command(home);
    command.env_remove("GIT_CONFIG_NOSYSTEM");
    command.env_remove("GIT_CONFIG_GLOBAL");
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        command.env("XDG_CONFIG_HOME", xdg);
    }
    command
}

fn config_command(home: Option<&OsStr>) -> Command {
    let mut command = clean_git();
    if let Some(home) = home {
        command.env("HOME", home);
    }
    command
}

async fn read_layout(common: Option<&CommonConfig>, deadline: Instant) -> io::Result<Vec<u8>> {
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
            r"^(core\.repositoryformatversion$|extensions\.)",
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
    let entries: BTreeMap<_, _> = settings(output)?.collect();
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

async fn effective_fetch_config(
    root: &OwnedFd,
    root_path: &Path,
    deadline: Instant,
    command: Command,
    protected: OriginPolicy<'_>,
) -> Option<String> {
    let output = config_query(
        root,
        deadline,
        command,
        &[
            "--includes",
            "--show-origin",
            "--get-regexp",
            concat!(
                r"^(core\.(sshcommand|gitproxy|askpass)$|extensions\.partialclone$",
                r"|remote\.|promisor\.|protocol\.|url\.|http\.|credential\.|ssh\.|fetch\.|transfer\.",
                r"|include\.path$|includeif\..*\.path$)",
            ),
        ],
    )
    .await
    .ok()?;
    let mut fields = std::str::from_utf8(&output).ok()?.split_terminator('\0');
    let mut entries = Vec::new();
    while let Some(origin) = fields.next() {
        let setting = fields.next()?;
        let reported_path = root_path.join(origin.strip_prefix("file:")?);
        if !protected(&reported_path) {
            return None;
        }
        let mut links_protected = true;
        let resolved = resolve_links_observing(&reported_path, |link| {
            links_protected &= protected(link);
        })
        .ok()?;
        if !links_protected
            || !protected(&resolved)
            || resolved != reported_path.canonicalize().ok()?
        {
            return None;
        }
        let (key, value) = setting
            .split_once('\n')
            .map_or((setting, None), |(key, value)| (key, Some(value)));
        // Include directives carry provenance but must not enter the private view.
        if key == "include.path" || key.starts_with("includeif.") && key.ends_with(".path") {
            continue;
        }
        entries.push((key, value));
    }
    if !entries.iter().any(|(key, _)| {
        *key == "extensions.partialclone"
            || (key.starts_with("remote.") && key.ends_with(".promisor"))
    }) {
        return None;
    }
    render_settings(&entries)
}

fn render_settings(entries: &[(&str, Option<&str>)]) -> Option<String> {
    let mut config = String::new();
    for (key, value) in entries {
        let (section, rest) = key.split_once('.')?;
        config.push('[');
        config.push_str(section);
        let name = if let Some((subsection, name)) = rest.rsplit_once('.') {
            if subsection.contains(['\n', '\r']) {
                return None;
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
    Some(config)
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
