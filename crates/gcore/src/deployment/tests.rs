//! Golden values from Python's derivation (`src/gobby/deployment.py:10-30`), computed in this
//! worktree at red-commit time with:
//!
//! ```text
//! uv run --no-sync python -c 'from pathlib import Path; from gobby.deployment import \
//!   deployment_token as t, deployment_advisory_key as k; [print(p, t(Path(p)), \
//!   k("agent-terminal-transition", token=t(Path(p))), k("gobby-hub-lease", token=t(Path(p)))) \
//!   for p in ("/nonexistent-gobby-golden/home/.gobby", "/nonexistent-gobby-golden/a/../b", "/")]; \
//!   print(k("agent-terminal-transition", token="deadbeefdeadbeef"), k("x", token="ffffffffffffffff"))'
//! ```
//!
//! which printed:
//!
//! ```text
//! /nonexistent-gobby-golden/home/.gobby 2e8efb46846b625b 5098617864294189789 -2094464043026872280
//! /nonexistent-gobby-golden/a/../b 1bf17e883d885502 2061694250007543291 -5033091312687934078
//! / 8a5edab282632443 6843201192993385812 -5746757763061216102
//! 6465208595478596185 5922643345840757571
//! ```

use super::*;

#[test]
fn deployment_advisory_keys_match_python_for_fixed_tokens() {
    assert_eq!(TERMINAL_FENCE_PURPOSE, "agent-terminal-transition");
    assert_eq!(
        deployment_advisory_key("agent-terminal-transition", "deadbeefdeadbeef"),
        6_465_208_595_478_596_185
    );
    assert_eq!(
        terminal_fence_key("deadbeefdeadbeef"),
        6_465_208_595_478_596_185
    );
    assert_eq!(
        deployment_advisory_key("x", "ffffffffffffffff"),
        5_922_643_345_840_757_571
    );
}

#[test]
fn deployment_hub_application_prefix_names_the_token() {
    assert_eq!(
        hub_application_prefix("2e8efb46846b625b"),
        "gobby-hub-2e8efb46846b625b-"
    );
}

#[cfg(unix)]
mod unix {
    use super::*;

    /// (home, token, terminal fence key, `gobby-hub-lease` key), from the module comment.
    const GOLDENS: [(&str, &str, i64, i64); 3] = [
        (
            "/nonexistent-gobby-golden/home/.gobby",
            "2e8efb46846b625b",
            5_098_617_864_294_189_789,
            -2_094_464_043_026_872_280,
        ),
        (
            "/nonexistent-gobby-golden/a/../b",
            "1bf17e883d885502",
            2_061_694_250_007_543_291,
            -5_033_091_312_687_934_078,
        ),
        (
            "/",
            "8a5edab282632443",
            6_843_201_192_993_385_812,
            -5_746_757_763_061_216_102,
        ),
    ];

    #[test]
    fn deployment_token_and_keys_match_python_goldens() {
        for (home, token, fence, lease) in GOLDENS {
            let derived = deployment_token(Path::new(home));
            assert_eq!(derived, token, "token for {home}");
            assert_eq!(terminal_fence_key(&derived), fence, "fence key for {home}");
            assert_eq!(deployment_advisory_key("gobby-hub-lease", &derived), lease);
        }
    }

    #[test]
    fn deployment_token_resolves_symlinks_like_python() {
        let root = tempfile::tempdir().expect("temporary root");
        let real = root.path().join("real");
        std::fs::create_dir(&real).expect("real home");
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let canonical = real.canonicalize().expect("canonical home");

        let expected = token_of(&canonical);
        assert_eq!(expected.len(), 16);
        assert_eq!(deployment_token(&real), expected);
        assert_eq!(
            deployment_token(&link),
            expected,
            "a symlinked home names its target"
        );
        assert_eq!(
            deployment_token(&link.join("missing").join("..")),
            expected,
            "`..` after a symlink pops the resolved target, as realpath does"
        );
        assert_eq!(
            deployment_token(&link.join("child")),
            token_of(&canonical.join("child")),
            "a missing tail stays lexical under the resolved prefix"
        );
    }

    /// The token of an already-resolved path, the way Python hashes `str(root)`.
    fn token_of(resolved: &Path) -> String {
        use sha2::{Digest as _, Sha256};
        let digest = Sha256::digest(resolved.to_str().expect("utf-8 path").as_bytes());
        digest
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}
