use super::*;
use std::fs;

#[test]
fn empty_candidates_are_refused() {
    let dir = tempfile::tempdir().expect("temporary directory");
    assert_eq!(
        preflight_candidates(&BTreeMap::new(), dir.path(), false),
        Err("workspace binary set promotion requires at least one member".to_owned()),
    );
}

#[test]
fn unknown_candidates_are_refused_in_sorted_order_before_path_checks() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = dir.path().join("not-created");
    let candidates = BTreeMap::from([
        ("z-tool".to_owned(), path.clone()),
        ("gcode".to_owned(), path.clone()),
        ("a-tool".to_owned(), path),
    ]);
    assert_eq!(
        preflight_candidates(&candidates, dir.path(), false),
        Err("unknown workspace binary set members: a-tool, z-tool".to_owned()),
    );
}

#[test]
fn candidates_must_be_regular_files_before_any_probe() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let unlaunchable = dir.path().join("unlaunchable");
    fs::write(&unlaunchable, "not an executable").expect("write candidate");
    let candidates = BTreeMap::from([
        ("gcode".to_owned(), unlaunchable),
        ("ghook".to_owned(), dir.path().to_owned()),
    ]);
    assert_eq!(
        preflight_candidates(&candidates, dir.path(), false),
        Err(format!(
            "workspace binary set member ghook is missing: {}",
            dir.path().display()
        )),
    );
}

#[cfg(unix)]
mod probes {
    use super::*;
    use crate::installed_set::{IDENTITY_STAMP_NAME, native_bin_name};
    use std::os::unix::fs::PermissionsExt;

    const V7: &str = r#"{"runner_protocol":1,"baseline_version":1,"baseline_checksum":"aa","latest_version":7,"latest_checksum":"bb","assets_root_hash":"cc"}"#;
    const V8: &str = r#"{"runner_protocol":1,"baseline_version":1,"baseline_checksum":"aa","latest_version":8,"latest_checksum":"dd","assets_root_hash":"ee"}"#;
    const RENDERED_V7: &str = r#"v7 {"assets_root_hash":"cc","baseline_checksum":"aa","baseline_version":1,"latest_checksum":"bb","latest_version":7,"runner_protocol":1}"#;
    const RENDERED_V8: &str = r#"v8 {"assets_root_hash":"ee","baseline_checksum":"aa","baseline_version":1,"latest_checksum":"dd","latest_version":8,"runner_protocol":1}"#;

    fn write_probe(path: &Path, member: &str, payload: &str) {
        let arguments = if member == "gdaemon" {
            "schema version --json"
        } else {
            "schema-identity --json"
        };
        fs::write(
            path,
            format!(
                "#!/bin/sh\n[ \"$*\" = '{arguments}' ] || exit 2\nprintf '%s\\n' '{payload}'\n"
            ),
        )
        .expect("write fixture probe");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .expect("make fixture probe executable");
    }

    fn candidates(dir: &Path, members: &[(&str, &str)]) -> BTreeMap<String, PathBuf> {
        members
            .iter()
            .map(|(member, payload)| {
                let path = dir.join(member);
                write_probe(&path, member, payload);
                ((*member).to_owned(), path)
            })
            .collect()
    }

    fn expected(members: &[&'static str]) -> Result<PromotionPreflight, String> {
        Ok(PromotionPreflight {
            members: members
                .iter()
                .map(|member| (*member, serde_json::from_str(V7).expect("fixture identity")))
                .collect(),
        })
    }

    #[test]
    fn complete_set_agrees_in_promotion_order_without_reading_installed_stamp() {
        let staged = tempfile::tempdir().expect("temporary candidate directory");
        let installed = tempfile::tempdir().expect("temporary install directory");
        fs::write(installed.path().join(IDENTITY_STAMP_NAME), "not json").expect("write stamp");
        let candidates = candidates(
            staged.path(),
            &[("ghook", V7), ("gdaemon", V7), ("gcode", V7)],
        );
        assert_eq!(
            preflight_candidates(&candidates, installed.path(), true),
            expected(&["gcode", "gdaemon", "ghook"]),
        );
    }

    #[test]
    fn complete_set_reports_conflicting_identities_in_promotion_order() {
        let staged = tempfile::tempdir().expect("temporary candidate directory");
        let installed = tempfile::tempdir().expect("temporary install directory");
        let candidates = candidates(
            staged.path(),
            &[("ghook", V8), ("gdaemon", V7), ("gcode", V7)],
        );
        assert_eq!(
            preflight_candidates(&candidates, installed.path(), false),
            Err(format!(
                "workspace binary set identities disagree: gcode={RENDERED_V7}; \
                 gdaemon={RENDERED_V7}; ghook={RENDERED_V8}; rebuild and install all three together"
            )),
        );
    }

    #[test]
    fn partial_set_requires_all_three_members_when_metadata_is_supplied() {
        let staged = tempfile::tempdir().expect("temporary candidate directory");
        let installed = tempfile::tempdir().expect("temporary install directory");
        let candidates = candidates(staged.path(), &[("gcode", V7)]);
        assert_eq!(
            preflight_candidates(&candidates, installed.path(), true),
            Err("workspace promotion metadata requires all three binary set members".to_owned()),
        );
    }

    #[test]
    fn partial_set_uses_stamp_ahead_of_installed_daemon() {
        let staged = tempfile::tempdir().expect("temporary candidate directory");
        let installed = tempfile::tempdir().expect("temporary install directory");
        let candidates = candidates(staged.path(), &[("gcode", V7), ("ghook", V7)]);
        write_probe(
            &installed.path().join(native_bin_name("gdaemon")),
            "gdaemon",
            V8,
        );
        fs::write(installed.path().join(IDENTITY_STAMP_NAME), V7).expect("write stamp");
        assert_eq!(
            preflight_candidates(&candidates, installed.path(), false),
            expected(&["gcode", "ghook"]),
        );
    }

    #[test]
    fn partial_set_refuses_an_invalid_stamp_without_falling_back_to_daemon() {
        let staged = tempfile::tempdir().expect("temporary candidate directory");
        let installed = tempfile::tempdir().expect("temporary install directory");
        let candidates = candidates(staged.path(), &[("gcode", V7)]);
        write_probe(
            &installed.path().join(native_bin_name("gdaemon")),
            "gdaemon",
            V7,
        );
        fs::write(installed.path().join(IDENTITY_STAMP_NAME), "[]").expect("write invalid stamp");
        assert_eq!(
            preflight_candidates(&candidates, installed.path(), false),
            Err("installed schema identity pin is invalid: gdaemon schema identity must be a JSON object".to_owned()),
        );
    }

    #[test]
    fn partial_set_uses_installed_daemon_without_a_stamp() {
        let staged = tempfile::tempdir().expect("temporary candidate directory");
        let installed = tempfile::tempdir().expect("temporary install directory");
        let candidates = candidates(staged.path(), &[("ghook", V7)]);
        write_probe(
            &installed.path().join(native_bin_name("gdaemon")),
            "gdaemon",
            V7,
        );
        assert_eq!(
            preflight_candidates(&candidates, installed.path(), false),
            expected(&["ghook"]),
        );
    }

    #[test]
    fn partial_set_refuses_identity_mismatch_with_installed_stamp() {
        let staged = tempfile::tempdir().expect("temporary candidate directory");
        let installed = tempfile::tempdir().expect("temporary install directory");
        let candidates = candidates(staged.path(), &[("gcode", V8), ("ghook", V7)]);
        fs::write(installed.path().join(IDENTITY_STAMP_NAME), V7).expect("write stamp");
        assert_eq!(
            preflight_candidates(&candidates, installed.path(), false),
            Err(format!(
                "workspace binary set promotion refused: gcode embedded identity {RENDERED_V8}, \
                 installed identity {RENDERED_V7}; rebuild and install all three together"
            )),
        );
    }

    #[test]
    fn partial_set_refuses_existing_members_without_an_installed_identity() {
        let staged = tempfile::tempdir().expect("temporary candidate directory");
        let installed = tempfile::tempdir().expect("temporary install directory");
        let candidates = candidates(staged.path(), &[("ghook", V7)]);
        write_probe(
            &installed.path().join(native_bin_name("gcode")),
            "gcode",
            V7,
        );
        assert_eq!(
            preflight_candidates(&candidates, installed.path(), false),
            Err(
                "installed schema identity is unavailable for partial workspace promotion; \
                 rebuild and install all three together"
                    .to_owned()
            ),
        );
    }

    #[test]
    fn partial_set_accepts_a_fresh_install_directory_without_creating_it() {
        let staged = tempfile::tempdir().expect("temporary candidate directory");
        let target = tempfile::tempdir().expect("temporary install parent directory");
        let bin_dir = target.path().join("not-created");
        let candidates = candidates(staged.path(), &[("gcode", V7)]);
        assert_eq!(
            preflight_candidates(&candidates, &bin_dir, false),
            expected(&["gcode"]),
        );
        assert!(!bin_dir.exists());
    }

    #[test]
    fn virgin_partial_set_preserves_each_candidate_identity() {
        let staged = tempfile::tempdir().expect("temporary candidate directory");
        let installed = tempfile::tempdir().expect("temporary install directory");
        let candidates = candidates(staged.path(), &[("gcode", V7), ("ghook", V8)]);
        assert_eq!(
            preflight_candidates(&candidates, installed.path(), false),
            Ok(PromotionPreflight {
                members: vec![
                    ("gcode", serde_json::from_str(V7).expect("fixture identity")),
                    ("ghook", serde_json::from_str(V8).expect("fixture identity")),
                ],
            }),
        );
    }
}
