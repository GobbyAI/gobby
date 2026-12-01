"""The auth route corpus: its cases, ledger coverage, pins, policy, redaction and lint.

Every test reads the committed corpus and first requires the family's cases to exist, so none
passes on an absent corpus. ``CASES`` names every auth case with its ledger key and the status
the read of the Python routes expects; a recording that answers otherwise is recorded as Python
answers, and this table changes with it.
"""

from __future__ import annotations

import re
from collections.abc import Iterator, Mapping
from typing import Any

from tests.contracts import pilot_family, pilot_policy, pilot_scan

FAMILY = "auth"
FAMILIES = (FAMILY,)
PREFIX = "auth_"
PIN = ("auth", "AUTH")
REVOKE = "HTTP DELETE /api/auth/keys/{key_id}"
LIST = "HTTP GET /api/auth/keys"
MINT = "HTTP POST /api/auth/keys"
BOOTSTRAP = "HTTP POST /api/auth/keys/bootstrap"
LOGIN = "HTTP POST /api/auth/login"
LOGOUT = "HTTP POST /api/auth/logout"
STATUS = "HTTP GET /api/auth/status"
SIGN_IN = "HTTP GET /api/auth/sign-in"
SIGN_IN_LINK = "HTTP POST /api/auth/sign-in-link"
ROWS = (REVOKE, LIST, MINT, BOOTSTRAP, LOGIN, LOGOUT, STATUS, SIGN_IN, SIGN_IN_LINK)
# Rows whose route answers 200 to every caller that reaches it; their refusal is the
# unauthenticated answer. On these public paths the front door forwards a garbage bearer to
# the route, which answers it as no credential.
ANSWERS_EVERY_CALLER = frozenset({LOGOUT, STATUS})
CASES: dict[str, tuple[str, int]] = {
    "auth_keys_revoke_cookie": (REVOKE, 200),
    "auth_keys_revoke_absent_cookie": (REVOKE, 404),
    "auth_keys_revoke_foreign_user_cookie": (REVOKE, 404),
    "auth_keys_revoke_none": (REVOKE, 401),
    "auth_keys_revoke_browser": (REVOKE, 403),
    "auth_keys_list_cookie": (LIST, 200),
    "auth_keys_list_cookie_revoked": (LIST, 401),
    "auth_keys_list_none": (LIST, 401),
    "auth_keys_list_invalid_bearer_garbage": (LIST, 401),
    "auth_keys_mint_cookie": (MINT, 200),
    "auth_keys_mint_missing_label_cookie": (MINT, 422),
    "auth_keys_mint_none": (MINT, 401),
    "auth_keys_mint_foreign_machine_cookie": (MINT, 403),
    "auth_keys_bootstrap_password": (BOOTSTRAP, 200),
    "auth_keys_bootstrap_wrong_password": (BOOTSTRAP, 401),
    "auth_keys_bootstrap_missing_label": (BOOTSTRAP, 422),
    "auth_keys_bootstrap_foreign_machine": (BOOTSTRAP, 403),
    "auth_keys_bootstrap_locked": (BOOTSTRAP, 429),
    "auth_login_password": (LOGIN, 200),
    "auth_login_remember_me": (LOGIN, 200),
    "auth_login_wrong_password": (LOGIN, 401),
    "auth_login_unknown_email": (LOGIN, 401),
    "auth_login_locked": (LOGIN, 429),
    "auth_logout_cookie": (LOGOUT, 200),
    "auth_logout_none": (LOGOUT, 200),
    "auth_logout_invalid_cookie_unknown": (LOGOUT, 200),
    "auth_status_none": (STATUS, 200),
    "auth_status_cookie": (STATUS, 200),
    "auth_status_cookie_revoked": (STATUS, 200),
    "auth_status_browser": (STATUS, 200),
    "auth_status_invalid_bearer_garbage": (STATUS, 200),
    "auth_sign_in_link_exchange": (SIGN_IN, 303),
    "auth_sign_in_consumed_link": (SIGN_IN, 401),
    "auth_sign_in_short_token": (SIGN_IN, 401),
    "auth_sign_in_foreign_origin": (SIGN_IN, 403),
    "auth_sign_in_link_operator": (SIGN_IN_LINK, 200),
    "auth_sign_in_link_cookie": (SIGN_IN_LINK, 403),
    "auth_sign_in_link_foreign_origin": (SIGN_IN_LINK, 403),
    "auth_sign_in_link_browser": (SIGN_IN_LINK, 403),
}
# The lockout cases fail five sign-ins first, so each runs on a daemon of its own.
LOCKOUT = ("auth_keys_bootstrap_locked", "auth_login_locked")
# Each answer that carries a minted secret, by case, with the pointer that must hold a placeholder.
MINTED: dict[str, tuple[str, ...]] = {
    "auth_keys_mint_cookie": ("/response/body/key",),
    "auth_keys_bootstrap_password": ("/response/body/key",),
    "auth_sign_in_link_operator": ("/response/body/url",),
    "auth_login_password": ("/response/session_cookie/value",),
    "auth_login_remember_me": ("/response/session_cookie/value",),
    "auth_sign_in_link_exchange": ("/response/session_cookie/value",),
}
ACTIVATION_ROUTES = ("/api/admin/restart", "/api/admin/shutdown")
PLACEHOLDER = re.compile(r"@[a-z][a-z0-9_]*(?::[a-z0-9_]+)?@")
REDACTED = re.compile(r"@redacted:[a-z][a-z0-9_]*@")


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(*FAMILIES)
    assert cases, "the auth corpus has no recorded case"
    return cases


def _by_name() -> dict[str, dict[str, Any]]:
    return {str(case["name"]): case for case in _cases()}


def _pointer(document: Any, pointer: str) -> Any:
    node = document
    for part in pointer.strip("/").split("/"):
        if isinstance(node, Mapping) and part in node:
            node = node[part]
        elif isinstance(node, list) and part.isdigit() and int(part) < len(node):
            node = node[int(part)]
        else:
            return None
    return node


def _passwords(node: Any) -> Iterator[Any]:
    if isinstance(node, Mapping):
        for key, value in node.items():
            if str(key).lower() == "password":
                yield value
            else:
                yield from _passwords(value)
    elif isinstance(node, list):
        for value in node:
            yield from _passwords(value)


def test_auth_family_in_manifest() -> None:
    cases = _cases()
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest declares the auth family as {declared}, not a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "auth is not a shared family"
    wrong = [case["name"] for case in cases if not str(case["name"]).startswith(PREFIX)]
    assert not wrong, f"auth cases outside the family prefix: {wrong}"


def test_every_named_auth_case_is_recorded() -> None:
    recorded = set(_by_name())
    missing = sorted(set(CASES) - recorded)
    extra = sorted(recorded - set(CASES))
    assert not missing, f"named auth cases with no recording: {missing}"
    assert not extra, f"recorded auth cases this table does not name: {extra}"


def test_auth_cases_carry_their_row_and_status() -> None:
    by_name = _by_name()
    wrong = [
        f"{name}: {case.get('ledger_key')} {pilot_family.http_status(case)}"
        for name, case in by_name.items()
        if name in CASES and (case.get("ledger_key"), pilot_family.http_status(case)) != CASES[name]
    ]
    assert not wrong, f"auth cases off their ledger row or expected status: {wrong}"


def test_every_auth_ledger_row_has_success_and_refusal() -> None:
    cases = _cases()
    ledger = {key for key in pilot_family.ledger_keys() if " /api/auth/" in key}
    assert ledger == set(ROWS), f"the ledger's auth rows differ: {sorted(ledger ^ set(ROWS))}"
    missing: list[str] = []
    for row in ROWS:
        matching = [case for case in cases if case.get("ledger_key") == row]
        if len(matching) < 3:
            missing.append(f"{row}: {len(matching)} cases")
        if not any(pilot_family.succeeded(case) for case in matching):
            missing.append(f"{row}: no success")
        refused = (
            any(
                _pointer(case, "/response/body/authenticated") is False
                or case.get("credential") in ("none", "invalid:cookie_unknown")
                for case in matching
            )
            if row in ANSWERS_EVERY_CALLER
            else any(not pilot_family.succeeded(case) for case in matching)
        )
        if not refused:
            missing.append(f"{row}: no refusal")
    assert not missing, f"auth ledger rows short of their cases: {missing}"


def test_auth_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, "the auth pin module is absent"
    assert sorted(pinned) == sorted(files), "the auth pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "auth is not in the full pin"


def test_auth_cases_record_the_platform_form() -> None:
    plain = [str(case["name"]) for case in _cases() if case.get("platform_http") is not True]
    assert not plain, f"auth cases that do not record the platform form: {plain}"


def test_lockout_cases_run_on_their_own_daemon() -> None:
    by_name = _by_name()
    wrong = [name for name in LOCKOUT if by_name.get(name, {}).get("daemon") != "own"]
    assert not wrong, f"lockout cases outside a daemon of their own: {wrong}"
    retry = [name for name in LOCKOUT if "retry-after" not in _headers(by_name.get(name))]
    assert not retry, f"lockout cases that record no retry-after header: {retry}"


def _headers(case: Mapping[str, Any] | None) -> dict[str, Any]:
    headers = _pointer(case, "/response/headers") if case is not None else None
    return {str(key).lower(): value for key, value in (headers or {}).items()}


def test_minted_secrets_are_redacted() -> None:
    by_name = _by_name()
    leaked: list[str] = []
    for name, pointers in MINTED.items():
        for pointer in pointers:
            value = _pointer(by_name.get(name), pointer)
            if not (isinstance(value, str) and REDACTED.fullmatch(value)):
                leaked.append(f"{name}{pointer}")
    for name, case in by_name.items():
        value = _pointer(case, "/response/session_cookie/value")
        if value is not None and value != "" and not REDACTED.fullmatch(str(value)):
            leaked.append(f"{name}/response/session_cookie/value")
    assert not leaked, f"auth answers holding a minted secret: {leaked}"


def test_accepted_passwords_are_run_placeholders() -> None:
    literal = [
        str(case["name"])
        for case in _cases()
        if pilot_family.succeeded(case)
        for value in _passwords(pilot_family.request_body(case))
        if not (isinstance(value, str) and PLACEHOLDER.fullmatch(value))
    ]
    assert not literal, f"accepted sign-ins that commit a literal password: {literal}"


def test_auth_cases_pass_pilot_lint() -> None:
    policy = pilot_policy.load_policy()
    problems = {
        str(case["name"]): found
        for case in _cases()
        if (found := pilot_scan.lint_pilot_case(case, policy=policy))
    }
    assert not problems, f"auth cases break the pilot lint: {problems}"


def test_auth_cases_pass_send_policy() -> None:
    cases = _cases()
    policy = pilot_policy.load_policy()
    families = pilot_policy.load_family_policies(policy=policy)
    assert FAMILY in families, "the auth family policy file is absent"
    named = str(families[FAMILY])
    assert not any(route in named for route in ACTIVATION_ROUTES), (
        "the auth family policy names an activation route"
    )
    effective = pilot_policy.effective_policy(policy, families)
    refused: list[str] = []
    for case in cases:
        steps = [
            step["http"]
            for step in case.get("seed", []) or []
            if isinstance(step, Mapping) and "http" in step
        ]
        steps.append(case.get("request") or {})
        for step in steps:
            method, path = str(step.get("method")), str(step.get("path"))
            known = any(
                pair.get("method") == method and pilot_policy.route_matches(pair["route"], path)
                for pairs in effective.get("routes", {}).values()
                for pair in pairs
            )
            if not known:
                refused.append(f"{case['name']}: {method} {path}")
    assert not refused, f"auth requests the send policy refuses: {refused}"


def test_auth_global_state_scoped_or_isolated() -> None:
    problems = pilot_scan.check_global_state(FAMILY, cases=_cases())
    assert not problems, f"auth cases touching global state: {problems}"


def test_auth_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, FAMILIES)
    assert not findings, f"auth files name bundled definitions: {findings}"


def test_sentinel_auth_family_holds_no_server_minted_value() -> None:
    cases = _cases()
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, FAMILIES))
    assert not hits, f"auth files hold refused shapes: {hits}"
