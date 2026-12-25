use std::path::Path;
use std::time::Duration;

use gobby_core::child::ProviderEnvironment;

use super::sync::{FailureKind, ProjectionFailure};

fn repair_project(
    _binary: &Path,
    _root: &Path,
    _environment: &ProviderEnvironment,
    _timeout: Duration,
) -> Result<(), ProjectionFailure> {
    Err(ProjectionFailure::new(
        FailureKind::Unavailable,
        "nightly repair is not wired",
    ))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn nightly_repair_passes_the_project_and_scoped_environment_to_gcode() {
        let temp = tempfile::tempdir().expect("temporary fixture");
        let root = temp.path().join("project root");
        fs::create_dir(&root).expect("project root");
        let binary = temp.path().join("gcode");
        let record = temp.path().join("record");
        fs::write(
            &binary,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" \"$NIGHTLY_TEST_SCOPE\" > \"$NIGHTLY_TEST_RECORD\"\nprintf '%s\\n' '{}'\n",
        )
        .expect("fake gcode");
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).expect("executable");
        let environment = ProviderEnvironment::from([
            (
                OsString::from("NIGHTLY_TEST_RECORD"),
                record.clone().into_os_string(),
            ),
            (
                OsString::from("NIGHTLY_TEST_SCOPE"),
                OsString::from("fixture-project"),
            ),
        ]);

        let result = repair_project(&binary, &root, &environment, Duration::from_secs(5));

        assert!(
            result.is_ok(),
            "the scoped repair should complete: {result:?}"
        );
        assert_eq!(
            fs::read_to_string(record).expect("recorded argv"),
            format!(
                "repair\n--project\n{}\n--format\njson\nfixture-project\n",
                root.display()
            ),
        );
    }
}
