"""The CLI send policy: argv paths stay under the run home and cwd, and modes are declared."""

from __future__ import annotations

import copy
import json
import os
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from uuid import uuid4

import pytest

from tests.contracts import cli_send_policy, recorder_v3
from tests.contracts.cli_send_policy import CliSend, CliSendPolicyError, CliSendRefusedError
from tests.fixtures.hub_guard import harness_database_name

pytestmark = pytest.mark.unit

HUB = "postgresql://gobby_test:gobby_test@127.0.0.1:60892"
SHIPPED_MODES = {
    "live": {"external_argv": "optional", "database_url_argv": False, "help_flag": False},
    "stub": {"external_argv": "required", "database_url_argv": False, "help_flag": False},
    "test_hub": {"external_argv": "optional", "database_url_argv": True, "help_flag": False},
    "help": {"external_argv": "forbidden", "database_url_argv": False, "help_flag": True},
}
LAUNCHCTL_EFFECT = {"channel": "external_argv", "match": {"tools": ["launchctl"]}}
# A synthetic row that declares one mode, for the row-declaration rule.
STUB_ONLY_ROW = "CLI gobby service install"


def _policy(rows: dict[str, list[str]] | None = None) -> dict[str, Any]:
    """The shipped policy's shape, built here so a red loader cannot hide it, plus ``rows``."""
    return {
        "default_mode": "live",
        "modes": copy.deepcopy(SHIPPED_MODES),
        "placeholders": {
            "@root:home@": "home",
            "@root:cwd@": "cwd",
            "@run:database_url@": "database_url",
        },
        "reserved_ports": [
            60887,
            60888,
            60889,
            60890,
            60891,
            60892,
            60893,
            60894,
            60895,
            60896,
            60897,
            60898,
            60899,
            60900,
        ],
        "url_schemes": {
            "http": "loopback",
            "https": "loopback",
            "postgres": "run_database",
            "postgresql": "run_database",
        },
        "rows": dict(rows or {}),
    }


def _roots(tmp_path: Path) -> tuple[Path, Path, str]:
    root = tmp_path.resolve() / "cli" / "cli_probe"
    home = root / "home"
    cwd = root / "cwd"
    for directory in (home / "files", cwd, root / "stub-bin"):
        directory.mkdir(parents=True)
    name = harness_database_name(os.getpid(), uuid4().hex[:12])
    return home, cwd, f"{HUB}/{name}"


def _case(
    argv: list[str],
    *,
    mode: str | None = None,
    ledger_key: str = "CLI gobby status",
    side_effects: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    invocation: dict[str, Any] = {"argv": argv, "stdin": None}
    if mode is not None:
        invocation["sandbox"] = mode
    return {
        "name": "cli_probe_case",
        "kind": "cli",
        "family": "cli_probe",
        "ledger_key": ledger_key,
        "invocation": invocation,
        "side_effects": side_effects or [],
    }


def _check(
    tmp_path: Path, case: dict[str, Any], policy: dict[str, Any] | None = None
) -> tuple[CliSend, Path, Path, str]:
    home, cwd, database_url = _roots(tmp_path)
    sent = cli_send_policy.check_cli_send(
        case,
        home=home,
        cwd=cwd,
        database_url=database_url,
        policy=policy if policy is not None else _policy(),
    )
    return sent, home, cwd, database_url


def test_the_shipped_policy_declares_each_sandbox_mode_and_live_by_default() -> None:
    policy = cli_send_policy.load_cli_policy()
    assert policy.get("modes") == SHIPPED_MODES
    assert policy.get("default_mode") == "live"
    assert policy.get("placeholders") == _policy()["placeholders"]
    assert policy.get("reserved_ports") == _policy()["reserved_ports"]
    assert isinstance(policy.get("rows"), dict)


@pytest.mark.parametrize(
    "mutation",
    [
        ("default_mode", "yolo"),
        ("modes", {"live": {"external_argv": "sometimes"}}),
        ("rows", {STUB_ONLY_ROW: ["yolo"]}),
        ("rows", {STUB_ONLY_ROW: []}),
        ("rows", {"gobby service install": ["stub"]}),
        ("placeholders", {"@root:sandbox@": "sandbox"}),
        ("url_schemes", {"file": "anywhere"}),
        ("extra", True),
        ("modes", {"live": {**SHIPPED_MODES["live"], "external_argv": ["optional"]}}),
        ("default_mode", ["live"]),
        ("placeholders", {"@root:home@": ["home"]}),
        ("url_schemes", {"http": ["loopback"]}),
        ("rows", {STUB_ONLY_ROW: [["stub"]]}),
    ],
    ids=[
        "default-mode-undefined",
        "mode-rule-unknown",
        "row-names-an-unknown-mode",
        "row-declares-no-mode",
        "row-is-not-a-cli-ledger-key",
        "placeholder-names-the-sandbox-root",
        "url-scheme-rule-unknown",
        "unknown-top-level-key",
        "list-valued-external-argv-rule",
        "list-valued-default-mode",
        "list-valued-placeholder-value",
        "list-valued-url-scheme-rule",
        "list-valued-row-mode",
    ],
)
def test_a_malformed_policy_file_is_refused(tmp_path: Path, mutation: tuple[str, Any]) -> None:
    key, value = mutation
    document = _policy()
    document[key] = value
    path = tmp_path / "cli_send_policy.json"
    path.write_text(json.dumps(document))
    with pytest.raises(CliSendPolicyError):
        cli_send_policy.load_cli_policy(path)


def test_a_policy_file_that_is_not_utf8_is_refused(tmp_path: Path) -> None:
    path = tmp_path / "cli_send_policy.json"
    path.write_bytes(b'{"default_mode": "\xff"}')
    with pytest.raises(CliSendPolicyError, match="cannot be read"):
        cli_send_policy.load_cli_policy(path)


def test_run_placeholders_expand_to_the_sandbox_home_cwd_and_run_database(
    tmp_path: Path,
) -> None:
    argv = [
        "postgres",
        "restore",
        "--from",
        "@root:home@/files/dump.sql",
        "--config=@root:cwd@/gobby.yaml",
        "@run:database_url@",
    ]
    sent, home, cwd, database_url = _check(tmp_path, _case(argv, mode="test_hub"))
    assert sent == CliSend(
        argv=[
            "postgres",
            "restore",
            "--from",
            f"{home}/files/dump.sql",
            f"--config={cwd}/gobby.yaml",
            database_url,
        ],
        mode="test_hub",
    )


@pytest.mark.parametrize(
    "argv",
    [
        ["status"],
        ["tasks", "import", "exports/tasks.json"],
        ["tasks", "import", "./tasks.json"],
        ["init", "--path", "@root:cwd@"],
        ["daemon", "ping", "--url", "http://127.0.0.1:61234/api/health"],
        ["memory", "export", "-o", "exports/memories.json"],
        ["tasks", "list", "-n10"],
        ["pipelines", "run", "probe", "-i", "title=two words"],
        ["daemon", "ping", "--port=61234"],
        ["config", "get", "daemon:port"],
    ],
    ids=[
        "no-path",
        "relative-under-cwd",
        "dot-relative",
        "cwd-itself",
        "loopback-family-port",
        "short-option-with-a-separate-path",
        "short-option-with-an-attached-number",
        "positional-key-value-text",
        "option-equals-port-number",
        "colon-word-with-an-unlisted-scheme",
    ],
)
def test_a_live_case_whose_paths_stay_under_the_home_and_cwd_is_admitted(
    tmp_path: Path, argv: list[str]
) -> None:
    sent, _home, cwd, _database_url = _check(tmp_path, _case(argv))
    expected = [arg.replace("@root:cwd@", str(cwd)) for arg in argv]
    assert sent == CliSend(argv=expected, mode="live")


@pytest.mark.parametrize(
    "argv",
    [
        ["tasks", "import", "/etc/hosts"],
        ["tasks", "import", "--file=/tmp/tasks.json"],
        ["tasks", "import", "@root:home@/../stub-bin/docker"],
        ["tasks", "import", "../home/bootstrap.yaml"],
        ["tasks", "import", "~/tasks.json"],
        ["tasks", "import", "@root:sandbox@/external-argv.jsonl"],
        ["daemon", "ping", "--url", "http://127.0.0.1:60887/api/health"],
        ["daemon", "ping", "--url", "http://192.0.2.10:61234/api/health"],
        ["daemon", "ping", "--url", "file:///etc/hosts"],
        ["postgres", "restore", "@run:database_url@"],
        ["memory", "export", "-o/etc/hosts"],
        ["tasks", "import", "-f/etc/hosts"],
        ["memory", "export", "-o/etc/hosts=x"],
        ["memory", "export", "-o=/etc/hosts"],
        ["memory", "export", "-vo/etc/hosts"],
        ["daemon", "ping", "-uhttp://192.0.2.10:61234/api/health"],
        ["daemon", "ping", "--url", "http://[::1/api/health"],
        ["memory", "export", "-o.."],
        ["memory", "export", "-o../x"],
        ["postgres", "restore", "postgresql:gobby_test@127.0.0.1:60892/gobby_test"],
        ["daemon", "ping", "--url", "http:127.0.0.1:60887"],
        ["postgres", "restore", "host=127.0.0.1 port=60892 dbname=gobby_test"],
        ["postgres", "restore", "--dsn=host=127.0.0.1 dbname=gobby_test"],
        ["postgres", "restore", "-dhost=127.0.0.1"],
        ["postgres", "restore", "-upostgresql:gobby_test@127.0.0.1"],
        ["config", "set", "database_url=postgresql:gobby_test@127.0.0.1:60892/gobby_test"],
        ["pipelines", "run", "probe", "-i", "dsn=host=127.0.0.1"],
        ["pipelines", "run", "probe", "-i", "next=http:192.0.2.10:61234/x"],
    ],
    ids=[
        "absolute-outside",
        "option-equals-outside",
        "parent-segment-out-of-the-home",
        "relative-parent-segment",
        "tilde-prefix",
        "undeclared-sandbox-root-placeholder",
        "operator-daemon-port",
        "off-loopback-url",
        "unlisted-url-scheme",
        "database-url-outside-a-test-hub-mode",
        "short-option-attached-absolute-path",
        "short-file-option-attached-absolute-path",
        "short-option-attached-path-with-equals",
        "short-option-attached-equals-path",
        "flag-cluster-attached-path",
        "short-option-attached-url",
        "unparseable-url",
        "short-option-attached-parent-segment",
        "short-option-attached-relative-escape",
        "database-url-scheme-without-slashes",
        "loopback-scheme-without-slashes",
        "keyword-dsn",
        "option-equals-keyword-dsn",
        "short-option-attached-keyword-dsn",
        "short-option-attached-scheme-without-slashes",
        "positional-key-value-database-url-without-slashes",
        "positional-key-value-keyword-dsn",
        "positional-key-value-off-loopback-url-without-slashes",
    ],
)
def test_an_argv_that_reaches_outside_the_run_home_and_cwd_is_refused(
    tmp_path: Path, argv: list[str]
) -> None:
    with pytest.raises(CliSendRefusedError, match="cli_probe_case"):
        _check(tmp_path, _case(argv))


@pytest.mark.parametrize("mode", ["live", "test_hub"])
def test_a_run_database_placeholder_is_refused_when_the_run_has_no_database(
    tmp_path: Path, mode: str
) -> None:
    home, cwd, _database_url = _roots(tmp_path)
    case = _case(["postgres", "restore", "@run:database_url@"], mode=mode)
    with pytest.raises(CliSendRefusedError, match="no database URL"):
        cli_send_policy.check_cli_send(case, home=home, cwd=cwd, database_url="", policy=_policy())


def test_a_symlink_under_the_home_that_leaves_it_is_refused(tmp_path: Path) -> None:
    home, cwd, database_url = _roots(tmp_path)
    outside = tmp_path / "outside"
    outside.mkdir()
    (home / "files" / "escape").symlink_to(outside)
    case = _case(["tasks", "import", "@root:home@/files/escape/tasks.json"])
    with pytest.raises(CliSendRefusedError, match="outside"):
        cli_send_policy.check_cli_send(
            case, home=home, cwd=cwd, database_url=database_url, policy=_policy()
        )


def test_a_test_hub_case_may_name_only_the_runs_own_database(tmp_path: Path) -> None:
    other = f"{HUB}/{harness_database_name(4242, '0123456789ab')}"
    with pytest.raises(CliSendRefusedError, match="database"):
        _check(tmp_path / "other", _case(["postgres", "restore", other], mode="test_hub"))
    with pytest.raises(CliSendRefusedError, match="database"):
        _check(
            tmp_path / "shared",
            _case(["postgres", "restore", f"{HUB}/gobby_test"], mode="test_hub"),
        )


@pytest.mark.parametrize(
    "spelling",
    [
        "postgresql:gobby_test:gobby_test@127.0.0.1:60892/{name}",
        "host=127.0.0.1 port=60892 user=gobby_test dbname={name}",
        "--dsn=dbname={name} host=127.0.0.1",
        "database_url=postgresql:gobby_test:gobby_test@127.0.0.1:60892/{name}",
    ],
    ids=[
        "scheme-without-slashes",
        "keyword-dsn",
        "option-equals-keyword-dsn",
        "positional-key-value-scheme-without-slashes",
    ],
)
def test_a_test_hub_case_names_its_run_database_only_by_the_exact_run_url(
    tmp_path: Path, spelling: str
) -> None:
    home, cwd, database_url = _roots(tmp_path)
    name = database_url.rsplit("/", 1)[1]
    case = _case(["postgres", "restore", spelling.format(name=name)], mode="test_hub")
    with pytest.raises(CliSendRefusedError, match="database"):
        cli_send_policy.check_cli_send(
            case, home=home, cwd=cwd, database_url=database_url, policy=_policy()
        )


@pytest.mark.parametrize(
    ("mode", "argv", "side_effects"),
    [
        ("stub", ["service", "install"], [LAUNCHCTL_EFFECT]),
        ("help", ["service", "--help"], []),
        ("live", ["service", "status"], [LAUNCHCTL_EFFECT]),
    ],
    ids=["stub-with-external-argv", "help-with-help-flag", "live-may-capture"],
)
def test_a_case_that_keeps_its_declared_modes_rules_is_admitted_in_that_mode(
    tmp_path: Path, mode: str, argv: list[str], side_effects: list[dict[str, Any]]
) -> None:
    sent, _home, _cwd, _database_url = _check(
        tmp_path, _case(argv, mode=mode, side_effects=side_effects)
    )
    assert sent == CliSend(argv=argv, mode=mode)


@pytest.mark.parametrize(
    ("mode", "argv", "side_effects", "why"),
    [
        ("yolo", ["status"], [], "mode"),
        ("stub", ["service", "install"], [], "external_argv"),
        ("help", ["service", "list"], [], "--help"),
        ("help", ["service", "--help"], [LAUNCHCTL_EFFECT], "external_argv"),
    ],
    ids=[
        "undefined-mode",
        "stub-without-external-argv",
        "help-without-help-flag",
        "help-with-external-argv",
    ],
)
def test_a_case_that_breaks_its_declared_modes_rules_is_refused(
    tmp_path: Path, mode: str, argv: list[str], side_effects: list[dict[str, Any]], why: str
) -> None:
    with pytest.raises(CliSendRefusedError, match=why):
        _check(tmp_path, _case(argv, mode=mode, side_effects=side_effects))


def test_a_row_the_policy_lists_runs_only_in_a_mode_it_declares(tmp_path: Path) -> None:
    policy = _policy({STUB_ONLY_ROW: ["stub"]})
    argv = ["service", "install"]
    admitted, _home, _cwd, _database_url = _check(
        tmp_path / "stub",
        _case(argv, mode="stub", ledger_key=STUB_ONLY_ROW, side_effects=[LAUNCHCTL_EFFECT]),
        policy,
    )
    assert admitted == CliSend(argv=argv, mode="stub")
    with pytest.raises(CliSendRefusedError, match="declares"):
        _check(tmp_path / "live", _case(argv, ledger_key=STUB_ONLY_ROW), policy)


@pytest.mark.parametrize(
    "url",
    [
        "https://svc:hunter2@203.0.113.9/x",
        "http://svc:hunter2@127.0.0.1:60887/api/health",
        "ftp://svc:hunter2@127.0.0.1/x",
        "postgresql:svc:hunter2@127.0.0.1:60892/gobby_test",
    ],
    ids=["off-loopback", "reserved-port", "unlisted-scheme", "scheme-without-slashes"],
)
def test_a_refusal_masks_the_urls_user_and_password(tmp_path: Path, url: str) -> None:
    with pytest.raises(CliSendRefusedError) as refused:
        _check(tmp_path, _case(["daemon", "ping", "--url", url]))
    message = str(refused.value)
    assert "hunter2" not in message
    assert "svc" not in message
    assert f"{cli_send_policy.MASKED_USERINFO}@" in message


def test_a_database_url_refusal_masks_its_password(tmp_path: Path) -> None:
    name = harness_database_name(4242, "0123456789ab")
    other = f"postgresql://gobby_test:s3cret-pass@127.0.0.1:60892/{name}"
    with pytest.raises(CliSendRefusedError, match="database") as refused:
        _check(tmp_path, _case(["postgres", "restore", other], mode="test_hub"))
    assert "s3cret-pass" not in str(refused.value)


@pytest.mark.parametrize("mode", ["live", "test_hub"])
def test_a_keyword_dsn_refusal_never_shows_the_dsn(tmp_path: Path, mode: str) -> None:
    dsn = "host=127.0.0.1 user=svc password=s3cret-pass dbname=gobby_test"
    with pytest.raises(CliSendRefusedError, match="DSN") as refused:
        _check(tmp_path, _case(["postgres", "restore", dsn], mode=mode))
    message = str(refused.value)
    assert "s3cret-pass" not in message
    assert "svc" not in message


@pytest.mark.parametrize(
    "ledger_key",
    [["CLI gobby status"], 7],
    ids=["list-valued", "number-valued"],
)
def test_a_ledger_key_that_is_not_a_string_is_refused(tmp_path: Path, ledger_key: Any) -> None:
    case = _case(["status"])
    case["ledger_key"] = ledger_key
    with pytest.raises(CliSendRefusedError, match="ledger_key"):
        _check(tmp_path, case, _policy({STUB_ONLY_ROW: ["stub"]}))


@pytest.mark.parametrize(
    "argv",
    ["tasks import /etc/hosts", ["status", 3], None],
    ids=["string-argv", "non-string-element", "null-argv"],
)
def test_an_argv_that_is_not_a_list_of_strings_is_refused(tmp_path: Path, argv: Any) -> None:
    case = _case([])
    case["invocation"]["argv"] = argv
    with pytest.raises(CliSendRefusedError, match="argv"):
        _check(tmp_path, case)


@pytest.mark.parametrize(
    ("extra", "why"),
    [
        ({"sandox": "help"}, "sandox"),
        ({"sandbox": ["help"]}, "not a mode name"),
    ],
    ids=["misspelled-mode-key", "list-valued-mode"],
)
def test_an_invocation_key_outside_the_cli_shape_is_refused(
    tmp_path: Path, extra: dict[str, Any], why: str
) -> None:
    case = _case(["service", "list"])
    case["invocation"].update(extra)
    with pytest.raises(CliSendRefusedError, match=why):
        _check(tmp_path, case)


def test_the_bare_cli_sender_refuses_an_argv_outside_the_policy_before_it_spawns(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    spawned: list[Any] = []

    def fake_run(argv: Any, **kwargs: Any) -> None:
        spawned.append(argv)

    monkeypatch.setattr(recorder_v3, "subprocess", SimpleNamespace(run=fake_run))
    with pytest.raises(CliSendRefusedError, match="short option"):
        recorder_v3.send_cli(
            ["memory", "export", "-o/etc/hosts"],
            stdin=None,
            scratch=tmp_path,
            daemon_url="http://127.0.0.1:61234",
        )
    assert spawned == []


def test_the_bare_cli_sender_refuses_the_run_database_placeholder_it_has_no_value_for(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    spawned: list[Any] = []

    def fake_run(argv: Any, **kwargs: Any) -> None:
        spawned.append(argv)

    monkeypatch.setattr(recorder_v3, "subprocess", SimpleNamespace(run=fake_run))
    with pytest.raises(CliSendRefusedError, match="no database URL"):
        recorder_v3.send_cli(
            ["postgres", "restore", "@run:database_url@"],
            stdin=None,
            scratch=tmp_path,
            daemon_url="http://127.0.0.1:61234",
        )
    assert spawned == []


# The cwd fixtures a cli case may name, from the file the recorder and the Rust replay read.
CWD_FIXTURES = json.loads(
    (Path(__file__).resolve().parent / "cli_cwd_fixtures.json").read_text(encoding="utf-8")
)["fixtures"]


def _refusal(tmp_path: Path, case: dict[str, Any]) -> str | None:
    """The policy's refusal of ``case``, or None when it admits the case."""
    try:
        _check(tmp_path, case)
    except CliSendRefusedError as error:
        return str(error)
    return None


@pytest.mark.parametrize("fixture", CWD_FIXTURES)
def test_a_case_may_name_a_cwd_fixture_the_fixture_file_lists(tmp_path: Path, fixture: str) -> None:
    case = _case(["status"])
    case["invocation"]["cwd"] = fixture
    assert _refusal(tmp_path, case) is None


@pytest.mark.parametrize("cwd", ["home", "/tmp", "../git", ["git"], 1, None], ids=repr)
def test_a_cwd_that_names_no_fixture_is_refused(tmp_path: Path, cwd: Any) -> None:
    case = _case(["status"])
    case["invocation"]["cwd"] = cwd
    refusal = _refusal(tmp_path, case)
    assert refusal is not None and "cwd fixture" in refusal, (
        f"a cwd of {cwd!r} is not refused as an unknown cwd fixture: {refusal}"
    )


# The archive variants an archive cwd case may name, from the same shared fixture file.
ARCHIVE_VARIANTS = sorted(
    json.loads(
        (Path(__file__).resolve().parent / "cli_cwd_fixtures.json").read_text(encoding="utf-8")
    )["archive"]["variants"]
)


def _archive_case(cwd: Any, archive: Any) -> dict[str, Any]:
    """A ``status`` case whose invocation names ``cwd`` and the archive variant ``archive``."""
    case = _case(["status"])
    case["invocation"]["cwd"] = cwd
    case["invocation"][cli_send_policy.ARCHIVE_KEY] = archive
    return case


def test_the_archive_variant_key_is_a_cli_invocation_key() -> None:
    assert cli_send_policy.ARCHIVE_KEY in cli_send_policy.INVOCATION_KEYS, (
        "the CLI send policy does not admit the archive variant key"
    )


@pytest.mark.parametrize("variant", ARCHIVE_VARIANTS)
def test_an_archive_cwd_case_may_name_an_archive_variant_the_fixture_file_lists(
    tmp_path: Path, variant: str
) -> None:
    refusal = _refusal(tmp_path, _archive_case("archive", variant))
    assert refusal is None, f"the archive variant {variant!r} is refused: {refusal}"


@pytest.mark.parametrize(
    ("cwd", "archive"),
    [
        ("archive", "zip"),
        ("archive", ["with_manifest"]),
        ("archive", None),
        ("git", "with_manifest"),
        ("scratch", "without_manifest"),
    ],
    ids=["unlisted-variant", "list-variant", "null-variant", "git-cwd", "scratch-cwd"],
)
def test_an_archive_variant_outside_the_fixture_file_or_the_archive_cwd_is_refused(
    tmp_path: Path, cwd: str, archive: Any
) -> None:
    refusal = _refusal(tmp_path, _archive_case(cwd, archive))
    assert refusal is not None and "archive variant" in refusal, (
        f"an archive variant of {archive!r} with the cwd {cwd!r} is not refused "
        f"as an archive variant: {refusal}"
    )


# The plan file variants a plan cwd case may name, from the same shared fixture file.
PLAN_VARIANTS = sorted(
    json.loads(
        (Path(__file__).resolve().parent / "cli_cwd_fixtures.json").read_text(encoding="utf-8")
    )["plan"]["variants"]
)


def _plan_case(cwd: Any, plan: Any) -> dict[str, Any]:
    """A ``status`` case whose invocation names ``cwd`` and the plan file variant ``plan``."""
    case = _case(["status"])
    case["invocation"]["cwd"] = cwd
    case["invocation"][cli_send_policy.PLAN_KEY] = plan
    return case


def test_the_plan_variant_key_is_a_cli_invocation_key() -> None:
    assert cli_send_policy.PLAN_KEY in cli_send_policy.INVOCATION_KEYS, (
        "the CLI send policy does not admit the plan variant key"
    )


@pytest.mark.parametrize("variant", PLAN_VARIANTS)
def test_a_plan_cwd_case_may_name_a_plan_variant_the_fixture_file_lists(
    tmp_path: Path, variant: str
) -> None:
    refusal = _refusal(tmp_path, _plan_case("plan", variant))
    assert refusal is None, f"the plan variant {variant!r} is refused: {refusal}"


@pytest.mark.parametrize(
    ("cwd", "plan"),
    [
        ("plan", "draft"),
        ("plan", ["valid"]),
        ("plan", None),
        ("archive", "valid"),
        ("scratch", "no_deliverable"),
    ],
    ids=["unlisted-variant", "list-variant", "null-variant", "archive-cwd", "scratch-cwd"],
)
def test_a_plan_variant_outside_the_fixture_file_or_the_plan_cwd_is_refused(
    tmp_path: Path, cwd: str, plan: Any
) -> None:
    refusal = _refusal(tmp_path, _plan_case(cwd, plan))
    assert refusal is not None and "plan variant" in refusal, (
        f"a plan variant of {plan!r} with the cwd {cwd!r} is not refused "
        f"as a plan variant: {refusal}"
    )
