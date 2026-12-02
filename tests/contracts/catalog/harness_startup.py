"""The catalog harness startup keys of a schema 3 manifest, and the shape each must have.

The recorder applies the harness keys around daemon startup and keeps them out of the startup
applier's input.

- ``stubs``: ``[{name, replies: [{argv, stdout, stderr, exit_code, stdio?}]}]``. Each stub is
  written into the run's own ``path-bin``, which leads the daemon's PATH. ``argv`` is a list of
  strings, or ``null`` to answer any call. ``stdio`` is a dialogue of ``{match, id?, write}``
  steps held over stdin and stdout after the reply's output (``fakes.stubs``).
- ``loopback_fakes``: ``{<name>: {port?, replies: [{method, path, status?, body?, headers?,
  hold?, before_case?, delay_ms?}]}}``. Each fake is started on loopback, and ``@loopback:<name>@`` in a
  startup ``config`` value is replaced by that fake's base URL. A ``port`` binds that fixed port;
  omitted, the port is ephemeral. A ``hold`` of ``true`` keeps that reply back until the case
  ends, so a case on the daemon lists the fake in a ``provider_loopback`` side effect. A
  ``before_case`` of ``true`` serves that reply only to seed calls: the case boundary restarts
  the route's sequence without it. A ``delay_ms`` (0 to ``MAX_FAKE_REPLY_DELAY_MS``) paces the
  reply: it is written no sooner than that long after its request arrived, so a state the daemon
  holds while it waits on the fake outlasts a CLI's poll interval and every run observes it.
- ``qdrant``: ``{collections?, aliases?}``. The harness seeds a disposable Qdrant before
  starting the daemon behind a holdable proxy. Collections map names to vector dimensions,
  and aliases map names to declared collections. The container is removed when the daemon's
  scope ends. The entry's ``config`` then names no ``databases.qdrant.url`` of its own.
- ``startup_git``: ``{history, detach?, staged?}``. Replaces the temporary checkout with a
  declared ``git_histories`` entry after startup and before the single case runs. That case
  names the repository ``.`` in ``git_delta``.
"""

from __future__ import annotations

import re
from collections.abc import Mapping
from sys import float_info
from typing import Any

from tests.contracts.catalog.fakes.qdrant import FORBIDDEN_PORTS
from tests.contracts.catalog.fakes.stubs import stdio_problem

QDRANT_KEY = "qdrant"
# The daemon config key the harness points at the disposable Qdrant's proxy.
QDRANT_URL_KEY = "databases.qdrant.url"
STARTUP_GIT_KEY = "startup_git"
HARNESS_STARTUP_KEYS = frozenset({"stubs", "loopback_fakes", QDRANT_KEY, STARTUP_GIT_KEY})
LOOPBACK_PLACEHOLDER = re.compile(r"@loopback:([A-Za-z0-9_-]+)@")
_FAKE_NAME = re.compile(r"[A-Za-z0-9_-]+")
_QDRANT_NAME = re.compile(r"[A-Za-z0-9_-]+(?:@[A-Za-z0-9_-]+)?")
SWITCH_GRAPH_STATES = ("staged", "promoted")
_STUB_REPLY_KEYS = frozenset({"argv", "stdout", "stderr", "exit_code", "stdio"})
_FAKE_KEYS = frozenset({"port", "replies", "down_until_stub"})
_RESERVED_LOOPBACK_PORTS = FORBIDDEN_PORTS | {11434, 26379}
_FAKE_REPLY_KEYS = frozenset(
    {"method", "path", "status", "body", "headers", "hold", "before_case", "delay_ms"}
)
# The longest pace a fake reply may carry, as fake_reply_pacing_vectors.json bounds it.
MAX_FAKE_REPLY_DELAY_MS = 60000


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _qdrant_fixture_problem(value: Any) -> str | None:
    if not isinstance(value, dict):
        return "qdrant must be an object"
    if set(value) - {"collections", "aliases"}:
        return "qdrant has unknown options"
    collections = value.get("collections", {})
    if not isinstance(collections, dict):
        return "qdrant collections must map names to dimensions"
    for name, dimension in collections.items():
        if not isinstance(name, str) or _QDRANT_NAME.fullmatch(name) is None:
            return f"invalid qdrant collection name {name!r}"
        if not _is_int(dimension) or dimension <= 0:
            return f"qdrant collection {name!r} needs a positive integer dimension"
    aliases = value.get("aliases", {})
    if not isinstance(aliases, dict):
        return "qdrant aliases must map names to declared collections"
    for alias, target in aliases.items():
        if not isinstance(alias, str) or _QDRANT_NAME.fullmatch(alias) is None:
            return f"invalid qdrant alias name {alias!r}"
        if alias in collections:
            return f"qdrant alias {alias!r} conflicts with a collection"
        if not isinstance(target, str) or target not in collections:
            return f"qdrant alias {alias!r} targets missing collection {target!r}"
    return None


def qdrant_hold_problem(value: Any) -> str | None:
    """Validate the runtime seed arguments accepted by the holdable proxy."""
    if not isinstance(value, Mapping):
        return "must be an object"
    if set(value) != {"method", "path_prefix", "nth"}:
        return "needs exactly method, path_prefix and nth"
    method = value["method"]
    methods = ("GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS")
    if not isinstance(method, str) or method not in methods:
        return "method must name a supported uppercase HTTP method"
    prefix = value["path_prefix"]
    if not isinstance(prefix, str) or not prefix.startswith("/"):
        return "path_prefix must start with '/'"
    if not _is_int(value["nth"]) or value["nth"] < 1:
        return "nth must be a positive integer"
    return None


def qdrant_state_problem(match: Mapping[str, Any]) -> str | None:
    """Validate a Qdrant capture's collection-absence wait and optional switch graph."""
    if unknown := sorted(set(match) - {"wait_for_absent", "switch_graph"}):
        return f"has unknown match keys {unknown}"
    if "switch_graph" in match:
        if match["switch_graph"] not in SWITCH_GRAPH_STATES:
            return "switch_graph must be staged or promoted"
        if "wait_for_absent" not in match:
            return "switch_graph requires wait_for_absent"
    if not match:
        return None
    wait = match["wait_for_absent"]
    if not isinstance(wait, dict) or set(wait) != {"collection", "deadline_seconds"}:
        return "wait_for_absent needs exactly collection and deadline_seconds"
    name = wait["collection"]
    if not isinstance(name, str) or _QDRANT_NAME.fullmatch(name) is None:
        return "wait_for_absent needs a valid collection name"
    deadline = wait["deadline_seconds"]
    if (
        isinstance(deadline, bool)
        or not isinstance(deadline, int | float)
        or not 0 < deadline <= float_info.max
    ):
        return "wait_for_absent deadline_seconds must be a finite positive number"
    return None


def _stub_reply_problem(reply: Any) -> str | None:
    if not isinstance(reply, dict) or set(reply) - _STUB_REPLY_KEYS:
        return f"a stub reply names only {sorted(_STUB_REPLY_KEYS)}"
    argv = reply.get("argv")
    if argv is not None and not (
        isinstance(argv, list) and all(isinstance(arg, str) for arg in argv)
    ):
        return "a stub reply argv is a list of strings or null"
    if not all(isinstance(reply.get(key, ""), str) for key in ("stdout", "stderr")):
        return "a stub reply stdout and stderr are strings"
    if not _is_int(reply.get("exit_code", 0)):
        return "a stub reply exit_code is an integer"
    if "stdio" in reply:
        return stdio_problem(reply["stdio"])
    return None


def _stubs_problem(stubs: Any) -> str | None:
    if not isinstance(stubs, list):
        return "stubs must be a list"
    for stub in stubs:
        if not isinstance(stub, dict) or set(stub) != {"name", "replies"}:
            return "a stub names exactly name and replies"
        if not isinstance(stub["name"], str) or not stub["name"]:
            return "a stub name is a non-empty string"
        replies = stub["replies"]
        if not isinstance(replies, list) or not replies:
            return f"stub {stub['name']} needs a non-empty replies list"
        for reply in replies:
            if (problem := _stub_reply_problem(reply)) is not None:
                return f"stub {stub['name']}: {problem}"
    return None


def _fake_reply_problem(reply: Any) -> str | None:
    if not isinstance(reply, dict) or set(reply) - _FAKE_REPLY_KEYS:
        return f"a fake reply names only {sorted(_FAKE_REPLY_KEYS)}"
    if not isinstance(reply.get("method"), str) or not isinstance(reply.get("path"), str):
        return "a fake reply names its method and path as strings"
    if not str(reply["path"]).startswith("/"):
        return "a fake reply path starts with /"
    if not _is_int(reply.get("status", 200)):
        return "a fake reply status is an integer"
    if not isinstance(reply.get("hold", False), bool):
        return "a fake reply hold is a boolean"
    if not isinstance(reply.get("before_case", False), bool):
        return "a fake reply before_case is a boolean"
    delay_ms = reply.get("delay_ms", 0)
    if not _is_int(delay_ms) or not 0 <= delay_ms <= MAX_FAKE_REPLY_DELAY_MS:
        return (
            f"a fake reply delay_ms is a non-negative integer of at most {MAX_FAKE_REPLY_DELAY_MS}"
        )
    headers = reply.get("headers", {})
    if not isinstance(headers, dict) or not all(
        isinstance(key, str) and isinstance(value, str) for key, value in headers.items()
    ):
        return "a fake reply headers map strings to strings"
    return None


def _stub_trigger_problem(trigger: Any) -> str | None:
    if not isinstance(trigger, dict) or set(trigger) != {"name", "argv"}:
        return "down_until_stub names exactly name and argv"
    if not isinstance(trigger["name"], str) or not trigger["name"]:
        return "down_until_stub needs a non-empty stub name"
    if not isinstance(trigger["argv"], list) or any(
        not isinstance(arg, str) or "\x00" in arg for arg in trigger["argv"]
    ):
        return "down_until_stub argv must be a list of strings without NULs"
    return None


def _fakes_problem(fakes: Any) -> str | None:
    if not isinstance(fakes, dict):
        return "loopback_fakes must be an object keyed by fake name"
    for name, fake in fakes.items():
        if not isinstance(name, str) or not _FAKE_NAME.fullmatch(name):
            return f"loopback fake name {name!r} is not a plain name"
        if not isinstance(fake, dict) or set(fake) - _FAKE_KEYS or "replies" not in fake:
            return f"loopback fake {name} names replies and optionally port and down_until_stub"
        if "down_until_stub" in fake:
            problem = _stub_trigger_problem(fake["down_until_stub"])
            if problem is not None:
                return f"loopback fake {name}: {problem}"
        port = fake.get("port", 0)
        if not _is_int(port) or not 0 <= port <= 65535:
            return f"loopback fake {name} port is an integer port number"
        if port in _RESERVED_LOOPBACK_PORTS:
            return f"loopback fake {name} port {port} is reserved for a service"
        if not isinstance(fake["replies"], list):
            return f"loopback fake {name} replies must be a list"
        for reply in fake["replies"]:
            if (problem := _fake_reply_problem(reply)) is not None:
                return f"loopback fake {name}: {problem}"
    return None


def _startup_git_problem(entry: Mapping[str, Any]) -> str | None:
    seed = entry[STARTUP_GIT_KEY]
    if not isinstance(seed, dict) or seed.keys() - {"history", "detach", "staged"}:
        return f"{STARTUP_GIT_KEY} needs a history and can specify detach and staged files"
    name = seed.get("history")
    histories = entry.get("git_histories")
    if not isinstance(name, str) or not name:
        return f"{STARTUP_GIT_KEY} history must name a declared git_histories entry"
    if "git_histories" in entry and (not isinstance(histories, Mapping) or name not in histories):
        return f"{STARTUP_GIT_KEY} history must name a declared git_histories entry"
    if not isinstance(seed.get("detach", False), bool):
        return f"{STARTUP_GIT_KEY} detach must be a boolean"
    staged = seed.get("staged", {})
    if not isinstance(staged, dict) or not all(
        isinstance(path, str) and isinstance(content, str) for path, content in staged.items()
    ):
        return f"{STARTUP_GIT_KEY} staged files must map paths to text"
    return None


def harness_startup_problem(entry: Mapping[str, Any]) -> str | None:
    """Why the entry's harness startup keys are malformed; ``None`` when they are well formed."""
    if "stubs" in entry and (problem := _stubs_problem(entry["stubs"])) is not None:
        return problem
    if QDRANT_KEY in entry:
        if (problem := _qdrant_fixture_problem(entry[QDRANT_KEY])) is not None:
            return problem
        config = entry.get("config")
        if isinstance(config, dict) and QDRANT_URL_KEY in config:
            return f"a {QDRANT_KEY} entry's config names no {QDRANT_URL_KEY}: the harness sets it"
        engines = entry.get("engines")
        if isinstance(engines, Mapping) and any(
            engines.get(switch) is True for switch in ("memory", "code_index")
        ):
            return "a qdrant startup fixture cannot be combined with memory or code_index engines"
    if STARTUP_GIT_KEY in entry and (problem := _startup_git_problem(entry)) is not None:
        return problem
    if "loopback_fakes" in entry:
        return _fakes_problem(entry["loopback_fakes"])
    return None


def loopback_placeholders(config: Mapping[str, Any]) -> set[str]:
    """The fake names that ``@loopback:<name>@`` placeholders in the config values refer to."""
    return {
        name
        for value in config.values()
        if isinstance(value, str)
        for name in LOOPBACK_PLACEHOLDER.findall(value)
    }
