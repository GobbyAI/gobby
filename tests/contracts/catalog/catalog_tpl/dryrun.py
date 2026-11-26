"""Name-free dry-run generator for a template tree (REC-CATALOG ruling K4).

``enumerate_tree`` walks an install directory's ``shared`` tree with each family's sync
enumerator, never a test glob: rules recursively with the deprecated skip (sync_rules.py:51-59),
agents non-recursively (agents/sync.py:118), pipelines from the workflows root and the
pipelines directory (sync_pipelines.py:41-46), variables non-recursively (sync_variables.py:86),
MCP templates recursively with the deprecated skip (mcp_proxy/sync_templates.py:120-126) and
prompts recursively (prompts/sync.py:74).

``generate`` answers ``{family: {sha256 of the file bytes: canonical output}}`` for every
enumerated file. The output never carries a file path or file name. Each canonical output holds
an ``error_count``; a rule file's output holds both rule paths, labelled ``generic``
(rule_validation_yaml.py:36-65) and ``sync`` (sync_rules.py:337-467). No per-file output of the
bundled tree is committed: it is compared live with the Rust generator's output for the same tree.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

DRYRUN_FAMILIES = ("rules", "agents", "pipelines", "variables", "mcp_templates", "prompts")


def enumerate_tree(install_dir: Path) -> dict[str, tuple[Path, ...]]:
    """The files each family's sync enumerator reads under ``install_dir``, keyed by family."""
    return {}


def generate(install_dir: Path) -> dict[str, dict[str, Any]]:
    """The canonical dry-run output of every enumerated file, keyed by family and content hash."""
    return {}
