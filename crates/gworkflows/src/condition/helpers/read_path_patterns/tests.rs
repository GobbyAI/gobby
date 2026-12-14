//! Values come from the Python functions run on the same synthetic inputs, under an
//! environment holding only `HOME=/synthetic/home/` and `SYN_DIR=/synthetic/dir`.

use std::path::{Path, PathBuf};

use super::*;

fn environment() -> HostEnvironment {
    HostEnvironment::new([
        ("HOME".to_owned(), "/synthetic/home/".to_owned()),
        ("SYN_DIR".to_owned(), "/synthetic/dir".to_owned()),
    ])
}

fn owned(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[test]
fn expandvars_matches_posixpath() {
    // posixpath.expandvars with _varpattern `\$(\w+|\{[^}]*\}?)` under re.ASCII.
    for (word, expected) in [
        ("$SYN_DIR/a", "/synthetic/dir/a"),
        ("${SYN_DIR}/a", "/synthetic/dir/a"),
        ("$UNKNOWN/a", "$UNKNOWN/a"),
        ("${SYN_DIR", "${SYN_DIR"),
        ("${SYN_DIR $SYN_DIR", "${SYN_DIR $SYN_DIR"),
        ("$SYN_DIRx", "$SYN_DIRx"),
        ("$\u{e9}/$SYN_DIR", "$\u{e9}//synthetic/dir"),
        ("a$", "a$"),
        ("${}", "${}"),
        ("${UNKNOWN}x$SYN_DIR", "${UNKNOWN}x/synthetic/dir"),
        ("no dollar", "no dollar"),
    ] {
        assert_eq!(environment().expandvars(word), expected, "{word}");
    }
}

#[test]
fn expanduser_matches_posixpath() {
    for (word, expected) in [
        ("~", "/synthetic/home"),
        ("~/a", "/synthetic/home/a"),
        ("~synthetic-nobody-user/a", "~synthetic-nobody-user/a"),
        ("a~", "a~"),
        ("~/", "/synthetic/home/"),
        ("~//b", "/synthetic/home//b"),
    ] {
        assert_eq!(environment().expanduser(word), expected, "{word}");
    }
    let root = HostEnvironment::new([("HOME".to_owned(), "/".to_owned())]);
    assert_eq!(root.expanduser("~"), "/");
}

#[test]
fn environment_debug_names_no_value() {
    let shown = format!("{:?}", environment());
    assert!(!shown.contains("synthetic"), "{shown}");
}

#[test]
fn parts_match_pure_posix_path() {
    for (path, expected) in [
        ("//a//b/./c/..", &["//", "a", "b", "c", ".."][..]),
        ("///a", &["/", "a"]),
        ("a/./b", &["a", "b"]),
        ("", &[]),
        (".", &[]),
        ("/", &["/"]),
    ] {
        assert_eq!(py_parts(path), owned(expected), "{path}");
    }
    assert_eq!(py_join_parts(&owned(&["//", "a"])), "//a");
    assert_eq!(py_join_parts(&[]), ".");
}

#[test]
fn brace_words_expand_one_group_per_pass() {
    for (word, expected) in [
        ("a{b,c}{d,e}", &["ace", "acd", "abe", "abd"][..]),
        ("{1..3}", &["*"]),
        ("{a}", &["{a}"]),
        ("x{a,{b,c}}y", &["xcy", "xay", "xby", "xay"]),
        ("}{,}", &["}", "}"]),
        ("{a..c..2}", &["*"]),
        ("{,}", &["", ""]),
    ] {
        assert_eq!(brace_read_words(word), Some(owned(expected)), "{word}");
    }
}

#[test]
fn extglob_groups_widen_or_refuse() {
    for (word, expected) in [
        ("@(a|b)c", Some("*c")),
        ("?(x", None),
        ("+(a/b)", None),
        ("!(x)*(y)", Some("**")),
        ("a(b)", Some("a(b)")),
    ] {
        assert_eq!(extglob_read_word(word).as_deref(), expected, "{word}");
    }
}

#[test]
fn shell_dot_words_add_dot_and_parent_variants() {
    for (word, pattern, expected) in [
        ("/s/.*", "/s/.*", &["/s/.*", "/s/.", "/s/..", "/s/.."][..]),
        (
            "/s/@(.|x)/f",
            "/s/*/f",
            &["/s/*/f", "/s/./f", "/s/../f", "/s/../f"],
        ),
        ("/s/a", "/s/a", &["/s/a"]),
        (".?", ".?", &[".?", ".."]),
        ("/s/.x/.y*", "/s/.x/.y*", &["/s/.x/.y*"]),
        (
            "/s/.[a-z]*/f",
            "/s/.[a-z]*/f",
            &["/s/.[a-z]*/f", "/s/./f", "/s/../f", "/s/../f"],
        ),
    ] {
        assert_eq!(
            shell_dot_read_words(word, pattern),
            Ok(Some(owned(expected))),
            "{word}"
        );
    }
    // Python's `os.path.join()` with no parts raises.
    assert_eq!(shell_dot_read_words("", ""), Err(HelperError::Exception));
}

#[test]
fn lexical_targets_normalize_without_the_filesystem() {
    let base = Path::new("/s/p");
    for (raw, base, pattern, expected) in [
        (
            "docs/*.md",
            Some(base),
            true,
            Some(("/s/p/docs/*.md", Some(4))),
        ),
        ("../x/./y", Some(base), false, Some(("/s/x/y", None))),
        ("/abs/*", None, true, Some(("/abs/*", Some(2)))),
        ("rel", None, false, None),
        (
            "$SYN_DIR/*",
            Some(Path::new("/s")),
            true,
            Some(("/synthetic/dir/*", Some(3))),
        ),
        (
            "~/a/../b*",
            None,
            true,
            Some(("/synthetic/home/b*", Some(3))),
        ),
    ] {
        let expected = expected.map(|(path, start)| (PathBuf::from(path), start));
        assert_eq!(
            lexical_read_target(&environment(), raw, base, pattern),
            expected,
            "{raw}"
        );
    }
}

#[test]
fn reaching_the_root_folds_case_and_spans_double_star() {
    let root = owned(&["/", "s", "w"]);
    for (parts, expected) in [
        (&["/", "**", "w"][..], true),
        (&["/", "S", "W*"], true),
        (&["/", "s"], false),
        (&["/", "[x]", "w"], true),
    ] {
        assert_eq!(
            pattern_reaches_root(&owned(parts), &root),
            expected,
            "{parts:?}"
        );
    }
}
