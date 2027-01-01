use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use flate2::read::{DeflateDecoder, MultiGzDecoder};
use gobby_core::{
    activation,
    child::{LookupMode, ProviderEnvironment, resolve_executable},
    durable_file::{FileLock, try_exclusive_lock},
    files_home::{
        Admitted, FilesHomeError,
        held_folder::{HeldFolder, PrivateHeldFolder},
    },
};
use gobby_ingress::integrations::rtk::{
    DEFAULT_PROBE_TIMEOUT, PROBE_OUTPUT_LIMIT, ProbeRunner, RtkProbe, managed_rtk_path, probe_rtk,
    rtk_candidates,
};
use rawzip::{CompressionMethod, ZipArchive};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Caller, content_sync};
use crate::front_door::hook_runtime::proxy_hooks::ChildProbeRunner;
use crate::logging::raw_stderr;

const MAX_RELEASE_BYTES: usize = 64 * 1024 * 1024;
const MAX_RECORD_BYTES: usize = 16 * 1024;
const MANAGED_LOCK: &str = ".rtk-gobby-install.lock";
const MANAGED_SIDECAR: &str = ".rtk-gobby-install.json";
const STAGE_PREFIX: &str = ".rtk-gobby-stage-";
const BACKUP_NAMES: [&str; 2] = ["old-executable", "old-ownership-record"];
const RELEASE_BASE: &str = "https://github.com/rtk-ai/rtk/releases/download/v0.45.0";
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const BREW_INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
const BREW_PREFIX_TIMEOUT: Duration = Duration::from_secs(30);
const PROBE_BUDGET: Duration = Duration::from_secs(8);

pub(super) enum Operation {
    ReadRuleState,
    SetRuleState { enabled: bool },
    ProbeRuntime,
    EnsureRuntime,
}

pub(super) fn run(operation: Operation, caller: Caller) -> i32 {
    if activation::refusal("install rtk", caller.agent_token_present()).is_some() {
        raw_stderr("Error: RTK install operations require a local operator.");
        return 1;
    }
    let result = (|| -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = runtime.block_on(execute(operation))?;
        let mut stdout = io::stdout().lock();
        serde_json::to_writer(&mut stdout, &result)?;
        writeln!(stdout)?;
        Ok(())
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            raw_stderr(&format!("Error: RTK operation failed: {error}"));
            1
        }
    }
}

async fn execute(operation: Operation) -> Result<serde_json::Value> {
    let change = match operation {
        Operation::ReadRuleState => None,
        Operation::SetRuleState { enabled } => Some(enabled),
        Operation::ProbeRuntime | Operation::EnsureRuntime => {
            let home = activation::account_home().context("RTK account home is unavailable")?;
            let env: ProviderEnvironment = std::env::vars_os().collect();
            let provision = matches!(operation, Operation::EnsureRuntime);
            let probe = probe_or_provision(home, env, provision).await?;
            return match probe {
                Some(probe) => Ok(serde_json::to_value(RuntimeVersion {
                    path: probe.path,
                    version: probe
                        .version
                        .context("compatible RTK probe omitted its version")?,
                })?),
                None if provision => bail!("no compatible RTK executable is available"),
                None => Ok(serde_json::Value::Null),
            };
        }
    };
    let home = gobby_core::gobby_home()?;
    let url = tokio::task::spawn_blocking(move || content_sync::database_url(&home))
        .await?
        .map_err(|_| anyhow::anyhow!("could not read the RTK rule registry hub configuration"))?;
    let pool = content_sync::open_hub(&url)
        .await
        .map_err(|_| anyhow::anyhow!("could not open the RTK rule registry hub"))?;
    if let Some(enabled) = change {
        let matched = gobby_workflows::registry::set_global_proxy_hook_state(&pool, "rtk", enabled)
            .await
            .map_err(|_| anyhow::anyhow!("could not update global RTK rule state"))?;
        Ok(serde_json::to_value(matched)?)
    } else {
        let enabled = gobby_workflows::registry::global_proxy_hook_state(&pool, "rtk")
            .await
            .map_err(|_| anyhow::anyhow!("could not read global RTK rule state"))?;
        Ok(serde_json::to_value(enabled)?)
    }
}

#[derive(Serialize)]
struct RuntimeVersion {
    path: PathBuf,
    version: String,
}

async fn probe_or_provision(
    home: PathBuf,
    env: ProviderEnvironment,
    provision: bool,
) -> Result<Option<RtkProbe>> {
    let lookup_home = home.clone();
    let lookup_env = env.clone();
    let probe = tokio::task::spawn_blocking(move || -> Result<_> {
        let cwd = lookup_home.clone();
        let probe_runner = ChildProbeRunner::new(
            cwd.clone(),
            lookup_env.clone(),
            Instant::now() + PROBE_BUDGET,
        );
        let candidates = lookup_env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<HashMap<_, _>>();
        if let Some(found) = find_existing_rtk(&lookup_home, &candidates, &probe_runner, provision)?
        {
            return Ok(Some(found));
        }
        if provision {
            return Ok(brew_install(&cwd, lookup_env));
        }
        Ok(None)
    })
    .await??;
    if probe.is_some() || !provision {
        return Ok(probe);
    }
    let asset = release_asset(std::env::consts::OS, std::env::consts::ARCH)?;
    let archive = fetch_release(&asset).await?;
    let installed = tokio::task::spawn_blocking(move || {
        ensure!(
            format!("{:x}", Sha256::digest(&archive)) == asset.sha256,
            "RTK release checksum mismatch"
        );
        let executable = release_executable(
            asset.kind,
            &archive,
            asset.executable_name,
            MAX_RELEASE_BYTES,
        )?;
        let runner = ChildProbeRunner::new(home.clone(), env, Instant::now() + PROBE_BUDGET);
        publish_rtk_release(&home, &executable, &runner)
    })
    .await??;
    Ok(Some(installed))
}

fn find_existing_rtk(
    home: &Path,
    env: &HashMap<OsString, OsString>,
    runner: &impl ProbeRunner,
    provision: bool,
) -> Result<Option<RtkProbe>> {
    let managed = managed_rtk_path(home);
    let mut checked_managed = false;
    for candidate in rtk_candidates(env, home) {
        let candidate = match candidate.strip_prefix("~") {
            Ok(tail) => home.join(tail),
            Err(_) => candidate,
        };
        let is_managed = candidate == managed
            || (candidate.is_absolute()
                && candidate.canonicalize().is_ok_and(|canonical| {
                    managed.canonicalize().is_ok_and(|path| path == canonical)
                }));
        let probe = if is_managed {
            if checked_managed {
                continue;
            }
            checked_managed = true;
            match probe_managed(home, &managed, runner, provision) {
                Ok(probe) => probe,
                Err(_) if !provision => return Ok(None),
                Err(error) => return Err(error),
            }
        } else {
            admitted_probe(runner, &candidate, home)
        };
        if probe.is_some() {
            return Ok(probe);
        }
    }
    Ok(None)
}

fn probe_managed(
    home: &Path,
    target: &Path,
    runner: &impl ProbeRunner,
    provision: bool,
) -> Result<Option<RtkProbe>> {
    let Some(bin) = optional_file(managed_bin(home, false))? else {
        return Ok(None);
    };
    let lock = lock_managed_install(&bin, provision)?;
    let state = inspect_managed(&bin, target)?;
    let executable = match &state {
        ManagedInstall::Empty => return Ok(None),
        ManagedInstall::Legacy(file) => file,
        ManagedInstall::Owned { files, .. } if lock.is_some() => &files[0],
        ManagedInstall::Owned { .. } => bail!("managed RTK installation lock is missing"),
    };
    let probe = admitted_probe(runner, target, home);
    let current_bin = managed_bin(home, false)?;
    ensure!(
        bin.same_directory(&current_bin)?,
        "RTK bin directory changed"
    );
    if lock.is_none() {
        // An installer can create the persistent lock after the read-only lookup starts.
        ensure!(
            matches!(inspect_managed(&current_bin, target)?, ManagedInstall::Legacy(file)
                if file.identity() == executable.identity())
                && optional_file(current_bin.open_owned_admitted(OsStr::new(MANAGED_LOCK)))?
                    .is_none(),
            "RTK installation changed during legacy probe"
        );
    } else {
        let name = target
            .file_name()
            .context("RTK executable name is unavailable")?;
        ensure!(
            current_bin.open_owned_admitted(name)?.identity() == executable.identity(),
            "RTK executable changed during probe"
        );
    }
    Ok(probe)
}

fn admitted_probe(runner: &impl ProbeRunner, candidate: &Path, cwd: &Path) -> Option<RtkProbe> {
    if !candidate.is_absolute() {
        return None;
    }
    let candidate = candidate.canonicalize().ok()?;
    let program = resolve_executable(
        candidate.as_os_str(),
        cwd,
        None,
        LookupMode::AbsolutePathOnly,
    )?;
    let probe = probe_rtk(runner, Path::new(&program), DEFAULT_PROBE_TIMEOUT);
    (probe.compatible && probe.version.is_some()).then_some(probe)
}

fn brew_install(cwd: &Path, env: ProviderEnvironment) -> Option<RtkProbe> {
    let brew = resolve_executable(
        OsStr::new("brew"),
        cwd,
        env.get(OsStr::new("PATH")).map(OsString::as_os_str),
        LookupMode::AbsolutePathOnly,
    )?;
    let brew = Path::new(&brew).canonicalize().ok()?;
    let brew = resolve_executable(brew.as_os_str(), cwd, None, LookupMode::AbsolutePathOnly)?;
    let cutoff = Instant::now() + BREW_INSTALL_TIMEOUT + BREW_PREFIX_TIMEOUT + PROBE_BUDGET;
    let runner = ChildProbeRunner::new(cwd.to_path_buf(), env, cutoff);
    let installed = runner.run(
        &[brew.clone(), "install".into(), "rtk".into()],
        BREW_INSTALL_TIMEOUT,
    )?;
    if installed.status != 0 {
        return None;
    }
    let prefix = runner.run(
        &[brew, "--prefix".into(), "rtk".into()],
        BREW_PREFIX_TIMEOUT,
    )?;
    if prefix.status != 0 || prefix.stdout.len() > PROBE_OUTPUT_LIMIT {
        return None;
    }
    let prefix = std::str::from_utf8(&prefix.stdout).ok()?.trim();
    admitted_probe(&runner, &Path::new(prefix).join("bin").join("rtk"), cwd)
}

struct ReleaseAsset {
    name: &'static str,
    sha256: &'static str,
    kind: ArchiveKind,
    executable_name: &'static str,
}

fn release_asset(os: &str, arch: &str) -> Result<ReleaseAsset> {
    let (name, sha256) = match (os, arch) {
        ("macos", "aarch64") => (
            "rtk-aarch64-apple-darwin.tar.gz",
            "064151cfc2d50b24d810b06a0af2e41b9c945e83534e4c438c3d3eae607fc3f4",
        ),
        ("macos", "x86_64") => (
            "rtk-x86_64-apple-darwin.tar.gz",
            "9ea02f889d5a2779e4fb700df4587824303c5a57cda22e903e30058079fca0ef",
        ),
        ("linux", "aarch64") => (
            "rtk-aarch64-unknown-linux-gnu.tar.gz",
            "80a746dd305ef944ff50ef011ae4ce3878dd5ba88dfe35d859d05498191637c3",
        ),
        ("linux", "x86_64") => (
            "rtk-x86_64-unknown-linux-musl.tar.gz",
            "c4c036fbf181fc55ef329786c8c17e0d427972b053b825944d968a6aafef1ba4",
        ),
        ("windows", "x86_64") => (
            "rtk-x86_64-pc-windows-msvc.zip",
            "34cea9009a8099acdaf85147b971d95f65efabfa63fb3aea7d3e2b73e6f517c3",
        ),
        _ => bail!("RTK fallback is unavailable on this platform"),
    };
    let (kind, executable_name) = if os == "windows" {
        (ArchiveKind::Zip, "rtk.exe")
    } else {
        (ArchiveKind::TarGzip, "rtk")
    };
    Ok(ReleaseAsset {
        name,
        sha256,
        kind,
        executable_name,
    })
}

async fn fetch_release(asset: &ReleaseAsset) -> Result<Vec<u8>> {
    let url = reqwest::Url::parse(&format!("{RELEASE_BASE}/{}", asset.name))?;
    let origin = url.clone();
    let client = reqwest::Client::builder()
        .https_only(true)
        .user_agent("gobby-installer/1.0")
        .timeout(DOWNLOAD_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            let target = attempt.url();
            if attempt.previous() == std::slice::from_ref(&origin)
                && target.scheme() == "https"
                && target.host_str() == Some("release-assets.githubusercontent.com")
                && target.port().is_none()
                && target.username().is_empty()
                && target.password().is_none()
            {
                attempt.follow()
            } else {
                attempt.error("unapproved RTK release redirect")
            }
        }))
        .build()
        .map_err(|_| anyhow::anyhow!("could not prepare the RTK release download"))?;
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("RTK release download failed"))?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "RTK release download returned HTTP {}",
        response.status()
    );
    ensure!(
        response
            .content_length()
            .is_none_or(|size| size <= MAX_RELEASE_BYTES as u64),
        "RTK release download exceeded its size limit"
    );
    let mut bytes = Vec::new();
    let mut remaining = MAX_RELEASE_BYTES;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("RTK release download failed"))?
    {
        remaining = remaining
            .checked_sub(chunk.len())
            .context("RTK release download exceeded its size limit")?;
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[derive(Clone, Copy)]
enum ArchiveKind {
    TarGzip,
    Zip,
}

fn release_executable(
    kind: ArchiveKind,
    archive: &[u8],
    name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    ensure!(
        archive.len() <= MAX_RELEASE_BYTES,
        "RTK archive is too large"
    );
    let max_bytes = max_bytes.min(MAX_RELEASE_BYTES);
    let mut executable = None;
    match kind {
        ArchiveKind::TarGzip => {
            let expanded = bounded_bytes(MultiGzDecoder::new(archive), MAX_RELEASE_BYTES)?;
            let mut archive = tar::Archive::new(expanded.as_slice());
            for entry in archive.entries()? {
                let entry = entry?;
                let kind = entry.header().entry_type();
                ensure!(
                    kind.is_file() || kind.is_dir(),
                    "RTK archive has a special member"
                );
                if matches_executable(&entry.path_bytes(), kind.is_dir(), name)? {
                    ensure!(
                        executable.is_none(),
                        "RTK archive has duplicate executables"
                    );
                    ensure!(
                        entry.size() <= max_bytes as u64,
                        "RTK executable is too large"
                    );
                    executable = Some(bounded_bytes(entry, max_bytes)?);
                }
            }
        }
        ArchiveKind::Zip => {
            let archive = ZipArchive::from_slice(archive)?;
            let mut entries = archive.entries();
            while let Some(record) = entries.next_entry()? {
                let mode = record.mode().value() & 0o170000;
                let directory = record.is_dir() || mode == 0o040000;
                ensure!(
                    matches!(mode, 0 | 0o040000 | 0o100000),
                    "RTK archive has a special member"
                );
                if matches_executable(record.file_path().as_ref(), directory, name)? {
                    ensure!(
                        executable.is_none(),
                        "RTK archive has duplicate executables"
                    );
                    ensure!(
                        record.uncompressed_size_hint() <= max_bytes as u64,
                        "RTK executable is too large"
                    );
                    let entry = archive.get_entry(record.wayfinder())?;
                    let data = entry.data();
                    let bytes = match record.compression_method() {
                        CompressionMethod::STORE => {
                            bounded_bytes(entry.verifying_reader(data), max_bytes)?
                        }
                        CompressionMethod::DEFLATE => bounded_bytes(
                            entry.verifying_reader(DeflateDecoder::new(data)),
                            max_bytes,
                        )?,
                        _ => bail!("RTK archive uses an unsupported compression method"),
                    };
                    executable = Some(bytes);
                }
            }
        }
    }
    executable
        .filter(|bytes| !bytes.is_empty())
        .context("RTK archive has no executable")
}

fn matches_executable(raw: &[u8], directory: bool, name: &str) -> Result<bool> {
    if directory && matches!(raw, b"." | b"./") {
        return Ok(false);
    }
    let path = raw.strip_prefix(b"./").unwrap_or(raw);
    let path = if directory {
        path.strip_suffix(b"/").unwrap_or(path)
    } else {
        path
    };
    ensure!(
        !path.iter().any(|byte| matches!(*byte, b'\\' | b':' | 0))
            && path
                .split(|byte| *byte == b'/')
                .all(|part| !matches!(part, b"" | b"." | b"..")),
        "RTK archive has an unsafe member path"
    );
    Ok(!directory && path.rsplit(|byte| *byte == b'/').next() == Some(name.as_bytes()))
}

fn bounded_bytes(input: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= limit,
        "RTK release data exceeds its size limit"
    );
    Ok(bytes)
}

#[derive(Serialize, Deserialize)]
struct ManagedRecord {
    path: PathBuf,
    sha256: String,
    version: Option<String>,
}

enum ManagedInstall {
    Empty,
    Legacy(Admitted<File>),
    Owned {
        files: [Admitted<File>; 2],
        hashes: [sha2::digest::Output<Sha256>; 2],
    },
}

fn inspect_managed(bin: &HeldFolder, target: &Path) -> Result<ManagedInstall> {
    let bin_path = target
        .parent()
        .context("RTK executable has no parent directory")?;
    let executable_name = target
        .file_name()
        .context("RTK executable name is unavailable")?;
    let sidecar = OsStr::new(MANAGED_SIDECAR);
    for name in bin.names()? {
        let Some(suffix) = name
            .to_str()
            .and_then(|name| name.strip_prefix(STAGE_PREFIX))
        else {
            continue;
        };
        if uuid::Uuid::try_parse(suffix).is_err() {
            continue;
        }
        let entries = bin.private_folder(&name)?.names()?;
        let contains = |name: &OsStr| entries.iter().any(|entry| entry == name);
        if BACKUP_NAMES
            .iter()
            .any(|backup| contains(OsStr::new(backup)))
            || (contains(sidecar) && !contains(executable_name))
        {
            bail!(
                "unfinished RTK publication has recovery files at {}",
                bin_path.join(&name).display()
            );
        }
    }

    let binary = optional_file(bin.open_owned_admitted(executable_name))?;
    let record = optional_file(bin.open_owned_admitted(sidecar))?;
    match (binary, record) {
        (None, None) => Ok(ManagedInstall::Empty),
        (Some(binary), None) => Ok(ManagedInstall::Legacy(binary)),
        (Some(binary), Some(record)) => {
            let bytes = bounded_bytes(record.get(), MAX_RECORD_BYTES)?;
            let metadata: ManagedRecord =
                serde_json::from_slice(&bytes).context("invalid RTK ownership record")?;
            ensure!(
                metadata.path == target,
                "RTK ownership record names another path"
            );
            let hash = bounded_digest(binary.get())?;
            ensure!(
                metadata.sha256 == format!("{hash:x}"),
                "managed RTK executable has changed"
            );
            Ok(ManagedInstall::Owned {
                files: [binary, record],
                hashes: [hash, Sha256::digest(bytes)],
            })
        }
        (None, Some(_)) => bail!(
            "incomplete managed RTK installation was preserved at {}",
            target.display()
        ),
    }
}

fn publish_rtk_release(
    home: &Path,
    executable: &[u8],
    runner: &impl ProbeRunner,
) -> Result<RtkProbe> {
    ensure!(
        home.is_absolute(),
        "RTK installation requires an absolute home directory"
    );
    ensure!(
        !executable.is_empty() && executable.len() <= MAX_RELEASE_BYTES,
        "invalid RTK executable size"
    );
    let target = managed_rtk_path(home);
    let bin_path = target
        .parent()
        .context("RTK executable has no parent directory")?;
    let executable_name = target
        .file_name()
        .context("RTK executable name is unavailable")?;
    let names = [executable_name, OsStr::new(MANAGED_SIDECAR)];
    let backups = BACKUP_NAMES.map(OsStr::new);
    let bin = managed_bin(home, true)?;
    let _lock = lock_managed_install(&bin, true)?.context("RTK installation lock is missing")?;
    let previous = match inspect_managed(&bin, &target)? {
        ManagedInstall::Empty => None,
        ManagedInstall::Owned { files, hashes } => Some((files, hashes)),
        ManagedInstall::Legacy(_) => bail!(
            "incomplete managed RTK installation was preserved at {}",
            target.display()
        ),
    };

    let stage_name = format!("{STAGE_PREFIX}{}", uuid::Uuid::new_v4());
    let stage_name = OsStr::new(&stage_name);
    let stage = bin.create_edit_stage(stage_name)?;
    let stage_path = bin_path.join(stage_name);
    let staged = (|| -> Result<_> {
        let mut output = stage.create(executable_name)?;
        output.write_all(executable)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            output.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
        output.sync_all()?;
        drop(output);
        let admitted = stage.open_owned_admitted(executable_name)?;
        let hash = Sha256::digest(executable);
        revalidate_stage(home, &bin, stage_name, &stage)?;
        let probe = probe_rtk(
            runner,
            &stage_path.join(executable_name),
            DEFAULT_PROBE_TIMEOUT,
        );
        ensure!(
            probe.compatible && probe.version.is_some(),
            "staged RTK executable failed verification"
        );
        let checked = stage.open_owned_admitted(executable_name)?;
        ensure!(
            checked.identity() == admitted.identity() && bounded_digest(checked.get())? == hash,
            "staged RTK executable changed during verification"
        );
        let mut record = serde_json::to_vec(&ManagedRecord {
            path: target.clone(),
            sha256: format!("{hash:x}"),
            version: probe.version.clone(),
        })?;
        record.push(b'\n');
        let mut output = stage.create(names[1])?;
        output.write_all(&record)?;
        output.sync_all()?;
        drop(output);
        stage.sync()?;
        let record_file = stage.open_owned_admitted(names[1])?;
        Ok((
            probe,
            [admitted, record_file],
            [hash, Sha256::digest(record)],
        ))
    })();
    let (mut probe, admitted, hashes) = match staged {
        Ok(staged) => staged,
        Err(error) => {
            for name in names {
                if optional_file(stage.open_owned_admitted(name))?.is_some() {
                    stage.remove(name)?;
                }
            }
            ensure!(
                bin.remove_private_folder(stage_name, &stage)?,
                "RTK stage changed during preparation at {}",
                stage_path.display()
            );
            bin.sync()?;
            return Err(error);
        }
    };
    revalidate_stage(home, &bin, stage_name, &stage).with_context(|| {
        format!(
            "RTK publication was interrupted before moving files from {}",
            stage_path.display()
        )
    })?;

    let mut captured = 0;
    let mut published = 0;
    let publication = (|| -> Result<()> {
        if let Some((files, old_hashes)) = &previous {
            for (index, name) in names.iter().enumerate() {
                bin.edit_owned_file(
                    name,
                    &files[index],
                    (&stage, backups[index]),
                    None,
                    |file| Ok(bounded_digest(file)? == old_hashes[index]),
                )?;
                captured += 1;
            }
        }
        for (index, name) in names.iter().enumerate() {
            let ready = stage.open_owned_admitted(name)?;
            ensure!(
                ready.identity() == admitted[index].identity()
                    && bounded_digest(ready.get())? == hashes[index],
                "staged RTK artifact changed before publication"
            );
            stage.rename_new_into(name, &bin, name)?;
            published += 1;
        }
        Ok(())
    })();
    if let Err(error) = publication {
        let mut recovery_failed = false;
        for index in (0..published).rev() {
            let recovered = bin.edit_owned_file(
                names[index],
                &admitted[index],
                (&stage, names[index]),
                None,
                |file| Ok(bounded_digest(file)? == hashes[index]),
            );
            recovery_failed |= recovered.is_err();
        }
        for index in (0..captured).rev() {
            recovery_failed |= stage
                .rename_new_into(backups[index], &bin, names[index])
                .is_err();
        }
        recovery_failed |= stage.sync().is_err();
        recovery_failed |= bin.sync().is_err();
        let recovery = if recovery_failed {
            "rollback incomplete"
        } else {
            "rollback attempted"
        };
        return Err(error).with_context(|| {
            format!(
                "RTK publication failed ({recovery}); recovery files are at {}",
                stage_path.display()
            )
        });
    }

    let finish = (|| -> Result<()> {
        bin.sync()?;
        stage.sync()?;
        revalidate_stage(home, &bin, stage_name, &stage)?;
        for (index, name) in names.iter().enumerate() {
            let live = bin.open_owned_admitted(name)?;
            ensure!(
                live.identity() == admitted[index].identity()
                    && bounded_digest(live.get())? == hashes[index],
                "published RTK artifact changed"
            );
        }
        for name in backups.iter().take(captured) {
            stage.remove(name)?;
        }
        ensure!(
            bin.remove_private_folder(stage_name, &stage)?,
            "RTK stage changed after publication"
        );
        bin.sync()?;
        Ok(())
    })();
    finish.with_context(|| {
        format!(
            "could not finish RTK publication at {}; staging path {}",
            target.display(),
            stage_path.display()
        )
    })?;
    probe.path = target;
    Ok(probe)
}

fn optional_file<T>(opened: Result<T, FilesHomeError>) -> Result<Option<T>> {
    match opened {
        Ok(file) => Ok(Some(file)),
        Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn managed_bin(home: &Path, create: bool) -> Result<HeldFolder, FilesHomeError> {
    let mut folder = HeldFolder::hold(home)?;
    for name in [OsStr::new(".gobby"), OsStr::new("bin")] {
        folder = match folder.owned_folder(name) {
            Err(FilesHomeError::Io(error)) if create && error.kind() == io::ErrorKind::NotFound => {
                match folder.create_folder(name) {
                    Ok(_) => folder.sync()?,
                    Err(FilesHomeError::Io(error))
                        if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                folder.owned_folder(name)?
            }
            result => result?,
        };
    }
    Ok(folder)
}

fn lock_managed_install(bin: &HeldFolder, create: bool) -> Result<Option<FileLock>> {
    let name = OsStr::new(MANAGED_LOCK);
    let existing = || -> Result<Option<File>> {
        optional_file(bin.open_owned_admitted(name))?
            .map(|file| file.get().try_clone().map_err(Into::into))
            .transpose()
    };
    let file = if create {
        match bin.create(name) {
            Ok(file) => Some(file),
            Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                Some(existing()?.context("RTK installation lock disappeared")?)
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        existing()?
    };
    let Some(file) = file else {
        return Ok(None);
    };
    ensure!(
        try_exclusive_lock(&file)?,
        "another RTK installation operation is active"
    );
    Ok(Some(FileLock::from_locked(file)))
}

fn revalidate_stage(
    home: &Path,
    bin: &HeldFolder,
    name: &OsStr,
    stage: &PrivateHeldFolder,
) -> Result<()> {
    let current_bin = managed_bin(home, false)?;
    ensure!(
        bin.same_directory(&current_bin)?,
        "RTK bin directory changed"
    );
    ensure!(
        stage.same_directory(&current_bin.private_folder(name)?)?,
        "RTK staging directory changed"
    );
    Ok(())
}

fn bounded_digest(file: &File) -> io::Result<sha2::digest::Output<Sha256>> {
    let mut digest = Sha256::new();
    let count = io::copy(&mut file.take(MAX_RELEASE_BYTES as u64 + 1), &mut digest)?;
    if count > MAX_RELEASE_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RTK file exceeds its size limit",
        ));
    }
    Ok(digest.finalize())
}

#[cfg(test)]
#[path = "rtk_install/tests.rs"]
mod tests;
