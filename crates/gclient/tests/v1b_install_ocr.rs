//! The named OCR install component verifies the pinned package before keeping it.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Output, Stdio};

use gobby_core::version_pins::{OCR_PACKAGE, OCR_VERSION};

use super::config_verb::{assert_exit, text, OperatorProgram};

const UPDATE_STAMP: &str = ".opencodereview/last-update-check";

fn installed_program() -> OperatorProgram {
    let program = OperatorProgram::new();
    fs::write(program.home().join("bootstrap.yaml"), "{}\n").expect("fixture bootstrap");
    program.install_gdaemon("exit 64");
    program
}

async fn install_ocr(program: &OperatorProgram) -> Output {
    program
        .command("http://127.0.0.1:1", None, &["install", "ocr"])
        .env("HOME", program.home())
        .env("USERPROFILE", program.home())
        .env("PATH", program.home().join("bin"))
        .stdin(Stdio::null())
        .output()
        .await
        .expect("run OCR install in a disposable home")
}

#[tokio::test]
async fn named_ocr_install_requires_an_existing_gobby_install() {
    let program = OperatorProgram::new();

    let output = install_ocr(&program).await;

    assert!(!program.home().join("bootstrap.yaml").exists());
    assert_exit(&output, 2);
    assert!(text(&output.stderr).contains("Gobby is not installed; run `gobby install` first."));
}

#[tokio::test]
async fn ocr_install_reports_missing_npm_without_writing_an_update_stamp() {
    let program = installed_program();

    let output = install_ocr(&program).await;

    assert!(!program.home().join(UPDATE_STAMP).exists());
    assert_exit(&output, 1);
    assert!(text(&output.stderr).contains("npm is required to install the pinned OCR CLI"));
}

#[tokio::test]
async fn ocr_install_cleans_up_after_verification_fails() {
    let program = installed_program();
    let npm = program.home().join("bin/npm");
    fs::write(
        &npm,
        format!(
            r#"#!/bin/sh
case "$1" in
    install)
        [ "$#" -eq 4 ] && [ "$2" = -g ] && [ "$3" = --ignore-scripts ] &&
            [ "$4" = '{OCR_PACKAGE}@{OCR_VERSION}' ] || exit 64
        printf 'install\n' >> "$HOME/npm-steps"
        ;;
    uninstall)
        [ "$#" -eq 3 ] && [ "$2" = -g ] && [ "$3" = '{OCR_PACKAGE}' ] || exit 64
        printf 'uninstall\n' >> "$HOME/npm-steps"
        exit 8
        ;;
    *) exit 64 ;;
esac
"#
        ),
    )
    .expect("write npm stand-in");
    fs::set_permissions(&npm, fs::Permissions::from_mode(0o700)).expect("make npm executable");

    let output = install_ocr(&program).await;

    assert_exit(&output, 1);
    assert!(text(&output.stderr).contains("OCR is missing"));
    assert_eq!(
        fs::read_to_string(program.home().join("npm-steps")).expect("npm stages"),
        "install\nuninstall\n"
    );
    assert!(!program.home().join(UPDATE_STAMP).exists());
}
