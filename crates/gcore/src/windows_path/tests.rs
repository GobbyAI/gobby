use super::ordinary_windows_path_spelling;

#[test]
fn converts_verbatim_drive_and_unc_spellings() {
    for (canonical, ordinary) in [
        (r"\\?\C:\checkouts\gobby", r"C:\checkouts\gobby"),
        (r"\\?\UNC\host\share\gobby", r"\\host\share\gobby"),
    ] {
        let canonical_units: Vec<_> = canonical.encode_utf16().collect();
        let ordinary_units = ordinary.encode_utf16().collect();
        assert_eq!(
            ordinary_windows_path_spelling(&canonical_units),
            Some(ordinary_units),
            "{canonical}"
        );
    }
}

#[test]
fn refuses_ordinary_malformed_and_unsupported_spellings() {
    for path in [
        r"C:\checkouts\gobby",
        r"\\host\share\gobby",
        r"\\?\C:relative",
        r"\\?\UNC\host\",
        r"\\?\Volume{identity}\gobby",
    ] {
        let units: Vec<_> = path.encode_utf16().collect();
        assert_eq!(ordinary_windows_path_spelling(&units), None, "{path}");
    }
}
