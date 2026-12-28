//! Bootstrap YAML decoding and its printable syntax diagnostics.

pub(super) fn parse(contents: &str) -> anyhow::Result<serde_yaml::Value> {
    // A parser error can include an input key or value. Only retain its location.
    serde_yaml::from_str(contents).map_err(|error| match error.location() {
        Some(location) => anyhow::anyhow!(
            "invalid bootstrap YAML at line {} column {}",
            location.line(),
            location.column()
        ),
        None => anyhow::anyhow!("invalid bootstrap YAML"),
    })
}

#[cfg(test)]
mod tests {
    use crate::bootstrap::parse_hub_database_bootstrap;

    #[test]
    fn bootstrap_yaml_error_omits_parser_payload() {
        let marker = "synthetic_bootstrap_key_marker";
        let malformed = format!("{marker}: first\n{marker}: second\n");
        let error = parse_hub_database_bootstrap(&malformed).unwrap_err();
        for (style, rendered) in [
            ("plain", format!("{error}")),
            ("chain", format!("{error:#}")),
            ("debug", format!("{error:?}")),
        ] {
            assert!(
                !rendered.contains(marker),
                "{style} error prints the YAML key"
            );
            assert!(
                rendered.contains("invalid bootstrap YAML"),
                "{style}: {rendered}"
            );
        }
    }

    #[test]
    fn bootstrap_yaml_syntax_error_keeps_location() {
        let error = parse_hub_database_bootstrap("mode: [\n").unwrap_err();
        let rendered = error.to_string();
        assert!(rendered.contains("line 2 column 1"), "{rendered}");
    }

    #[cfg(unix)]
    #[test]
    fn bootstrap_file_permission_error_remains_distinct() {
        use crate::bootstrap::read_hub_database_bootstrap_file;
        use std::os::unix::fs::PermissionsExt as _;

        // SAFETY: geteuid has no inputs and does not modify process state.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        assert!(read_hub_database_bootstrap_file(&path).unwrap().is_none());
        std::fs::write(&path, "mode: standalone\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let error = read_hub_database_bootstrap_file(&path).unwrap_err();
        let rendered = error.to_string();
        assert!(
            rendered.starts_with("failed to read Gobby bootstrap"),
            "{rendered}"
        );
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied).to_string();
        assert!(
            rendered.to_lowercase().contains(&denied.to_lowercase()),
            "{rendered}"
        );
    }
}
