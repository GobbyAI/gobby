//! The optional codesign_identity and the signer that uses it (#26814).
//!
//! `VECTORS` is inlined, byte for byte, from Python's twin
//! (tests/install/test_codesign_identity.py). Change both together.
//! Expected outcomes: "adhoc", "id:<value>", or "refused:<kind>".

use std::cell::RefCell;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use super::{
    CodesignIdentity, IdentityRefusal, MAX_IDENTITY_CHARS, read_codesign_identity, read_for_owner,
    sign_with,
};
use crate::installed_set::{OUTPUT_LIMIT, ProbeError};

const SENTINEL: &str = "Developer ID Application: Sentinel Example (SENTINEL99)";
const MANAGED_MEMBERS: [&str; 6] = ["gcode", "gdaemon", "ghook", "gclient", "gmcp", "gterm"];
const BOOL_WORDS: [&str; 18] = [
    "yes", "Yes", "YES", "no", "No", "NO", "true", "True", "TRUE", "false", "False", "FALSE", "on",
    "On", "ON", "off", "Off", "OFF",
];

#[rustfmt::skip]
const VECTORS: &[(&str, &[u8], &str)] = &[
    ("empty_file", b"", "adhoc"),
    ("comment_only", b"# nothing here\n", "adhoc"),
    ("bare_document_start", b"---\n", "adhoc"),
    ("root_tilde", b"~\n", "adhoc"),
    ("root_null", b"null\n", "adhoc"),
    ("root_explicit_null", b"!!null ''\n", "adhoc"),
    ("root_scalar", b"A\n", "refused:unreadable"),
    ("root_sequence", b"- a\n", "refused:unreadable"),
    ("root_custom_tag", b"!foo {codesign_identity: A}\n", "refused:unreadable"),
    ("root_nonspecific_tag", b"! {codesign_identity: A}\n", "refused:unreadable"),
    ("root_map_tag", b"!!map {codesign_identity: A}\n", "id:A"),
    ("flow_root", b"{codesign_identity: A, other: 1}\n", "id:A"),
    ("explicit_document", b"---\ncodesign_identity: A\n...\n", "id:A"),
    ("second_document", b"codesign_identity: A\n---\nx: 1\n", "refused:unreadable"),
    ("second_empty_document", b"codesign_identity: A\n---\n", "refused:unreadable"),
    ("later_parse_error", b"codesign_identity: A\nother: [\n", "refused:unreadable"),
    ("no_key", b"other: 1\n", "adhoc"),
    ("plain", b"codesign_identity: Gobby Test\n", "id:Gobby Test"),
    ("double_quoted_real", b"codesign_identity: \"Developer ID Application: Gobby Test (TEAM123456)\"\n", "id:Developer ID Application: Gobby Test (TEAM123456)"),
    ("single_quoted", b"codesign_identity: 'A B'\n", "id:A B"),
    ("verbatim_spaces", b"codesign_identity: \" A \"\n", "id: A "),
    ("literal_keep_newline", b"codesign_identity: |\n  A\n", "refused:control_character"),
    ("literal_strip", b"codesign_identity: |-\n  A\n", "id:A"),
    ("folded_strip", b"codesign_identity: >-\n  A\n  B\n", "id:A B"),
    ("str_tag_number", b"codesign_identity: !!str 12\n", "id:12"),
    ("verbatim_str_tag", b"codesign_identity: !<tag:yaml.org,2002:str> A\n", "id:A"),
    ("quoted_yes", b"codesign_identity: \"yes\"\n", "id:yes"),
    ("quoted_one", b"codesign_identity: '1'\n", "id:1"),
    ("multibyte", b"codesign_identity: \xc3\xa9\n", "id:\u{e9}"),
    ("c1_is_not_control", b"codesign_identity: \"\\u0080\"\n", "id:\u{80}"),
    ("null_tilde", b"codesign_identity: ~\n", "adhoc"),
    ("null_word", b"codesign_identity: null\n", "adhoc"),
    ("null_title", b"codesign_identity: Null\n", "adhoc"),
    ("null_upper", b"codesign_identity: NULL\n", "adhoc"),
    ("null_empty", b"codesign_identity:\n", "adhoc"),
    ("null_tag_empty", b"codesign_identity: !!null ''\n", "adhoc"),
    ("null_tag_text", b"codesign_identity: !!null x\n", "adhoc"),
    ("null_mixed_case_is_text", b"codesign_identity: nUll\n", "id:nUll"),
    ("tilde_inside_text", b"codesign_identity: a~b\n", "id:a~b"),
    ("int_hex", b"codesign_identity: 0x1F\n", "refused:not_string"),
    ("int_negative_hex", b"codesign_identity: -0x1F\n", "refused:not_string"),
    ("int_octal", b"codesign_identity: 012\n", "refused:not_string"),
    ("int_binary", b"codesign_identity: 0b101\n", "refused:not_string"),
    ("int_underscore", b"codesign_identity: 1_000\n", "refused:not_string"),
    ("int_plus", b"codesign_identity: +1\n", "refused:not_string"),
    ("int_zero", b"codesign_identity: 0\n", "refused:not_string"),
    ("int_sexagesimal", b"codesign_identity: 1:30\n", "refused:not_string"),
    ("float_exponent", b"codesign_identity: 1.0e+3\n", "refused:not_string"),
    ("float_underscore", b"codesign_identity: 1_0.5\n", "refused:not_string"),
    ("float_trailing_dot", b"codesign_identity: 1.\n", "refused:not_string"),
    ("float_leading_dot", b"codesign_identity: .5\n", "refused:not_string"),
    ("float_inf", b"codesign_identity: .inf\n", "refused:not_string"),
    ("float_negative_inf", b"codesign_identity: -.Inf\n", "refused:not_string"),
    ("float_plus_inf", b"codesign_identity: +.INF\n", "refused:not_string"),
    ("float_nan", b"codesign_identity: .NaN\n", "refused:not_string"),
    ("float_sexagesimal", b"codesign_identity: 190:20:30.15\n", "refused:not_string"),
    ("timestamp_date", b"codesign_identity: 2001-12-14\n", "refused:not_string"),
    ("timestamp_impossible_date", b"codesign_identity: 2001-13-45\n", "refused:not_string"),
    ("timestamp_spaced", b"codesign_identity: 2001-12-14 21:59:43.10 -5\n", "refused:not_string"),
    ("timestamp_lower_t", b"codesign_identity: 2001-12-14t21:59:43.10-05:00\n", "refused:not_string"),
    ("value_equals", b"codesign_identity: =\n", "refused:not_string"),
    ("merge_as_value", b"codesign_identity: <<\n", "refused:not_string"),
    ("plain_y", b"codesign_identity: y\n", "id:y"),
    ("plain_upper_y", b"codesign_identity: Y\n", "id:Y"),
    ("plain_n", b"codesign_identity: n\n", "id:n"),
    ("exponent_without_dot", b"codesign_identity: 1e3\n", "id:1e3"),
    ("yaml12_octal_is_text", b"codesign_identity: 0o17\n", "id:0o17"),
    ("lone_dot", b"codesign_identity: .\n", "id:."),
    ("bare_hex_prefix", b"codesign_identity: 0x\n", "id:0x"),
    ("sexagesimal_out_of_range", b"codesign_identity: 1:60\n", "id:1:60"),
    ("short_date", b"codesign_identity: 2001-1-1\n", "id:2001-1-1"),
    ("tag_int", b"codesign_identity: !!int 5\n", "refused:not_string"),
    ("tag_float", b"codesign_identity: !!float 1\n", "refused:not_string"),
    ("tag_bool", b"codesign_identity: !!bool yes\n", "refused:not_string"),
    ("tag_binary", b"codesign_identity: !!binary QQ==\n", "refused:not_string"),
    ("tag_timestamp", b"codesign_identity: !!timestamp 2001-12-14\n", "refused:not_string"),
    ("tag_python", b"codesign_identity: !!python/name:builtins.len\n", "refused:not_string"),
    ("tag_custom", b"codesign_identity: !custom A\n", "refused:not_string"),
    ("tag_nonspecific_text", b"codesign_identity: ! A\n", "refused:not_string"),
    ("tag_nonspecific_plain_bool", b"codesign_identity: ! yes\n", "refused:not_string"),
    ("tag_nonspecific_quoted_bool", b"codesign_identity: ! \"yes\"\n", "refused:not_string"),
    ("tag_handle_redirected", b"%TAG !! tag:example.com,2000:\n---\ncodesign_identity: !!str A\n", "refused:not_string"),
    ("flow_sequence", b"codesign_identity: [a]\n", "refused:not_string"),
    ("empty_flow_sequence", b"codesign_identity: []\n", "refused:not_string"),
    ("flow_mapping", b"codesign_identity: {a: 1}\n", "refused:not_string"),
    ("block_sequence", b"codesign_identity:\n  - a\n", "refused:not_string"),
    ("anchored_sequence", b"codesign_identity: &a [x]\n", "refused:not_string"),
    ("anchor_on_value", b"codesign_identity: &a A\n", "id:A"),
    ("alias_value", b"x: &a A\ncodesign_identity: *a\n", "refused:unreadable"),
    ("alias_under_unrelated_key", b"other: &b 1\nlist: [*b]\ncodesign_identity: A\n", "id:A"),
    ("single_quoted_key", b"'codesign_identity': A\n", "id:A"),
    ("double_quoted_key", b"\"codesign_identity\": A\n", "id:A"),
    ("str_tagged_key", b"!!str codesign_identity: A\n", "id:A"),
    ("complex_key_form", b"? codesign_identity\n: A\n", "id:A"),
    ("space_before_colon", b"codesign_identity : A\n", "id:A"),
    ("case_variant_key", b"Codesign_identity: A\n", "adhoc"),
    ("nested_flow_key", b"other: {codesign_identity: A}\n", "adhoc"),
    ("nested_block_key", b"other:\n  codesign_identity: A\n", "adhoc"),
    ("alias_key_matching", b"x: &a codesign_identity\n*a : A\n", "refused:unreadable"),
    ("alias_key_unrelated", b"x: &a y\n*a : 1\ncodesign_identity: A\n", "refused:unreadable"),
    ("sequence_key", b"[codesign_identity]: A\n", "refused:unreadable"),
    ("mapping_key", b"? {a: 1}\n: x\ncodesign_identity: A\n", "refused:unreadable"),
    ("int_tagged_key", b"!!int codesign_identity: A\n", "refused:unreadable"),
    ("nonspecific_tagged_key", b"! codesign_identity: A\n", "refused:unreadable"),
    ("redirected_str_key", b"%TAG !! tag:example.com,2000:\n---\n!!str codesign_identity: A\n", "refused:unreadable"),
    ("tagged_unrelated_key", b"!!int 5: x\ncodesign_identity: A\n", "id:A"),
    ("duplicate_key", b"codesign_identity: A\ncodesign_identity: B\n", "refused:unreadable"),
    ("duplicate_key_quoted", b"codesign_identity: A\n'codesign_identity': B\n", "refused:unreadable"),
    ("merge_carrying_key", b"<<: {codesign_identity: A}\n", "refused:unreadable"),
    ("merge_unrelated", b"<<: {x: 1}\ncodesign_identity: A\n", "refused:unreadable"),
    ("tagged_merge", b"!!merge <<: {x: 1}\ncodesign_identity: A\n", "refused:unreadable"),
    ("quoted_merge_is_text", b"'<<': x\ncodesign_identity: A\n", "id:A"),
    ("unrelated_impossible_date", b"other: 2001-13-45\ncodesign_identity: A\n", "id:A"),
    ("unrelated_equals", b"other: =\ncodesign_identity: A\n", "id:A"),
    ("unrelated_bad_int_tag", b"other: !!int x\ncodesign_identity: A\n", "id:A"),
    ("unrelated_python_tag", b"other: !!python/name:builtins.len\ncodesign_identity: A\n", "id:A"),
    ("unrelated_custom_tag", b"other: !custom [1]\ncodesign_identity: A\n", "id:A"),
    ("utf8_bom", b"\xef\xbb\xbfcodesign_identity: A\n", "id:A"),
    ("latin1_byte", b"codesign_identity: \xe9\n", "refused:unreadable"),
    ("nul_byte", b"codesign_identity: A\x00\n", "refused:unreadable"),
    ("empty_string", b"codesign_identity: ''\n", "refused:empty"),
    ("spaces_only", b"codesign_identity: \"   \"\n", "refused:empty"),
    ("nbsp_only", b"codesign_identity: \"\\u00a0\"\n", "refused:empty"),
    ("nel_only", b"codesign_identity: \"\\u0085\"\n", "refused:empty"),
    ("line_separator_only", b"codesign_identity: \"\\u2028\"\n", "refused:empty"),
    ("ideographic_space_only", b"codesign_identity: \"\\u3000\"\n", "refused:empty"),
    ("tab_only", b"codesign_identity: \"\\t\"\n", "refused:control_character"),
    ("tab_inside", b"codesign_identity: \"a\\tb\"\n", "refused:control_character"),
    ("delete", b"codesign_identity: \"a\\x7f\"\n", "refused:control_character"),
    ("nul_escape", b"codesign_identity: \"a\\0\"\n", "refused:control_character"),
    ("start_of_heading", b"codesign_identity: \"a\\x01\"\n", "refused:control_character"),
    ("unit_separator", b"codesign_identity: \"\\x1f\"\n", "refused:control_character"),
    ("leading_dash", b"codesign_identity: -A\n", "refused:leading_dash"),
    ("lone_dash", b"codesign_identity: \"-\"\n", "refused:leading_dash"),
    ("dash_and_control", b"codesign_identity: \"-A\\x01\"\n", "refused:control_character"),
    ("space_then_dash", b"codesign_identity: \" -A\"\n", "id: -A"),
];

/// Vectors too long to inline; Python's twin builds the same ones the same way.
fn generated_vectors() -> Vec<(String, Vec<u8>, String)> {
    let mut vectors: Vec<(String, Vec<u8>, String)> = BOOL_WORDS
        .iter()
        .map(|word| {
            (
                format!("bool_{word}"),
                format!("codesign_identity: {word}\n").into_bytes(),
                "refused:not_string".to_owned(),
            )
        })
        .collect();
    let digits = "9".repeat(5000);
    vectors.push((
        "int_5000_digits".to_owned(),
        format!("codesign_identity: {digits}\n").into_bytes(),
        "refused:not_string".to_owned(),
    ));
    vectors.push((
        "unrelated_5000_digits".to_owned(),
        format!("other: {digits}\ncodesign_identity: A\n").into_bytes(),
        "id:A".to_owned(),
    ));
    for (name, unit) in [("ascii", "a"), ("multibyte", "\u{e9}")] {
        let at_limit = unit.repeat(MAX_IDENTITY_CHARS);
        let over = unit.repeat(MAX_IDENTITY_CHARS + 1);
        vectors.push((
            format!("length_{name}_at_limit"),
            format!("codesign_identity: {at_limit}\n").into_bytes(),
            format!("id:{at_limit}"),
        ));
        vectors.push((
            format!("length_{name}_over"),
            format!("codesign_identity: {over}\n").into_bytes(),
            "refused:too_long".to_owned(),
        ));
    }
    let long_dash = format!("-{}", "a".repeat(MAX_IDENTITY_CHARS + 44));
    vectors.push((
        "dash_and_too_long".to_owned(),
        format!("codesign_identity: {long_dash}\n").into_bytes(),
        "refused:leading_dash".to_owned(),
    ));
    let text = "\u{feff}codesign_identity: A\n";
    let little: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let big: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
    vectors.push((
        "utf16_le_bom".to_owned(),
        little,
        "refused:unreadable".to_owned(),
    ));
    vectors.push((
        "utf16_be_bom".to_owned(),
        big,
        "refused:unreadable".to_owned(),
    ));
    vectors
}

fn write_bootstrap(directory: &Path, content: &[u8], mode: u32) -> PathBuf {
    let path = directory.join("bootstrap.yaml");
    fs::write(&path, content).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    path
}

fn render(result: Result<Option<CodesignIdentity>, IdentityRefusal>) -> String {
    match result {
        Ok(None) => "adhoc".to_owned(),
        Ok(Some(identity)) => format!("id:{}", identity.as_str()),
        Err(refusal) => format!("refused:{}", refusal.token()),
    }
}

fn outcome(path: &Path) -> String {
    render(read_codesign_identity(path))
}

#[test]
fn vector_names_are_unique() {
    let mut names: Vec<String> = VECTORS
        .iter()
        .map(|(name, _, _)| (*name).to_owned())
        .collect();
    names.extend(generated_vectors().into_iter().map(|(name, _, _)| name));
    let total = names.len();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), total);
}

#[test]
fn every_vector_matches_python() {
    let mut mismatches = Vec::new();
    let generated = generated_vectors();
    let all = VECTORS
        .iter()
        .map(|(name, content, expected)| (*name, *content, *expected))
        .chain(generated.iter().map(|(name, content, expected)| {
            (name.as_str(), content.as_slice(), expected.as_str())
        }));
    for (name, content, expected) in all {
        let directory = tempfile::tempdir().unwrap();
        let path = write_bootstrap(directory.path(), content, 0o600);
        let observed = outcome(&path);
        if observed != expected {
            mismatches.push(format!(
                "{name}: expected {expected:?}, observed {observed:?}"
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn refusals_never_carry_the_value() {
    let directory = tempfile::tempdir().unwrap();
    let secret = format!("-SECRETVALUE\\x01{}", "x".repeat(MAX_IDENTITY_CHARS));
    let content = format!("codesign_identity: \"{secret}\"\nother: [\n");
    let path = write_bootstrap(directory.path(), content.as_bytes(), 0o600);
    let refusal = read_codesign_identity(&path).unwrap_err();
    assert_eq!(refusal, IdentityRefusal::Unreadable);
    assert_eq!(
        refusal.to_string(),
        "bootstrap.yaml codesign_identity refused: unreadable"
    );
    assert!(!format!("{refusal:?}").contains("SECRETVALUE"));
}

#[test]
fn identity_debug_is_redacted() {
    let identity = CodesignIdentity(SENTINEL.to_owned());
    assert!(!format!("{identity:?}").contains("SENTINEL99"));
    assert!(!format!("{:?}", Some(&identity)).contains("SENTINEL99"));
    assert!(!format!("{:?}", Ok::<_, IdentityRefusal>(Some(identity))).contains("SENTINEL99"));
}

// --- The file itself ----------------------------------------------------------------------

#[test]
fn missing_file_is_adhoc() {
    let directory = tempfile::tempdir().unwrap();
    assert_eq!(outcome(&directory.path().join("bootstrap.yaml")), "adhoc");
}

#[test]
fn owner_only_read_only_file_is_read() {
    let directory = tempfile::tempdir().unwrap();
    let path = write_bootstrap(directory.path(), b"codesign_identity: A\n", 0o400);
    assert_eq!(outcome(&path), "id:A");
}

#[test]
fn group_or_other_bits_are_unreadable() {
    for mode in [0o640, 0o604, 0o602, 0o620, 0o610, 0o601] {
        let directory = tempfile::tempdir().unwrap();
        let path = write_bootstrap(directory.path(), b"codesign_identity: A\n", mode);
        assert_eq!(outcome(&path), "refused:unreadable", "mode {mode:o}");
    }
}

#[test]
fn symlink_is_unreadable() {
    let directory = tempfile::tempdir().unwrap();
    let target = write_bootstrap(directory.path(), b"codesign_identity: A\n", 0o600);
    let real = directory.path().join("real.yaml");
    fs::rename(&target, &real).unwrap();
    symlink(&real, &target).unwrap();
    assert_eq!(outcome(&target), "refused:unreadable");
}

#[test]
fn dangling_symlink_is_unreadable() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("bootstrap.yaml");
    symlink(directory.path().join("absent.yaml"), &path).unwrap();
    assert_eq!(outcome(&path), "refused:unreadable");
}

#[test]
fn directory_is_unreadable() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("bootstrap.yaml");
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(outcome(&path), "refused:unreadable");
}

#[test]
fn fifo_is_unreadable_without_blocking() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("bootstrap.yaml");
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `name` is a valid NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (sender, receiver) = mpsc::channel();
    let reader_path = path.clone();
    thread::spawn(move || {
        let _ = sender.send(outcome(&reader_path));
    });
    let observed = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("reading a FIFO must not block");
    assert_eq!(observed, "refused:unreadable");
}

#[test]
fn permission_denied_is_unreadable() {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let path = write_bootstrap(directory.path(), b"codesign_identity: A\n", 0o000);
    assert_eq!(outcome(&path), "refused:unreadable");
}

#[test]
fn foreign_owner_is_unreadable() {
    let directory = tempfile::tempdir().unwrap();
    let path = write_bootstrap(directory.path(), b"codesign_identity: A\n", 0o600);
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    assert_eq!(render(read_for_owner(&path, euid)), "id:A");
    assert_eq!(
        render(read_for_owner(&path, euid.wrapping_add(1))),
        "refused:unreadable"
    );
}

fn padded(size: usize) -> Vec<u8> {
    let head = b"codesign_identity: A\n#";
    let mut content = head.to_vec();
    content.resize(size - 1, b'x');
    content.push(b'\n');
    content
}

#[test]
fn file_at_the_read_cap_is_read() {
    let directory = tempfile::tempdir().unwrap();
    let content = padded(OUTPUT_LIMIT);
    assert_eq!(content.len(), OUTPUT_LIMIT);
    let path = write_bootstrap(directory.path(), &content, 0o600);
    assert_eq!(outcome(&path), "id:A");
}

#[test]
fn file_over_the_read_cap_is_unreadable() {
    let directory = tempfile::tempdir().unwrap();
    let path = write_bootstrap(directory.path(), &padded(OUTPUT_LIMIT + 1), 0o600);
    assert_eq!(outcome(&path), "refused:unreadable");
}

#[test]
fn read_cap_matches_the_python_promotion_input_bound() {
    // Python `gobby.config.codesign.PROMOTION_INPUT_LIMIT`; a comment on each names the other.
    assert_eq!(OUTPUT_LIMIT, 64 * 1024);
}

// --- The signer ---------------------------------------------------------------------------

type Call = (OsString, Vec<OsString>);

fn exited(code: i32, echo: &str) -> Output {
    Output {
        status: ExitStatus::from_raw(code << 8),
        stdout: echo.as_bytes().to_vec(),
        stderr: echo.as_bytes().to_vec(),
    }
}

fn recording(
    calls: &RefCell<Vec<Call>>,
    outcome: Result<Output, ProbeError>,
) -> impl FnOnce(Command) -> Result<Output, ProbeError> + '_ {
    move |command: Command| {
        calls.borrow_mut().push((
            command.get_program().to_owned(),
            command.get_args().map(ToOwned::to_owned).collect(),
        ));
        outcome
    }
}

fn staged(directory: &Path, member: &str) -> PathBuf {
    let path = directory.join(member);
    fs::write(&path, b"candidate").unwrap();
    path
}

fn args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

#[test]
fn adhoc_argv_is_unchanged() {
    let directory = tempfile::tempdir().unwrap();
    let path = staged(directory.path(), "gdaemon");
    let calls = RefCell::new(Vec::new());
    sign_with(&path, None, recording(&calls, Ok(exited(0, "")))).unwrap();
    let path_text = path.to_str().unwrap();
    assert_eq!(
        calls.into_inner(),
        vec![(
            OsString::from("/usr/bin/codesign"),
            args(&["-f", "-s", "-", path_text])
        )]
    );
}

#[test]
fn adhoc_without_codesign_is_skipped() {
    let directory = tempfile::tempdir().unwrap();
    let path = staged(directory.path(), "gdaemon");
    let calls = RefCell::new(Vec::new());
    let missing = Err(ProbeError::Launch(io::Error::from(io::ErrorKind::NotFound)));
    assert_eq!(sign_with(&path, None, recording(&calls, missing)), Ok(()));
    assert_eq!(calls.borrow().len(), 1);
}

#[test]
fn identity_argv() {
    for member in MANAGED_MEMBERS {
        let directory = tempfile::tempdir().unwrap();
        let path = staged(directory.path(), member);
        let calls = RefCell::new(Vec::new());
        let identity = CodesignIdentity(SENTINEL.to_owned());
        sign_with(
            &path,
            Some(&identity),
            recording(&calls, Ok(exited(0, SENTINEL))),
        )
        .unwrap();
        let path_text = path.to_str().unwrap();
        let bundle = format!("com.gobby.{member}");
        assert_eq!(
            calls.into_inner(),
            vec![(
                OsString::from("/usr/bin/codesign"),
                args(&["-f", "-s", SENTINEL, "-i", &bundle, path_text])
            )],
            "{member}"
        );
    }
}

#[test]
fn identity_mode_refuses_an_unknown_member() {
    let directory = tempfile::tempdir().unwrap();
    let path = staged(directory.path(), "Evil");
    let calls = RefCell::new(Vec::new());
    let identity = CodesignIdentity(SENTINEL.to_owned());
    let error =
        sign_with(&path, Some(&identity), recording(&calls, Ok(exited(0, "")))).unwrap_err();
    assert_eq!(error, "identity signing refused: unknown_member");
    assert!(calls.borrow().is_empty());
}

fn identity_refusal(outcome: Result<Output, ProbeError>) -> (String, usize) {
    let directory = tempfile::tempdir().unwrap();
    let path = staged(directory.path(), "gdaemon");
    let calls = RefCell::new(Vec::new());
    let identity = CodesignIdentity(SENTINEL.to_owned());
    let error = sign_with(&path, Some(&identity), recording(&calls, outcome)).unwrap_err();
    assert!(!error.contains("SENTINEL99"), "{error}");
    (error, calls.borrow().len())
}

#[test]
fn identity_failure_reports_the_exit_code_only() {
    let echoed = format!("{SENTINEL}: no identity found in keychain");
    assert_eq!(
        identity_refusal(Ok(exited(1, &echoed))),
        ("gdaemon: identity signing failed (exit 1)".to_owned(), 1)
    );
}

#[test]
fn identity_timeout_refuses_without_retry_or_fallback() {
    for timed_out in [ProbeError::TimedOut, ProbeError::OutputTimedOut] {
        assert_eq!(
            identity_refusal(Err(timed_out)),
            ("gdaemon: identity signing refused: timeout".to_owned(), 1)
        );
    }
}

#[test]
fn identity_without_codesign_refuses() {
    let missing = ProbeError::Launch(io::Error::from(io::ErrorKind::NotFound));
    assert_eq!(
        identity_refusal(Err(missing)),
        (
            "gdaemon: identity signing refused: codesign_unavailable".to_owned(),
            1
        )
    );
}

#[test]
fn identity_launch_failure_refuses() {
    for error in [
        ProbeError::Launch(io::Error::from(io::ErrorKind::PermissionDenied)),
        ProbeError::Wait(io::Error::other("wait failed")),
    ] {
        assert_eq!(
            identity_refusal(Err(error)),
            (
                "gdaemon: identity signing refused: launch_failed".to_owned(),
                1
            )
        );
    }
}
