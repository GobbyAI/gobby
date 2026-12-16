//! Port of Python's installed-set view (`src/gobby/storage/schema_divergence.py:73-157`) and
//! its member probe (`src/gobby/install/bin_set_coherence.py:44-115`), with the texts copied.

use super::*;

const IDENTITY: &str = r#"{"runner_protocol":1,"baseline_version":1,"baseline_checksum":"aa","latest_version":7,"latest_checksum":"bb","assets_root_hash":"cc"}"#;
const RENDERED: &str = r#"v7 {"assets_root_hash":"cc","baseline_checksum":"aa","baseline_version":1,"latest_checksum":"bb","latest_version":7,"runner_protocol":1}"#;

fn parsed(text: &str) -> serde_json::Value {
    serde_json::from_str(text).expect("test json")
}

/// `IDENTITY` as a key-ordered map, built without the code under test.
fn expected_identity() -> Identity {
    serde_json::from_str(IDENTITY).expect("test identity")
}

#[test]
fn installed_set_validates_identities_with_python_texts() {
    assert_eq!(SET_MEMBERS, ["gcode", "gdaemon", "ghook"]);
    assert_eq!(IDENTITY_STAMP_NAME, ".gdaemon-schema-identity.json");
    assert_eq!(REBUILD_REMEDY, "rebuild and install all three together");
    assert_eq!(PROBE_TIMEOUT, Duration::from_secs(10));

    let identity = expected_identity();
    assert_eq!(validate_identity(&parsed(IDENTITY)), Ok(identity.clone()));
    assert_eq!(render_identity(Some(&identity)), RENDERED);
    assert_eq!(render_identity(None), "unreadable");

    assert_eq!(
        validate_identity(&parsed("[]")),
        Err("gdaemon schema identity must be a JSON object".to_owned())
    );
    assert_eq!(
        validate_identity(&parsed(r#"{"runner_protocol":1}"#)),
        Err(
            "gdaemon schema identity must contain exactly ['assets_root_hash', \
             'baseline_checksum', 'baseline_version', 'latest_checksum', 'latest_version', \
             'runner_protocol']"
                .to_owned()
        )
    );
    for (field, value) in [
        ("runner_protocol", "true"),
        ("baseline_version", "1.0"),
        ("latest_version", "\"7\""),
    ] {
        let text = IDENTITY.replace(
            &format!("\"{field}\":{}", identity_value(field)),
            &format!("\"{field}\":{value}"),
        );
        assert_eq!(
            validate_identity(&parsed(&text)),
            Err(format!(
                "gdaemon schema identity field {field} must be an integer"
            )),
            "{text}"
        );
    }
    for (field, value) in [("baseline_checksum", "\"\""), ("assets_root_hash", "3")] {
        let text = IDENTITY.replace(
            &format!("\"{field}\":{}", identity_value(field)),
            &format!("\"{field}\":{value}"),
        );
        assert_eq!(
            validate_identity(&parsed(&text)),
            Err(format!(
                "gdaemon schema identity field {field} must be a string"
            )),
            "{text}"
        );
    }
}

/// The JSON text `IDENTITY` holds for `field`.
fn identity_value(field: &str) -> String {
    parsed(IDENTITY)[field].to_string()
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Instant;

    /// A fake member that prints `stdout` (and `stderr`, exiting `code`) only for its own probe
    /// arguments, so a wrong argv fails the probe.
    fn member(dir: &Path, name: &str, stdout: &str, stderr: &str, code: i32) {
        let expected = if name == "gdaemon" {
            "schema version --json"
        } else {
            "schema-identity --json"
        };
        let script = format!(
            "#!/bin/sh\nif [ \"$*\" != \"{expected}\" ]; then echo \"bad args: $*\" >&2; exit 64; fi\n\
             printf '%s' '{stdout}'\nprintf '%s' '{stderr}' >&2\nexit {code}\n"
        );
        let path = dir.join(name);
        fs::write(&path, script).expect("write member");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod member");
    }

    fn coherent(dir: &Path) {
        for name in SET_MEMBERS {
            member(dir, name, IDENTITY, "", 0);
        }
        fs::write(dir.join(IDENTITY_STAMP_NAME), format!("{IDENTITY}\n")).expect("stamp");
    }

    fn bin_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("bin dir")
    }

    #[test]
    fn installed_set_coherent_set_is_not_mixed() {
        let dir = bin_dir();
        coherent(dir.path());
        let view = collect(dir.path());
        assert_eq!(view.pin_identity, Some(expected_identity()));
        assert!(!view.mixed(), "{view:?}");
        assert_eq!(view.refusal(), None);

        let empty = bin_dir();
        let view = collect(empty.path());
        assert_eq!(view.pin_identity, None);
        assert!(!view.mixed(), "no installed member is not a mixed set");
    }

    #[test]
    fn installed_set_skips_members_that_are_not_installed() {
        let dir = bin_dir();
        member(dir.path(), "gdaemon", IDENTITY, "", 0);
        fs::write(dir.path().join(IDENTITY_STAMP_NAME), IDENTITY).expect("stamp");
        let view = collect(dir.path());
        assert!(view.pin_identity.is_some(), "the pin is read");
        assert!(!view.mixed(), "{view:?}");
    }

    #[test]
    fn installed_set_mismatch_refuses_with_python_text() {
        let dir = bin_dir();
        coherent(dir.path());
        let newer = IDENTITY.replace("\"latest_version\":7", "\"latest_version\":8");
        member(dir.path(), "ghook", &newer, "", 0);
        let view = collect(dir.path());
        assert!(view.mixed());
        let rendered_newer = RENDERED
            .replace("v7", "v8")
            .replace("\"latest_version\":7", "\"latest_version\":8");
        assert_eq!(
            view.refusal().as_deref(),
            Some(
                format!(
                    "mixed installed binary set: ghook identity {rendered_newer}; installed pin \
                     {RENDERED}; rebuild and install all three together"
                )
                .as_str()
            )
        );
    }

    #[test]
    fn installed_set_unreadable_members_carry_the_probe_reason() {
        let dir = bin_dir();
        coherent(dir.path());
        member(dir.path(), "gcode", "", "  boom \n", 3);
        member(dir.path(), "ghook", "out only", "", 4);
        let view = collect(dir.path());
        assert!(view.mixed());
        assert_eq!(
            view.describe(),
            "mixed installed binary set: gcode identity unreadable: gcode schema identity probe \
             failed: boom; ghook identity unreadable: ghook schema identity probe failed: out only"
        );

        member(dir.path(), "gcode", "", "", 5);
        member(dir.path(), "ghook", IDENTITY, "", 0);
        assert_eq!(
            collect(dir.path()).describe(),
            "mixed installed binary set: gcode identity unreadable: gcode schema identity probe \
             failed: exit 5"
        );
    }

    #[test]
    fn installed_set_invalid_contracts_are_unreadable() {
        let dir = bin_dir();
        coherent(dir.path());
        member(dir.path(), "ghook", r#"{"runner_protocol":1}"#, "", 0);
        member(dir.path(), "gcode", "not json", "", 0);
        let view = collect(dir.path());
        assert_eq!(view.unreadable_members.len(), 2, "{view:?}");
        let (gcode, gcode_reason) = &view.unreadable_members[0];
        assert_eq!(gcode, "gcode");
        assert!(
            gcode_reason.starts_with("gcode schema identity probe returned an invalid contract: "),
            "{gcode_reason}"
        );
        assert_eq!(
            view.unreadable_members[1],
            (
                "ghook".to_owned(),
                "ghook schema identity probe returned an invalid contract: gdaemon schema \
                 identity must contain exactly ['assets_root_hash', 'baseline_checksum', \
                 'baseline_version', 'latest_checksum', 'latest_version', 'runner_protocol']"
                    .to_owned()
            )
        );
    }

    #[test]
    fn installed_set_unreadable_pin_is_mixed() {
        let dir = bin_dir();
        coherent(dir.path());
        fs::remove_file(dir.path().join(IDENTITY_STAMP_NAME)).expect("remove stamp");
        let view = collect(dir.path());
        assert!(view.mixed());
        assert_eq!(view.pin_identity, None);
        let error = view.pin_error.clone().unwrap_or_default();
        assert!(
            error.starts_with("installed schema identity pin is unreadable: "),
            "{error}"
        );
        assert_eq!(
            view.refusal(),
            Some(format!(
                "mixed installed binary set: {error}; {REBUILD_REMEDY}"
            ))
        );

        fs::write(dir.path().join(IDENTITY_STAMP_NAME), "{}").expect("stamp");
        assert_eq!(
            collect(dir.path()).pin_error.as_deref(),
            Some(
                "installed schema identity pin is unreadable: gdaemon schema identity must \
                 contain exactly ['assets_root_hash', 'baseline_checksum', 'baseline_version', \
                 'latest_checksum', 'latest_version', 'runner_protocol']"
            )
        );
    }

    #[test]
    fn installed_set_probe_times_out_and_kills_the_member() {
        let dir = bin_dir();
        let path = dir.path().join("gdaemon");
        fs::write(&path, "#!/bin/sh\nexec sleep 30\n").expect("write member");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        let started = Instant::now();
        let outcome = probe_member_within(&path, "gdaemon", Duration::from_secs(1));
        assert_eq!(
            outcome,
            Err("gdaemon schema identity probe timed out after 1 seconds".to_owned())
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the member is killed at the bound"
        );
    }

    #[test]
    fn installed_set_probe_times_out_when_a_descendant_holds_the_output() {
        let dir = bin_dir();
        let path = dir.path().join("gcode");
        fs::write(&path, "#!/bin/sh\nsleep 7 &\nexit 0\n").expect("write member");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        let outcome = probe_member_within(&path, "gcode", Duration::from_secs(5));
        assert_eq!(
            outcome,
            Err("gcode schema identity probe timed out after 5 seconds \
                 waiting for its output to close"
                .to_owned())
        );
    }

    #[test]
    fn installed_set_probe_reports_launch_failures_and_unknown_members() {
        let dir = bin_dir();
        let path = dir.path().join("gcode");
        fs::write(&path, "not executable").expect("write member");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
        let error = probe_member(&path, "gcode").expect_err("a member that cannot launch");
        assert!(
            error.starts_with("failed to launch gcode schema identity probe: "),
            "{error}"
        );

        assert_eq!(
            probe_member(&path, "gterm"),
            Err("unknown workspace binary set member: gterm".to_owned())
        );
    }

    #[test]
    fn installed_set_probe_drains_large_output() {
        let dir = bin_dir();
        let path = dir.path().join("ghook");
        let script = format!(
            "#!/bin/sh\nprintf '%s' '{IDENTITY}'\nhead -c 200000 /dev/zero | tr '\\0' ' '\n\
             head -c 200000 /dev/zero | tr '\\0' ' ' >&2\n"
        );
        fs::write(&path, script).expect("write member");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        let outcome = probe_member_within(&path, "ghook", Duration::from_secs(5));
        assert_eq!(outcome, Ok(expected_identity()));
    }
}
