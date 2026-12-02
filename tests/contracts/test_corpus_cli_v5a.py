"""The cli_v5a corpus: rules, pipelines, variables, hooks, webhooks and cron CLI rows.

Every ledger row the V5A selector names has a recorded cli_v5a case. A group row has a ``--help``
case and a case that names an unknown subcommand. A leaf row runs (not only its ``--help``) with
a refusal case, and with a success case unless the family policy file lists its success path as
one the sandbox cannot record (a row still pending a ruling is not exempt). ``cron add`` of the
handler kind records its success. Every cron case that names a job names one the family seed
inserts or an absent one, and the family shares one daemon, so each job a successful cron write
changes is named by that case alone. Each cron write that changes its job row in place records
that row, park and wake included. The family policy lists a success path as one it cannot
record only for a leaf whose every run Python refuses, with the run tagged as a known-bad
candidate, and never for a success the pin requires. ``webhooks test`` succeeds against an endpoint the family startup declares, whose host
the loopback provider edge answers. ``pipelines approve`` and ``reject`` name approval tokens the
seed fixes and record both the execution and its step, and every delta on pipeline executions is
keyed on a unique column. Every case
that lists, shows, exports or checks rule or pipeline definitions is scoped to the synthetic
definitions the family startup declares, and that startup is synthetic-only. Every case passes
the CLI send policy and names no bundled definition, and the family's pin module lists its case
files. Every golden was recorded from the template, seeds and startup committed at its recording
head as they are now.

Each test first requires the family's recorded cases, so none passes on an absent corpus.
"""

from __future__ import annotations

import json
import re
from collections.abc import Mapping
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

import pytest

from tests.contracts import pilot_family, pilot_policy
from tests.contracts.cli_golden_drift import stale_goldens
from tests.contracts.cli_send_policy import check_cli_send
from tests.contracts.recorder_v3_startup import SYNTHETIC_TAG

pytestmark = pytest.mark.unit

FAMILY = "cli_v5a"
PREFIX = "cli_v5a_"
PIN = ("cli_v5a", "CLI_V5A")
SELECTOR = re.compile(r"^CLI gobby (cron|hooks|pipelines|rules|variables|webhooks)( |$)")
GROUP_ROWS = (
    "CLI gobby cron",
    "CLI gobby hooks",
    "CLI gobby pipelines",
    "CLI gobby pipelines runs",
    "CLI gobby rules",
    "CLI gobby variables",
    "CLI gobby webhooks",
)
LEAF_ROWS = (
    "CLI gobby cron add",
    "CLI gobby cron edit",
    "CLI gobby cron list",
    "CLI gobby cron park",
    "CLI gobby cron remove",
    "CLI gobby cron run",
    "CLI gobby cron runs",
    "CLI gobby cron toggle",
    "CLI gobby cron wake",
    "CLI gobby hooks disable",
    "CLI gobby hooks enable",
    "CLI gobby hooks list",
    "CLI gobby hooks run",
    "CLI gobby hooks status",
    "CLI gobby hooks test",
    "CLI gobby pipelines approve",
    "CLI gobby pipelines check",
    "CLI gobby pipelines history",
    "CLI gobby pipelines import",
    "CLI gobby pipelines list",
    "CLI gobby pipelines reject",
    "CLI gobby pipelines run",
    "CLI gobby pipelines runs list",
    "CLI gobby pipelines runs show",
    "CLI gobby pipelines search",
    "CLI gobby pipelines show",
    "CLI gobby rules audit",
    "CLI gobby rules disable",
    "CLI gobby rules enable",
    "CLI gobby rules export",
    "CLI gobby rules import",
    "CLI gobby rules list",
    "CLI gobby rules show",
    "CLI gobby variables get",
    "CLI gobby variables set",
    "CLI gobby webhooks list",
    "CLI gobby webhooks test",
)
ROWS = tuple(sorted((*GROUP_ROWS, *LEAF_ROWS)))
SUCCESS_SUFFIX = " success path"
# The rows whose success path the family policy file lists, with its reason, as unrecordable.
UNRECORDABLE = frozenset({"CLI gobby hooks test", "CLI gobby webhooks list"})
KNOWN_BAD_PREFIX = "known_bad_candidate:"
PENDING_OWNER = "pending"
SEED = "cli_v5a_fixtures.sql"
# Cron rows whose argument names one job, and the rows whose success writes that job.
CRON_JOB_ROWS = tuple(
    f"CLI gobby cron {verb}" for verb in ("edit", "park", "remove", "run", "runs", "toggle", "wake")
)
CRON_WRITER_ROWS = tuple(
    f"CLI gobby cron {verb}" for verb in ("edit", "park", "remove", "run", "toggle", "wake")
)
# Cron rows whose success changes its job row in place, and the columns each delta must record.
CRON_ROW_DELTA_COLUMNS = {
    "CLI gobby cron edit": ("name", "description"),
    "CLI gobby cron park": ("name", "next_run_at"),
    "CLI gobby cron remove": ("name",),
    "CLI gobby cron toggle": ("name", "enabled"),
    "CLI gobby cron wake": ("name", "next_run_at"),
}
# Success paths the pin requires outright, whatever the family policy says.
REQUIRED_SUCCESSES = (
    "CLI gobby pipelines approve",
    "CLI gobby pipelines reject",
    "CLI gobby webhooks test",
)
APPROVAL_ROWS = ("CLI gobby pipelines approve", "CLI gobby pipelines reject")
WEBHOOKS_ENABLED_KEY = "hook_extensions.webhooks.enabled"
WEBHOOK_ENDPOINTS_KEY = "hook_extensions.webhooks.endpoints"
RUN_DATABASE_URL = "postgresql://cli:cli@127.0.0.1:5432/cli_v5a_probe"
# Rows that read definitions by a group or tag filter: the option each must pass.
SCOPED_LISTINGS = {
    "CLI gobby rules list": (("-g", "--group"), "rules", "group"),
    "CLI gobby rules export": (("-g", "--group"), "rules", "group"),
    "CLI gobby pipelines list": (("--tag",), "pipelines", "tags"),
}
# Rows that read one definition by name: the name must be one of the family's own.
NAMED_READS = ("CLI gobby rules show", "CLI gobby pipelines show", "CLI gobby pipelines check")
FAMILY_NAME_PREFIX = "cli-v5a-"


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, f"the {FAMILY} family has no recorded case"
    return cases


def _words(key: str) -> list[str]:
    return key.removeprefix("CLI gobby ").split(" ")


def _argv(case: Mapping[str, Any]) -> list[str]:
    invocation = case.get("invocation")
    argv = invocation.get("argv") if isinstance(invocation, Mapping) else None
    return [str(arg) for arg in argv] if isinstance(argv, list) else []


def _exit(case: Mapping[str, Any]) -> Any:
    response = case.get("response")
    return response.get("exit") if isinstance(response, Mapping) else None


def _runs(case: Mapping[str, Any]) -> bool:
    """Whether the case runs its command rather than printing its help."""
    return "--help" not in _argv(case)


def _option_value(argv: list[str], names: tuple[str, ...]) -> str | None:
    for index, arg in enumerate(argv[:-1]):
        if arg in names:
            return argv[index + 1]
    return None


def _startup_values(kind: str, field: str) -> set[str]:
    """The values of ``field`` across the family startup's synthetic ``kind`` definitions.

    The startup applier stamps each definition row it creates with the synthetic tag, and the
    tag filter reads that row column, so the synthetic tag is one of every row's tags.
    """
    definitions = pilot_family.startup(FAMILY).get("definitions", {}) or {}
    values: set[str] = {SYNTHETIC_TAG} if field == "tags" else set()
    for item in definitions.get(kind, []) or []:
        value = item.get("definition", {}).get(field)
        if isinstance(value, str):
            values.add(value)
        elif isinstance(value, list):
            values.update(str(entry) for entry in value)
    return values


def _unrecordable_successes() -> set[str]:
    """The rows whose success path the family policy file lists as one it cannot record.

    A row whose owner is still pending a ruling is not exempt: its success case stays required.
    """
    document = pilot_policy.load_family_policies().get(FAMILY, {})
    items = [
        str(row.get("item"))
        for row in document.get("cannot_record", [])
        if not str(row.get("owner", "")).startswith(PENDING_OWNER)
    ]
    return {item.removesuffix(SUCCESS_SUFFIX) for item in items if item.endswith(SUCCESS_SUFFIX)}


def _seeded_cron_jobs() -> set[str]:
    """The cron job names the family seed inserts."""
    text = (pilot_family.V3_DIR / "seeds" / SEED).read_text()
    return set(re.findall(r"'(cli-v5a-[a-z-]+)', '(?:interval|once)'", text))


def _seeded_approval_tokens() -> set[str]:
    """The fixed approval tokens the family seed gives its waiting steps."""
    text = (pilot_family.V3_DIR / "seeds" / SEED).read_text()
    return set(re.findall(r"'waiting_approval', '(cli-v5a-[a-z-]+-token)'", text))


def _deltas(case: Mapping[str, Any], table: str) -> list[Mapping[str, Any]]:
    entries = case.get("db_delta")
    if not isinstance(entries, list):
        return []
    return [e for e in entries if isinstance(e, Mapping) and e.get("table") == table]


def _edge_hosts(case: Mapping[str, Any]) -> set[str]:
    effects = case.get("side_effects")
    hosts: set[str] = set()
    for effect in effects if isinstance(effects, list) else []:
        if isinstance(effect, Mapping) and effect.get("channel") == "provider_edge":
            match = effect.get("match")
            listed = match.get("hosts") if isinstance(match, Mapping) else None
            if isinstance(listed, list):
                hosts.update(str(host) for host in listed)
    return hosts


def _successes(cases: list[dict[str, Any]], key: str) -> list[dict[str, Any]]:
    return [c for c in cases if c.get("ledger_key") == key and _runs(c) and _exit(c) == 0]


def test_every_v5a_ledger_row_has_a_recorded_case() -> None:
    selected = sorted(key for key in pilot_family.ledger_keys() if SELECTOR.match(key))
    assert selected == list(ROWS), f"the V5A selector names {selected}, not the pinned rows"
    covered = {str(case.get("ledger_key")) for case in pilot_family.family_cases(FAMILY)}
    missing = [key for key in ROWS if key not in covered]
    assert not missing, f"V5A ledger rows without a recorded {FAMILY} case: {missing}"


def test_every_v5a_group_row_has_help_and_an_unknown_subcommand_case() -> None:
    cases = _cases()
    missing: list[str] = []
    for key in GROUP_ROWS:
        words = _words(key)
        keyed = [case for case in cases if case.get("ledger_key") == key]
        helps = [c for c in keyed if _argv(c) == [*words, "--help"] and _exit(c) == 0]
        unknown = [
            c for c in keyed if _argv(c)[: len(words)] == words and _runs(c) and _exit(c) != 0
        ]
        if not helps:
            missing.append(f"{key} --help")
        if not unknown:
            missing.append(f"{key} unknown subcommand")
    assert not missing, f"group rows without their help or refusal case: {missing}"


def test_every_v5a_leaf_row_runs_with_a_success_and_a_refusal_case() -> None:
    cases = _cases()
    unrecordable = _unrecordable_successes()
    assert unrecordable <= set(ROWS), f"the family policy names unknown rows {unrecordable}"
    missing: list[str] = []
    for key in LEAF_ROWS:
        runs = [c for c in cases if c.get("ledger_key") == key and _runs(c)]
        outcomes = {_exit(c) == 0 for c in runs if isinstance(_exit(c), int)}
        needed = {False} if key in unrecordable else {True, False}
        if not needed <= outcomes:
            missing.append(key)
    assert not missing, f"leaf rows without a run that succeeds and one that is refused: {missing}"


def test_cron_add_of_the_handler_kind_records_its_success() -> None:
    cases = _cases()
    handler_adds = [
        case
        for case in cases
        if case.get("ledger_key") == "CLI gobby cron add"
        and _option_value(_argv(case), ("-t", "--action-type")) == "handler"
        and _exit(case) == 0
    ]
    assert handler_adds, "no case records a successful cron add of the handler kind"


def test_cron_cases_name_seeded_jobs_and_each_write_its_own_job() -> None:
    cases = _cases()
    seeded = _seeded_cron_jobs()
    named: dict[str, list[str]] = {}
    unseeded: list[str] = []
    for case in cases:
        key = str(case.get("ledger_key"))
        argv = _argv(case)
        if key not in CRON_JOB_ROWS or not _runs(case) or len(argv) < 3:
            continue
        job = argv[2]
        named.setdefault(job, []).append(str(case["name"]))
        if job not in seeded and "absent" not in job:
            unseeded.append(str(case["name"]))
    assert not unseeded, f"cron cases that name a job the seed does not insert: {unseeded}"
    shared: list[str] = []
    for case in cases:
        if case.get("ledger_key") in CRON_WRITER_ROWS and _runs(case) and _exit(case) == 0:
            job = _argv(case)[2]
            if named.get(job) != [str(case["name"])]:
                shared.append(f"{case['name']} writes {job}, also named by {named.get(job)}")
    assert not shared, f"cron writes another case reads: {shared}"


def test_cron_row_writes_record_the_job_row_they_change() -> None:
    cases = _cases()
    unrecorded: list[str] = []
    for case in cases:
        key = str(case.get("ledger_key"))
        if key not in CRON_ROW_DELTA_COLUMNS or not _runs(case) or _exit(case) != 0:
            continue
        required = set(CRON_ROW_DELTA_COLUMNS[key])
        recorded = [
            entry
            for entry in _deltas(case, "cron_jobs")
            if list(entry.get("key", [])) == ["name"]
            and required <= set(entry.get("columns", []) or [])
        ]
        if not recorded:
            unrecorded.append(f"{case['name']} needs a cron_jobs delta on {sorted(required)}")
    assert not unrecorded, f"cron writes whose golden misses the row they change: {unrecorded}"


def test_only_python_flaws_are_listed_as_unrecordable_successes() -> None:
    cases = _cases()
    document = pilot_policy.load_family_policies().get(FAMILY, {})
    rows = document.get("cannot_record", [])
    listed = {str(row.get("item")).removesuffix(SUCCESS_SUFFIX) for row in rows}
    required = sorted(listed & set(REQUIRED_SUCCESSES))
    assert not required, f"the {FAMILY} policy lists required success paths: {required}"
    unproven: list[str] = []
    for key in sorted(listed):
        runs = [c for c in cases if c.get("ledger_key") == key and _runs(c)]
        flagged = [
            c for c in runs if any(str(t).startswith(KNOWN_BAD_PREFIX) for t in c.get("tags", []))
        ]
        if key not in LEAF_ROWS or not flagged or any(_exit(c) == 0 for c in runs):
            unproven.append(key)
    assert not unproven, f"listed rows without a refused run tagged as a Python flaw: {unproven}"
    missing = [key for key in REQUIRED_SUCCESSES if not _successes(cases, key)]
    assert not missing, f"rows without a recorded success case: {missing}"


def test_webhooks_test_succeeds_against_a_declared_endpoint_the_edge_answers() -> None:
    cases = _cases()
    config = pilot_family.startup(FAMILY).get("config", {}) or {}
    assert config.get(WEBHOOKS_ENABLED_KEY) is True, f"the {FAMILY} startup leaves webhooks off"
    endpoints = config.get(WEBHOOK_ENDPOINTS_KEY)
    assert isinstance(endpoints, list) and endpoints, (
        f"the {FAMILY} startup declares no {WEBHOOK_ENDPOINTS_KEY}"
    )
    declared = {
        str(item.get("name")): urlsplit(str(item.get("url")))
        for item in endpoints
        if isinstance(item, Mapping)
    }
    unreached: list[str] = []
    for case in _successes(cases, "CLI gobby webhooks test"):
        url = declared.get(_argv(case)[2])
        if url is None or url.scheme != "https" or url.hostname not in _edge_hosts(case):
            unreached.append(str(case["name"]))
    assert _successes(cases, "CLI gobby webhooks test"), "no webhooks test success is recorded"
    assert not unreached, f"webhooks test successes not answered by the provider edge: {unreached}"


def test_pipeline_approvals_name_seeded_tokens_and_record_execution_and_step() -> None:
    cases = _cases()
    tokens = _seeded_approval_tokens()
    problems: list[str] = []
    for key in APPROVAL_ROWS:
        successes = _successes(cases, key)
        if not successes:
            problems.append(f"{key}: no success case")
        for case in successes:
            name = str(case["name"])
            if _argv(case)[2] not in tokens:
                problems.append(f"{name}: names a token the seed does not fix")
            for table in ("pipeline_executions", "step_executions"):
                if not _deltas(case, table):
                    problems.append(f"{name}: no {table} delta")
    assert not problems, f"approval cases that miss their seeded state: {problems}"


def test_pipeline_execution_deltas_key_on_a_unique_column() -> None:
    cases = _cases()
    shared_keys = [
        str(case["name"])
        for case in cases
        for entry in _deltas(case, "pipeline_executions")
        if list(entry.get("key", [])) != ["id"]
    ]
    assert not shared_keys, f"pipeline execution deltas keyed on a shared column: {shared_keys}"


def test_rules_import_refuses_an_invalid_rule_and_still_writes_its_valid_sibling() -> None:
    cases = [c for c in _cases() if c["name"] == "cli_v5a_rules_import_invalid_when"]
    assert cases, "no case imports a file with one invalid rule"
    (case,) = cases
    seeded = {f"@root:cwd@/{step['file']['path']}" for step in case["seed"] if "file" in step}
    assert _argv(case)[2] in seeded, "the import reads a file its own seed does not write"
    assert _exit(case) == 1 and case["response"]["stdout"] == ""
    stderr = case["response"]["stderr"]
    assert "cli-v5a-mixed-invalid" in stderr and "'(' was never closed" in stderr, stderr
    (delta,) = _deltas(case, "rule_definitions")
    assert [row["name"] for row in delta["recorded"]["added"]] == ["cli-v5a-mixed-valid"]
    assert (delta["recorded"]["removed"], delta["recorded"]["changed"]) == ([], [])


def test_definition_reads_are_scoped_to_the_familys_synthetic_definitions() -> None:
    cases = _cases()
    assert pilot_family.startup(FAMILY).get("synthetic_only") is True, (
        f"the {FAMILY} startup is not synthetic-only"
    )
    unscoped: list[str] = []
    for case in cases:
        key = str(case.get("ledger_key"))
        argv = _argv(case)
        if not _runs(case):
            continue
        if key in SCOPED_LISTINGS and _exit(case) == 0:
            options, kind, field = SCOPED_LISTINGS[key]
            value = _option_value(argv, options)
            if value is None or value not in _startup_values(kind, field):
                unscoped.append(str(case["name"]))
        if key in NAMED_READS:
            names = argv[len(_words(key)) :]
            if not names or not names[0].startswith(FAMILY_NAME_PREFIX):
                unscoped.append(str(case["name"]))
    assert not unscoped, f"cases that may read a definition the family did not seed: {unscoped}"


def test_every_cli_v5a_template_is_recorded_and_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    templates = sorted(
        path.name
        for path in (pilot_family.V3_DIR / "templates").glob(f"{PREFIX}*.json")
        if json.loads(path.read_text()).get("family") == FAMILY
    )
    assert sorted(files) == templates, "the recorded cli_v5a cases differ from the templates"
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None and sorted(pinned) == sorted(files), (
        f"the {FAMILY} pin differs from its case files"
    )
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), f"{FAMILY} is not in the full pin"
    manifest = pilot_family.manifest()
    assert manifest["families"].get(FAMILY) == {"parity": "proxy", "origin": "python"}
    assert FAMILY in manifest.get("shared_families", []), f"{FAMILY} is not a shared family"


def test_cli_v5a_cases_pass_the_send_policy_and_name_no_bundled_definition(
    tmp_path: Path,
) -> None:
    cases = _cases()
    home, cwd = tmp_path / "home", tmp_path / "cwd"
    for directory in (home, cwd):
        directory.mkdir()
    for case in cases:
        assert case["kind"] == "cli" and str(case["name"]).startswith(PREFIX), case["name"]
        check_cli_send(case, home=home, cwd=cwd, database_url=RUN_DATABASE_URL)
    findings = pilot_family.bundled_name_findings(cases, [FAMILY])
    assert not findings, f"cli_v5a files name bundled definitions: {findings}"


def test_every_cli_v5a_golden_is_recorded_from_its_current_inputs() -> None:
    _cases()
    stale = stale_goldens(FAMILY)
    assert not stale, f"{len(stale)} {FAMILY} goldens to re-record: {stale}"
