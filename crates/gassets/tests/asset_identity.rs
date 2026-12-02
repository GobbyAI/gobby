use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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
