#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::condition::helpers::call_path_helper;
use gobby_workflows::condition::helpers::paths::{PathHost, PlanConversation};
use gobby_workflows::condition::regex_specs::NativeCompiler;
use gobby_workflows::condition::value::Value;
use gobby_workflows::condition::{Args, HelperError};
use gobby_workflows::seams::{
    CheckoutFacts, CheckoutReadCode, CheckoutReads, LocalCheckout, NodeCheckoutBackend,
    NodeReadError, NodeReply, NodeRequest, PathFact, PathKind, memory::ScriptedCheckout,
};
use serde_json::{Value as Json, json};
use uuid::Uuid;

const CURRENT: &str = ".gobby/plans/current.md";
const PLAN_WRITE: &str = "plan_write_paths_allowed";
const CURRENT_ARTIFACT: &str = "is_current_plan_artifact";
const MACHINE: Uuid = Uuid::from_u128(0xf1);

fn value(value: &Json) -> Value {
    Value::from_json(value).expect("fixture condition value")
}

fn args(items: &[Json]) -> Args {
    Args {
        positional: items.iter().map(value).collect(),
        keywords: Vec::new(),
    }
}

/// A call with the plan files that [`dirs`] needs.
fn write(tool: Json, provider: &str, current_only: bool) -> Args {
    let mut call = args(&[tool, json!(provider), json!(CURRENT), json!(current_only)]);
    let plan_files = json!({"claude": ["~/.active/plans/*.md"]});
    call.keywords
        .push(("plan_files".into(), value(&plan_files)));
    call
}

/// A call as a rule makes it, with the rule's own list.
fn listed(tool: Json, provider: &str, plan_files: &Json) -> Args {
    let mut call = args(&[tool, json!(provider)]);
    call.keywords.push(("plan_files".into(), value(plan_files)));
    call
}

fn input(path: impl AsRef<Path>) -> Json {
    json!({"file_path": path.as_ref()})
}

/// The active provider has a real name, because the name decides where its plan files lie.
fn dirs() -> Vec<(String, String)> {
    vec![
        ("claude".into(), ".active".into()),
        ("inactive".into(), ".inactive".into()),
    ]
}

type Reply = Option<Result<Value, HelperError>>;

fn local(host: &PathHost, helper: &str, args: &Args) -> Reply {
    let checkout = LocalCheckout::default();
    let mut node = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, "/", &checkout, &mut node);
    call_path_helper(&mut reads, host, &mut NativeCompiler, helper, args)
}

fn check(rows: impl IntoIterator<Item = (&'static str, Reply, Option<bool>)>) {
    let failures: Vec<_> = rows
        .into_iter()
        .filter_map(|(label, actual, expected)| match (&actual, expected) {
            (Some(Ok(Value::Bool(actual))), Some(expected)) if *actual == expected => None,
            (Some(Err(HelperError::Exception)), None) => None,
            _ => Some(format!("{label}: expected {expected:?}, got {actual:?}")),
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn current_artifact_compares_a_normalized_project_relative_name() {
    let host = PathHost {
        plan_project_path: Some("/fixture/project".into()),
        ..PathHost::default()
    };
    check(
        [
            (
                "absolute exact",
                json!("/fixture/project/.gobby/plans/current.md"),
                json!(CURRENT),
                true,
            ),
            (
                "neighbor",
                json!("/fixture/project/.gobby/plans/other.md"),
                json!(CURRENT),
                false,
            ),
            ("absent artifact", json!(CURRENT), Json::Null, false),
            (
                "normalized dot segments",
                json!(" /fixture/project/dir/../.gobby/./plans/current.md "),
                json!(CURRENT),
                true,
            ),
            (
                "relative with separators",
                json!(".gobby\\plans\\current.md"),
                json!(CURRENT),
                true,
            ),
            (
                "outside project",
                json!("/fixture/project-other/.gobby/plans/current.md"),
                json!(CURRENT),
                false,
            ),
            (
                "absolute artifact",
                json!(CURRENT),
                json!("/fixture/project/.gobby/plans/current.md"),
                false,
            ),
        ]
        .map(|(label, path, artifact, expected)| {
            (
                label,
                local(&host, CURRENT_ARTIFACT, &args(&[path, artifact])),
                Some(expected),
            )
        }),
    );
}

struct Hub {
    _fixture: tempfile::TempDir,
    project: PathBuf,
    home: PathBuf,
    temp: PathBuf,
}

impl Hub {
    fn new() -> Self {
        let fixture = tempfile::tempdir().expect("isolated tree");
        let root = fixture.path().canonicalize().expect("canonical fixture");
        let temp = root.join("temp");
        let home = temp.join("home");
        let project = home.join(".active/project");
        for path in [
            project.join(".gobby/plans"),
            home.join(".inactive"),
            temp.join("foreign"),
        ] {
            fs::create_dir_all(path).expect("fixture directory");
        }
        Self {
            _fixture: fixture,
            project,
            home,
            temp,
        }
    }

    fn host(&self) -> PathHost {
        PathHost {
            resolved_home: self.home.clone(),
            plan_project_path: Some(self.project.to_str().expect("fixture path").into()),
            plan_provider_dirs: dirs(),
            plan_temp_root: Some(self.temp.clone()),
            ..PathHost::default()
        }
    }
}

#[test]
fn hub_plan_write_uses_trusted_context_and_requires_every_target() {
    let hub = Hub::new();
    let mut host = hub.host();
    host.plan_canonical_file_path = Some(format!(" {CURRENT} "));
    let absolute_scratch = hub.temp.join("note.txt");
    check(
        [
            ("project markdown", input(CURRENT), false, true),
            ("current relative markdown", input(CURRENT), true, true),
            (
                "another plan in current mode",
                input(".gobby/plans/other.md"),
                true,
                false,
            ),
            (
                "neighboring directory",
                input("plans/current.md"),
                false,
                false,
            ),
            (
                "coverage data",
                input(".gobby/plans/coverage/run.json"),
                false,
                false,
            ),
            (
                "project nested under provider and temp",
                input(hub.project.join("src/lib.rs")),
                false,
                false,
            ),
            ("trusted singular fallback", json!({}), false, true),
            ("explicit target wins", input("outside.md"), false, false),
            (
                "all paths allowed",
                json!({"file_paths": [CURRENT, absolute_scratch]}),
                false,
                true,
            ),
            (
                "refused path first",
                json!({"file_paths": ["src/lib.rs", CURRENT]}),
                false,
                false,
            ),
            (
                "refused path last",
                json!({"file_paths": [CURRENT, "src/lib.rs"]}),
                false,
                false,
            ),
        ]
        .map(|(label, tool, current, expected)| {
            (
                label,
                local(&host, PLAN_WRITE, &write(tool, "claude", current)),
                Some(expected),
            )
        }),
    );
    let mut injected = write(input(CURRENT), "claude", false);
    injected
        .keywords
        .push(("project_path".into(), value(&json!("/untrusted"))));
    let mut event_keyword = write(json!({}), "claude", false);
    event_keyword.keywords.push((
        "event_data".into(),
        value(&json!({"canonical_file_path": CURRENT})),
    ));
    check([
        (
            "project keyword refused",
            local(&host, PLAN_WRITE, &injected),
            None,
        ),
        (
            "event keyword refused",
            local(&host, PLAN_WRITE, &event_keyword),
            None,
        ),
        (
            "optional arguments default to ordinary plan mode",
            local(
                &host,
                PLAN_WRITE,
                &args(&[input(".gobby/plans/other.md"), json!("claude")]),
            ),
            Some(true),
        ),
        (
            "no structured or canonical path",
            local(&hub.host(), PLAN_WRITE, &write(json!({}), "claude", false)),
            Some(false),
        ),
    ]);
}

#[test]
fn hub_current_artifact_checks_both_spelling_and_resolution() {
    let hub = Hub::new();
    let host = hub.host();
    let artifact = hub.project.join(CURRENT);
    let alias = hub.project.join("alias.md");
    let elsewhere = hub.project.join("elsewhere.md");
    fs::write(&artifact, "").expect("canonical file");
    fs::write(&elsewhere, "").expect("other file");
    symlink(&artifact, &alias).expect("alias link");
    let alias_result = local(&host, PLAN_WRITE, &write(input(alias), "claude", true));
    fs::remove_file(&artifact).expect("remove fixture file");
    symlink(&elsewhere, &artifact).expect("canonical name redirected");
    let other_result = local(&host, PLAN_WRITE, &write(input(CURRENT), "claude", true));
    let no_project = PathHost {
        plan_project_path: None,
        ..host.clone()
    };
    let unresolved = hub.project.join("loop");
    symlink("loop", &unresolved).expect("looping fixture link");
    let invalid_project = PathHost {
        plan_project_path: Some(unresolved.to_str().expect("fixture path").into()),
        ..host
    };
    check([
        (
            "alias to current remains refused",
            alias_result,
            Some(false),
        ),
        (
            "canonical spelling resolves elsewhere",
            other_result,
            Some(false),
        ),
        (
            "no project for relative artifact",
            local(
                &no_project,
                PLAN_WRITE,
                &write(input(CURRENT), "claude", true),
            ),
            Some(false),
        ),
        (
            "missing project allows scratch",
            local(
                &no_project,
                PLAN_WRITE,
                &write(input(hub.temp.join("note")), "claude", false),
            ),
            Some(true),
        ),
        (
            "unresolvable project denies scratch",
            local(
                &invalid_project,
                PLAN_WRITE,
                &write(input(hub.temp.join("note")), "claude", false),
            ),
            Some(false),
        ),
    ]);
}

#[test]
fn hub_scratch_checks_provider_roots_before_temp() {
    let hub = Hub::new();
    let host = hub.host();
    let active = hub.home.join(".active");
    let inactive = hub.home.join(".inactive");
    let foreign = hub.temp.join("foreign");
    for (target, link) in [
        (&foreign, active.join("escape")),
        (&foreign, hub.home.join(".inactive-link")),
    ] {
        symlink(target, link).expect("provider fixture link");
    }
    let linked = PathHost {
        plan_provider_dirs: vec![
            ("claude".into(), ".active".into()),
            ("inactive".into(), ".inactive-link".into()),
        ],
        ..host.clone()
    };
    let escaped = PathHost {
        plan_provider_dirs: vec![
            ("claude".into(), ".inactive-link".into()),
            ("inactive".into(), ".inactive".into()),
        ],
        ..host.clone()
    };
    let missing_metadata = PathHost {
        plan_provider_dirs: Vec::new(),
        ..host.clone()
    };
    let nested_first = PathHost {
        plan_provider_dirs: vec![
            ("inactive".into(), ".active/plans".into()),
            ("claude".into(), ".active".into()),
        ],
        ..host.clone()
    };
    let mut parent_first = nested_first.clone();
    parent_first.plan_provider_dirs.reverse();
    symlink("loop", hub.temp.join("loop")).expect("looping configured temp");
    let unavailable_temp = PathHost {
        plan_temp_root: Some(hub.temp.join("loop")),
        ..host.clone()
    };
    let no_project = PathHost {
        plan_project_path: None,
        ..host.clone()
    };
    symlink("loop.md", hub.project.join(".gobby/plans/loop.md")).expect("looping plan link");
    let when = |host, path, provider| local(host, PLAN_WRITE, &write(path, provider, false));
    check([
        (
            "active directory",
            when(&host, input(active.join("plans/draft.md")), " CLAUDE "),
            Some(true),
        ),
        (
            "home-relative active directory",
            when(&host, input("~/.active/plans/draft.md"), "claude"),
            Some(true),
        ),
        (
            "OS temp",
            when(&host, input(hub.temp.join("draft")), "claude"),
            Some(true),
        ),
        (
            "scratch allowed in current-only mode",
            local(
                &host,
                PLAN_WRITE,
                &write(input(hub.temp.join("draft")), "claude", true),
            ),
            Some(true),
        ),
        (
            "null provider denies scratch",
            local(
                &host,
                PLAN_WRITE,
                &args(&[input(hub.temp.join("draft")), Json::Null]),
            ),
            Some(false),
        ),
        (
            "POSIX temp",
            when(&host, input("/tmp/pair-f-draft"), "claude"),
            Some(true),
        ),
        (
            "relative scratch rejected",
            when(&no_project, input(".active/plans/draft.md"), "claude"),
            Some(false),
        ),
        (
            "home-relative scratch without a project",
            when(&no_project, input("~/.active/plans/draft.md"), "claude"),
            Some(true),
        ),
        (
            "looping project plan link",
            when(&host, input(".gobby/plans/loop.md"), "claude"),
            Some(false),
        ),
        (
            "looping scratch link",
            when(&host, input(hub.temp.join("loop")), "claude"),
            Some(false),
        ),
        (
            "path below looping scratch link",
            when(&host, input(hub.temp.join("loop/x")), "claude"),
            Some(false),
        ),
        (
            "unknown provider denies temp",
            when(&host, input(hub.temp.join("draft")), "unknown"),
            Some(false),
        ),
        (
            "unknown provider can write a plan",
            when(&host, input(CURRENT), "unknown"),
            Some(true),
        ),
        (
            "empty metadata denies scratch",
            when(&missing_metadata, input(hub.temp.join("draft")), "claude"),
            Some(false),
        ),
        (
            "inactive under temp",
            when(&host, input(inactive.join("plans/draft.md")), "claude"),
            Some(false),
        ),
        (
            "traversal into an inactive provider root",
            when(
                &host,
                input(active.join("../.inactive/plans/draft.md")),
                "claude",
            ),
            Some(false),
        ),
        (
            "inactive symlink into temp",
            when(&linked, input(foreign.join("draft")), "claude"),
            Some(false),
        ),
        (
            "candidate symlink to inactive root",
            when(&linked, input(active.join("escape/draft")), "claude"),
            Some(false),
        ),
        (
            "active provider root escapes home",
            when(&escaped, input(foreign.join("draft")), "claude"),
            Some(false),
        ),
        (
            "first provider root is inactive",
            when(
                &nested_first,
                input(active.join("plans/draft.md")),
                "claude",
            ),
            Some(false),
        ),
        (
            "first provider root is active",
            when(
                &parent_first,
                input(active.join("plans/draft.md")),
                "claude",
            ),
            Some(true),
        ),
        (
            "unusable configured temp leaves POSIX temp available",
            when(&unavailable_temp, input("/tmp/pair-f-draft"), "claude"),
            Some(true),
        ),
    ]);
}

#[derive(Default)]
struct Node {
    fail_root: bool,
}

impl NodeCheckoutBackend for Node {
    fn read(&mut self, machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        assert_eq!(machine, MACHINE);
        let NodeRequest::Files {
            cwd,
            paths,
            read_limit: None,
        } = request
        else {
            panic!("unexpected node request {request:?}");
        };
        let files = paths
            .into_iter()
            .map(|path| {
                let absolute = if path.starts_with('/') {
                    path.clone()
                } else {
                    format!("{cwd}/{path}")
                };
                let resolved = match absolute.as_str() {
                    "/node/unknown" if self.fail_root => {
                        return Err(NodeReadError::TransportClosed);
                    }
                    "/node/work" => "/node/home/.active/project".into(),
                    "/node/home/.active/project/alias.md" => {
                        format!("/node/home/.active/project/{CURRENT}")
                    }
                    "/node/home/.active/project/.gobby/plans/loop.md" => {
                        return Err(NodeReadError::Command(CheckoutReadCode::LinkLoop));
                    }
                    "/node/home/.active/plans/linked.md"
                    | "/node/home/.active/plans/../settings.json" => {
                        "/node/home/.active/settings.json".into()
                    }
                    "/node/home/.inactive" => "/node/temp/inactive".into(),
                    "/tmp" => "/node/posix-temp".into(),
                    _ => absolute,
                };
                Ok(PathFact {
                    path,
                    resolved,
                    kind: PathKind::Missing,
                    checkout_root: None,
                    git_common_dir: None,
                    project_root: None,
                    project_id: None,
                    data: None,
                    truncated: false,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(NodeReply::Files(CheckoutFacts {
            root: "/node/work".into(),
            project_id: "synthetic".into(),
            home: "/node/home".into(),
            temp_dir: "/node/temp".into(),
            files,
        }))
    }
}

#[test]
fn node_plan_write_uses_only_resolved_node_targets_and_roots() {
    let host = PathHost {
        resolved_home: "/hub/home".into(),
        plan_project_path: Some("/node/work".into()),
        plan_provider_dirs: dirs(),
        plan_temp_root: Some("/hub/temp".into()),
        ..PathHost::default()
    };
    let answer = |host: &PathHost, path: &str, current, fail_root| {
        let checkout = LocalCheckout::default();
        let mut node = Node { fail_root };
        let mut reads = CheckoutReads::new(
            EpochScope::Remote(MACHINE),
            "/node/work",
            &checkout,
            &mut node,
        );
        call_path_helper(
            &mut reads,
            host,
            &mut NativeCompiler,
            PLAN_WRITE,
            &write(input(path), "claude", current),
        )
    };
    let unavailable = PathHost {
        plan_project_path: Some("/node/unknown".into()),
        ..host.clone()
    };
    check([
        (
            "current via alias on node",
            answer(&host, "/node/home/.active/project/alias.md", true, false),
            Some(true),
        ),
        (
            "ordinary node plan",
            answer(
                &host,
                "/node/home/.active/project/.gobby/plans/other.md",
                false,
                false,
            ),
            Some(true),
        ),
        (
            "node project before scratch",
            answer(&host, "/node/home/.active/project/not_a_plan", false, false),
            Some(false),
        ),
        (
            "node active provider",
            answer(&host, "/node/home/.active/plans/draft.md", false, false),
            Some(true),
        ),
        (
            "node temp only",
            answer(&host, "/node/temp/draft", false, false),
            Some(true),
        ),
        (
            "hub temp rejected by node",
            answer(&host, "/hub/temp/draft", false, false),
            Some(false),
        ),
        (
            "resolved POSIX tmp on node",
            answer(&host, "/node/posix-temp/draft", false, false),
            Some(true),
        ),
        (
            "inactive node root beats temp",
            answer(&host, "/node/temp/inactive/plans/draft.md", false, false),
            Some(false),
        ),
        (
            "provider directory prefix is not a component match",
            answer(
                &host,
                "/node/home/.active-other/plans/draft.md",
                false,
                false,
            ),
            Some(false),
        ),
        (
            "looping node target",
            answer(
                &host,
                "/node/home/.active/project/.gobby/plans/loop.md",
                false,
                false,
            ),
            Some(false),
        ),
        (
            "unavailable node read",
            answer(&unavailable, "/node/temp/draft", false, true),
            Some(false),
        ),
    ]);
}

/// Files a provider reads as settings, hooks, skills or commands, and names that only look
/// like a plan. None is a plan file directly in the provider's `plans`.
const PROVIDER_FILES: [(&str, &str); 9] = [
    ("settings", "settings.json"),
    ("hook", "hooks/start.sh"),
    ("skill", "skills/sample/SKILL.md"),
    ("command", "commands/sample.md"),
    ("Markdown beside plans", "notes.md"),
    ("other suffix in plans", "plans/run.sh"),
    ("no suffix in plans", "plans/draft"),
    ("directory below plans", "plans/nested/draft.md"),
    ("traversal out of plans", "plans/../settings.json"),
];

#[test]
fn hub_provider_directory_admits_only_its_plan_files() {
    let hub = Hub::new();
    let host = hub.host();
    let active = hub.home.join(".active");
    let when = |tool| local(&host, PLAN_WRITE, &write(tool, "claude", false));
    let plan = active.join("plans/draft.md");
    // Judged before `plans` exists: a provider without the directory gets no wider access.
    let refused =
        PROVIDER_FILES.map(|(name, file)| (name, when(input(active.join(file))), Some(false)));
    fs::create_dir(active.join("plans")).expect("plans directory");
    fs::write(active.join("settings.json"), "{}").expect("settings file");
    symlink("../settings.json", active.join("plans/linked.md")).expect("link inside plans");
    let linked = Hub::new();
    fs::create_dir(linked.home.join(".active/commands")).expect("commands directory");
    symlink("commands", linked.home.join(".active/plans")).expect("linked plans directory");
    check(refused.into_iter().chain([
        ("plan file", when(input(&plan)), Some(true)),
        (
            "link inside plans to the settings",
            when(input(active.join("plans/linked.md"))),
            Some(false),
        ),
        (
            "several plan files",
            when(json!({"file_paths": [plan, active.join("plans/second.md")]})),
            Some(true),
        ),
        (
            "one bad target among several",
            when(json!({"file_paths": [plan, active.join("settings.json")]})),
            Some(false),
        ),
        (
            "plans directory is a link",
            local(
                &linked.host(),
                PLAN_WRITE,
                &write(input("~/.active/plans/draft.md"), "claude", false),
            ),
            Some(false),
        ),
    ]));
}

fn on_node(host: &PathHost, args: &Args) -> Reply {
    let checkout = LocalCheckout::default();
    let mut node = Node::default();
    let mut reads = CheckoutReads::new(
        EpochScope::Remote(MACHINE),
        "/node/work",
        &checkout,
        &mut node,
    );
    call_path_helper(&mut reads, host, &mut NativeCompiler, PLAN_WRITE, args)
}

/// Each provider, its directory, and where it keeps its own plan files. Sources, read
/// 2026-12-26 without running a provider:
/// - claude: `.claude/plans/`, src/gobby/servers/session_changes.py.
/// - codex: no plan file found, so nothing is admitted.
/// - droid: 15 dated plan files directly in `.factory/specs`.
/// - grok: its user guide, 19-plan-mode.md, "The Plan File":
///   `sessions/<cwd>/<session-id>/plan.md`.
/// - agy: one `implementation_plan.md` of 2026-05-22 in a conversation's directory, with the
///   metadata type `ARTIFACT_TYPE_IMPLEMENTATION_PLAN`. Other names occur beside it.
const PLAN_PLACES: [(&str, &str, Option<&str>); 5] = [
    ("claude", ".claude", Some("plans/draft.md")),
    ("codex", ".codex", None),
    ("droid", ".factory", Some("specs/draft.md")),
    ("grok", ".grok", Some("sessions/cwd/own/plan.md")),
    ("agy", ".gemini", Some("antigravity-cli/brain/own/draft.md")),
];

/// The list a rule gives for [`PLAN_PLACES`].
const PLAN_FILES: [(&str, &str); 4] = [
    ("claude", "~/.claude/plans/*.md"),
    ("droid", "~/.factory/specs/*.md"),
    ("grok", "~/.grok/sessions/*/{conversation}/plan.md"),
    ("agy", "~/.gemini/antigravity-cli/brain/{conversation}/*.md"),
];

fn plan_files() -> Json {
    PLAN_FILES
        .iter()
        .map(|(provider, pattern)| ((*provider).to_owned(), json!([pattern])))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn all_dirs() -> Vec<(String, String)> {
    PLAN_PLACES
        .map(|(provider, directory, _)| (provider.into(), directory.into()))
        .into()
}

/// Paths tried in every provider's directory: each plan place, one level above and below it,
/// its neighbors, and files that configure a provider.
const TRIED: [&str; 21] = [
    "plans/draft.md",
    "plans/draft.json",
    "plans/sub/draft.md",
    "specs/draft.md",
    "specs/draft.json",
    "specs/sub/draft.md",
    "sessions/plan.md",
    "sessions/cwd/plan.md",
    "sessions/cwd/own/plan.md",
    "sessions/cwd/own/notes.md",
    "sessions/cwd/own/goal/plan.md",
    "antigravity-cli/brain/draft.md",
    "antigravity-cli/brain/own/draft.md",
    "antigravity-cli/brain/own/draft.json",
    "antigravity-cli/brain/own/sub/draft.md",
    "antigravity-cli/settings.json",
    "draft.md",
    "settings.json",
    "hooks/start.sh",
    "skills/sample/SKILL.md",
    "commands/sample.md",
];

/// Every provider may write its own plan place and nothing else in any provider's directory.
/// An unknown provider may write none.
fn check_plan_places(home: &Path, judge: impl Fn(&PathHost, &Args) -> Reply, host: PathHost) {
    let host = PathHost {
        plan_provider_dirs: all_dirs(),
        plan_conversation: PlanConversation::Unchecked,
        ..host
    };
    let plan_files = plan_files();
    let mut wrong = Vec::new();
    for (provider, own, place) in PLAN_PLACES.into_iter().chain([("unknown", "", None)]) {
        for (_, directory, _) in PLAN_PLACES {
            for path in TRIED {
                let target = home.join(directory).join(path);
                let expected = directory == own && Some(path) == place;
                let reply = judge(&host, &listed(input(&target), provider, &plan_files));
                if !matches!(reply, Some(Ok(Value::Bool(actual))) if actual == expected) {
                    wrong.push(format!("{provider}, {directory}/{path}: {reply:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn hub_admits_each_providers_own_plan_place_only() {
    let hub = Hub::new();
    check_plan_places(
        &hub.home,
        |host, args| local(host, PLAN_WRITE, args),
        hub.host(),
    );
}

#[test]
fn node_admits_each_providers_own_plan_place_only() {
    let host = PathHost {
        plan_project_path: Some("/node/work".into()),
        ..PathHost::default()
    };
    check_plan_places(Path::new("/node/home"), on_node, host);
}

/// Judges `call` on the hub and on a node, whose home folders hold the same names.
fn both(host: &PathHost, call: impl Fn(&Path) -> Args) -> [Reply; 2] {
    let hub = Hub::new();
    let on_hub = PathHost {
        plan_provider_dirs: host.plan_provider_dirs.clone(),
        plan_conversation: host.plan_conversation.clone(),
        ..hub.host()
    };
    let node = PathHost {
        plan_project_path: Some("/node/work".into()),
        ..host.clone()
    };
    [
        local(&on_hub, PLAN_WRITE, &call(&hub.home)),
        on_node(&node, &call(Path::new("/node/home"))),
    ]
}

fn assert_both(label: &str, replies: [Reply; 2], expected: bool) {
    for (place, reply) in ["hub", "node"].into_iter().zip(replies) {
        assert!(
            matches!(reply, Some(Ok(Value::Bool(actual))) if actual == expected),
            "{label}, {place}: expected {expected}, got {reply:?}"
        );
    }
}

/// The cases that the Python check shares.
fn list_table() -> Json {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/plan_write_lists.json"
    ))
    .expect("shared list cases")
}

fn list_host() -> PathHost {
    PathHost {
        plan_provider_dirs: all_dirs(),
        plan_conversation: PlanConversation::Unchecked,
        ..PathHost::default()
    }
}

/// The user changes the places in the rule. Only that list counts.
#[test]
fn the_rules_own_list_decides_which_plan_files_count() {
    let host = list_host();
    let table = list_table();
    for row in table["lists"].as_array().expect("list rows") {
        let list = &row["plan_files"];
        let file = row["file"].as_str().expect("file");
        let replies = both(&host, |home| listed(input(home.join(file)), "claude", list));
        let allowed = row["allowed"].as_bool().expect("allowed");
        assert_both(&format!("{list}, {file}"), replies, allowed);
    }
    let missing = both(&host, |home| {
        let file = input(home.join(".claude/plans/draft.md"));
        args(&[file, json!("claude")])
    });
    assert_both("no list", missing, false);
}

/// One bad entry refuses the call, a project plan included, so a typing error is noticed.
#[test]
fn a_list_with_one_bad_entry_refuses_every_write() {
    let table = list_table();
    let good = &table["good_entry"];
    let bad_entries = table["bad_entries"].as_array().expect("bad entries");
    let bad_lists = table["bad_lists"].as_array().expect("bad lists");
    // The first list is good, so both files count without the bad entry.
    let lists = [json!({"claude": [good]})]
        .into_iter()
        .chain(bad_entries.iter().flat_map(|bad| {
            [
                json!({"claude": [good, bad]}),
                json!({"claude": [good], "codex": [bad]}),
            ]
        }))
        .chain(bad_lists.iter().cloned());
    for (index, list) in lists.enumerate() {
        let plan = both(&list_host(), |home| {
            listed(input(home.join(".claude/plans/draft.md")), "claude", &list)
        });
        assert_both(&format!("{list}, provider plan"), plan, index == 0);
        let project_plan = both(&list_host(), |_| listed(input(CURRENT), "claude", &list));
        assert_both(&format!("{list}, project plan"), project_plan, index == 0);
    }
}

/// Grok and AGY keep plan files per conversation. A chat gets only its own, and none before
/// its id is known. A terminal's hook context has no id, so every conversation counts there.
#[test]
fn a_plan_file_of_another_conversation_counts_only_where_the_id_is_unchecked() {
    let own = |id: &str| PlanConversation::Own(id.into());
    let conversations = [
        (PlanConversation::Unchecked, true),
        (own("own"), true),
        (own("other"), false),
        (own("cwd"), false),
        (own(""), false),
        (own(".."), false),
        (own("cwd/own"), false),
        (own("*"), false),
        (own("{conversation}"), false),
        (PlanConversation::Unknown, false),
    ];
    for (conversation, expected) in conversations {
        let host = PathHost {
            plan_provider_dirs: all_dirs(),
            plan_conversation: conversation.clone(),
            ..PathHost::default()
        };
        for (provider, directory, place) in PLAN_PLACES {
            let Some(place) = place else { continue };
            let per_conversation = matches!(provider, "grok" | "agy");
            let replies = both(&host, |home| {
                let file = input(home.join(directory).join(place));
                listed(file, provider, &plan_files())
            });
            let label = format!("{provider}, {conversation:?}");
            assert_both(&label, replies, expected || !per_conversation);
        }
    }
}

/// The file stands where a check that joined the id onto the path would look.
#[test]
fn a_conversation_id_that_is_a_path_opens_no_place() {
    for (provider, directory, folder, name) in [
        ("grok", ".grok", "sessions/cwd", "plan.md"),
        ("agy", ".gemini", "antigravity-cli/brain", "new.md"),
    ] {
        for (id, expected) in [
            ("own", true),
            ("", false),
            (".", false),
            ("..", false),
            ("own/sub", false),
            ("../../agents", false),
        ] {
            let host = PathHost {
                plan_provider_dirs: all_dirs(),
                plan_conversation: PlanConversation::Own(id.into()),
                ..PathHost::default()
            };
            let replies = both(&host, |home| {
                let file = home.join(directory).join(folder).join(id).join(name);
                listed(input(file), provider, &plan_files())
            });
            assert_both(&format!("{provider}, {id:?}"), replies, expected);
        }
    }
}

#[test]
fn hub_refuses_a_link_in_place_of_a_plan_file_or_its_folders() {
    let mut wrong = Vec::new();
    for (provider, directory, place) in PLAN_PLACES {
        let Some(place) = place else { continue };
        let hub = Hub::new();
        let host = PathHost {
            plan_provider_dirs: all_dirs(),
            plan_conversation: PlanConversation::Unchecked,
            ..hub.host()
        };
        let own = hub.home.join(directory);
        let file = own.join(place);
        fs::create_dir_all(own.join("commands")).expect("commands directory");
        fs::create_dir_all(file.parent().expect("plan folder")).expect("plan folder");
        fs::write(own.join("settings.json"), "{}").expect("settings file");
        let judge = || {
            let call = listed(input(&file), provider, &plan_files());
            local(&host, PLAN_WRITE, &call)
        };
        if !matches!(judge(), Some(Ok(Value::Bool(true)))) {
            wrong.push(format!("{provider}: refused without a link"));
        }

        symlink(own.join("settings.json"), &file).expect("linked plan file");
        let linked_file = judge();
        fs::remove_file(&file).expect("remove link");
        let mut replies = vec![(place.to_owned(), linked_file)];
        for folder in Path::new(place).ancestors().skip(1) {
            if folder.as_os_str().is_empty() {
                break;
            }
            fs::remove_dir_all(own.join(folder)).expect("remove folder");
            symlink(own.join("commands"), own.join(folder)).expect("linked folder");
            replies.push((folder.display().to_string(), judge()));
            fs::remove_file(own.join(folder)).expect("remove link");
        }
        wrong.extend(
            replies
                .into_iter()
                .filter(|(_, reply)| !matches!(reply, Some(Ok(Value::Bool(false)))))
                .map(|(link, _)| format!("{provider}: {link} is a link")),
        );
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn node_provider_directory_admits_only_its_plan_files() {
    let host = PathHost {
        plan_project_path: Some("/node/work".into()),
        plan_provider_dirs: dirs(),
        ..PathHost::default()
    };
    let when = |tool| on_node(&host, &write(tool, "claude", false));
    let active = Path::new("/node/home/.active");
    let plan = active.join("plans/draft.md");
    let refused =
        PROVIDER_FILES.map(|(name, file)| (name, when(input(active.join(file))), Some(false)));
    check(refused.into_iter().chain([
        ("plan file", when(input(&plan)), Some(true)),
        (
            "link inside plans to the settings",
            when(input(active.join("plans/linked.md"))),
            Some(false),
        ),
        (
            "one bad target among several",
            when(json!({"file_paths": [plan, active.join("settings.json")]})),
            Some(false),
        ),
    ]));
}

struct NodeWithRootFailure {
    unavailable: bool,
    backend: Node,
}

impl NodeCheckoutBackend for NodeWithRootFailure {
    fn read(&mut self, machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        if self.unavailable
            && let NodeRequest::Files { paths, .. } = &request
            && paths.iter().any(|path| path == "/node/home/.inactive")
        {
            return Err(NodeReadError::TransportClosed);
        }
        self.backend.read(machine, request)
    }
}

#[test]
fn node_plan_write_requires_available_roots_even_without_scratch() {
    let host = PathHost {
        plan_project_path: Some("/node/work".into()),
        plan_provider_dirs: dirs(),
        ..PathHost::default()
    };
    let answer = |unavailable, provider| {
        let checkout = LocalCheckout::default();
        let mut node = NodeWithRootFailure {
            unavailable,
            backend: Node::default(),
        };
        let mut reads = CheckoutReads::new(
            EpochScope::Remote(MACHINE),
            "/node/work",
            &checkout,
            &mut node,
        );
        call_path_helper(
            &mut reads,
            &host,
            &mut NativeCompiler,
            PLAN_WRITE,
            &write(
                input("/node/home/.active/project/.gobby/plans/current.md"),
                provider,
                false,
            ),
        )
    };
    check([
        (
            "node plan with an unavailable provider root",
            answer(true, "claude"),
            Some(false),
        ),
        (
            "node plan with an unknown provider",
            answer(false, "unknown"),
            Some(true),
        ),
    ]);
}
