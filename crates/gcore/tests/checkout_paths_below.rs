//! `Target::below` on its own, apart from the Python-compatible `Target::resolve`, so a later
//! change to the resolving constructor cannot loosen the strict one.

use std::fs::{self, File};
use std::io::Read as _;
use std::os::fd::OwnedFd;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use gobby_core::checkout_paths::{PathError, Target};
use tempfile::TempDir;

/// A held checkout with `src/anchor.rs`, beside a foreign tree that holds the same names.
struct Held {
    _root: TempDir,
    checkout: PathBuf,
    foreign: PathBuf,
    held: OwnedFd,
}

impl Held {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let (checkout, foreign) = (root.path().join("checkout"), root.path().join("foreign"));
        for (directory, content) in [
            (checkout.join("src"), "held"),
            (foreign.join("src"), "foreign"),
        ] {
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("anchor.rs"), content).unwrap();
        }
        let held = OwnedFd::from(File::open(&checkout).unwrap());
        Self {
            _root: root,
            checkout,
            foreign,
            held,
        }
    }

    fn read(&self, relative: &str) -> Result<String, PathError> {
        let mut file = Target::below(&self.held, Path::new(relative))?.open_file()?;
        let mut content = String::new();
        file.read_to_string(&mut content).unwrap();
        Ok(content)
    }
}

#[test]
fn a_file_below_the_held_directory_is_read() {
    let held = Held::new();
    assert_eq!(held.read("src/anchor.rs"), Ok("held".to_owned()));
    assert_eq!(held.read("./src/./anchor.rs"), Ok("held".to_owned()));
}

#[test]
fn a_renamed_checkout_is_still_read_through_the_held_directory() {
    let held = Held::new();
    fs::rename(&held.checkout, held.checkout.with_extension("moved")).unwrap();
    symlink(&held.foreign, &held.checkout).unwrap();
    assert_eq!(held.read("src/anchor.rs"), Ok("held".to_owned()));
}

#[test]
fn a_linked_directory_is_refused() {
    let held = Held::new();
    let src = held.checkout.join("src");
    fs::rename(&src, held.checkout.join("retired")).unwrap();
    symlink(held.foreign.join("src"), &src).unwrap();
    assert_eq!(held.read("src/anchor.rs"), Err(PathError::Outside));
}

#[test]
fn a_link_that_stays_inside_is_refused_too() {
    let held = Held::new();
    symlink("src", held.checkout.join("alias")).unwrap();
    symlink("anchor.rs", held.checkout.join("src/leaf.rs")).unwrap();
    assert_eq!(held.read("alias/anchor.rs"), Err(PathError::Outside));
    assert_eq!(held.read("src/leaf.rs"), Err(PathError::Outside));
}

#[test]
fn a_special_file_is_refused_without_waiting() {
    let held = Held::new();
    let anchor = held.checkout.join("src/anchor.rs");
    fs::remove_file(&anchor).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&anchor)
            .status()
            .unwrap()
            .success()
    );
    let started = Instant::now();
    let refused = held.read("src/anchor.rs");
    assert!(
        matches!(&refused, Err(PathError::Unopened(error)) if error.raw_os_error() == libc::EINVAL),
        "{refused:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_spelling_that_climbs_out_is_refused_before_any_open() {
    let held = Held::new();
    for relative in [
        "../foreign/src/anchor.rs",
        "src/../../foreign/src/anchor.rs",
        "/etc/hosts",
    ] {
        assert_eq!(
            Target::below(&held.held, Path::new(relative)).map(|_| ()),
            Err(PathError::Outside),
            "{relative}"
        );
    }
}

#[test]
fn a_missing_file_is_missing() {
    let held = Held::new();
    for relative in ["src/absent.rs", "absent/anchor.rs", "src/anchor.rs/below"] {
        assert_eq!(held.read(relative), Err(PathError::Missing), "{relative}");
    }
}
