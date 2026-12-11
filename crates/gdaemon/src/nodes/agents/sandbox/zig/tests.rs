//! Replays `tests/agents/test_sandbox_zig_packages.py`, plus the D125 member refusals of the
//! in-crate tarball reader. Archives are built here from ustar headers and gzip.

use super::super::zig_tar::{ZigTarError, extract_tar_gz};
use super::{ZIG_PACKAGES, materialize_zig_packages, prepare_zig_system_dir};
use flate2::{Compression, write::GzEncoder};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

const PKGID: &str = "libxev-0.0.0-86vtcXXXX";
const MISSING: &str = "vaxis-0.6.0-BWNVXXXX";
const REFRESH: &str = "refresh it with scripts/build_vendored_libghostty_vt.sh";

fn extracted_package(parent: &Path, marker: &str) -> PathBuf {
    let package = parent.join(PKGID);
    fs::create_dir_all(package.join("src")).unwrap();
    fs::write(package.join("src").join("marker.txt"), marker).unwrap();
    package
}

fn vendored(checkout: &Path) -> PathBuf {
    let vendored = checkout
        .join("crates")
        .join("gterminal")
        .join("vendor")
        .join("libghostty-vt");
    fs::create_dir_all(&vendored).unwrap();
    vendored
}

fn materialize(
    source: &Path,
    cache: &Path,
    vendored_zig_pkg: Option<&Path>,
    manifest: Option<&Path>,
) -> (bool, Vec<String>) {
    let mut reports = Vec::new();
    let complete =
        materialize_zig_packages(source, cache, vendored_zig_pkg, manifest, &mut |line| {
            reports.push(line)
        })
        .unwrap();
    (complete, reports)
}

/// One ustar header block. `name` over 100 bytes is split at a slash into the prefix field.
fn header(name: &str, typeflag: u8, size: usize, linkname: &str) -> [u8; 512] {
    let mut block = [0u8; 512];
    let (prefix, base) = match name.len() > 100 {
        true => name.rsplit_once('/').unwrap(),
        false => ("", name),
    };
    block[..base.len()].copy_from_slice(base.as_bytes());
    block[100..108].copy_from_slice(b"0000644\0");
    block[108..116].copy_from_slice(b"0000000\0");
    block[116..124].copy_from_slice(b"0000000\0");
    block[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    block[136..148].copy_from_slice(b"00000000000\0");
    block[156] = typeflag;
    block[157..157 + linkname.len()].copy_from_slice(linkname.as_bytes());
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    block[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    seal(&mut block);
    block
}

/// Writes the header checksum, the checksum field counted as spaces.
fn seal(block: &mut [u8; 512]) {
    block[148..156].copy_from_slice(b"        ");
    let sum: u32 = block.iter().map(|byte| u32::from(*byte)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}

fn padded(data: &[u8]) -> Vec<u8> {
    let mut out = data.to_vec();
    out.resize(data.len().div_ceil(512) * 512, 0);
    out
}

enum Member<'a> {
    File(&'a str, &'a [u8]),
    LongFile(&'a str, &'a [u8]),
    PaxFile(&'a str, &'a [u8]),
    Raw(&'a str, u8, &'a str),
    Header(&'a [u8; 512]),
}

fn tarball(path: &Path, members: &[Member<'_>]) {
    let mut tar = Vec::new();
    for member in members {
        match member {
            Member::File(name, data) => {
                tar.extend(header(name, b'0', data.len(), ""));
                tar.extend(padded(data));
            }
            Member::LongFile(name, data) => {
                let mut long = name.as_bytes().to_vec();
                long.push(0);
                tar.extend(header("././@LongLink", b'L', long.len(), ""));
                tar.extend(padded(&long));
                tar.extend(header(&name[..90], b'0', data.len(), ""));
                tar.extend(padded(data));
            }
            Member::PaxFile(name, data) => {
                let body = format!(" path={name}\n");
                let mut len = body.len() + 1;
                while len.to_string().len() + body.len() != len {
                    len += 1;
                }
                let record = format!("{len}{body}");
                tar.extend(header("PaxHeaders/pax", b'x', record.len(), ""));
                tar.extend(padded(record.as_bytes()));
                tar.extend(header(&name[..90], b'0', data.len(), ""));
                tar.extend(padded(data));
            }
            Member::Raw(name, typeflag, linkname) => {
                tar.extend(header(name, *typeflag, 0, linkname))
            }
            Member::Header(block) => tar.extend(*block),
        }
    }
    tar.extend([0u8; 1024]);
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&tar).unwrap();
    fs::write(path, gz.finish().unwrap()).unwrap();
}

#[test]
fn mirror_links_extracted_packages_as_real_dirs() {
    let tmp = TempDir::new().unwrap();
    let machine = tmp.path().join("machine");
    let source = extracted_package(&machine, "machine-payload");
    let cache = tmp.path().join("cache");

    let (complete, reports) = materialize(&machine, &cache, None, None);

    let package = cache.join(ZIG_PACKAGES).join(PKGID);
    assert!(complete);
    assert_eq!(reports, Vec::<String>::new());
    assert!(
        !package.symlink_metadata().unwrap().is_symlink(),
        "the root is a real directory"
    );
    assert_eq!(
        fs::read_link(package.join("src")).unwrap(),
        source.join("src")
    );
    assert_eq!(
        fs::read_to_string(package.join("src").join("marker.txt")).unwrap(),
        "machine-payload"
    );
}

#[test]
fn mirror_prefers_vendored_extraction() {
    let tmp = TempDir::new().unwrap();
    let machine = tmp.path().join("machine");
    fs::create_dir_all(&machine).unwrap();
    fs::write(
        machine.join(format!("{PKGID}.tar.gz")),
        b"not read: the vendored copy is reused",
    )
    .unwrap();
    let zig_pkg = tmp.path().join("main").join("zig-pkg");
    let vendored_copy = extracted_package(&zig_pkg, "vendored-payload");
    let cache = tmp.path().join("cache");

    let (complete, reports) = materialize(&machine, &cache, Some(&zig_pkg), None);

    assert!(complete, "{reports:?}");
    let package = cache.join(ZIG_PACKAGES).join(PKGID);
    assert_eq!(
        fs::read_link(package.join("src")).unwrap(),
        vendored_copy.join("src")
    );
}

#[test]
fn mirror_extracts_ustar_prefix_gnu_long_names_and_pax_paths() {
    let tmp = TempDir::new().unwrap();
    let machine = tmp.path().join("machine");
    fs::create_dir_all(&machine).unwrap();
    let deep = format!("{PKGID}/{}/deep.zig", "d".repeat(120));
    let long = format!("{PKGID}/{0}/{0}/long.zig", "l".repeat(130));
    let pax = format!("{PKGID}/{}/pax.zig", "x".repeat(200));
    tarball(
        &machine.join(format!("{PKGID}.tar.gz")),
        &[
            Member::File(&format!("{PKGID}/build.zig"), b"pub fn build() void {}\n"),
            Member::File(&deep, b"deep"),
            Member::LongFile(&long, b"long"),
            Member::PaxFile(&pax, b"pax"),
        ],
    );
    let cache = tmp.path().join("cache");

    let (complete, reports) = materialize(&machine, &cache, None, None);

    assert!(complete, "{reports:?}");
    let packages = cache.join(ZIG_PACKAGES);
    assert_eq!(
        fs::read_to_string(packages.join(format!("{PKGID}/build.zig"))).unwrap(),
        "pub fn build() void {}\n"
    );
    assert_eq!(fs::read_to_string(packages.join(&deep)).unwrap(), "deep");
    assert_eq!(fs::read_to_string(packages.join(&long)).unwrap(), "long");
    assert_eq!(fs::read_to_string(packages.join(&pax)).unwrap(), "pax");
    let leftovers: Vec<String> = fs::read_dir(&cache)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(leftovers, [ZIG_PACKAGES], "staging is removed");
}

/// Mirrors one package holding a good file and `member`, which must be refused.
/// `member` receives an absolute path that lies outside the cache.
fn assert_member_refused(id: &str, member: impl for<'a> FnOnce(&'a str) -> Member<'a>) {
    let tmp = TempDir::new().unwrap();
    let machine = tmp.path().join("machine");
    fs::create_dir_all(&machine).unwrap();
    let absolute = tmp
        .path()
        .join("escaped.zig")
        .to_string_lossy()
        .into_owned();
    let build = format!("{id}/build.zig");
    tarball(
        &machine.join(format!("{id}.tar.gz")),
        &[Member::File(&build, b"ok"), member(&absolute)],
    );
    let cache = tmp.path().join("cache");

    let (complete, reports) = materialize(&machine, &cache, None, None);

    assert!(
        !complete,
        "{id}: a refused member leaves the mirror incomplete"
    );
    assert_eq!(reports.len(), 1, "{id}: {reports:?}");
    assert!(
        reports[0].starts_with(&format!("zig package {id} could not be materialized: ")),
        "{id}: {reports:?}"
    );
    assert!(
        !cache.join(ZIG_PACKAGES).join(id).exists(),
        "{id}: no partial package"
    );
    assert!(
        !tmp.path().join("escaped.zig").exists(),
        "{id}: nothing escapes"
    );
}

#[test]
fn mirror_refuses_absolute_member() {
    assert_member_refused("absolute", |absolute| Member::File(absolute, b"x"));
}

#[test]
fn mirror_refuses_dotdot_member() {
    assert_member_refused("dotdot", |_| Member::File("pkg/../../escaped.zig", b"x"));
}

#[test]
fn mirror_refuses_escaping_symlink() {
    assert_member_refused("symlink", |_| {
        Member::Raw("pkg/link", b'2', "../../outside")
    });
}

#[test]
fn mirror_refuses_contained_symlink() {
    assert_member_refused("contained-symlink", |_| {
        Member::Raw("pkg/link", b'2', "build.zig")
    });
}

#[test]
fn mirror_refuses_hardlink() {
    assert_member_refused("hardlink", |_| {
        Member::Raw("pkg/hard", b'1', "pkg/build.zig")
    });
}

#[test]
fn mirror_refuses_chardev() {
    assert_member_refused("chardev", |_| Member::Raw("pkg/dev", b'3', ""));
}

#[test]
fn mirror_refuses_fifo() {
    assert_member_refused("fifo", |_| Member::Raw("pkg/fifo", b'6', ""));
}

#[test]
fn mirror_refuses_pax_global_header() {
    assert_member_refused("pax-global", |_| Member::Raw("pax_global_header", b'g', ""));
}

#[test]
fn mirror_rebuilds_stale_and_reuses_resolving() {
    let tmp = TempDir::new().unwrap();
    let machine = tmp.path().join("machine");
    fs::create_dir_all(&machine).unwrap();
    fs::write(
        machine.join(format!("{PKGID}.tar.gz")),
        b"not read: a vendored copy is reused",
    )
    .unwrap();
    let first = tmp.path().join("first").join("zig-pkg");
    let second = tmp.path().join("second").join("zig-pkg");
    extracted_package(&first, "first-payload");
    extracted_package(&second, "second-payload");
    let mirror = tmp.path().join("mirror");

    assert!(materialize(&machine, &mirror, Some(&first), None).0);
    // A resolving package is reused as it is, even when another vendored copy is offered.
    assert!(materialize(&machine, &mirror, Some(&second), None).0);
    let package = mirror.join(ZIG_PACKAGES).join(PKGID);
    assert_eq!(
        fs::read_link(package.join("src")).unwrap(),
        first.join(PKGID).join("src")
    );

    fs::remove_dir_all(&first).unwrap();
    let (complete, reports) = materialize(&machine, &mirror, Some(&second), None);
    assert!(complete);
    assert_eq!(reports, Vec::<String>::new());
    assert_eq!(
        fs::read_link(package.join("src")).unwrap(),
        second.join(PKGID).join("src")
    );
    assert_eq!(
        fs::read_to_string(package.join("src").join("marker.txt")).unwrap(),
        "second-payload"
    );
    let entries: Vec<String> = fs::read_dir(&mirror)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, [ZIG_PACKAGES], "stale staging is removed");
}

#[test]
fn mirror_reports_missing_nonlazy_pins() {
    let tmp = TempDir::new().unwrap();
    let machine = tmp.path().join("machine");
    let present = extracted_package(&machine, "present");
    fs::write(
        present.join("build.zig.zon"),
        ".{ .dependencies = .{ .nested = .{ .hash = \"nested-0.1.0-NESTXXXX\" } } }\n",
    )
    .unwrap();
    let manifest_dir = tmp.path().join("vendored");
    fs::create_dir_all(manifest_dir.join("sub")).unwrap();
    fs::write(
        manifest_dir.join("sub").join("build.zig.zon"),
        ".{ .dependencies = .{ .sub = .{ .hash = \"sub-0.1.0-SUBXXXX\" } } }\n",
    )
    .unwrap();
    let manifest = manifest_dir.join("build.zig.zon");
    fs::write(
        &manifest,
        format!(
            ".{{ .dependencies = .{{ \
             .present = .{{ .hash = \"{PKGID}\" }}, \
             .gone = .{{ .hash = \"{MISSING}\" }}, \
             .optional = .{{ .hash = \"lazy-0.1.0-LAZYXXXX\", .lazy = true }}, \
             .local = .{{ .path = \"sub\" }} }} }}\n"
        ),
    )
    .unwrap();
    let cache = tmp.path().join("cache");

    let (complete, mut reports) = materialize(&machine, &cache, None, Some(&manifest));

    assert!(!complete);
    reports.sort();
    let source = machine.to_string_lossy();
    let mut expected: Vec<String> = [MISSING, "nested-0.1.0-NESTXXXX", "sub-0.1.0-SUBXXXX"]
        .iter()
        .map(|pkgid| {
            format!("zig package {pkgid} pinned by the vendored libghostty-vt is missing from {source}; {REFRESH}")
        })
        .collect();
    expected.sort();
    assert_eq!(
        reports, expected,
        "lazy pins are neither required nor walked"
    );
}

#[test]
fn mirror_empty_source_is_incomplete() {
    let tmp = TempDir::new().unwrap();
    let machine = tmp.path().join("machine");
    fs::create_dir_all(&machine).unwrap();
    let (complete, reports) = materialize(&machine, &tmp.path().join("cache"), None, None);
    assert!(
        !complete,
        "an empty machine cache cannot back a --system build"
    );
    assert_eq!(reports, Vec::<String>::new());
}

#[test]
fn system_dir_requires_vendored_tree_and_machine_cache() {
    let tmp = TempDir::new().unwrap();
    let machine = tmp.path().join("home").join(".cache").join("zig").join("p");
    fs::create_dir_all(&machine).unwrap();
    fs::write(
        machine.join(format!("{PKGID}.tar.gz")),
        b"not read: the vendored copy is reused",
    )
    .unwrap();
    let main = tmp.path().join("main");
    let git_dir = main.join(".git").join("worktrees").join("wt");
    fs::create_dir_all(&git_dir).unwrap();
    let main_copy = extracted_package(&vendored(&main).join("zig-pkg"), "main-checkout-payload");
    let worktree = tmp.path().join("wt");
    fs::create_dir_all(&worktree).unwrap();
    fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", git_dir.display()),
    )
    .unwrap();
    let cache = tmp.path().join("cache");
    let mut reports = Vec::new();
    let mut report = |line: String| reports.push(line);

    let plain = tmp.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    assert_eq!(
        prepare_zig_system_dir(&plain, &machine, &cache, &mut report),
        None
    );
    vendored(&worktree);
    assert_eq!(
        prepare_zig_system_dir(&worktree, &tmp.path().join("absent"), &cache, &mut report),
        None
    );
    assert_eq!(
        prepare_zig_system_dir(&worktree, &machine, &cache, &mut report),
        Some(cache.join(ZIG_PACKAGES))
    );
    let package = cache.join(ZIG_PACKAGES).join(PKGID);
    assert_eq!(
        fs::read_link(package.join("src")).unwrap(),
        main_copy.join("src")
    );
    assert_eq!(reports, Vec::<String>::new());
}

/// A directory member whose base-256 size is u64::MAX: rounding it up to a whole block would
/// pass u64::MAX, and the reader reports a malformed archive instead.
#[test]
fn tar_reader_refuses_size_past_block_padding() {
    let tmp = TempDir::new().unwrap();
    let mut block = header(&format!("{PKGID}/dir/"), b'5', 0, "");
    block[124] = 0x80;
    block[125..128].fill(0);
    block[128..136].fill(0xff);
    seal(&mut block);
    let archive = tmp.path().join("overflow.tar.gz");
    tarball(&archive, &[Member::Header(&block)]);
    let dest = tmp.path().join("dest");
    fs::create_dir_all(&dest).unwrap();

    let result = extract_tar_gz(&archive, &dest);

    assert!(
        matches!(result, Err(ZigTarError::Malformed(_))),
        "{result:?}"
    );
}
