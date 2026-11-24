//! Port of Python's `validate_build_root` (`src/gobby/config/agent_build.py:26-48`), with its
//! four messages copied.

#[cfg(unix)]
use super::*;

#[cfg(unix)]
mod unix {
    use super::*;
    use std::fs;
    use std::path::Path;

    /// A canonical temporary directory: macOS temp dirs sit under `/var`, a symlink to
    /// `/private/var`, so the raw path would trip the canonical check.
    fn canonical_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temporary dir");
        let canonical = dir.path().canonicalize().expect("canonical dir");
        (dir, canonical)
    }

    fn text(path: &Path) -> String {
        path.to_str().expect("utf-8 path").to_owned()
    }

    /// Python's `resolve` keeps the given spelling, so on a case-insensitive volume a
    /// case-variant spelling of an existing directory is canonical to Python.
    #[test]
    fn agent_build_accepts_a_case_variant_spelling_like_python() {
        let (_dir, root) = canonical_dir();
        fs::create_dir(root.join("builds")).expect("build root");
        let variant = root.join("BUILDS");
        if variant.exists() {
            assert_eq!(
                validate_build_root(Some(&text(&variant))),
                Ok(Some(variant.clone()))
            );
        }
    }

    #[test]
    fn agent_build_accepts_an_existing_canonical_directory() {
        assert_eq!(AGENT_BUILD_ROOT_KEY, "agent_build.build_root");
        let (_dir, root) = canonical_dir();
        let build = root.join("builds");
        fs::create_dir(&build).expect("build root");
        assert_eq!(
            validate_build_root(Some(&text(&build))),
            Ok(Some(build.clone()))
        );
        assert_eq!(
            validate_build_root(Some(&format!("{}/", text(&build)))),
            Ok(Some(build)),
            "a trailing separator is the same path, as pathlib reads it"
        );
        assert_eq!(
            validate_build_root(None),
            Ok(None),
            "unset uses the Gobby cache"
        );
        assert_eq!(
            validate_build_root(Some("")),
            Ok(None),
            "empty uses the Gobby cache"
        );
    }

    #[test]
    fn agent_build_refuses_a_relative_root() {
        assert_eq!(
            validate_build_root(Some("relative/builds")),
            Err("agent build root must be absolute: relative/builds".to_owned())
        );
    }

    #[test]
    fn agent_build_refuses_a_symlinked_or_unnormalized_root() {
        let (_dir, root) = canonical_dir();
        let real = root.join("real");
        fs::create_dir(&real).expect("real");
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        for value in [
            text(&link),
            text(&link.join("..").join("real")),
            format!("{}/a/..", text(&real)),
        ] {
            assert_eq!(
                validate_build_root(Some(&value)),
                Err(format!(
                    "agent build root must be canonical, with no symlink components: {value}"
                ))
            );
        }
    }

    #[test]
    fn agent_build_refuses_a_missing_root_or_a_file() {
        let (_dir, root) = canonical_dir();
        let file = root.join("file");
        fs::write(&file, "").expect("file");
        for value in [
            text(&root.join("missing")),
            text(&root.join("missing").join("deeper")),
            text(&file),
        ] {
            assert_eq!(
                validate_build_root(Some(&value)),
                Err(format!(
                    "agent build root does not exist or is not a directory: {value}"
                )),
                "a canonical-looking path that does not exist is not called non-canonical"
            );
        }
    }

    #[test]
    fn agent_build_refuses_a_filesystem_root_or_an_account_home() {
        assert_eq!(
            validate_build_root(Some("/")),
            Err("agent build root is too broad: /".to_owned())
        );
        let (_dir, root) = canonical_dir();
        assert_eq!(
            validate_against(Some(&text(&root)), &[Some(root.clone()), None]),
            Err(format!("agent build root is too broad: {}", text(&root)))
        );
        assert_eq!(
            validate_against(Some(&text(&root)), &[None, Some(root.join("other"))]),
            Ok(Some(root.clone()))
        );
        if let Some(home) =
            account_home().filter(|home| home.canonicalize().ok().as_ref() == Some(home))
        {
            assert_eq!(
                validate_build_root(Some(&text(&home))),
                Err(format!("agent build root is too broad: {}", text(&home))),
                "the passwd home is refused whatever $HOME says"
            );
        }
    }
}
