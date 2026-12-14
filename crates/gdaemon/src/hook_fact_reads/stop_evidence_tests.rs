use super::registered_windows_root_matches;

#[test]
fn registered_drive_root_accepts_verbatim_spelling_only_for_the_same_checkout() {
    let registered: Vec<_> = r"C:\checkouts\gobby".encode_utf16().collect();
    let canonical: Vec<_> = r"\\?\C:\checkouts\gobby".encode_utf16().collect();
    let redirected: Vec<_> = r"\\?\C:\checkouts\other".encode_utf16().collect();

    assert_eq!(
        [
            registered_windows_root_matches(&registered, &canonical),
            registered_windows_root_matches(&registered, &redirected),
        ],
        [true, false]
    );
}
