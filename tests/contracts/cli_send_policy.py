"""The CLI send policy: what a cli case's argv may name, and the sandbox mode it runs in.

Every cli case is checked before its child starts. The check expands the run placeholders in the
case's argv (``@root:home@`` and ``@root:cwd@`` to the family sandbox's home and cwd, and
``@run:database_url@`` to the run's own database URL), then refuses the case unless:

- the invocation gives only the keys a cli invocation has (``argv``, ``stdin``, ``timeout_s``,
  ``sandbox``, ``cwd``, ``archive``, ``plan``, ``reset_service_start``, ``transcript_archive``
  and ``aged_build_cache``), so a misspelled mode key never falls back to the default mode;
- its ``reset_service_start``, when given, is a boolean;
- its ``transcript_archive``, when given, selects an external ID the fixture file lists;
- its ``aged_build_cache``, when given, selects a build folder the fixture file lists;
- its ``cwd``, when it gives one, names a fixture cli_cwd_fixtures.json lists;
- its ``archive``, when it gives one, beside the ``archive`` cwd only, names an archive variant
  that file lists, and its ``plan``, beside the ``plan`` cwd only, names a plan variant it lists;
- the case's ``ledger_key``, when it gives one, is a string, and its argv is a list of strings;
- every path-like argument (one that is not a URL or DSN argument and starts with ``/``, ``~``
  or ``.``, or holds a ``/``, and the value of a ``--option=value`` argument) resolves, symlinks
  followed, under the sandbox's home or cwd, with no ``..`` segment and no ``~`` prefix; a
  relative path resolves against the cwd;
- no short option carries a path-like, URL or DSN value attached to it (``-o/etc/hosts``):
  click reads everything after the option letter, or after a cluster of flag letters, as the
  value, so such a value is given as its own argument instead;
- every URL argument (one that holds ``://``, or whose ``urlsplit`` scheme is one the policy
  lists, as in ``postgresql:user@host/db``; the URL rule alone checks it, never the path rule)
  uses a scheme the policy lists: an ``http`` or ``https`` URL names a
  loopback host on no reserved port, and a ``postgres`` or ``postgresql`` URL is exactly the
  run's own database URL, admitted only in a mode whose ``database_url_argv`` is true;
- every keyword-style DSN argument (one holding a ``dbname=``, ``host=``, ``port=``, ``user=``
  or ``password=`` token) is likewise exactly the run's own database URL in such a mode, so no
  DSN ever names a database;
- the text after the first ``=`` of a positional ``key=value`` argument takes the URL and DSN
  rules as well, so ``database_url=postgresql:user@host/db`` is refused like the bare URL;
- an argv names ``@run:database_url@`` only when the run has a database URL (``send_cli`` and a
  replay with no run database give the empty string), so it never expands to an empty argument;
- the case's declared mode (``invocation.sandbox``, else the policy's ``default_mode``) is one
  the policy defines and, when the policy lists the case's ledger row, one that row declares;
- the mode's own rules hold: ``external_argv`` says whether the case must, may or must not
  declare an ``external_argv`` side effect, and ``help_flag`` requires ``--help`` in the argv.

An argument that still holds a run placeholder after expansion names one the policy does not
declare, and is refused. A refusal shows a URL with everything between its scheme and its last
``@`` masked, and never shows a DSN's text. The policy lives in cli_send_policy.json beside this
module. The Rust replay's sealed CLI observer reads the same file and applies the same rules
(crates/gdaemon/tests/http_replay/cli_send_policy.rs), so a replay runs the argv recording ran.
Family commits add rows to it.
"""

from __future__ import annotations

import json
import re
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any, NoReturn
from urllib.parse import urlsplit

from tests.contracts.corpus_v3 import _KEY_PATTERNS
from tests.contracts.pilot_policy import SendRefusedError

POLICY_PATH = Path(__file__).resolve().parent / "cli_send_policy.json"
MODE_KEY = "sandbox"
# The cwd fixture a case runs in, one the shared fixture file lists (recorder_v3_cli_fixtures).
CWD_KEY = "cwd"
CWD_FIXTURES_FILE = Path(__file__).resolve().parent / "cli_cwd_fixtures.json"
_CWD_DOCUMENT = json.loads(CWD_FIXTURES_FILE.read_text(encoding="utf-8"))
CWD_FIXTURES = frozenset(_CWD_DOCUMENT["fixtures"])
CHECKOUT_CWD = "checkout"
CHECKOUT_MARKER_MTIME: str = _CWD_DOCUMENT[CHECKOUT_CWD]["marker_mtime"]
# The archive variant an ``archive`` cwd case runs beside, one the shared fixture file lists.
ARCHIVE_KEY = "archive"
ARCHIVE_CWD = "archive"
ARCHIVE_VARIANTS = frozenset(_CWD_DOCUMENT[ARCHIVE_CWD]["variants"])
# The plan file variant a ``plan`` cwd case runs beside, one the shared fixture file lists.
PLAN_KEY = "plan"
PLAN_CWD = "plan"
PLAN_VARIANTS = frozenset(_CWD_DOCUMENT[PLAN_CWD]["variants"])
RESET_SERVICE_START_KEY = "reset_service_start"
TRANSCRIPT_ARCHIVE_KEY = "transcript_archive"
TRANSCRIPT_ARCHIVE_VARIANTS = frozenset(_CWD_DOCUMENT[TRANSCRIPT_ARCHIVE_KEY]["variants"])
AGED_BUILD_CACHE_KEY = "aged_build_cache"
AGED_BUILD_CACHE_VARIANTS = frozenset(_CWD_DOCUMENT[AGED_BUILD_CACHE_KEY]["variants"])
# Runs the case in its own sealed home with no install: no bootstrap.yaml and no bin/gdaemon.
UNINSTALLED_HOME_KEY = "uninstalled_home"
# The keys a cli invocation may give. Any other key, a misspelled mode key among them, is refused.
INVOCATION_KEYS = frozenset(
    {
        "argv",
        "stdin",
        "timeout_s",
        MODE_KEY,
        CWD_KEY,
        ARCHIVE_KEY,
        PLAN_KEY,
        RESET_SERVICE_START_KEY,
        TRANSCRIPT_ARCHIVE_KEY,
        AGED_BUILD_CACHE_KEY,
        UNINSTALLED_HOME_KEY,
    }
)
# Each variant key, its required cwd if any, and the variants the fixture file lists.
_VARIANT_KEYS = (
    (ARCHIVE_KEY, ARCHIVE_CWD, ARCHIVE_VARIANTS),
    (PLAN_KEY, PLAN_CWD, PLAN_VARIANTS),
    (TRANSCRIPT_ARCHIVE_KEY, None, TRANSCRIPT_ARCHIVE_VARIANTS),
    (AGED_BUILD_CACHE_KEY, None, AGED_BUILD_CACHE_VARIANTS),
)
POLICY_KEYS = frozenset(
    {"default_mode", "modes", "placeholders", "reserved_ports", "url_schemes", "rows"}
)
EXTERNAL_ARGV_RULES = frozenset({"required", "optional", "forbidden"})
# Each mode gives exactly these rules: external_argv is one of EXTERNAL_ARGV_RULES, and the
# other two are booleans.
MODE_RULES = ("external_argv", "database_url_argv", "help_flag")
# The run values a placeholder may expand to. The sandbox root is never one: it holds the stub
# directory and the stubs' capture file, which no case argv may name.
PLACEHOLDER_VALUES = frozenset({"home", "cwd", "database_url"})
URL_SCHEME_RULES = frozenset({"loopback", "run_database"})
LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})
PLACEHOLDER_PATTERN = re.compile(r"@[a-z_]+:[a-z_]+@")
# A token that makes an argument a keyword-style libpq DSN (``host=127.0.0.1 dbname=x``).
DSN_TOKEN = re.compile(r"(?:^|\s)(?:dbname|host|port|user|password)\s*=")
# A refusal shows a URL's userinfo, everything between its scheme and its last ``@``, as this.
MASKED_USERINFO = "***"
# Raises CliSendRefusedError naming the case and the reason.
Refuse = Callable[[str], NoReturn]


class CliSendPolicyError(ValueError):
    """The CLI send policy file is malformed."""


class CliSendRefusedError(SendRefusedError):
    """A cli case's argv or sandbox mode is outside the CLI send policy."""


@dataclass(frozen=True)
class CliSend:
    """A checked cli case: the argv its child runs, placeholders expanded, and its mode."""

    argv: list[str]
    mode: str


def _is_name(value: Any, names: frozenset[str] | Mapping[str, Any]) -> bool:
    """``value`` is a string among ``names``; a list or other unhashable value never is."""
    return isinstance(value, str) and value in names


def _check_policy(policy: Any) -> dict[str, Any]:
    """``policy`` once its shape is proven, else CliSendPolicyError naming the first fault."""
    if not isinstance(policy, dict) or set(policy) != POLICY_KEYS:
        keys = sorted(policy) if isinstance(policy, dict) else type(policy).__name__
        raise CliSendPolicyError(f"the CLI send policy keys {keys} are not {sorted(POLICY_KEYS)}")
    modes = policy["modes"]
    if not isinstance(modes, dict) or not modes:
        raise CliSendPolicyError("the CLI send policy defines no modes")
    for mode, rules in modes.items():
        if not isinstance(rules, dict) or set(rules) != set(MODE_RULES):
            raise CliSendPolicyError(f"mode {mode!r} does not give exactly {sorted(MODE_RULES)}")
        if not _is_name(rules["external_argv"], EXTERNAL_ARGV_RULES):
            raise CliSendPolicyError(
                f"mode {mode!r} rule external_argv is {rules['external_argv']!r}"
            )
        for rule in MODE_RULES[1:]:
            if not isinstance(rules[rule], bool):
                raise CliSendPolicyError(f"mode {mode!r} rule {rule} is {rules[rule]!r}")
    if not _is_name(policy["default_mode"], modes):
        raise CliSendPolicyError(f"the default mode {policy['default_mode']!r} is not defined")
    placeholders = policy["placeholders"]
    if not isinstance(placeholders, dict) or not all(
        isinstance(name, str)
        and PLACEHOLDER_PATTERN.fullmatch(name)
        and _is_name(value, PLACEHOLDER_VALUES)
        for name, value in placeholders.items()
    ):
        raise CliSendPolicyError(f"the placeholders {placeholders!r} name an unknown run value")
    ports = policy["reserved_ports"]
    if not isinstance(ports, list) or not all(
        isinstance(port, int) and not isinstance(port, bool) for port in ports
    ):
        raise CliSendPolicyError(f"the reserved ports {ports!r} are not a port list")
    schemes = policy["url_schemes"]
    if not isinstance(schemes, dict) or not all(
        isinstance(scheme, str) and _is_name(rule, URL_SCHEME_RULES)
        for scheme, rule in schemes.items()
    ):
        raise CliSendPolicyError(f"the URL schemes {schemes!r} name an unknown rule")
    rows = policy["rows"]
    if not isinstance(rows, dict):
        raise CliSendPolicyError("the CLI send policy rows are not an object")
    for key, declared in rows.items():
        if not isinstance(key, str) or _KEY_PATTERNS["cli"].fullmatch(key) is None:
            raise CliSendPolicyError(f"the row {key!r} is not a CLI ledger key")
        if not isinstance(declared, list) or not declared:
            raise CliSendPolicyError(f"the row {key!r} declares no mode")
        unknown = [mode for mode in declared if not _is_name(mode, modes)]
        if unknown:
            raise CliSendPolicyError(f"the row {key!r} names undefined modes {unknown}")
    return policy


def load_cli_policy(path: Path = POLICY_PATH) -> dict[str, Any]:
    """Load and shape-check the CLI send policy at ``path``."""
    try:
        document = json.loads(path.read_text(encoding="utf-8"))
    # ValueError covers json.JSONDecodeError and the UnicodeDecodeError of a non-UTF-8 file.
    except (OSError, ValueError) as exc:
        raise CliSendPolicyError(f"the CLI send policy {path} cannot be read: {exc}") from exc
    return _check_policy(document)


def case_mode(case: Mapping[str, Any], policy: Mapping[str, Any]) -> str:
    """The sandbox mode ``case`` declares, or the policy's default mode."""
    invocation = case.get("invocation") or {}
    return str(invocation.get(MODE_KEY, policy["default_mode"]))


def expand_argv(
    argv: Sequence[str], *, home: Path, cwd: Path, database_url: str, policy: Mapping[str, Any]
) -> list[str]:
    """``argv`` with each run placeholder the policy declares replaced by its run value."""
    values = {"home": str(home), "cwd": str(cwd), "database_url": database_url}
    expanded = []
    for arg in argv:
        for placeholder, value in policy["placeholders"].items():
            arg = arg.replace(placeholder, values[value])
        expanded.append(arg)
    return expanded


def _masked(url: str) -> str:
    """``url`` with everything between its scheme (and any ``//``) and its last ``@`` masked.

    This covers a netloc's userinfo and the userinfo of a URL with no ``//``
    (``postgresql:user:pw@host/db``), which ``urlsplit`` leaves in the path.
    """
    at = url.rfind("@")
    if at < 0:
        return url
    marker = url.find("://")
    start = marker + 3 if marker >= 0 else url.find(":") + 1
    if at < start:
        return url
    return f"{url[:start]}{MASKED_USERINFO}{url[at:]}"


def _is_url(value: str, policy: Mapping[str, Any]) -> bool:
    """``value`` takes the URL rule: it holds ``://`` or its ``urlsplit`` scheme is listed.

    A value ``urlsplit`` cannot parse is taken as a URL too, so the URL rule refuses it.
    """
    if "://" in value:
        return True
    try:
        scheme = urlsplit(value).scheme
    except ValueError:
        return True
    return scheme in policy["url_schemes"]


def _is_dsn(value: str) -> bool:
    """``value`` holds a keyword-style DSN token (``host=``, ``dbname=`` and the like)."""
    return DSN_TOKEN.search(value) is not None


def _check_url(
    url: str,
    *,
    refuse: Refuse,
    database_url: str,
    rules: Mapping[str, Any],
    policy: Mapping[str, Any],
) -> None:
    """Refuse ``url`` unless its scheme's rule admits it. A refusal masks the URL's userinfo."""
    shown = _masked(url)
    try:
        parts = urlsplit(url)
    except ValueError:
        refuse("names a URL that does not parse")
    rule = policy["url_schemes"].get(parts.scheme)
    if rule is None:
        refuse(f"names the URL {shown!r}, whose scheme the policy does not list")
    if rule == "run_database":
        if not rules["database_url_argv"]:
            refuse(f"names the database URL {shown!r} outside a mode that admits one")
        if url != database_url:
            refuse(f"names the database URL {shown!r}, which is not the run's own database")
        return
    try:
        port = parts.port
    except ValueError:
        refuse(f"names the URL {shown!r}, which has no valid port")
    if parts.hostname not in LOOPBACK_HOSTS:
        refuse(f"names the URL {shown!r}, which is not on a loopback host")
    if port in policy["reserved_ports"]:
        refuse(f"names the URL {shown!r}, which is on the reserved port {port}")


def _check_dsn(dsn: str, *, refuse: Refuse, database_url: str, rules: Mapping[str, Any]) -> None:
    """Refuse the keyword-style DSN ``dsn`` unless it is the run's own database URL.

    A refusal never shows the DSN, whose ``password=`` token would print the secret.
    """
    if not rules["database_url_argv"]:
        refuse("names a keyword-style database DSN outside a mode that admits a database URL")
    if dsn != database_url:
        refuse("names a keyword-style database DSN, which is not the run's own database URL")


def _check_url_or_dsn(
    text: str,
    *,
    refuse: Refuse,
    database_url: str,
    rules: Mapping[str, Any],
    policy: Mapping[str, Any],
) -> bool:
    """Apply the URL rule or the DSN rule to ``text`` when it takes one; whether it took one."""
    if _is_url(text, policy):
        _check_url(text, refuse=refuse, database_url=database_url, rules=rules, policy=policy)
        return True
    if _is_dsn(text):
        _check_dsn(text, refuse=refuse, database_url=database_url, rules=rules)
        return True
    return False


def _check_path(value: str, *, refuse: Refuse, home: Path, cwd: Path) -> None:
    """Refuse the path ``value`` unless it resolves under ``home`` or ``cwd``."""
    if value.startswith("~"):
        refuse(f"names the path {value!r}, outside the run home and cwd behind a ~ prefix")
    if ".." in Path(value).parts:
        refuse(f"names the path {value!r}, which leaves through a .. segment")
    candidate = Path(value) if value.startswith("/") else cwd / value
    resolved = candidate.resolve()
    if not any(resolved.is_relative_to(root.resolve()) for root in (home, cwd)):
        refuse(f"names the path {value!r}, which resolves to {resolved}, outside the run home")


def _is_path_like(value: str) -> bool:
    return value.startswith(("/", "~", ".")) or "/" in value


def _attaches_a_value(arg: str, policy: Mapping[str, Any]) -> bool:
    """``arg`` is a short option (or flag cluster) with a path-like, URL or DSN value attached."""
    if not arg.startswith("-") or arg.startswith("--") or len(arg) <= 2:
        return False
    attached = arg[2:]
    return _is_url(attached, policy) or _is_dsn(attached) or _is_path_like(attached)


def check_cli_send(
    case: Mapping[str, Any],
    *,
    home: Path,
    cwd: Path,
    database_url: str,
    policy: Mapping[str, Any] | None = None,
) -> CliSend:
    """Refuse ``case`` with CliSendRefusedError unless the policy admits it; else its send."""
    checked = policy if policy is not None else load_cli_policy()
    name = case.get("name", "<unnamed>")

    def refuse(reason: str) -> NoReturn:
        raise CliSendRefusedError(f"cli case {name!r} {reason}")

    invocation = case.get("invocation") or {}
    if not isinstance(invocation, Mapping):
        refuse("gives an invocation that is not an object")
    unknown = sorted(str(key) for key in invocation if key not in INVOCATION_KEYS)
    if unknown:
        refuse(f"gives the invocation keys {unknown}, which a cli invocation does not have")
    if not isinstance(invocation.get(RESET_SERVICE_START_KEY, False), bool):
        refuse(f"{RESET_SERVICE_START_KEY} must be a boolean")
    if UNINSTALLED_HOME_KEY in invocation and invocation[UNINSTALLED_HOME_KEY] is not True:
        refuse(f"{UNINSTALLED_HOME_KEY} must be true; it names no path")
    if CWD_KEY in invocation and not _is_name(invocation[CWD_KEY], CWD_FIXTURES):
        refuse(
            f"names the cwd {invocation[CWD_KEY]!r}, which is not a cwd fixture "
            f"({sorted(CWD_FIXTURES)})"
        )
    for key, fixture, variants in _VARIANT_KEYS:
        if key not in invocation:
            continue
        variant = invocation[key]
        if fixture is None and not _is_name(variant, variants):
            refuse(f"names the {key} variant {variant!r}, which must be one of {sorted(variants)}")
        if fixture is not None and (
            invocation.get(CWD_KEY) != fixture or not _is_name(variant, variants)
        ):
            refuse(
                f"names the {key} variant {variant!r} with the cwd "
                f"{invocation.get(CWD_KEY)!r}; that variant goes only with the "
                f"{fixture!r} cwd and is one of {sorted(variants)}"
            )
    if not isinstance(invocation.get(MODE_KEY, ""), str):
        refuse(f"declares the sandbox mode {invocation[MODE_KEY]!r}, which is not a mode name")
    mode = case_mode(case, checked)
    rules = checked["modes"].get(mode)
    if rules is None:
        refuse(f"declares the sandbox mode {mode!r}, which the policy does not define")
    ledger_key = case.get("ledger_key")
    if ledger_key is not None and not isinstance(ledger_key, str):
        refuse(f"gives a ledger_key of type {type(ledger_key).__name__}, which is not a string")
    declared = checked["rows"].get(ledger_key) if ledger_key is not None else None
    if declared is not None and mode not in declared:
        refuse(f"runs in mode {mode!r}, but its row {ledger_key!r} declares {declared}")
    raw_argv = invocation.get("argv")
    if not isinstance(raw_argv, list) or not all(isinstance(arg, str) for arg in raw_argv):
        # The argv is not shown: a URL inside it would print its userinfo unmasked.
        refuse("gives an argv that is not a list of strings")
    if not database_url:
        for placeholder, run_value in checked["placeholders"].items():
            if run_value == "database_url" and any(placeholder in arg for arg in raw_argv):
                refuse(f"names the placeholder {placeholder!r}, but the run has no database URL")
    argv = expand_argv(raw_argv, home=home, cwd=cwd, database_url=database_url, policy=checked)
    captures = any(
        effect.get("channel") == "external_argv" for effect in case.get("side_effects") or []
    )
    if rules["external_argv"] == "required" and not captures:
        refuse(f"runs in mode {mode!r}, which needs an external_argv side effect")
    if rules["external_argv"] == "forbidden" and captures:
        refuse(f"runs in mode {mode!r}, which admits no external_argv side effect")
    if rules["help_flag"] and "--help" not in argv:
        refuse(f"runs in mode {mode!r}, which needs --help in its argv")
    for arg in argv:
        leftover = PLACEHOLDER_PATTERN.search(arg)
        if leftover is not None:
            refuse(f"names the placeholder {leftover.group()!r}, which the policy does not declare")
        if _attaches_a_value(arg, checked):
            refuse(
                f"attaches a path, URL or DSN value to the short option {arg[:2]!r}; "
                "a case gives that value as its own argument"
            )
        tail = arg.split("=", 1)[1] if "=" in arg else None
        positional = not arg.startswith("-")
        value = arg if positional or tail is None else tail
        took = _check_url_or_dsn(
            value, refuse=refuse, database_url=database_url, rules=rules, policy=checked
        )
        if not took and _is_path_like(value):
            _check_path(value, refuse=refuse, home=home, cwd=cwd)
        if positional and tail is not None:
            # A positional key=value argument's value takes the URL and DSN rules as well.
            _check_url_or_dsn(
                tail, refuse=refuse, database_url=database_url, rules=rules, policy=checked
            )
    return CliSend(argv=argv, mode=mode)
