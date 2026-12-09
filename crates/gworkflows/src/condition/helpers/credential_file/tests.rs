use super::*;

fn environment() -> HostEnvironment {
    HostEnvironment::new([
        ("HOME".to_owned(), "/synthetic/home".to_owned()),
        ("GOBBY_HOME".to_owned(), "/synthetic/config".to_owned()),
    ])
}

/// `_interpreter_paths(command)` at the Python fold-cap car, with `HOME` and `GOBBY_HOME` as in
/// `environment()`: one body per fold branch, in `ast.walk` order.
const INTERPRETER_ORACLE: &[(&str, &[&str])] = &[
    (r#"python -c '"/a" "/b"'"#, &["/a/b"]),
    (
        r#"python -c 'x = 1; "/a" f"/b{x}c" "/d"'"#,
        &["/a/b", "c/d"],
    ),
    (r#"python -c 'f"/p{x=}q"'"#, &["/px=", "q"]),
    (r#"python -c 'f"/f{x:>{w}}/z"'"#, &["/f", "/z", ">"]),
    (r#"python -c 't"/t{x}u"'"#, &["/t", "u"]),
    (r#"python -c 'b"/bytes"'"#, &[]),
    (r#"python -c '"/h/%s" % "a"'"#, &["/h/a", "/h/%s", "a"]),
    (
        r#"python -c '"/h/%s/%s" % ("a", "b")'"#,
        &["/h/a/b", "/h/%s/%s", "a", "b"],
    ),
    (
        r#"python -c '"/".join(["", "j", "k"])'"#,
        &["/j/k", "/", "j", "k"],
    ),
    (
        r#"python -c '"/{}/{1}/{}".format("a", "b", "c")'"#,
        &["/a/b/c", "a", "b", "c", "/{}/{1}/{}"],
    ),
    (
        r#"python -c 'os.environ["HOME"] + "/.gobby"'"#,
        &[
            "/synthetic/home/.gobby",
            "/synthetic/home",
            "/.gobby",
            "HOME",
        ],
    ),
    (
        r#"python -c 'os.getenv("GOBBY_HOME")'"#,
        &["/synthetic/config", "GOBBY_HOME"],
    ),
    (r#"python -c 'os.sep'"#, &["/"]),
    (
        r#"python -c 'Path("/a") / "b"'"#,
        &["/a/b", "/a", "b", "/a"],
    ),
    (
        r#"python -c 'Path("/a").joinpath("b", "c")'"#,
        &["/a/b/c", "b", "c", "/a", "/a"],
    ),
    (
        r#"python -c 'os.path.expandvars("$HOME/x")'"#,
        &["/synthetic/home/x", "$HOME/x"],
    ),
    (
        r#"python -c 'os.path.expanduser("~/y")'"#,
        &["/synthetic/home/y", "~/y"],
    ),
    (r#"python -c 'open("/kw", mode="r")'"#, &["/kw", "r"]),
    (
        r#"python -c '{"/k": "/v", **{"/w": 1}}'"#,
        &["/k", "/v", "/w"],
    ),
    ("python -c 'match x:\n case \"/m\": pass'", &["/m"]),
    (r#"python -c 'def f(a="/d"): pass'"#, &["/d"]),
    (
        r#"python -c 'os.path.join(Path.home(), ".gobby", "bootstrap.yaml")'"#,
        &[
            "/synthetic/home/.gobby/bootstrap.yaml",
            "/synthetic/home",
            ".gobby",
            "bootstrap.yaml",
        ],
    ),
    (
        r#"perl -e 'print "$ENV{HOME}/.gobby"; @'"#,
        &["$HOME/.gobby"],
    ),
    (r#"ruby -Ie 'puts "/r"' -x"#, &["/r"]),
];

/// The Bash rewrites of `credential_file_access` at the Python fold-cap car: the command the
/// shared reader sees and whether `_TREE_READER` matched.
const REWRITE_ORACLE: &[(&str, &str, bool)] = &[
    (
        r"cat $'\x2e\U00110000\101\u00e9\n'",
        "cat '.U00110000Aé\n'",
        false,
    ),
    (
        "X=~/a Y=b cat {bootstrap.yaml} $ENV{HOME}/k",
        "~/a Y=b cat ./bootstrap.yaml $HOME/k",
        false,
    ),
    ("éF=/y _G=$HOME a=b=/c", "éF=/y $HOME a=/c", false),
    (
        "RG foo; ripgrep2 x; tar-x; ſcp a",
        "RG foo; ripgrep2 x; tar-x; ſcp a",
        true,
    ),
    (
        "ripgrep2 x; tar-x; rglob2",
        "ripgrep2 x; tar-x; rglob2",
        false,
    ),
    ("ſcp a", "ſcp a", true),
    ("7ZA x", "7ZA x", true),
    (
        "cat .SECRET_KEK x/local_cli_token ../bootstrap.yaml a.bootstrap.yaml bootstrap.yaml",
        "cat ./.SECRET_KEK x/local_cli_token ../bootstrap.yaml a.bootstrap.yaml ./bootstrap.yaml",
        false,
    ),
];

#[test]
fn interpreter_paths_match_the_python_oracle() {
    for (command, expected) in INTERPRETER_ORACLE {
        assert_eq!(
            interpreter_paths(command, &fold_inline_source, &environment()),
            Ok(expected.iter().map(|path| (*path).to_owned()).collect()),
            "{command}"
        );
    }
}

#[test]
fn bash_rewrites_match_the_python_oracle() {
    for (command, rewritten, recursive) in REWRITE_ORACLE {
        assert_eq!(
            rewrite_command(command),
            Ok(((*rewritten).to_owned(), *recursive)),
            "{command}"
        );
    }
}

#[test]
fn a_surrogate_escape_is_undecodable() {
    assert_eq!(
        rewrite_command("cat $'\\ud800'"),
        Err(CredentialCause::Decode)
    );
}

#[test]
fn a_real_body_folds_its_joined_home_path() {
    let paths = interpreter_paths(
        "python -c 'import os; os.path.join(os.path.expanduser(\"~\"), \".gobby\")'",
        &fold_inline_source,
        &environment(),
    );
    let paths = paths.expect("the body folds");
    assert!(
        paths.iter().any(|path| path == "/synthetic/home/.gobby"),
        "{paths:?}"
    );
}

#[test]
fn a_real_body_past_the_value_limit_answers_fold() {
    let body = format!("\"{}\" + \"{}\"", "x".repeat(40_000), "y".repeat(40_000));
    assert_eq!(
        interpreter_paths(
            &format!("python -c '{body}'"),
            &fold_inline_source,
            &environment()
        ),
        Err(CredentialCause::Fold)
    );
}

// The assignment row is `_PATH_ASSIGNMENT.sub` at the Python fold-cap car.
#[test]
fn rewrites_follow_python_word_boundaries() {
    assert_eq!(drop_path_assignments("F=/x éF=/y G=z"), "/x éF=/y G=z");
    assert_eq!(
        promote_bare_credentials("cat bootstrap.yaml x/bootstrap.yaml .SECRET_KEK"),
        "cat ./bootstrap.yaml x/bootstrap.yaml ./.SECRET_KEK"
    );
    let (_, recursive) = rewrite_command("rglob -x").expect("rewrites");
    assert!(recursive);
    let (_, recursive) = rewrite_command("rg-like ripgrep2").expect("rewrites");
    assert!(!recursive);
}

// Each row is `_protected_target(Path(target), Path(root), start=start)` at the Python
// fold-cap car.
#[test]
fn protected_targets_match_python() {
    let root = "/synthetic/config";
    assert!(protected_target(
        "/synthetic/config/bootstrap.yaml",
        root,
        None
    ));
    assert!(protected_target(
        "/Synthetic/Config/a/.Secret_Kek",
        root,
        None
    ));
    assert!(!protected_target(
        "/synthetic/config/a/bootstrap.yaml",
        root,
        None
    ));
    assert!(protected_target(
        "/synthetic/*/bootstrap.yaml",
        root,
        Some(2)
    ));
    assert!(protected_target("/synthetic/*/x/.secret_*", root, Some(2)));
    assert!(!protected_target("/other/*/.secret_*", root, Some(2)));
}
