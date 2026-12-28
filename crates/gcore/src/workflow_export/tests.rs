use crate::HomeUnresolved;
use crate::home::{PosixHomeInputs, WindowsHomeInputs, posix_gobby_home, windows_gobby_home};

use super::{ExportError, ExportName, windows_stem_refused};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// Names with a separator, NUL, nothing, `.` or `..` are refused; leading dots, interior `..`,
/// backslashes, Unicode and whitespace are file names on Unix and are kept exactly.
#[test]
fn refuses_separator_and_dot_stems() {
    let refused: Vec<_> = ["a/b", "/a", "a/", "a\0b", "", ".", ".."]
        .into_iter()
        .map(|stem| {
            (
                stem,
                matches!(ExportName::new(stem), Err(ExportError::InvalidName)),
            )
        })
        .collect();
    assert!(refused.iter().all(|(_, refused)| *refused), "{refused:?}");

    let kept: Vec<_> = [
        ".hidden",
        "a..b",
        "a\\b",
        "r\u{e8}gle",
        " spaced ",
        "x.yaml",
    ]
    .into_iter()
    .map(|stem| {
        (
            stem,
            ExportName::new(stem)
                .ok()
                .map(|name| name.as_str().to_owned()),
        )
    })
    .collect();
    assert_eq!(
        kept,
        vec![
            (".hidden", Some(".hidden.yaml".to_owned())),
            ("a..b", Some("a..b.yaml".to_owned())),
            ("a\\b", Some("a\\b.yaml".to_owned())),
            ("r\u{e8}gle", Some("r\u{e8}gle.yaml".to_owned())),
            (" spaced ", Some(" spaced .yaml".to_owned())),
            ("x.yaml", Some("x.yaml.yaml".to_owned())),
        ]
    );
}

/// The Windows stem filter, run on every platform: a reserved character (`:` included, so no
/// stream alias), a code point below 32, or a device name before the first dot, matched
/// case-insensitively with trailing spaces trimmed, is refused. Names that only resemble a
/// device are kept.
#[test]
fn windows_workflow_stems_refuse_device_and_stream_aliases() {
    let mut devices: Vec<String> = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .into_iter()
        .map(String::from)
        .collect();
    for family in ["COM", "LPT"] {
        for suffix in ('0'..='9').chain(['\u{b9}', '\u{b2}', '\u{b3}']) {
            devices.push(format!("{family}{suffix}"));
        }
    }
    let mut refused = Vec::new();
    for device in &devices {
        refused.push(device.clone());
        refused.push(device.to_lowercase());
        refused.push(format!("{device}.tar"));
        refused.push(format!("{device}  .x.y"));
        refused.push(format!("{device} "));
    }
    for reserved in ['<', '>', ':', '"', '/', '\\', '|', '?', '*'] {
        refused.push(format!("a{reserved}b"));
    }
    refused.push("stream:$DATA".to_owned());
    refused.extend((0u8..32).map(|code| format!("a{}b", char::from(code))));
    let accepted: Vec<_> = refused
        .iter()
        .filter(|stem| !windows_stem_refused(stem))
        .collect();
    assert!(accepted.is_empty(), "accepted: {accepted:?}");

    let kept = [
        "CONSOLE",
        "COM10",
        "LPT",
        "nul_",
        "a.con",
        "x.CON",
        "COM\u{2074}",
        "con-fig",
        " spaced",
    ];
    let wrongly: Vec<_> = kept
        .into_iter()
        .filter(|stem| windows_stem_refused(stem))
        .collect();
    assert!(wrongly.is_empty(), "refused: {wrongly:?}");
}

/// `paths.py:103-108` with injected POSIX inputs: a blank or missing value is `~/.gobby`; a
/// configured value keeps inner whitespace and relativity and expands a leading tilde from
/// `HOME`, the real uid's account, or a named account; an unresolved tilde is `HomeUnresolved`.
#[test]
fn python_gobby_home_matches_configured_default_and_tilde() {
    let accounts = |name: Option<&[u8]>| match name {
        None => Some(b"/accounts/me".to_vec()),
        Some(b"other") => Some(b"/accounts/other/".to_vec()),
        Some(_) => None,
    };
    let no_accounts = |_: Option<&[u8]>| None;
    let with_home = PosixHomeInputs {
        home: Some(b"/home/me"),
        account: &accounts,
    };
    let no_home = PosixHomeInputs {
        home: None,
        account: &accounts,
    };
    let nothing = PosixHomeInputs {
        home: None,
        account: &no_accounts,
    };
    let empty_home = PosixHomeInputs {
        home: Some(b""),
        account: &accounts,
    };
    let tilde_home = PosixHomeInputs {
        home: Some(b"~foo"),
        account: &accounts,
    };
    let posix = |configured: Option<&str>, inputs: &PosixHomeInputs<'_>| {
        posix_gobby_home(configured.map(str::as_bytes), inputs)
            .map(|path| String::from_utf8_lossy(&path).into_owned())
            .map_err(|error| error.to_string())
    };
    let unresolved = Err(HomeUnresolved.to_string());
    let posix_cases = vec![
        (posix(None, &with_home), Ok("/home/me/.gobby".to_owned())),
        (
            posix(Some(""), &with_home),
            Ok("/home/me/.gobby".to_owned()),
        ),
        (
            posix(Some(" \t "), &with_home),
            Ok("/home/me/.gobby".to_owned()),
        ),
        (posix(None, &no_home), Ok("/accounts/me/.gobby".to_owned())),
        (
            posix(Some("/srv/g h"), &with_home),
            Ok("/srv/g h".to_owned()),
        ),
        (posix(Some(" rel/g "), &with_home), Ok(" rel/g ".to_owned())),
        (posix(Some("~/x"), &with_home), Ok("/home/me/x".to_owned())),
        (posix(Some("~"), &no_home), Ok("/accounts/me".to_owned())),
        (
            posix(Some("~other/x"), &with_home),
            Ok("/accounts/other/x".to_owned()),
        ),
        (posix(Some("~unknown/x"), &with_home), unresolved.clone()),
        (posix(Some("~"), &nothing), unresolved.clone()),
        (posix(None, &nothing), unresolved.clone()),
        // pathlib expands the first parsed component: leading `.` parts are skipped, and a
        // later or rooted `~` is literal.
        (
            posix(Some("./~/x"), &with_home),
            Ok("/home/me/x".to_owned()),
        ),
        (posix(Some("a/~/x"), &with_home), Ok("a/~/x".to_owned())),
        (posix(Some("/~/x"), &with_home), Ok("/~/x".to_owned())),
        // An empty HOME expands to the root.
        (posix(Some("~/x"), &empty_home), Ok("/x".to_owned())),
        // Path.home() refuses only an exact `~`; a configured tilde refuses any `~` result.
        (posix(None, &tilde_home), Ok("~foo/.gobby".to_owned())),
        (posix(Some("~/x"), &tilde_home), unresolved.clone()),
    ];
    let (posix_got, posix_want): (Vec<_>, Vec<_>) = posix_cases.into_iter().unzip();
    assert_eq!(posix_got, posix_want);
}

/// `paths.py:103-108` with injected Windows inputs, as `ntpath.expanduser` reads them:
/// `USERPROFILE`, else `HOMEDRIVE` and `HOMEPATH`, with `USERNAME` for a named account.
#[test]
fn python_gobby_home_matches_windows_inputs() {
    let unresolved = Err(HomeUnresolved.to_string());
    let profile = wide(r"C:\Users\me");
    let me = wide("me");
    let you = wide("you");
    let drive = wide("D:");
    let homepath = wide(r"\Homes\me");
    let windows = |configured: Option<&str>, inputs: &WindowsHomeInputs<'_>| {
        windows_gobby_home(configured.map(wide).as_deref(), inputs)
            .map(|path| String::from_utf16_lossy(&path))
            .map_err(|error| error.to_string())
    };
    let profiled = WindowsHomeInputs {
        userprofile: Some(&profile),
        username: Some(&me),
        ..WindowsHomeInputs::default()
    };
    let mismatched = WindowsHomeInputs {
        userprofile: Some(&profile),
        username: Some(&you),
        ..WindowsHomeInputs::default()
    };
    let drive_path = WindowsHomeInputs {
        homedrive: Some(&drive),
        homepath: Some(&homepath),
        ..WindowsHomeInputs::default()
    };
    let empty = wide("");
    let empty_profile = WindowsHomeInputs {
        userprofile: Some(&empty),
        username: Some(&me),
        ..WindowsHomeInputs::default()
    };
    let tilde = wide("~foo");
    let tilde_profile = WindowsHomeInputs {
        userprofile: Some(&tilde),
        username: Some(&me),
        ..WindowsHomeInputs::default()
    };
    let windows_cases = vec![
        (
            windows(None, &profiled),
            Ok(r"C:\Users\me\.gobby".to_owned()),
        ),
        (
            windows(Some(r"~\x"), &profiled),
            Ok(r"C:\Users\me\x".to_owned()),
        ),
        (
            windows(Some(r"~other\x"), &profiled),
            Ok(r"C:\Users\other\x".to_owned()),
        ),
        (
            windows(Some(r"~you\x"), &mismatched),
            Ok(r"C:\Users\me\x".to_owned()),
        ),
        (
            windows(Some("~"), &drive_path),
            Ok(r"D:\Homes\me".to_owned()),
        ),
        (windows(Some(r"E:\g"), &profiled), Ok(r"E:\g".to_owned())),
        (windows(Some(r"~other\x"), &mismatched), unresolved.clone()),
        (
            windows(None, &WindowsHomeInputs::default()),
            unresolved.clone(),
        ),
        (
            windows(Some("~"), &WindowsHomeInputs::default()),
            unresolved.clone(),
        ),
        // The first parsed component, below no drive and no root.
        (
            windows(Some(r".\~\x"), &profiled),
            Ok(r"C:\Users\me\x".to_owned()),
        ),
        (windows(Some(r"C:~\x"), &profiled), Ok(r"C:~\x".to_owned())),
        (windows(Some(r"\~\x"), &profiled), Ok(r"\~\x".to_owned())),
        // An empty USERPROFILE is an empty relative base, so the tail stays relative.
        (windows(Some(r"~\x"), &empty_profile), Ok("x".to_owned())),
        // Path.home() refuses only an exact `~`.
        (windows(None, &tilde_profile), Ok(r"~foo\.gobby".to_owned())),
        (windows(Some(r"~\x"), &tilde_profile), unresolved),
    ];
    let (windows_got, windows_want): (Vec<_>, Vec<_>) = windows_cases.into_iter().unzip();
    assert_eq!(windows_got, windows_want);
}

#[test]
fn python_gobby_home_preserves_the_windows_drive_root_for_named_tilde() {
    let profile = wide(r"C:\Josh");
    let username = wide("Josh");
    let inputs = WindowsHomeInputs {
        userprofile: Some(&profile),
        username: Some(&username),
        ..WindowsHomeInputs::default()
    };

    assert_eq!(
        [
            windows_gobby_home(Some(&wide("~Other")), &inputs).unwrap(),
            windows_gobby_home(Some(&wide(r"~Other\data")), &inputs).unwrap(),
        ],
        [wide(r"C:\Other"), wide(r"C:\Other\data")],
    );
}

/// The platform resolver keeps a configured path that has no tilde, without reading any home
/// input, and refuses nothing for it.
#[test]
fn python_gobby_home_keeps_a_configured_path_without_tilde() {
    let configured = std::env::temp_dir().join("configured gobby home");
    let resolved =
        super::python_gobby_home(Some(configured.as_os_str())).map_err(|error| error.to_string());
    assert_eq!(resolved, Ok(configured));
}

/// On Windows a workflow hold refuses a stem the Windows filter names before any I/O, however
/// the name was built; a coverage hold keeps the portable rules and admits `COM0.coverage`.
#[cfg(windows)]
#[test]
fn windows_stem_policy_governs_only_workflow_holds() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let checkout = temp.path();
    let workflows = super::ExportRoot::hold(
        super::ExportScope::Project(checkout),
        super::ExportKind::Rule,
    )?;
    for stem in ["CON", "com1.backup", "a\\b", "x:y"] {
        let name = ExportName::new(stem)?;
        let replaced = workflows.replace(&name, b"refused");
        assert!(
            matches!(replaced, Err(ExportError::InvalidName)),
            "{stem}: {replaced:?}"
        );
        let observed = workflows.observe(&name);
        assert!(
            matches!(observed, Err(ExportError::InvalidName)),
            "{stem}: {observed:?}"
        );
    }
    let rules = checkout.join(".gobby").join("workflows").join("rules");
    assert_eq!(std::fs::read_dir(rules)?.count(), 0);

    let coverage = super::ExportRoot::hold_coverage_manifest(checkout, "project-1", "task-1")?;
    let name = ExportName::new("COM0.coverage")?;
    coverage.replace(&name, b"kept")?;
    assert!(coverage.observe(&name)?.is_some());
    Ok(())
}

#[cfg(unix)]
mod fixture {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};

    /// A canonical scratch directory: the export walk is lexical, so no symlinked prefix
    /// (macOS `/var`) may stand in its path.
    pub fn scratch() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().expect("scratch directory");
        let base = fs::canonicalize(temp.path()).expect("canonical scratch directory");
        (temp, base)
    }

    pub fn dir_with_mode(path: &Path, mode: u32) -> PathBuf {
        fs::create_dir_all(path).expect("fixture directory");
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("fixture mode");
        path.to_path_buf()
    }

    pub fn mode_of(path: &Path) -> Option<u32> {
        fs::symlink_metadata(path)
            .ok()
            .filter(fs::Metadata::is_dir)
            .map(|meta| meta.permissions().mode() & 0o7777)
    }

    /// The script that names `directory`'s group the effective user's private group.
    pub fn private_group_of(directory: &Path) -> crate::files_home::export_unix::Lookup {
        use std::os::unix::fs::MetadataExt as _;
        let gid = fs::metadata(directory).expect("fixture metadata").gid();
        crate::files_home::export_unix::Lookup {
            user: b"me".to_vec(),
            primary_gid: gid,
            entry: Some(crate::files_home::export_unix::GroupEntry {
                gid,
                name: b"me".to_vec(),
                members: Vec::new(),
            }),
        }
    }
}

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
use super::{ExportKind, ExportRoot, ExportScope};
#[cfg(unix)]
use crate::files_home::hook::{Action, Hook, Point};
#[cfg(unix)]
use crate::files_home::{FilesHome, FilesHomeError, Untrusted};

#[cfg(unix)]
fn refusal(outcome: Result<ExportRoot, ExportError>) -> Option<String> {
    match outcome {
        Ok(_) => None,
        Err(ExportError::Files(error)) => Some(format!("{error:?}")),
        Err(error) => Some(format!("{error:?}")),
    }
}

#[cfg(unix)]
fn untrusted(kind: Untrusted) -> Option<String> {
    Some(format!("{:?}", FilesHomeError::Untrusted(kind)))
}

/// A hook that answers `action` at the `nth` firing of `point` (counted from 0).
#[cfg(unix)]
fn at_nth(point: Point, nth: usize, action: fn() -> Action) -> Hook {
    let mut seen = 0;
    Box::new(move |fired| {
        if fired != point {
            return Action::Proceed;
        }
        seen += 1;
        if seen == nth + 1 {
            action()
        } else {
            Action::Proceed
        }
    })
}

/// A symlinked `.gobby` or kind directory is refused, and nothing is created through it.
#[cfg(unix)]
#[test]
fn refuses_symlinked_component_before_mutation() {
    let (_temp, base) = fixture::scratch();
    let outside = fixture::dir_with_mode(&base.join("outside"), 0o700);
    let checkout = fixture::dir_with_mode(&base.join("checkout"), 0o700);
    std::os::unix::fs::symlink(&outside, checkout.join(".gobby")).expect("fixture link");
    let linked_dot = refusal(ExportRoot::hold(
        ExportScope::Project(&checkout),
        ExportKind::Rule,
    ));

    let other = fixture::dir_with_mode(&base.join("other"), 0o700);
    fixture::dir_with_mode(&other.join(".gobby/workflows"), 0o700);
    std::os::unix::fs::symlink(&outside, other.join(".gobby/workflows/rules")).expect("link");
    let linked_kind = refusal(ExportRoot::hold(
        ExportScope::Project(&other),
        ExportKind::Rule,
    ));

    let symlink = Some(format!("{:?}", FilesHomeError::Symlink));
    assert_eq!((linked_dot, linked_kind), (symlink.clone(), symlink));
    let outside_entries = fs::read_dir(&outside).map(Iterator::count).ok();
    assert_eq!(
        outside_entries,
        Some(0),
        "nothing was created through the link"
    );
}

/// An anchor whose owner is not the effective uid is refused before any component is created.
#[cfg(unix)]
#[test]
fn refuses_foreign_owned_anchor() {
    let (_temp, base) = fixture::scratch();
    let checkout = fixture::dir_with_mode(&base.join("checkout"), 0o700);
    let outcome = refusal(ExportRoot::hold_hooked(
        ExportScope::Project(&checkout),
        ExportKind::Rule,
        at_nth(Point::ExportAnchor, 0, || Action::ForeignOwner),
    ));
    assert_eq!(outcome, untrusted(Untrusted::RootOwner));
    assert_eq!(fixture::mode_of(&checkout.join(".gobby")), None);
}

/// When the anchor is `/` itself, the root passes the anchor gate: it must be owned by the
/// effective uid, and `ExportAnchor` fires there. With no suffix and no anchor creation the
/// walk writes nothing, whatever the gate decides.
#[cfg(unix)]
#[test]
fn the_root_as_anchor_passes_the_anchor_gate() {
    let outcome = FilesHome::hold_export_hooked(
        Path::new("/"),
        false,
        &[],
        at_nth(Point::ExportAnchor, 0, || Action::ForeignOwner),
    )
    .err()
    .map(|error| format!("{error:?}"));
    assert_eq!(outcome, untrusted(Untrusted::RootOwner));
}

/// Each suffix component (`.gobby`, `workflows`, the kind directory, and the coverage
/// manifest's components) whose owner is not the effective uid is refused.
#[cfg(unix)]
#[test]
fn refuses_foreign_owned_suffix_component() {
    let (_temp, base) = fixture::scratch();
    let checkout = fixture::dir_with_mode(&base.join("checkout"), 0o700);
    fixture::dir_with_mode(&checkout.join(".gobby/workflows/rules"), 0o755);
    fixture::dir_with_mode(&checkout.join(".gobby/plans/coverage/p1/t1"), 0o755);
    let mut outcomes = Vec::new();
    for nth in 0..3 {
        outcomes.push(refusal(ExportRoot::hold_hooked(
            ExportScope::Project(&checkout),
            ExportKind::Rule,
            at_nth(Point::ExportComponent, nth, || Action::ForeignOwner),
        )));
    }
    for nth in 0..5 {
        outcomes.push(refusal(ExportRoot::hold_coverage_manifest_hooked(
            &checkout,
            "p1",
            "t1",
            at_nth(Point::ExportComponent, nth, || Action::ForeignOwner),
        )));
    }
    assert_eq!(outcomes, vec![untrusted(Untrusted::RootOwner); 8]);
}

/// A 0775 component, above the anchor or in the suffix, is admitted when its group is the
/// effective user's private group.
#[cfg(unix)]
#[test]
fn accepts_0775_private_group_component() {
    let (_temp, base) = fixture::scratch();
    let parent = fixture::dir_with_mode(&base.join("parent"), 0o775);
    let checkout = fixture::dir_with_mode(&parent.join("checkout"), 0o700);
    let dot = fixture::dir_with_mode(&checkout.join(".gobby"), 0o775);
    let _script = crate::files_home::export_unix::script_lookup(fixture::private_group_of(&dot));
    let held = refusal(ExportRoot::hold(
        ExportScope::Project(&checkout),
        ExportKind::Rule,
    ));
    assert_eq!(held, None);
    // The created mode depends on the inherited umask; the umask-002 child test pins it.
    assert!(fixture::mode_of(&dot.join("workflows/rules")).is_some());
}

/// With no private group (the default script), a 0775 component above the anchor, the anchor
/// itself, or a suffix component is refused.
#[cfg(unix)]
#[test]
fn refuses_0775_shared_group_component() {
    let (_temp, base) = fixture::scratch();
    let mut outcomes = Vec::new();
    for (case, shared) in ["parent", "parent/checkout", "parent/checkout/.gobby"]
        .iter()
        .enumerate()
    {
        let root = base.join(format!("case{case}"));
        let checkout = fixture::dir_with_mode(&root.join("parent/checkout"), 0o700);
        fixture::dir_with_mode(&root.join("parent"), 0o755);
        fixture::dir_with_mode(&checkout.join(".gobby"), 0o755);
        fixture::dir_with_mode(&root.join(shared), 0o775);
        outcomes.push(refusal(ExportRoot::hold(
            ExportScope::Project(&checkout),
            ExportKind::Rule,
        )));
    }
    assert_eq!(outcomes, vec![untrusted(Untrusted::AncestorWritable); 3]);
}

/// A 0777 component is refused with or without a private group.
#[cfg(unix)]
#[test]
fn refuses_0777_component() {
    let (_temp, base) = fixture::scratch();
    let mut outcomes = Vec::new();
    for private in [false, true] {
        for shared in ["parent", "parent/checkout/.gobby"] {
            let root = base.join(format!("{private}-{}", shared.len()));
            let checkout = fixture::dir_with_mode(&root.join("parent/checkout"), 0o700);
            fixture::dir_with_mode(&root.join("parent"), 0o755);
            fixture::dir_with_mode(&checkout.join(".gobby"), 0o755);
            let open = fixture::dir_with_mode(&root.join(shared), 0o777);
            let _script = private.then(|| {
                crate::files_home::export_unix::script_lookup(fixture::private_group_of(&open))
            });
            outcomes.push(refusal(ExportRoot::hold(
                ExportScope::Project(&checkout),
                ExportKind::Rule,
            )));
        }
    }
    assert_eq!(outcomes, vec![untrusted(Untrusted::AncestorWritable); 4]);
}

/// Every kind maps to its directory, project and global, and a missing configured home is
/// created; nothing is written outside the scope.
#[cfg(unix)]
#[test]
fn holds_every_kind_in_project_and_global_scope() {
    let (_temp, base) = fixture::scratch();
    let checkout = fixture::dir_with_mode(&base.join("checkout"), 0o700);
    let home = base.join("fresh/home");
    let kinds = [
        (ExportKind::Rule, "rules"),
        (ExportKind::Variable, "variables"),
        (ExportKind::Agent, "agents"),
        (ExportKind::Pipeline, "pipelines"),
    ];
    let mut held = Vec::new();
    for (kind, directory) in kinds {
        let project = refusal(ExportRoot::hold(ExportScope::Project(&checkout), kind));
        let global = refusal(ExportRoot::hold(ExportScope::Global(&home), kind));
        held.push((
            directory,
            project,
            global,
            fixture::mode_of(&checkout.join(".gobby/workflows").join(directory)).is_some(),
            fixture::mode_of(&home.join("workflows").join(directory)).is_some(),
        ));
    }
    assert_eq!(
        held,
        kinds
            .map(|(_, directory)| (directory, None, None, true, true))
            .to_vec()
    );
    let mut top: Vec<_> = fs::read_dir(&base)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.file_name())
                .collect()
        })
        .unwrap_or_default();
    top.sort();
    assert_eq!(
        top,
        ["checkout", "fresh"].map(std::ffi::OsString::from).to_vec()
    );
}

/// A project checkout that does not exist is refused, and nothing is created.
#[cfg(unix)]
#[test]
fn refuses_a_missing_project_checkout() {
    let (_temp, base) = fixture::scratch();
    let missing = base.join("missing");
    let outcome = refusal(ExportRoot::hold(
        ExportScope::Project(&missing),
        ExportKind::Agent,
    ));
    assert_eq!(outcome, untrusted(Untrusted::NotDirectory));
    assert_eq!(fixture::mode_of(&missing), None);
}

/// The coverage constructor admits every `_sanitize` output shape, holds only
/// `<checkout>/.gobby/plans/coverage/<project>/<root_task>`, and refuses anything `_sanitize`
/// cannot produce before creating anything.
#[cfg(unix)]
#[test]
fn admits_only_scoped_coverage_manifest_components() {
    let (_temp, base) = fixture::scratch();
    let checkout = fixture::dir_with_mode(&base.join("checkout"), 0o700);
    let long = format!("{}-{}", "a".repeat(56), "1f2e3d4");
    let admitted = [
        "proj-1",
        "26174",
        "CON_",
        "lpt9_",
        "COM0",
        "a.b",
        "x",
        long.as_str(),
    ];
    let held: Vec<_> = admitted
        .iter()
        .map(|component| {
            let outcome = refusal(ExportRoot::hold_coverage_manifest(
                &checkout, component, "t1",
            ));
            let made = fixture::mode_of(
                &checkout
                    .join(".gobby/plans/coverage")
                    .join(component)
                    .join("t1"),
            );
            (*component, outcome, made.is_some())
        })
        .collect();
    assert_eq!(
        held,
        admitted.map(|component| (component, None, true)).to_vec()
    );

    let refused_components = [
        "", ".", "..", "a/b", "#12", "-x", "x.", "_x", "con", "a b", "\u{e9}",
    ];
    let other = fixture::dir_with_mode(&base.join("other"), 0o700);
    let refused: Vec<_> = refused_components
        .iter()
        .flat_map(|bad| {
            [
                ExportRoot::hold_coverage_manifest(&other, bad, "t1"),
                ExportRoot::hold_coverage_manifest(&other, "p1", bad),
            ]
        })
        .map(|outcome| matches!(outcome, Err(ExportError::InvalidComponent)))
        .collect();
    assert_eq!(refused, vec![true; refused_components.len() * 2]);
    assert_eq!(fixture::mode_of(&other.join(".gobby")), None);
}

/// Created components start at 0755 and lose only what the umask clears: under umask 002 they
/// are 0755, where Python's are 0775. The umask is process-wide, so the export runs in a child.
#[cfg(unix)]
#[test]
fn created_components_are_0755_under_umask_002() {
    const CHILD: &str = "GOBBY_TEST_S16_UMASK_CHILD";
    if let Some(checkout) = std::env::var_os(CHILD) {
        // SAFETY: umask has no memory-safety preconditions; this child process is single-purpose.
        unsafe { libc::umask(0o002) };
        let held = ExportRoot::hold(ExportScope::Project(Path::new(&checkout)), ExportKind::Rule);
        std::process::exit(if held.is_ok() { 0 } else { 3 });
    }
    let (_temp, base) = fixture::scratch();
    let checkout = fixture::dir_with_mode(&base.join("checkout"), 0o700);
    let status = std::env::current_exe().and_then(|exe| {
        std::process::Command::new(exe)
            .args([
                "--exact",
                "workflow_export::tests::created_components_are_0755_under_umask_002",
                "--nocapture",
            ])
            .env(CHILD, &checkout)
            .status()
    });
    assert!(
        status.is_ok_and(|status| status.success()),
        "the child export succeeds"
    );
    let modes = [".gobby", ".gobby/workflows", ".gobby/workflows/rules"]
        .map(|component| fixture::mode_of(&checkout.join(component)));
    assert_eq!(modes, [Some(0o755); 3]);
}

/// Byte publication and checked unlink, kept in a sibling file.
#[cfg(unix)]
#[path = "publication_tests.rs"]
mod publication;
