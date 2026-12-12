//! RTK executable discovery and compatibility checks.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

pub const RTK_MINIMUM_VERSION: (u64, u64, u64) = (0, 45, 0);
pub const REWRITE_CONTRACT_MARKER: &str = "Raw command to rewrite";
pub const PROBE_OUTPUT_LIMIT: usize = 32 * 1024;
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

const EXECUTABLE_NAME: &str = if cfg!(windows) { "rtk.exe" } else { "rtk" };

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtkProbe {
    pub path: PathBuf,
    pub version: Option<String>,
    pub compatible: bool,
    pub error: Option<String>,
}

impl RtkProbe {
    fn failed(path: PathBuf, version: Option<String>, error: &str) -> Self {
        Self {
            path,
            version,
            compatible: false,
            error: Some(error.to_owned()),
        }
    }
}

pub struct ProbeOutput {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub trait ProbeRunner {
    /// Run literal argv. Return `None` on timeout or process failure.
    fn run(&self, argv: &[OsString], timeout: Duration) -> Option<ProbeOutput>;
}

pub fn managed_rtk_path(home: &Path) -> PathBuf {
    home.join(".gobby").join("bin").join(EXECUTABLE_NAME)
}

pub fn rtk_candidates(env: &HashMap<OsString, OsString>, home: &Path) -> Vec<PathBuf> {
    let override_path = env
        .get(OsStr::new("GOBBY_RTK_BIN"))
        .filter(|path| !path.is_empty());
    let managed = managed_rtk_path(home);
    let path_candidate = which_rtk(env);
    let mut seen = HashSet::new();
    override_path
        .map(PathBuf::from)
        .into_iter()
        .chain([managed])
        .chain(path_candidate)
        .filter(|candidate| {
            let expanded = expand_candidate(candidate).unwrap_or(Cow::Borrowed(candidate));
            seen.insert(expanded.into_owned())
        })
        .collect()
}

fn expand_candidate(path: &Path) -> Option<Cow<'_, Path>> {
    let mut components = path.components();
    let mut first = components.next();
    if first == Some(Component::CurDir) {
        first = components.next();
    }
    match first {
        Some(Component::Normal(name)) if name == "~" => {
            let mut home = process_home()?;
            if !components.as_path().as_os_str().is_empty() {
                home.push(components.as_path());
            }
            Some(Cow::Owned(home))
        }
        Some(Component::Normal(name)) if name.as_encoded_bytes().starts_with(b"~") => None,
        _ => Some(Cow::Borrowed(path)),
    }
}

#[cfg(unix)]
fn process_home() -> Option<PathBuf> {
    std::env::home_dir()
}

#[cfg(windows)]
fn process_home() -> Option<PathBuf> {
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        return Some(PathBuf::from(profile));
    }
    let path = std::env::var_os("HOMEPATH")?;
    let mut home = std::env::var_os("HOMEDRIVE").unwrap_or_default();
    home.push(path);
    Some(PathBuf::from(home))
}

#[cfg(unix)]
fn which_rtk(env: &HashMap<OsString, OsString>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let path = env
        .get(OsStr::new("PATH"))
        .filter(|path| !path.is_empty())?;
    std::env::split_paths(path)
        .map(|dir| dir.join(EXECUTABLE_NAME))
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

#[cfg(windows)]
fn which_rtk(env: &HashMap<OsString, OsString>) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    let path = env
        .get(OsStr::new("PATH"))
        .filter(|path| !path.is_empty())?;
    let extensions = std::env::var_os("PATHEXT").filter(|extensions| !extensions.is_empty());
    let extensions = extensions
        .as_deref()
        .unwrap_or(OsStr::new(".COM;.EXE;.BAT;.CMD;.VBS;.JS;.WS;.MSC"));

    let extensions: Vec<_> = extensions.encode_wide().collect();
    let names: Vec<_> = extensions
        .split(|ch| *ch == u16::from(b';'))
        .filter(|ext| !ext.is_empty())
        .map(|ext| {
            let end = ext
                .iter()
                .rposition(|ch| *ch != u16::from(b'.'))
                .map_or(0, |i| i + 1);
            let mut name = OsString::from("rtk");
            name.push(OsString::from_wide(&ext[..end]));
            name
        })
        .collect();
    let current = std::env::var_os("NoDefaultCurrentDirectoryInExePath")
        .is_none()
        .then(|| PathBuf::from("."));
    current
        .into_iter()
        .chain(std::env::split_paths(path))
        .find_map(|dir| {
            names
                .iter()
                .map(|name| dir.join(name))
                .find(|file| file.is_file())
        })
}

fn run_probe(
    runner: &impl ProbeRunner,
    path: &Path,
    args: &[&str],
    timeout: Duration,
) -> Option<ProbeOutput> {
    let argv: Vec<_> = std::iter::once(path.as_os_str().to_owned())
        .chain(args.iter().map(OsString::from))
        .collect();
    let output = runner.run(&argv, timeout)?;
    let length = output.stdout.len().checked_add(output.stderr.len())?;
    (length <= PROBE_OUTPUT_LIMIT).then_some(output)
}

fn version_component(text: &mut &str) -> Option<u64> {
    let count = text.bytes().take_while(u8::is_ascii_digit).count();
    let (digits, remainder) = text.split_at(count);
    *text = remainder;
    digits.parse().ok()
}

struct ParsedVersion<'a> {
    text: &'a str,
    numbers: (u64, u64, u64),
    prerelease: bool,
}

fn parse_version(line: &str) -> Option<ParsedVersion<'_>> {
    let (name, separator_and_version) = line.trim().split_at_checked(3)?;
    if !name.eq_ignore_ascii_case("rtk") {
        return None;
    }
    let version =
        separator_and_version.trim_start_matches([' ', '\t', '\n', '\r', '\u{000b}', '\u{000c}']);
    if version.len() == separator_and_version.len() {
        return None;
    }
    let mut rest = version;
    let major = version_component(&mut rest)?;
    rest = rest.strip_prefix('.')?;
    let minor = version_component(&mut rest)?;
    rest = rest.strip_prefix('.')?;
    let patch = version_component(&mut rest)?;
    if !rest.is_empty() {
        let suffix = rest.strip_prefix(['-', '+'])?;
        if suffix.is_empty() || !suffix.as_bytes().iter().all(u8::is_ascii_graphic) {
            return None;
        }
    }
    Some(ParsedVersion {
        text: version,
        numbers: (major, minor, patch),
        prerelease: rest.starts_with('-'),
    })
}

pub fn probe_rtk(runner: &impl ProbeRunner, path: &Path, timeout: Duration) -> RtkProbe {
    let Some(path) = expand_candidate(path).map(Cow::into_owned) else {
        return RtkProbe::failed(path.to_path_buf(), None, "version probe failed");
    };
    let Some(output) = run_probe(runner, &path, &["--version"], timeout) else {
        return RtkProbe::failed(path, None, "version probe failed");
    };
    let Ok(line) = std::str::from_utf8(&output.stdout) else {
        return RtkProbe::failed(path, None, "version output is not UTF-8");
    };
    let Some(parsed) = parse_version(line).filter(|_| output.status == 0) else {
        return RtkProbe::failed(path, None, "executable identity probe failed");
    };
    let printed = Some(parsed.text.to_owned());
    if parsed.numbers < RTK_MINIMUM_VERSION
        || (parsed.numbers == RTK_MINIMUM_VERSION && parsed.prerelease)
    {
        return RtkProbe::failed(path, printed, "RTK 0.45.0 or newer is required");
    }

    let Some(mut help) = run_probe(runner, &path, &["rewrite", "--help"], timeout) else {
        return RtkProbe::failed(path, printed, "rewrite probe failed");
    };
    help.stdout.append(&mut help.stderr);
    if help.status != 0 || !String::from_utf8_lossy(&help.stdout).contains(REWRITE_CONTRACT_MARKER)
    {
        return RtkProbe::failed(path, printed, "rewrite contract is unavailable");
    }

    let Ok(absolute_path) = resolved_probe_path(&path) else {
        return RtkProbe::failed(path, printed, "executable identity probe failed");
    };
    RtkProbe {
        path: absolute_path,
        version: printed,
        compatible: true,
        error: None,
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct FileSignature {
    index: u64,
    size: u64,
    modified: SystemTime,
}

#[cfg(unix)]
fn file_signature(path: &Path) -> Option<FileSignature> {
    use std::os::unix::fs::MetadataExt;

    let meta = fs::metadata(path).ok()?;
    Some(FileSignature {
        index: meta.ino(),
        size: meta.len(),
        modified: meta.modified().ok()?,
    })
}

#[cfg(windows)]
fn file_signature(path: &Path) -> Option<FileSignature> {
    use std::os::windows::fs::OpenOptionsExt;

    // Query metadata from the same handle used to obtain the index.
    let file = fs::OpenOptions::new().access_mode(0).open(path).ok()?;
    let info = winapi_util::file::information(&file).ok()?;
    let meta = file.metadata().ok()?;
    Some(FileSignature {
        index: info.file_index(),
        size: meta.len(),
        modified: meta.modified().ok()?,
    })
}

type CacheEntries = HashMap<PathBuf, (FileSignature, RtkProbe)>;

#[derive(Default)]
pub struct RtkProbeCache {
    entries: Mutex<CacheEntries>,
}

impl RtkProbeCache {
    fn entries(&self) -> MutexGuard<'_, CacheEntries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn probe(
        &self,
        runner: &impl ProbeRunner,
        candidate: &Path,
        timeout: Duration,
    ) -> RtkProbe {
        let signature = file_signature(candidate);
        {
            let mut entries = self.entries();
            if let Some((saved, probe)) = entries.get(candidate)
                && signature == Some(*saved)
            {
                return probe.clone();
            }
            entries.remove(candidate);
        }

        let probe = probe_rtk(runner, candidate, timeout);
        // A file changed during the subprocess calls has no confirmed cache signature.
        if let Some(signature) = signature
            && probe.compatible
            && file_signature(candidate) == Some(signature)
        {
            self.entries()
                .insert(candidate.to_path_buf(), (signature, probe.clone()));
        }
        probe
    }

    pub fn clear(&self) {
        self.entries().clear();
    }
}

pub fn resolve_rtk(
    cache: &RtkProbeCache,
    runner: &impl ProbeRunner,
    env: &HashMap<OsString, OsString>,
    home: &Path,
    timeout: Duration,
) -> Option<RtkProbe> {
    rtk_candidates(env, home).into_iter().find_map(|candidate| {
        let expanded = expand_candidate(&candidate)?;
        if !expanded.is_file() {
            return None;
        }
        let probe = cache.probe(runner, &expanded, timeout);
        probe.compatible.then_some(probe)
    })
}

fn resolved_probe_path(path: &Path) -> std::io::Result<PathBuf> {
    let resolved = path.canonicalize().or_else(|_| std::path::absolute(path))?;
    #[cfg(windows)]
    let resolved = ordinary_windows_path(path, resolved);
    Ok(resolved)
}

#[cfg(windows)]
fn ordinary_windows_path(original: &Path, resolved: PathBuf) -> PathBuf {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::Prefix;

    if let Some(Component::Prefix(prefix)) = original.components().next()
        && prefix.kind().is_verbatim()
    {
        return resolved;
    }
    let Some(Component::Prefix(prefix)) = resolved.components().next() else {
        return resolved;
    };
    let (strip, replace) = match prefix.kind() {
        Prefix::VerbatimDisk(_) => (r"\\?\", ""),
        Prefix::VerbatimUNC(..) => (r"\\?\UNC\", r"\\"),
        _ => return resolved,
    };
    let spelling: Vec<_> = replace
        .encode_utf16()
        .chain(resolved.as_os_str().encode_wide().skip(strip.len()))
        .collect();
    let ordinary = PathBuf::from(OsString::from_wide(&spelling));
    if ordinary
        .canonicalize()
        .is_ok_and(|checked| checked == resolved)
    {
        ordinary
    } else {
        resolved
    }
}
