//! The Rust CLI send policy refuses and admits what the Python one does.
//!
//! Each table below mirrors a test in `tests/contracts/test_cli_send_policy.py`, entry for entry,
//! so the two checks cannot drift apart on the cases both pin.

use std::path::PathBuf;

use serde_json::{Value, json};

use super::{
    CliPolicy, CliSend, CliSendRefused, MASKED_USERINFO, POLICY_PATH, SendRoots, check_cli_send,
    load_cli_policy, parse_cli_policy,
};

const HUB: &str = "postgresql://gobby_test:gobby_test@127.0.0.1:60892";
const STUB_ONLY_ROW: &str = "CLI gobby service install";

fn shipped_shape(rows: Value) -> Value {
    json!({
        "default_mode": "live",
        "modes": {
            "live": {"external_argv": "optional", "database_url_argv": false, "help_flag": false},
            "stub": {"external_argv": "required", "database_url_argv": false, "help_flag": false},
            "test_hub": {"external_argv": "optional", "database_url_argv": true, "help_flag": false},
            "help": {"external_argv": "forbidden", "database_url_argv": false, "help_flag": true},
        },
        "placeholders": {
            "@root:home@": "home",
            "@root:cwd@": "cwd",
            "@run:database_url@": "database_url",
        },
        "reserved_ports": [
            60887, 60888, 60889, 60890, 60891, 60892, 60893, 60894, 60895, 60896, 60897, 60898,
            60899, 60900
        ],
        "url_schemes": {
            "http": "loopback",
            "https": "loopback",
            "postgres": "run_database",
            "postgresql": "run_database",
        },
        "rows": rows,
    })
}

fn policy() -> CliPolicy {
    parse_cli_policy(&shipped_shape(json!({}))).expect("the shipped shape parses")
}

/// A sandbox laid out as the Python recorder lays it out, and a per-run database URL.
struct Roots {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
    database_url: String,
}

fn roots() -> Roots {
    let dir = tempfile::tempdir().expect("sandbox");
    let root = dir
        .path()
        .canonicalize()
        .expect("canonical sandbox")
        .join("cli/cli_probe");
    let (home, cwd) = (root.join("home"), root.join("cwd"));
    for directory in [home.join("files"), cwd.clone(), root.join("stub-bin")] {
        std::fs::create_dir_all(directory).expect("sandbox directory");
    }
    let database_url = format!("{HUB}/gobby_test_h{}_rustprobe", std::process::id());
    Roots {
        _dir: dir,
        root,
        home,
        cwd,
        database_url,
    }
}

fn case(argv: Value, mode: Option<&str>, side_effects: Value) -> Value {
    let mut invocation = json!({"argv": argv, "stdin": null});
    if let Some(mode) = mode {
        invocation["sandbox"] = json!(mode);
    }
    json!({
        "name": "cli_probe_case",
        "ledger_key": "CLI gobby status",
        "invocation": invocation,
        "side_effects": side_effects,
    })
}

fn live(argv: Value) -> Value {
    case(argv, None, json!([]))
}

fn check_in(roots: &Roots, case: &Value, policy: &CliPolicy) -> Result<CliSend, CliSendRefused> {
    let send_roots = SendRoots {
        home: &roots.home,
        cwd: &roots.cwd,
        database_url: &roots.database_url,
    };
    check_cli_send(case, &send_roots, policy)
}

fn refusal(roots: &Roots, case: &Value, policy: &CliPolicy) -> CliSendRefused {
    let refused = check_in(roots, case, policy).expect_err("the case is refused");
    assert_eq!(
        refused.case, "cli_probe_case",
        "the refusal does not name the case"
    );
    refused
}

fn launchctl_effect() -> Value {
    json!([{"channel": "external_argv", "match": {"tools": ["launchctl"]}}])
}

#[test]
fn the_shipped_policy_file_is_the_shape_the_python_tests_pin() {
    let loaded = load_cli_policy(std::path::Path::new(POLICY_PATH)).expect("shipped policy");
    let expected = policy();
    assert_eq!(loaded.modes, expected.modes);
    assert_eq!(loaded.default_mode, "live");
    assert_eq!(loaded.placeholders, expected.placeholders);
    assert_eq!(loaded.reserved_ports, expected.reserved_ports);
    assert_eq!(loaded.url_schemes, expected.url_schemes);
}

#[test]
fn a_malformed_policy_is_refused() {
    let mutations = [
        ("default_mode", json!("yolo")),
        ("modes", json!({"live": {"external_argv": "sometimes"}})),
        ("rows", json!({STUB_ONLY_ROW: ["yolo"]})),
        ("rows", json!({STUB_ONLY_ROW: []})),
        ("rows", json!({"gobby service install": ["stub"]})),
        ("placeholders", json!({"@root:sandbox@": "sandbox"})),
        ("url_schemes", json!({"file": "anywhere"})),
        ("extra", json!(true)),
        (
            "modes",
            json!({"live": {"external_argv": ["optional"], "database_url_argv": false, "help_flag": false}}),
        ),
        ("default_mode", json!(["live"])),
        ("placeholders", json!({"@root:home@": ["home"]})),
        ("url_schemes", json!({"http": ["loopback"]})),
        ("rows", json!({STUB_ONLY_ROW: [["stub"]]})),
    ];
    for (key, value) in mutations {
        let mut document = shipped_shape(json!({}));
        document[key] = value.clone();
        assert!(
            parse_cli_policy(&document).is_err(),
            "the policy with {key} = {value} is admitted"
        );
    }
}

#[test]
fn a_policy_file_that_is_not_utf8_is_refused() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("cli_send_policy.json");
    std::fs::write(&path, b"{\"default_mode\": \"\xff\"}").expect("write");
    let error = load_cli_policy(&path).expect_err("a non-UTF-8 policy is refused");
    assert!(error.to_string().contains("cannot be read"), "{error}");
}

#[test]
fn run_placeholders_expand_to_the_sandbox_home_cwd_and_run_database() {
    let roots = roots();
    let argv = json!([
        "postgres",
        "restore",
        "--from",
        "@root:home@/files/dump.sql",
        "--config=@root:cwd@/gobby.yaml",
        "@run:database_url@",
    ]);
    let sent =
        check_in(&roots, &case(argv, Some("test_hub"), json!([])), &policy()).expect("admitted");
    let expected = vec![
        "postgres".to_owned(),
        "restore".to_owned(),
        "--from".to_owned(),
        format!("{}/files/dump.sql", roots.home.display()),
        format!("--config={}/gobby.yaml", roots.cwd.display()),
        roots.database_url.clone(),
    ];
    assert_eq!(
        sent,
        CliSend {
            argv: expected,
            mode: "test_hub".to_owned()
        }
    );
}

#[test]
fn a_live_case_whose_paths_stay_under_the_home_and_cwd_is_admitted() {
    let admitted = [
        json!(["status"]),
        json!(["tasks", "import", "exports/tasks.json"]),
        json!(["tasks", "import", "./tasks.json"]),
        json!(["init", "--path", "@root:cwd@"]),
        json!([
            "daemon",
            "ping",
            "--url",
            "http://127.0.0.1:61234/api/health"
        ]),
        json!(["memory", "export", "-o", "exports/memories.json"]),
        json!(["tasks", "list", "-n10"]),
        json!(["pipelines", "run", "probe", "-i", "title=two words"]),
        json!(["daemon", "ping", "--port=61234"]),
        json!(["config", "get", "daemon:port"]),
    ];
    for argv in admitted {
        let roots = roots();
        let sent = check_in(&roots, &live(argv.clone()), &policy());
        let cwd = roots.cwd.display().to_string();
        let expected: Vec<String> = argv
            .as_array()
            .expect("argv")
            .iter()
            .map(|arg| arg.as_str().expect("text").replace("@root:cwd@", &cwd))
            .collect();
        assert_eq!(
            sent,
            Ok(CliSend {
                argv: expected,
                mode: "live".to_owned()
            }),
            "{argv} is not admitted"
        );
    }
}

#[test]
fn an_argv_that_reaches_outside_the_run_home_and_cwd_is_refused() {
    let refused = [
        json!(["tasks", "import", "/etc/hosts"]),
        json!(["tasks", "import", "--file=/tmp/tasks.json"]),
        json!(["tasks", "import", "@root:home@/../stub-bin/docker"]),
        json!(["tasks", "import", "../home/bootstrap.yaml"]),
        json!(["tasks", "import", "~/tasks.json"]),
        json!(["tasks", "import", "@root:sandbox@/external-argv.jsonl"]),
        json!([
            "daemon",
            "ping",
            "--url",
            "http://127.0.0.1:60887/api/health"
        ]),
        json!([
            "daemon",
            "ping",
            "--url",
            "http://192.0.2.10:61234/api/health"
        ]),
        json!(["daemon", "ping", "--url", "file:///etc/hosts"]),
        json!(["postgres", "restore", "@run:database_url@"]),
        json!(["memory", "export", "-o/etc/hosts"]),
        json!(["tasks", "import", "-f/etc/hosts"]),
        json!(["memory", "export", "-o/etc/hosts=x"]),
        json!(["memory", "export", "-o=/etc/hosts"]),
        json!(["memory", "export", "-vo/etc/hosts"]),
        json!(["daemon", "ping", "-uhttp://192.0.2.10:61234/api/health"]),
        json!(["daemon", "ping", "--url", "http://[::1/api/health"]),
        json!(["memory", "export", "-o.."]),
        json!(["memory", "export", "-o../x"]),
        json!([
            "postgres",
            "restore",
            "postgresql:gobby_test@127.0.0.1:60892/gobby_test"
        ]),
        json!(["daemon", "ping", "--url", "http:127.0.0.1:60887"]),
        json!([
            "postgres",
            "restore",
            "host=127.0.0.1 port=60892 dbname=gobby_test"
        ]),
        json!([
            "postgres",
            "restore",
            "--dsn=host=127.0.0.1 dbname=gobby_test"
        ]),
        json!(["postgres", "restore", "-dhost=127.0.0.1"]),
        json!(["postgres", "restore", "-upostgresql:gobby_test@127.0.0.1"]),
        json!([
            "config",
            "set",
            "database_url=postgresql:gobby_test@127.0.0.1:60892/gobby_test"
        ]),
        json!(["pipelines", "run", "probe", "-i", "dsn=host=127.0.0.1"]),
        json!([
            "pipelines",
            "run",
            "probe",
            "-i",
            "next=http:192.0.2.10:61234/x"
        ]),
    ];
    for argv in refused {
        let roots = roots();
        if let Ok(sent) = check_in(&roots, &live(argv.clone()), &policy()) {
            panic!("{argv} is admitted as {sent:?}");
        }
        refusal(&roots, &live(argv), &policy());
    }
}

#[test]
fn a_run_database_placeholder_is_refused_when_the_run_has_no_database() {
    let roots = roots();
    let send_roots = SendRoots {
        home: &roots.home,
        cwd: &roots.cwd,
        database_url: "",
    };
    for mode in ["live", "test_hub"] {
        let argv = json!(["postgres", "restore", "@run:database_url@"]);
        let refused = check_cli_send(&case(argv, Some(mode), json!([])), &send_roots, &policy())
            .expect_err("a run database placeholder with no run database is refused");
        assert_eq!(refused.case, "cli_probe_case");
        assert!(refused.reason.contains("no database URL"), "{refused}");
    }
}

#[test]
fn the_sandbox_root_itself_is_outside_the_home_and_cwd() {
    let roots = roots();
    let stub = format!("{}/stub-bin/docker", roots.root.display());
    let refused = refusal(&roots, &live(json!(["tasks", "import", stub])), &policy());
    assert!(refused.reason.contains("outside the run home"), "{refused}");
}

#[test]
#[cfg(unix)]
fn a_symlink_under_the_home_that_leaves_it_is_refused() {
    let roots = roots();
    let outside = tempfile::tempdir().expect("outside");
    std::os::unix::fs::symlink(outside.path(), roots.home.join("files/escape")).expect("link");
    let argv = json!(["tasks", "import", "@root:home@/files/escape/tasks.json"]);
    let refused = refusal(&roots, &live(argv), &policy());
    assert!(refused.reason.contains("outside"), "{refused}");
}

#[test]
fn a_test_hub_case_may_name_only_the_runs_own_database() {
    let roots = roots();
    let name = roots
        .database_url
        .rsplit_once('/')
        .expect("name")
        .1
        .to_owned();
    let spellings = [
        format!("{HUB}/gobby_test_h4242_0123456789ab"),
        format!("{HUB}/gobby_test"),
        format!("postgresql:gobby_test:gobby_test@127.0.0.1:60892/{name}"),
        format!("host=127.0.0.1 port=60892 user=gobby_test dbname={name}"),
        format!("--dsn=dbname={name} host=127.0.0.1"),
        format!("database_url=postgresql:gobby_test:gobby_test@127.0.0.1:60892/{name}"),
    ];
    for spelling in spellings {
        let argv = json!(["postgres", "restore", spelling]);
        let refused = refusal(&roots, &case(argv, Some("test_hub"), json!([])), &policy());
        assert!(refused.reason.contains("database"), "{refused}");
    }
}

#[test]
fn a_case_that_keeps_its_declared_modes_rules_is_admitted_in_that_mode() {
    let admitted = [
        ("stub", json!(["service", "install"]), launchctl_effect()),
        ("help", json!(["service", "--help"]), json!([])),
        ("live", json!(["service", "status"]), launchctl_effect()),
    ];
    for (mode, argv, effects) in admitted {
        let roots = roots();
        let sent = check_in(&roots, &case(argv.clone(), Some(mode), effects), &policy());
        let argv = argv.as_array().expect("argv").iter();
        let argv = argv
            .map(|arg| arg.as_str().expect("text").to_owned())
            .collect();
        assert_eq!(
            sent,
            Ok(CliSend {
                argv,
                mode: mode.to_owned()
            })
        );
    }
}

#[test]
fn a_case_that_breaks_its_declared_modes_rules_is_refused() {
    let refused = [
        ("yolo", json!(["status"]), json!([]), "mode"),
        (
            "stub",
            json!(["service", "install"]),
            json!([]),
            "external_argv",
        ),
        ("help", json!(["service", "list"]), json!([]), "--help"),
        (
            "help",
            json!(["service", "--help"]),
            launchctl_effect(),
            "external_argv",
        ),
    ];
    for (mode, argv, effects, why) in refused {
        let refused = refusal(&roots(), &case(argv, Some(mode), effects), &policy());
        assert!(refused.reason.contains(why), "{refused}");
    }
}

#[test]
fn a_row_the_policy_lists_runs_only_in_a_mode_it_declares() {
    let listed = parse_cli_policy(&shipped_shape(json!({STUB_ONLY_ROW: ["stub"]}))).expect("rows");
    let mut stub = case(
        json!(["service", "install"]),
        Some("stub"),
        launchctl_effect(),
    );
    stub["ledger_key"] = json!(STUB_ONLY_ROW);
    assert!(
        check_in(&roots(), &stub, &listed).is_ok(),
        "the stub run is refused"
    );
    let mut live_run = live(json!(["service", "install"]));
    live_run["ledger_key"] = json!(STUB_ONLY_ROW);
    let refused = refusal(&roots(), &live_run, &listed);
    assert!(refused.reason.contains("declares"), "{refused}");
}

#[test]
fn a_refusal_masks_the_urls_user_and_password() {
    let urls = [
        "https://svc:hunter2@203.0.113.9/x",
        "http://svc:hunter2@127.0.0.1:60887/api/health",
        "ftp://svc:hunter2@127.0.0.1/x",
        "postgresql:svc:hunter2@127.0.0.1:60892/gobby_test",
    ];
    for url in urls {
        let refused = refusal(
            &roots(),
            &live(json!(["daemon", "ping", "--url", url])),
            &policy(),
        );
        let message = refused.to_string();
        assert!(
            !message.contains("hunter2") && !message.contains("svc"),
            "{message}"
        );
        assert!(
            message.contains(&format!("{MASKED_USERINFO}@")),
            "{message}"
        );
    }
}

#[test]
fn a_database_url_refusal_masks_its_password() {
    let other = "postgresql://gobby_test:s3cret-pass@127.0.0.1:60892/gobby_test_h4242_0123456789ab";
    let argv = json!(["postgres", "restore", other]);
    let refused = refusal(
        &roots(),
        &case(argv, Some("test_hub"), json!([])),
        &policy(),
    );
    assert!(refused.reason.contains("database"), "{refused}");
    assert!(!refused.to_string().contains("s3cret-pass"), "{refused}");
}

#[test]
fn a_keyword_dsn_refusal_never_shows_the_dsn() {
    let dsn = "host=127.0.0.1 user=svc password=s3cret-pass dbname=gobby_test";
    for mode in ["live", "test_hub"] {
        let argv = json!(["postgres", "restore", dsn]);
        let refused = refusal(&roots(), &case(argv, Some(mode), json!([])), &policy());
        let message = refused.to_string();
        assert!(message.contains("DSN"), "{message}");
        assert!(
            !message.contains("s3cret-pass") && !message.contains("svc"),
            "{message}"
        );
    }
}

#[test]
fn an_invocation_key_outside_the_cli_shape_is_refused() {
    for (key, value, why) in [
        ("sandox", json!("help"), "sandox"),
        ("sandbox", json!(["help"]), "not a mode name"),
    ] {
        let mut probe = live(json!(["service", "list"]));
        probe["invocation"][key] = value;
        let refused = refusal(&roots(), &probe, &policy());
        assert!(refused.reason.contains(why), "{refused}");
    }
}

#[test]
fn a_ledger_key_that_is_not_a_string_is_refused() {
    let listed = parse_cli_policy(&shipped_shape(json!({STUB_ONLY_ROW: ["stub"]}))).expect("rows");
    for key in [json!(["CLI gobby status"]), json!(7)] {
        let mut probe = live(json!(["status"]));
        probe["ledger_key"] = key;
        let refused = refusal(&roots(), &probe, &listed);
        assert!(refused.reason.contains("ledger_key"), "{refused}");
    }
}

#[test]
fn an_argv_that_is_not_a_list_of_strings_is_refused() {
    for argv in [
        json!("tasks import /etc/hosts"),
        json!(["status", 3]),
        json!(null),
    ] {
        let refused = refusal(&roots(), &live(argv), &policy());
        assert!(refused.reason.contains("argv"), "{refused}");
    }
}

/// Values that are not the uninstalled home key's one admitted value, path-shaped ones among
/// them, as Python's `MALFORMED` in `tests/contracts/test_cli_uninstalled_home.py`.
fn malformed_uninstalled_homes() -> [Value; 10] {
    [
        json!(false),
        json!(null),
        json!(1),
        json!("true"),
        json!("/etc"),
        json!(".."),
        json!("../home/bootstrap.yaml"),
        json!("bootstrap.yaml"),
        json!(["bootstrap.yaml", "bin/gdaemon"]),
        json!({"path": "bin/gdaemon"}),
    ]
}

fn uninstalled(value: Value) -> Value {
    let mut probe = live(json!(["install"]));
    probe["invocation"][super::UNINSTALLED_HOME_KEY] = value;
    probe
}

#[test]
fn the_uninstalled_home_key_is_a_declared_cli_invocation_key() {
    assert!(
        super::INVOCATION_KEYS.contains(&super::UNINSTALLED_HOME_KEY),
        "the CLI send policy does not declare the uninstalled home key"
    );
    let admitted = check_in(&roots(), &uninstalled(json!(true)), &policy());
    assert!(
        admitted.is_ok(),
        "the declared uninstalled home is refused: {admitted:?}"
    );
    for near_miss in [
        "uninstalled-home",
        "uninstall_home",
        "uninstalledHome",
        "home_uninstalled",
    ] {
        let mut probe = live(json!(["install"]));
        probe["invocation"][near_miss] = json!(true);
        let refused = refusal(&roots(), &probe, &policy());
        assert!(
            refused
                .reason
                .contains("which a cli invocation does not have"),
            "the undeclared key {near_miss:?} is not refused as such: {refused}"
        );
    }
}

#[test]
fn the_policy_refuses_an_uninstalled_home_that_is_not_true() {
    for value in malformed_uninstalled_homes() {
        let refused = check_in(&roots(), &uninstalled(value.clone()), &policy());
        assert!(
            refused.as_ref().is_err_and(|refused| refused
                .reason
                .contains(&format!("{} must be true", super::UNINSTALLED_HOME_KEY))),
            "the uninstalled home {value} is not refused as a malformed key: {refused:?}"
        );
    }
}
