//! The hub process's `HubPathFacts` on POSIX, as CPython 3.14.3 derives each one.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use gobby_core::workflow_export::python_gobby_home;
use gobby_runtime::pystr::nfc;
use gobby_workflows::condition::helpers::read_path_patterns::HostEnvironment;

use super::HubPathFacts;

impl HubPathFacts {
    /// The hub process's facts. `None` where Python's `Path.home()`, `os.getcwd()` or
    /// `tempfile.gettempdir()` would raise.
    pub fn from_process() -> Option<Self> {
        let cwd = std::env::current_dir().ok()?;
        facts(
            &|name| std::env::var_os(name),
            cwd,
            HostEnvironment::from_process(),
        )
    }
}

/// The facts over an environment lookup. `Path.home()` reads the process's `HOME` or
/// passwd entry through `python_gobby_home`, which unconfigured is `Path.home() / ".gobby"`.
fn facts(
    var: &dyn Fn(&str) -> Option<OsString>,
    cwd: PathBuf,
    environment: HostEnvironment,
) -> Option<HubPathFacts> {
    let home = pure_path(python_gobby_home(None).ok()?.parent()?.as_os_str());
    let gobby_home = pure_path(
        python_gobby_home(var("GOBBY_HOME").as_deref())
            .ok()?
            .as_os_str(),
    );
    // `claude_config_home()`: a value set to empty is still set.
    let claude_config_home = match var("CLAUDE_CONFIG_DIR") {
        Some(configured) => pure_path(&nfc_os(&configured)),
        None => home.join(".claude"),
    };
    let temp_dir = temp_dir(var, &cwd)?;
    Some(HubPathFacts {
        home,
        gobby_home,
        claude_config_home,
        temp_dir,
        cwd,
        environment,
    })
}

/// `unicodedata.normalize("NFC", ...)` over a value Python decodes with surrogateescape: an
/// undecodable byte is a starter that composes with nothing, so each valid run normalizes
/// alone.
fn nfc_os(value: &OsStr) -> OsString {
    let mut out = Vec::with_capacity(value.len());
    for chunk in value.as_bytes().utf8_chunks() {
        out.extend_from_slice(nfc(chunk.valid()).as_bytes());
        out.extend_from_slice(chunk.invalid());
    }
    OsString::from_vec(out)
}

/// `str(PurePosixPath(path))`, with Python's `.` as the empty path so a join reads as
/// pathlib's does.
fn pure_path(path: &OsStr) -> PathBuf {
    let (initial, parts) = posix_parts(path.as_bytes());
    join_parts(initial, &parts)
}

/// A POSIX path's leading slashes as Python keeps them (exactly two stay two), and its
/// parts with `.` and empty parts dropped.
fn posix_parts(path: &[u8]) -> (&'static [u8], Vec<&[u8]>) {
    let initial: &'static [u8] = match path.iter().take_while(|byte| **byte == b'/').count() {
        0 => b"",
        2 => b"//",
        _ => b"/",
    };
    let parts = path
        .split(|byte| *byte == b'/')
        .filter(|part| !matches!(*part, b"" | b"."))
        .collect();
    (initial, parts)
}

fn join_parts(initial: &[u8], parts: &[&[u8]]) -> PathBuf {
    let mut out = initial.to_vec();
    out.extend_from_slice(&parts.join(&b'/'));
    PathBuf::from(OsString::from_vec(out))
}

/// `posixpath.abspath`: `normpath(join(os.getcwd(), path))`.
fn abspath(path: &OsStr, cwd: &Path) -> PathBuf {
    let path = path.as_bytes();
    let mut joined = Vec::new();
    if !path.starts_with(b"/") {
        joined.extend_from_slice(cwd.as_os_str().as_bytes());
        if !joined.is_empty() && !joined.ends_with(b"/") {
            joined.push(b'/');
        }
    }
    joined.extend_from_slice(path);
    let (initial, parts) = posix_parts(&joined);
    let mut folded: Vec<&[u8]> = Vec::new();
    for part in parts {
        match part {
            b".." if folded.last().is_some_and(|last| *last != b"..") => {
                folded.pop();
            }
            b".." if !initial.is_empty() => {}
            _ => folded.push(part),
        }
    }
    join_parts(initial, &folded)
}

/// `tempfile.gettempdir()` (CPython 3.14.3 `_candidate_tempdir_list` and
/// `_get_default_tempdir`): the first usable candidate, made absolute unless it is exactly
/// `os.curdir`, which is probed relative to `cwd` and returned as given.
fn temp_dir(var: &dyn Fn(&str) -> Option<OsString>, cwd: &Path) -> Option<PathBuf> {
    ["TMPDIR", "TEMP", "TMP"]
        .into_iter()
        .filter_map(var)
        .filter(|dirname| !dirname.is_empty())
        .chain(["/tmp", "/var/tmp", "/usr/tmp"].map(OsString::from))
        .chain(std::iter::once(cwd.as_os_str().to_owned()))
        .map(|dir| {
            if dir == "." {
                PathBuf::from(dir)
            } else {
                abspath(&dir, cwd)
            }
        })
        .find(|dir| usable(&cwd.join(dir)))
}

/// `_RandomNameSequence`'s alphabet.
const NAME_CHARACTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";

/// Whether a file can be created, written and removed in `dir`: up to 100 fresh names, any
/// refusal but an existing name ending the directory's turn.
fn usable(dir: &Path) -> bool {
    use rand::Rng as _;
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut rng = rand::thread_rng();
    for _ in 0..100 {
        let name: String = (0..8)
            .map(|_| char::from(NAME_CHARACTERS[rng.gen_range(0..NAME_CHARACTERS.len())]))
            .collect();
        let path = dir.join(name);
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path);
        match opened {
            Ok(mut file) => {
                let wrote = file.write(b"blat");
                drop(file);
                return std::fs::remove_file(&path).is_ok() && wrote.is_ok();
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};

    use gobby_core::workflow_export::python_gobby_home;
    use gobby_workflows::condition::helpers::read_path_patterns::HostEnvironment;

    use super::{abspath, facts, nfc_os, pure_path, temp_dir};

    fn os(bytes: &[u8]) -> &OsStr {
        OsStr::from_bytes(bytes)
    }

    /// An environment holding exactly `vars`.
    fn lookup(vars: Vec<(&'static str, OsString)>) -> impl Fn(&str) -> Option<OsString> {
        move |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn abspath_matches_posixpath() {
        // `posixpath.normpath(posixpath.join(b"/c/d", path))` under CPython 3.14.3.
        let cwd = Path::new("/c/d");
        for (path, expected) in [
            (&b"a/../b"[..], &b"/c/d/b"[..]),
            (b"/x/", b"/x"),
            (b"//x/./y/", b"//x/y"),
            (b"///x", b"/x"),
            (b"/..", b"/"),
            (b"../../../a", b"/a"),
            (b".", b"/c/d"),
            (b"/x/\xff/../y", b"/x/y"),
            (b"/x/\xff", b"/x/\xff"),
        ] {
            assert_eq!(
                abspath(os(path), cwd).as_os_str().as_bytes(),
                expected,
                "{:?}",
                os(path)
            );
        }
    }

    #[test]
    fn pure_path_matches_pathlib() {
        // `str(PurePosixPath(path))` under CPython 3.14.3, its `.` read as empty.
        for (path, expected) in [
            ("/a//b/", "/a/b"),
            ("a/./b", "a/b"),
            ("a/../b", "a/../b"),
            ("//a", "//a"),
            ("///a", "/a"),
            ("", ""),
            (".", ""),
        ] {
            assert_eq!(
                pure_path(OsStr::new(path)).as_os_str(),
                expected,
                "{path:?}"
            );
        }
        assert_eq!(
            pure_path(OsStr::new("")).join("projects"),
            Path::new("projects"),
            "str(PurePosixPath('') / 'projects')"
        );
    }

    #[test]
    fn nfc_os_normalizes_each_decodable_run() {
        // `os.fsencode(unicodedata.normalize("NFC", os.fsdecode(value)))`.
        for (value, expected) in [
            (&b"cafe\xcc\x81"[..], &b"caf\xc3\xa9"[..]),
            (b"e\xff\xcc\x81", b"e\xff\xcc\x81"),
            (b"\xffe\xcc\x81", b"\xff\xc3\xa9"),
        ] {
            assert_eq!(nfc_os(os(value)).as_bytes(), expected, "{:?}", os(value));
        }
    }

    #[test]
    fn temp_dir_takes_the_first_usable_candidate() -> std::io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let base = std::fs::canonicalize(scratch.path())?;
        let missing = base.join("missing");
        let file = base.join("file");
        std::fs::write(&file, b"")?;
        let usable = base.join("usable");
        std::fs::create_dir(&usable)?;
        let other = base.join("other");
        std::fs::create_dir(&other)?;
        let link = base.join("link");
        std::os::unix::fs::symlink(&usable, &link)?;
        let mut with_slash = usable.clone().into_os_string();
        with_slash.push("/");

        let env = lookup(vec![
            ("TMPDIR", missing.into_os_string()),
            ("TEMP", file.into_os_string()),
            ("TMP", with_slash),
        ]);
        assert_eq!(
            temp_dir(&env, &other),
            Some(usable.clone()),
            "an unusable candidate falls through; the trailing slash is dropped"
        );
        let env = lookup(vec![
            ("TMPDIR", OsString::new()),
            ("TEMP", usable.clone().into_os_string()),
        ]);
        assert_eq!(
            temp_dir(&env, &other),
            Some(usable.clone()),
            "an empty TMPDIR is skipped, not made the cwd"
        );
        let env = lookup(vec![
            ("TMPDIR", OsString::from("usable/../other")),
            ("TEMP", usable.clone().into_os_string()),
        ]);
        assert_eq!(
            temp_dir(&env, &base),
            Some(other.clone()),
            "a relative candidate is made absolute against the cwd"
        );
        let env = lookup(vec![("TMPDIR", link.clone().into_os_string())]);
        assert_eq!(
            temp_dir(&env, &other),
            Some(link),
            "abspath resolves no link"
        );
        assert_eq!(
            temp_dir(&lookup(Vec::new()), &other),
            Some(PathBuf::from("/tmp")),
            "with nothing set, /tmp"
        );
        Ok(())
    }

    #[test]
    fn temp_dir_keeps_a_literal_curdir() -> std::io::Result<()> {
        // `_get_default_tempdir` skips `abspath` for a candidate equal to `os.curdir`
        // (CPython 3.14.3 Lib/tempfile.py:180-196).
        let scratch = tempfile::tempdir()?;
        let cwd = std::fs::canonicalize(scratch.path())?;
        let env = lookup(vec![("TMPDIR", OsString::from("."))]);
        assert_eq!(
            temp_dir(&env, &cwd).as_deref().map(Path::as_os_str),
            Some(OsStr::new(".")),
            "TMPDIR='.' is returned as '.'"
        );
        Ok(())
    }

    #[test]
    fn facts_follow_python() -> std::io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let base = std::fs::canonicalize(scratch.path())?;
        let process_home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .expect("the test runs with HOME set");
        let home: PathBuf = Path::new(&process_home).components().collect();
        let environment = HostEnvironment::new([]);

        let env = lookup(vec![
            ("TMPDIR", base.clone().into_os_string()),
            ("GOBBY_HOME", OsString::from("~/g")),
            ("CLAUDE_CONFIG_DIR", OsString::new()),
        ]);
        let set = facts(&env, base.clone(), environment.clone()).expect("facts");
        assert_eq!(set.home, home, "Path.home()");
        assert_eq!(set.gobby_home, home.join("g"), "Path('~/g').expanduser()");
        assert_eq!(
            set.claude_config_home.join("projects"),
            Path::new("projects"),
            "CLAUDE_CONFIG_DIR set to empty is Path('')"
        );
        assert_eq!(set.temp_dir, base, "tempfile.gettempdir()");
        assert_eq!(set.cwd, base, "os.getcwd()");
        assert_eq!(set.environment, environment, "the given environment");

        let env = lookup(vec![
            ("TMPDIR", base.clone().into_os_string()),
            ("GOBBY_HOME", OsString::from("  ")),
            ("CLAUDE_CONFIG_DIR", OsString::from("/a//cafe\u{301}/")),
        ]);
        let set = facts(&env, base.clone(), environment.clone()).expect("facts");
        assert_eq!(set.gobby_home, home.join(".gobby"), "a blank GOBBY_HOME");
        assert_eq!(
            python_gobby_home(None).ok().as_deref(),
            Some(home.join(".gobby").as_path()),
            "get_gobby_home() unset"
        );
        assert_eq!(
            set.claude_config_home.as_os_str(),
            "/a/caf\u{e9}",
            "Path(unicodedata.normalize('NFC', CLAUDE_CONFIG_DIR))"
        );

        let env = lookup(vec![("TMPDIR", base.clone().into_os_string())]);
        let set = facts(&env, base, environment).expect("facts");
        assert_eq!(
            set.claude_config_home,
            home.join(".claude"),
            "unset is Path.home() / '.claude'"
        );
        Ok(())
    }
}
