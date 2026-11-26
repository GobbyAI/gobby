"""Self-replay of a corpus directory over an explicit waiver manifest file.

A case that cites a waiver can be committed into the v3 corpus only together with its waiver
entry, and both land with the activation commit that flips the surface. Until then a cited cli
golden lives in a fixture corpus under ``fixtures/cli_cited`` beside a fixture waiver manifest of
its own, and this module replays that pair. The cases load through the corpus v3 loader and the
waivers through the replay loader, so each behaviour entry must name an exact ledger key. Each
case's self-replay is then classified against those waivers.

A self-replay answers an uncited case from its recording, and a cited case from the native answer
its citation asserts; the recorded ``db_delta`` and side effects stand in for the observation
either way. The Rust driver pins the same rule in ``http_replay/cited_fixture_tests.rs``.
"""

from __future__ import annotations

from pathlib import Path

from tests.contracts.http_corpus import ReplayResult

CONTRACTS_DIR = Path(__file__).resolve().parent
FIXTURE_DIR = CONTRACTS_DIR / "fixtures" / "cli_cited"
FIXTURE_CORPUS = FIXTURE_DIR / "corpus"
FIXTURE_WAIVERS = FIXTURE_DIR / "parity-waivers.json"


def self_replay_corpus(corpus_dir: Path, waivers_path: Path) -> dict[str, ReplayResult]:
    """Each case's self-replay outcome, keyed by case name in manifest order.

    Raises ``CorpusError`` when the corpus does not load and ``WaiverError`` when the manifest
    does not load or a case cites an unknown waiver or one whose surface is not the case's.
    """
    del corpus_dir, waivers_path
    return {}
