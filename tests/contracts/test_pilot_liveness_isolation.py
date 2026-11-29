"""A case whose seed leaves a terminal-context session row runs on a daemon of its own.

The liveness monitor (src/gobby/sessions/liveness_monitor.py) expires, on each 30 s poll once
the daemon is ready, an active session row whose terminal_context names no live owning process.
On a shared daemon a seeded row of that shape outlives its case, and the poll expires it inside
a later case's window, where every sessions db_delta records the change.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from tests.contracts import corpus_v3, pilot_replay
from tests.contracts.recorder_v3 import SEED_DIR, TEMPLATE_DIR, read_template

FAMILY = "pilot_probe"
GHOST_SQL = (
    "INSERT INTO sessions (id, status, terminal_context)\n"
    "VALUES ('synthetic-ghost', 'active', '{\"parent_pid\": 424242}');\n"
)
PLAIN_SQL = "INSERT INTO sessions (id, status) VALUES ('synthetic-plain', 'active');\n"


def _shared_manifest() -> dict[str, Any]:
    return {"shared_families": [FAMILY]}


def test_a_seed_naming_a_terminal_context_puts_its_case_on_its_own_daemon(
    tmp_path: Path,
) -> None:
    (tmp_path / "ghost.sql").write_text(GHOST_SQL)
    (tmp_path / "plain.sql").write_text(PLAIN_SQL)
    ghost = {"family": FAMILY, "name": "pilot_probe_ghost", "seed": [{"sql": "ghost.sql"}]}
    hook = {
        "family": FAMILY,
        "name": "pilot_probe_hook",
        "seed": [{"http": {"body": {"input_data": {"terminal_context": {}}}}}],
    }
    plain = {"family": FAMILY, "name": "pilot_probe_plain", "seed": [{"sql": "plain.sql"}]}
    manifest = _shared_manifest()

    assert pilot_replay.group_key(ghost, manifest, seed_dir=tmp_path) == "own:pilot_probe_ghost", (
        "a case whose SQL seed inserts a terminal-context session shares the family daemon"
    )
    assert pilot_replay.group_key(hook, manifest, seed_dir=tmp_path) == "own:pilot_probe_hook", (
        "a case whose http seed sends a terminal context shares the family daemon"
    )
    assert pilot_replay.group_key(plain, manifest, seed_dir=tmp_path) == FAMILY, (
        "a case with no terminal-context seed left the family daemon"
    )


def _seed_texts(template: dict[str, Any]) -> list[str]:
    texts = []
    for step in template.get("seed") or []:
        if "sql" in step:
            texts.append((SEED_DIR / str(step["sql"])).read_text())
        else:
            texts.append(json.dumps(step))
    return texts


def test_no_manifest_case_with_a_terminal_context_seed_shares_a_daemon() -> None:
    manifest = corpus_v3.load_manifest(corpus_v3.V3_DIR)
    seeded = [
        template
        for template in (read_template(TEMPLATE_DIR / str(name)) for name in manifest["cases"])
        if any("terminal_context" in text for text in _seed_texts(template))
    ]
    assert seeded, "no manifest case seeds a terminal context, so this gate checks nothing"

    on_shared = sorted(
        str(template["name"])
        for template in seeded
        if not pilot_replay.group_key(template, manifest).startswith(pilot_replay.OWN_PREFIX)
    )
    assert on_shared == [], (
        f"{len(on_shared)} cases seed a terminal-context session on a shared daemon: {on_shared}"
    )
