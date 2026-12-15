use super::declares_workspace;

/// Each row is `(text, Python)`: what `tomllib.loads` plus the `tool.uv.workspace` key
/// check gave under Python 3.14.3. None is a `TOMLDecodeError`.
const PYTHON_ROWS: &[(&str, Option<bool>)] = &[
    ("[tool.uv.workspace]\nmembers = []\n", Some(true)),
    ("[tool.uv]\nworkspace = 1\n", Some(true)),
    ("[tool.uv]\nmanaged = true\n", Some(false)),
    ("tool = 1\n", Some(false)),
    ("[[tool.uv]]\nworkspace = 1\n", Some(false)),
    ("\u{feff}[tool.uv.workspace]\n", None),
    ("a = \"\\e\"\n", None),
    ("a = \"\\x41\"\n", None),
    ("a = \"\"\"\\x41\"\"\"\n", None),
    ("\"\\x41\" = 1\n", None),
    ("a = \"\\\\x41\"\n", Some(false)),
    ("a = '\\x41'\n", Some(false)),
    ("a = {\n b = 1 }\n", None),
    ("a = { b = 1, # c\n }\n", None),
    ("a = { b = 1, }\n", None),
    ("a = { b = [\n 1, # c\n 2,\n ] }\n", Some(false)),
    ("a = [1, 2,]\n", Some(false)),
    ("a = 1979-05-27T07:32Z\n", None),
    ("a = 07:32\n", None),
    ("a = 1979-05-27 07:32:00\n", Some(false)),
    ("a = 1979-05-27T07:32:60Z\n", None),
    ("a = 0000-01-01\n", None),
    ("a = 1979-02-30\n", None),
    ("a = 0x\n", None),
    ("a = 0xff\n", Some(false)),
    ("a = 99999999999999999999\n", Some(false)),
    ("a = 1e400\n", Some(false)),
    ("a = \"\u{7f}\"\n", None),
    ("\u{e9} = 1\n", None),
    ("a = \"\\ \"\n", None),
    ("a = \"\\uD800\"\n", None),
    ("[a]\nb = 1\n[a]\nc = 2\n", None),
    ("[a.b]\nc = 1\n[a]\nb.d = 2\n", None),
    ("a = 1\r\nb = 2\r\n", Some(false)),
    ("[tool.uv]\nworkspace.members = []\n", Some(true)),
    ("tool.uv.workspace = {}\n", Some(true)),
];

#[test]
fn workspace_declaration_matches_python_tomllib() {
    let outcomes: Vec<_> = PYTHON_ROWS
        .iter()
        .map(|(text, _)| (*text, declares_workspace(text)))
        .collect();
    let expected: Vec<_> = PYTHON_ROWS
        .iter()
        .map(|(text, python)| (*text, *python))
        .collect();
    assert_eq!(outcomes, expected);
}

/// The crate refuses these and `tomllib` accepts them; refusal leaves the project
/// unproven, which is the stricter side.
#[test]
fn crate_depth_limit_is_the_recorded_stricter_difference() {
    let deep = format!("a = {}1{}\n", "[".repeat(100), "]".repeat(100));
    let dotted = format!("{} = 1\n", vec!["k"; 100].join("."));
    assert_eq!(declares_workspace(&deep), None);
    assert_eq!(declares_workspace(&dotted), None);
    assert_eq!(declares_workspace("a = [[1]]\nb.c.d = 1\n"), Some(false));
}
