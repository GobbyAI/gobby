use super::full_match;

/// Each row is `PurePosixPath(path).full_match(pattern)` under Python 3.13.
#[test]
fn full_match_follows_python() {
    for (path, pattern, expected) in [
        ("docs/a.md", "docs/*.md", true),
        ("docs/deeper/b.md", "docs/*.md", false),
        ("/x/docs/a.md", "docs/*.md", false),
        ("docs/.hidden.md", "docs/*.md", true),
        ("docs/./a.md", "docs/*.md", true),
        ("docs//a.md", "docs/*.md", true),
        ("docs/a.md/", "docs/*.md", true),
        ("a/b/c.md", "a/**/c.md", true),
        ("a/c.md", "a/**/c.md", true),
        ("a/b/c.md", "**/*.md", true),
        ("/a/c.md", "**/c.md", true),
        ("a/b", "a/**", true),
        ("a", "a/**", false),
        ("a", "*", true),
        ("a/b", "*", false),
        ("docs/b.md", "docs/[a-c].md", true),
        ("docs/d.md", "docs/[a-c].md", false),
        ("docs/d.md", "docs/[!a-c].md", true),
        ("docs/-.md", "docs/[a-].md", true),
        ("docs/b.md", "docs/[c-a].md", false),
        ("docs/[.md", "docs/[.md", true),
        ("docs/ab.md", "docs/a?.md", true),
        ("Docs/a.md", "docs/*.md", false),
    ] {
        assert_eq!(
            full_match(path, pattern),
            expected,
            "{path} against {pattern}"
        );
    }
}
