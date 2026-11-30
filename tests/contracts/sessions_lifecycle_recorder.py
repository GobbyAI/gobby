"""Recorder for the sessions lifecycle vector corpus.

Each case runs in process after the vector harness resets process globals, under a
temporary ``HOME`` and ``GOBBY_HOME`` that is also the working directory, with this machine's
id fixed at ``sessions_lifecycle_seed.LOCAL_MACHINE_ID`` and one frozen clock: ``utc_now`` in
the lifecycle storage modules and ``asyncio.sleep`` in the lifecycle manager read it, so a
loop records its sleeps instead of waiting. Database cases run on a migrated, empty schema of
the isolated test hub; their row ages are relative to the database clock.

``replay_case`` returns the JSON form of the answer with seeded ids written as ``@<name>@``,
other UUIDs as ordinals and paths under the case home as ``<home>``. The replays live in
``sessions_lifecycle_replay_expiry`` (expiry steps, cycle, loop and sweep),
``sessions_lifecycle_replay_processing`` (pending pages, the processing cycle and loop) and
``sessions_lifecycle_replay_surfaces`` (lineage, dropped surfaces, the remote-owner refusal).

``GOBBY_CORPUS_RECORD=1`` writes each replay into the raw case file's ``expect`` block.
"""

from __future__ import annotations

import contextlib
import json
import os
import tempfile
from collections.abc import Callable, Iterator, Mapping
from pathlib import Path
from typing import Any
from unittest import mock

import gobby.utils.machine_id as machine_id_module
from tests.contracts.sessions_lifecycle_replay_boundary import BOUNDARY_REPLAYS
from tests.contracts.sessions_lifecycle_replay_delivery import DELIVERY_REPLAYS
from tests.contracts.sessions_lifecycle_replay_expiry import EXPIRY_REPLAYS
from tests.contracts.sessions_lifecycle_replay_handoff import HANDOFF_REPLAYS
from tests.contracts.sessions_lifecycle_replay_processing import PROCESSING_REPLAYS
from tests.contracts.sessions_lifecycle_replay_surfaces import SURFACE_REPLAYS
from tests.contracts.sessions_lifecycle_seed import LOCAL_MACHINE_ID
from tests.contracts.sessions_lifecycle_support import CaseContext, Replay
from tests.contracts.sessions_transcripts_support import normalize_paths, to_json
from tests.contracts.vector_clock import frozen_clock
from tests.contracts.vector_support import reset_process_globals

RECORD_ENV = "GOBBY_CORPUS_RECORD"
HOME_PLACEHOLDER = "<home>"
# Modules whose ``utc_now`` reads the case clock.
CLOCK_MODULES = (
    "gobby.storage.session_lifecycle",
    "gobby.storage.hook_receipts",
    "gobby.storage.sessions._transcript",
    "gobby.storage.sessions._operator_claim_hold",
)
# Modules whose ``asyncio.sleep`` advances the case clock.
SLEEP_MODULES = ("gobby.sessions.lifecycle",)
# Case kinds that stage, deliver or retire handoffs, expire sessions or start fresh ones.
HANDOFF_KINDS = frozenset(
    {"set_handoff", "compact_delivery", "web_chat", "expire", "fresh_session"}
)
# What those kinds add: ``utc_now`` in the handoff modules, ``asyncio.sleep`` in the compaction
# ladder, the pane submit ladder, the continuation sender and the delivery hook, and
# ``time.monotonic`` in the ladder's settle wait.
HANDOFF_CLOCK_MODULES = (
    "gobby.sessions.handoff",
    "gobby.sessions.handoff_records",
    "gobby.sessions.handoff_retirement",
    "gobby.sessions.handoff_reconciliation",
    "gobby.sessions.handoff_shutdown",
    "gobby.hooks.terminal_handoff_delivery",
    "gobby.hooks.handoff_dispatch_recovery",
    "gobby.storage.session_activity",
    "gobby.storage.sessions._field_update",
    "gobby.storage.attention",
)
HANDOFF_SLEEP_MODULES = (
    "gobby.mcp_proxy.tools.sessions._terminal_compaction",
    "gobby.terminals.pane_io",
    "gobby.sessions.compact_continuation",
    "gobby.hooks.terminal_handoff_delivery",
)
HANDOFF_MONOTONIC_MODULES = ("gobby.mcp_proxy.tools.sessions._terminal_compaction",)

Loader = Callable[[Path], tuple[dict[str, Any], list[dict[str, Any]]]]
Writer = Callable[[Path, dict[str, Any]], None]

REPLAYS: dict[tuple[str, str], Replay] = {
    **EXPIRY_REPLAYS,
    **PROCESSING_REPLAYS,
    **SURFACE_REPLAYS,
    **HANDOFF_REPLAYS,
    **DELIVERY_REPLAYS,
    **BOUNDARY_REPLAYS,
}


@contextlib.contextmanager
def case_context(*, handoff: bool = False) -> Iterator[CaseContext]:
    """A temporary home as the working directory, a fixed machine id and a frozen clock.

    ``handoff`` adds the handoff modules to the clock. The Rust toolchain homes keep their
    real locations: the test hub's schema authority is built by cargo on first use, and a
    toolchain resolved under the temporary home would start from an empty registry and
    toolchain.
    """
    toolchain = {
        "CARGO_HOME": os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")),
        "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")),
    }
    with tempfile.TemporaryDirectory(prefix="gobby-lifecycle-case-") as raw:
        home = Path(raw).resolve()
        gobby_home = home / ".gobby"
        gobby_home.mkdir()
        environment = {
            **toolchain,
            "HOME": str(home),
            "GOBBY_HOME": str(gobby_home),
            "GOBBY_LOGGING_DIR": str(gobby_home / "logs"),
        }
        clock = frozen_clock(
            utc_now_modules=CLOCK_MODULES + (HANDOFF_CLOCK_MODULES if handoff else ()),
            sleep_modules=SLEEP_MODULES + (HANDOFF_SLEEP_MODULES if handoff else ()),
            monotonic_modules=HANDOFF_MONOTONIC_MODULES if handoff else (),
        )
        with (
            mock.patch.dict(os.environ, environment),
            mock.patch.object(machine_id_module, "_cached_machine_id", LOCAL_MACHINE_ID),
            clock as frozen,
            contextlib.chdir(home),
        ):
            yield CaseContext(home=home, clock=frozen)


def replay_case(case: Mapping[str, Any]) -> dict[str, Any]:
    """Run one loaded case in process and return its normalized JSON answer."""
    key = (str(case.get("kind")), str(case.get("operation")))
    replay = REPLAYS.get(key)
    if replay is None:
        raise ValueError(f"{case.get('id')}: the recorder has no replay for {key}")
    reset_process_globals()
    with case_context(handoff=key[0] in HANDOFF_KINDS) as context:
        answer = to_json(replay(case, context))
        normalized = normalize_paths(answer, {str(context.home): HOME_PLACEHOLDER})
    if not isinstance(normalized, dict):
        raise TypeError(f"{case.get('id')}: a replay answer must be a JSON object")
    return normalized


def record_corpus(corpus_dir: Path, load: Loader, writer: Writer) -> None:
    """Fill each case's ``expect`` block with a fresh replay of the loaded case.

    Runs only when ``GOBBY_CORPUS_RECORD`` is 1; otherwise the corpus files are left unchanged.
    """
    if os.environ.get(RECORD_ENV) != "1":
        return
    _manifest, cases = load(corpus_dir)
    loaded = {str(case["id"]): case for case in cases}
    for path in sorted((corpus_dir / "cases").glob("*.json")):
        document = json.loads(path.read_text())
        for case in document["cases"]:
            case["expect"] = replay_case(loaded[str(case["id"])])
        writer(path, document)
