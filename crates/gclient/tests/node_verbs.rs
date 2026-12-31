#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn client(directory: &Path, name: &str) -> Command {
    let path = directory.join(name);
    fs::copy(env!("CARGO_BIN_EXE_gclient"), &path).unwrap();
    let mut command = Command::new(path);
    command
        .env_clear()
        .env("HOME", directory)
        .env("GOBBY_HOME", directory);
    command
}

#[test]
fn node_setup_verbs_exec_sibling_gdaemon() {
    let sandbox = tempfile::tempdir().unwrap();
    let directory = sandbox.path();
    let daemon = directory.join("gdaemon");
    fs::write(
        &daemon,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$HOME/args\"\nexit 7\n",
    )
    .unwrap();
    fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
    for (name, verb) in [("gclient", "install"), ("gobby", "enroll")] {
        let args = [
            "node",
            verb,
            "--hub",
            "https://hub.example",
            "--email=user@example.test",
            "--label",
            "two words",
        ];
        let output = client(directory, name).args(args).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(7),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(directory.join("args")).unwrap(),
            args.join("\n") + "\n"
        );
    }
}

#[test]
fn node_setup_verbs_name_missing_gdaemon() {
    let sandbox = tempfile::tempdir().unwrap();
    let output = client(sandbox.path(), "gobby")
        .args(["node", "enroll"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let expected = sandbox.path().canonicalize().unwrap().join("gdaemon");
    assert!(String::from_utf8_lossy(&output.stderr).contains(expected.to_str().unwrap()));
}
