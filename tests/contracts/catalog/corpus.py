"""Loader and replay for the in-process catalog cases: vector and call-log cases.

A family's cases live in ``catalog/<family>/*.json``. Each file is
``{"schema_version": 1, "family": <family>, "cases": [...]}`` and each case is:

- ``id``: unique within the family;
- ``kind``: ``"vector"`` (a pure function's answer) or ``"call_log"`` (the answer plus the
  ordered calls the function made into the captured collaborators);
- ``target``: the callable the case runs, a name in the replay's ``targets`` mapping or
  ``"<module>:<attribute>"``; a coroutine function is run to completion;
- ``args`` and ``kwargs``: plain JSON, so a Rust reader needs no Python object model (a family
  that needs a built object passes a builder through ``targets``);
- ``clock`` (optional): ``{"instant": <aware ISO 8601>, "targets": [...]}``, see ``clock``;
- ``capture`` (``call_log`` only): ``[{"target": "<module>:<attribute>", "result"?: <JSON>,
  "error"?: <text>}]``; a ``result`` answers in place of the real callable, an ``error`` fails
  the call with ``CapturedFailure``, and neither passes the call through;
- ``expect``: what ``replay_case`` returns, filled by the recorder.

``replay_case`` returns ``{"result": <JSON>}`` or ``{"raises": {"type": <name>, "message":
<text>}}``, plus ``"calls"`` for a ``call_log`` case. Each call is ``{"target", "args",
"kwargs", "outcome"}`` with ``outcome`` one of ``"ok"``, ``"scripted"`` and ``"failed"``
(an injected failure, or a passed-through call that raised). A harness error, such as a
doubled capture target or a coroutine target replayed inside a running event loop, raises
``CorpusError`` and is never recorded as the case's answer.
``jsonable`` turns a datetime into its ISO text, a dataclass into its fields, a tuple into a
list and a mapping's keys into text.
"""

from __future__ import annotations

import asyncio
import dataclasses
import importlib
import inspect
import json
from collections.abc import Awaitable, Callable, Iterator, Mapping, Sequence
from contextlib import ExitStack, contextmanager
from datetime import date, datetime
from pathlib import Path
from types import ModuleType
from typing import Any

from tests.contracts.catalog import clock

CATALOG_DIR = Path(__file__).resolve().parent
SCHEMA_VERSION = 1
FAMILIES = (
    "catalog_tpl",
    "catalog_skills",
    "catalog_plans",
    "catalog_cron",
    "catalog_src",
    "catalog_ai",
)
CASE_KINDS = ("vector", "call_log")


class CorpusError(ValueError):
    """A catalog case file is refused; the message names the file or the case."""


class CapturedFailure(RuntimeError):
    """The failure a ``capture`` entry with an ``error`` injects into its collaborator."""


class CallLog:
    """The ordered calls into the captured collaborators of one replay."""

    def __init__(self) -> None:
        self.calls: list[dict[str, Any]] = []


def _attribute(target: str) -> tuple[ModuleType, str]:
    """The module and attribute name a ``"<module>:<attribute>"`` target names."""
    module_name, separator, attribute = target.partition(":")
    if not separator or not module_name or not attribute:
        raise CorpusError(f"{target!r} is not '<module>:<attribute>'")
    try:
        module = importlib.import_module(module_name)
    except ImportError as error:
        raise CorpusError(f"{target!r}: module {module_name} cannot be imported") from error
    if attribute not in vars(module):
        raise CorpusError(f"{target!r}: module {module_name} has no attribute {attribute}")
    return module, attribute


def _logging_wrapper(
    spec: Mapping[str, Any], original: Callable[..., Any], log: CallLog
) -> Callable[..., Any]:
    target = spec["target"]
    scripted = "result" in spec
    error = spec.get("error")

    def enter(args: tuple[Any, ...], kwargs: dict[str, Any]) -> dict[str, Any]:
        entry = {"target": target, "args": jsonable(args), "kwargs": jsonable(kwargs)}
        log.calls.append(entry)
        if error is not None:
            entry["outcome"] = "failed"
            raise CapturedFailure(str(error))
        if scripted:
            entry["outcome"] = "scripted"
        return entry

    if inspect.iscoroutinefunction(original):

        async def async_wrapper(*args: Any, **kwargs: Any) -> Any:
            entry = enter(args, kwargs)
            if scripted:
                return spec["result"]
            try:
                answer = await original(*args, **kwargs)
            except BaseException:
                entry["outcome"] = "failed"
                raise
            entry["outcome"] = "ok"
            return answer

        return async_wrapper

    def wrapper(*args: Any, **kwargs: Any) -> Any:
        entry = enter(args, kwargs)
        if scripted:
            return spec["result"]
        try:
            answer = original(*args, **kwargs)
        except BaseException:
            entry["outcome"] = "failed"
            raise
        entry["outcome"] = "ok"
        return answer

    return wrapper


@contextmanager
def capture_calls(specs: Sequence[Mapping[str, Any]]) -> Iterator[CallLog]:
    """Wrap each ``specs`` target for the block and log every call it receives, in order."""
    log = CallLog()
    resolved: list[tuple[ModuleType, str, Mapping[str, Any]]] = []
    seen: set[str] = set()
    for spec in specs:
        target = spec.get("target")
        if not isinstance(target, str):
            raise CorpusError(f"a capture entry names no target: {dict(spec)}")
        if target in seen:
            raise CorpusError(f"capture {target!r} has more than one entry")
        seen.add(target)
        if "result" in spec and "error" in spec:
            raise CorpusError(f"capture {target!r} has both a result and an error")
        module, attribute = _attribute(target)
        if not callable(vars(module)[attribute]):
            raise CorpusError(f"capture {target!r} is not callable")
        resolved.append((module, attribute, spec))
    originals: list[tuple[ModuleType, str, Any]] = []
    try:
        for module, attribute, spec in resolved:
            original = vars(module)[attribute]
            originals.append((module, attribute, original))
            setattr(module, attribute, _logging_wrapper(spec, original, log))
        yield log
    finally:
        for module, attribute, original in reversed(originals):
            setattr(module, attribute, original)


def jsonable(value: Any) -> Any:
    """``value`` as plain JSON in the committed form."""
    if isinstance(value, datetime | date):
        return value.isoformat()
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return {
            field.name: jsonable(getattr(value, field.name)) for field in dataclasses.fields(value)
        }
    if isinstance(value, Mapping):
        return {str(key): jsonable(item) for key, item in value.items()}
    if isinstance(value, list | tuple):
        return [jsonable(item) for item in value]
    return value


def load_family_files(family: str, root: Path = CATALOG_DIR) -> list[tuple[Path, dict[str, Any]]]:
    """Every case file of ``family`` under ``root`` with its document, in file name order.

    Refuses what ``load_family`` refuses.
    """
    if family not in FAMILIES:
        raise CorpusError(f"{family!r} is no catalog family (one of {', '.join(FAMILIES)})")
    directory = root / family
    files = sorted(directory.glob("*.json")) if directory.is_dir() else []
    seen: dict[str, str] = {}
    loaded: list[tuple[Path, dict[str, Any]]] = []
    for path in files:
        name = f"{family}/{path.name}"
        try:
            document = json.loads(path.read_text())
        except ValueError as error:
            raise CorpusError(f"{name}: not JSON: {error}") from error
        if not isinstance(document, dict):
            raise CorpusError(f"{name}: the document is not an object")
        version = document.get("schema_version")
        if version != SCHEMA_VERSION:
            raise CorpusError(f"{name}: schema_version {version!r}, expected {SCHEMA_VERSION}")
        if document.get("family") != family:
            raise CorpusError(f"{name}: names family {document.get('family')!r}, not {family}")
        cases = document.get("cases")
        if not isinstance(cases, list):
            raise CorpusError(f"{name}: cases is not a list")
        for case in cases:
            _check_case(name, case, seen)
        loaded.append((path, document))
    return loaded


def _check_case(name: str, case: Any, seen: dict[str, str]) -> None:
    if not isinstance(case, dict):
        raise CorpusError(f"{name}: a case is not an object")
    case_id = case.get("id")
    if not isinstance(case_id, str) or not case_id:
        raise CorpusError(f"{name}: a case has no id")
    if case_id in seen:
        raise CorpusError(f"{name}: case id {case_id} is already used in {seen[case_id]}")
    seen[case_id] = name
    kind = case.get("kind")
    if kind not in CASE_KINDS:
        raise CorpusError(f"{name}: case {case_id} has unknown case kind {kind!r}")
    if not isinstance(case.get("target"), str):
        raise CorpusError(f"{name}: case {case_id} names no target")
    if "capture" in case and kind != "call_log":
        raise CorpusError(f"{name}: case {case_id} captures calls but is not a call_log case")


def load_family(family: str, root: Path = CATALOG_DIR) -> list[dict[str, Any]]:
    """Every case of ``family`` under ``root``, in file and case order.

    Raises ``CorpusError`` for a family outside ``FAMILIES``, a stale ``schema_version``, a file
    whose ``family`` is another, an unknown case kind or a duplicate case id.
    """
    return [case for _, document in load_family_files(family, root) for case in document["cases"]]


def _callable(name: str, targets: Mapping[str, Callable[..., Any]]) -> Callable[..., Any]:
    if name in targets:
        return targets[name]
    if ":" not in name:
        raise CorpusError(f"target {name!r} is neither a replay target nor '<module>:<attribute>'")
    module, attribute = _attribute(name)
    found: object = vars(module)[attribute]
    if not callable(found):
        raise CorpusError(f"target {name!r} is not callable")
    return found


async def _awaited(awaitable: Awaitable[Any]) -> Any:
    return await awaitable


def _run_awaitable(awaitable: Awaitable[Any]) -> Any:
    """Run ``awaitable`` to completion; inside a running event loop that is a harness error."""
    try:
        asyncio.get_running_loop()
    except RuntimeError:
        return asyncio.run(_awaited(awaitable))
    close = getattr(awaitable, "close", None)
    if callable(close):
        close()
    raise CorpusError("replay_case cannot run a coroutine target inside a running event loop")


def replay_case(
    case: Mapping[str, Any], *, targets: Mapping[str, Callable[..., Any]] | None = None
) -> dict[str, Any]:
    """Run one case under its clock and captures and return the observed ``expect`` block."""
    function = _callable(case["target"], targets or {})
    args = case.get("args", [])
    kwargs = case.get("kwargs", {})
    with ExitStack() as stack:
        spec = case.get("clock")
        if spec is not None:
            instant = clock.parse_instant(spec["instant"])
            stack.enter_context(clock.fixed_instant(instant, spec.get("targets", [])))
        log = stack.enter_context(capture_calls(case.get("capture", [])))
        observed: dict[str, Any]
        try:
            answer = function(*args, **kwargs)
            if inspect.isawaitable(answer):
                answer = _run_awaitable(answer)
            observed = {"result": jsonable(answer)}
        except CorpusError:
            raise
        except Exception as raised:
            observed = {"raises": {"type": type(raised).__name__, "message": str(raised)}}
    if case.get("kind") == "call_log":
        observed["calls"] = log.calls
    return observed
