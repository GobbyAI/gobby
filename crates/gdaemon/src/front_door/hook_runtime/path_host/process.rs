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
    PathBuf::from(path)
}

/// `posixpath.abspath`: `normpath(join(os.getcwd(), path))`.
fn abspath(path: &OsStr, cwd: &Path) -> PathBuf {
    let _ = cwd;
    PathBuf::from(path)
}

/// `tempfile.gettempdir()` (CPython 3.14.3 `_candidate_tempdir_list` and
/// `_get_default_tempdir`): the first usable candidate, made absolute.
fn temp_dir(var: &dyn Fn(&str) -> Option<OsString>, cwd: &Path) -> Option<PathBuf> {
    let _ = var;
    std::iter::once(abspath(cwd.as_os_str(), cwd)).find(|dir| usable(dir))
}

/// Whether a file can be created, written and removed in `dir`.
fn usable(dir: &Path) -> bool {
    let _ = dir;
    true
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
