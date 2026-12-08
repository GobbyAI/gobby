use super::{GroupEntry, private_group};

fn entry(gid: libc::gid_t, name: &str, members: &[&str]) -> GroupEntry {
    GroupEntry {
        gid,
        name: name.as_bytes().to_vec(),
        members: members.iter().map(|m| m.as_bytes().to_vec()).collect(),
    }
}

/// The private-group test over the entries it meets: macOS `staff` (gid 20, listing `root`), a
/// group named as the user with no member, one listing another member, a primary gid other than
/// the group's, and a failed lookup.
#[test]
fn private_group_classifies_entries() {
    let cases = [
        (
            "staff with root",
            private_group(b"me", 20, Some(&entry(20, "staff", &["root"]))),
        ),
        (
            "named, no members",
            private_group(b"me", 501, Some(&entry(501, "me", &[]))),
        ),
        (
            "named, only the user",
            private_group(b"me", 501, Some(&entry(501, "me", &["me"]))),
        ),
        (
            "named, another member",
            private_group(b"me", 501, Some(&entry(501, "me", &["me", "eve"]))),
        ),
        (
            "named, wrong primary gid",
            private_group(b"me", 20, Some(&entry(501, "me", &[]))),
        ),
        (
            "other name",
            private_group(b"me", 501, Some(&entry(501, "you", &[]))),
        ),
        ("lookup failed", private_group(b"me", 501, None)),
    ];
    assert_eq!(
        cases.to_vec(),
        vec![
            ("staff with root", false),
            ("named, no members", true),
            ("named, only the user", true),
            ("named, another member", false),
            ("named, wrong primary gid", false),
            ("other name", false),
            ("lookup failed", false),
        ]
    );
}
