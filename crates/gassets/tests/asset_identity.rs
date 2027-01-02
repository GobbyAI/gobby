use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use gobby_assets::AssetTree;

#[path = "../build_support.rs"]
mod build_support;

const ASSET_ROOT: &str = "assets/shared";
const NESTED_FILE: &str = "assets/shared/group/nested/data.bin";
const NESTED_BYTES: &[u8] = b"\x00\xff\n";

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .expect("start fixture Git");
    assert!(
        output.status.success(),
        "fixture Git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(root: &Path, path: &str, bytes: &[u8]) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().expect("fixture path parent")).expect("create parent");
    fs::write(path, bytes).expect("write fixture");
}

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("create isolated fixture");
    git(root.path(), &["init", "--quiet"]);
    write(root.path(), ".gitignore", b"*.ignored\n");
    write(root.path(), NESTED_FILE, NESTED_BYTES);
    git(root.path(), &["add", "--", ".gitignore", NESTED_FILE]);
    root
}

fn build_asset_fixture(root: &Path) -> String {
    let output = Command::new(env!("CARGO"))
        .args([
            "build",
            "--offline",
            "--verbose",
            "--color=never",
            "--manifest-path=crates/gassets/Cargo.toml",
            "--target-dir=target",
        ])
        .env("GIT_CONFIG_GLOBAL", root.join("global-gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(root)
        .output()
        .expect("run Cargo for the asset fixture");
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "asset fixture build: {diagnostics}"
    );
    diagnostics.into_owned()
}

fn bundled_fixture_paths(root: &Path) -> String {
    let binary = format!("asset-build-fixture{}", std::env::consts::EXE_SUFFIX);
    let output = Command::new(root.join("target/debug").join(binary))
        .output()
        .expect("run the built asset fixture");
    assert!(output.status.success());
    String::from_utf8(output.stdout).expect("decode asset paths")
}

#[test]
fn optional_ignore_inputs_keep_the_asset_build_fresh() {
    let fixture = tempfile::tempdir().expect("create isolated asset checkout");
    let root = fixture.path();
    git(root, &["init", "--quiet", "--template="]);
    git(root, &["config", "core.excludesFile", "external-ignore"]);
    write(root, "global-gitconfig", b"");
    write(root, ".gitignore", b"/target/\n");
    write(
        root,
        "crates/gassets/Cargo.toml",
        b"[package]\nname = \"asset-build-fixture\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    );
    write(
        root,
        "crates/gassets/build.rs",
        include_bytes!("../build.rs"),
    );
    write(
        root,
        "crates/gassets/build_support.rs",
        include_bytes!("../build_support.rs"),
    );
    write(
        root,
        "crates/gassets/src/main.rs",
        br#"fn main() {
    let assets: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/assets.rs"));
    for (key, _) in assets {
        println!("{key}");
    }
}
"#,
    );
    let tracked = "src/gobby/install/shared/tracked.txt";
    let claude = "src/gobby/install/claude/fixture.txt";
    let droid = "src/gobby/install/droid/fixture.txt";
    write(root, tracked, b"tracked");
    write(root, claude, b"fixture");
    write(root, droid, b"fixture");
    write(root, "src/gobby/install/shared/local.txt", b"local");
    write(root, "src/gobby/install/shared/external.txt", b"external");
    git(root, &["add", "--", ".gitignore", tracked, claude, droid]);

    build_asset_fixture(root);
    let all_paths = "external.txt\nlocal.txt\ntracked.txt\n";
    assert_eq!(bundled_fixture_paths(root), all_paths);
    let second = build_asset_fixture(root);
    assert!(second.contains("Fresh asset-build-fixture "), "{second}");

    // A new external ignore file was outside the previous Cargo watch set.
    write(root, "external-ignore", b"external.txt\n");
    let after_external_create = build_asset_fixture(root);
    assert!(
        after_external_create.contains("Fresh asset-build-fixture "),
        "{after_external_create}"
    );
    assert_eq!(bundled_fixture_paths(root), all_paths);

    // The existing root ignore file is watched. Its edit also picks up the
    // newly created external ignore file on the same rebuild.
    write(root, ".gitignore", b"/target/\nlocal.txt\n");
    build_asset_fixture(root);
    assert_eq!(bundled_fixture_paths(root), "tracked.txt\n");
}

fn asset_bytes(workspace: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let members = build_support::asset_members(workspace, Path::new(ASSET_ROOT))
        .expect("enumerate release assets");
    members
        .into_iter()
        .map(|relative| {
            let bytes = fs::read(workspace.join(ASSET_ROOT).join(&relative))
                .expect("read selected fixture asset");
            (relative, bytes)
        })
        .collect()
}

#[test]
fn ignored_assets_do_not_change_embedded_keys_or_bytes() {
    let clean = fixture();
    let dirty = fixture();
    write(
        dirty.path(),
        "assets/shared/group/nested/local.ignored",
        b"local fixture bytes",
    );

    let expected = vec![(
        PathBuf::from("group/nested/data.bin"),
        NESTED_BYTES.to_vec(),
    )];
    assert_eq!(asset_bytes(clean.path()), expected);
    assert_eq!(asset_bytes(dirty.path()), expected);
}

#[test]
fn asset_members_follow_tracked_and_visible_untracked_files() {
    let root = fixture();
    write(root.path(), "assets/shared/second.txt", b"tracked");
    git(root.path(), &["add", "--", "assets/shared/second.txt"]);
    write(root.path(), "assets/shared/third.txt", b"untracked");
    write(root.path(), "outside.txt", b"outside embedded input");
    fs::remove_file(root.path().join(NESTED_FILE)).expect("remove tracked fixture asset");

    assert_eq!(
        asset_bytes(root.path()),
        vec![
            (PathBuf::from("second.txt"), b"tracked".to_vec()),
            (PathBuf::from("third.txt"), b"untracked".to_vec()),
        ]
    );
}

#[test]
fn exact_and_directory_reads_preserve_binary_and_version_bytes() {
    const VERSIONED: &[u8] = b"---\nversion: \"2.1.0\"\n---\nA synthetic prompt\n";
    let tree = AssetTree::new(&[
        ("group/nested/data.bin", NESTED_BYTES),
        ("group/versioned.md", VERSIONED),
        ("group2/other.md", b"another group"),
    ]);

    assert_eq!(tree.get("group/nested/data.bin"), Some(NESTED_BYTES));
    assert_eq!(tree.get("group/versioned.md"), Some(VERSIONED));
    assert_eq!(tree.get("group/versioned"), None);
    assert_eq!(
        tree.under("group").collect::<Vec<_>>(),
        [
            ("group/nested/data.bin", NESTED_BYTES),
            ("group/versioned.md", VERSIONED),
        ]
    );
    assert!(tree.under("missing").next().is_none());
}

#[test]
fn asset_members_equal_the_release_identity_git_selector() {
    let root = fixture();
    write(root.path(), "assets/shared/published.md", b"untracked");
    write(root.path(), "assets/shared/local.ignored", b"ignored");
    let output = Command::new("git")
        .current_dir(root.path())
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            ":(literal)assets/shared",
        ])
        .output()
        .expect("run release identity selector");
    assert!(output.status.success());
    let mut expected: Vec<_> = std::str::from_utf8(&output.stdout)
        .expect("UTF-8 fixture keys")
        .split_terminator('\0')
        .map(Path::new)
        .filter(|path| root.path().join(path).is_file())
        .map(|path| {
            path.strip_prefix(ASSET_ROOT)
                .expect("asset prefix")
                .to_owned()
        })
        .collect();
    expected.sort_unstable();
    expected.dedup();

    assert_eq!(
        build_support::asset_members(root.path(), Path::new(ASSET_ROOT))
            .expect("read asset membership"),
        expected
    );
}

#[test]
fn manifest_rejects_an_ignored_candidate_and_accepts_a_selected_candidate() {
    let root = fixture();
    write(root.path(), "assets/shared/local.ignored", b"ignored");
    let members = build_support::asset_members(root.path(), Path::new(ASSET_ROOT))
        .expect("read asset membership");

    assert!(build_support::require_manifest_member(&members, Path::new("local.ignored")).is_err());
    assert!(
        build_support::require_manifest_member(&members, Path::new("group/nested/data.bin"))
            .is_ok()
    );
}

#[cfg(unix)]
#[test]
fn refuses_a_selected_symlink_that_escapes_the_bundle() {
    use std::os::unix::fs::symlink;

    for outside_is_directory in [false, true] {
        let root = fixture();
        let target = if outside_is_directory {
            fs::create_dir(root.path().join("outside-dir")).expect("create outside directory");
            root.path().join("outside-dir")
        } else {
            write(root.path(), "outside.txt", b"outside");
            root.path().join("outside.txt")
        };
        symlink(target, root.path().join("assets/shared/escape")).expect("make fixture link");
        git(root.path(), &["add", "--", "assets/shared/escape"]);

        assert!(build_support::asset_members(root.path(), Path::new(ASSET_ROOT)).is_err());
    }
}

#[test]
fn refuses_gitless_input_and_empty_asset_membership() {
    let workspace = tempfile::tempdir().expect("create isolated workspace");
    write(
        workspace.path(),
        "assets/shared/existing.ignored",
        b"fixture",
    );
    assert!(build_support::asset_members(workspace.path(), Path::new(ASSET_ROOT)).is_err());

    git(workspace.path(), &["init", "--quiet"]);
    write(workspace.path(), ".gitignore", b"*.ignored\n");
    assert!(build_support::asset_members(workspace.path(), Path::new(ASSET_ROOT)).is_err());
}
