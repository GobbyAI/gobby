"""Process-wide ownership of memory ids for knowledge-graph extraction.

A rebuild's hold and a background queue claim on a memory id are shared by
every memory storage instance in this process, so a memory-services bundle
replacement keeps them.
"""

from __future__ import annotations


def reset_graph_ownership() -> None:
    """Drop every rebuild hold and queue claim in this process.

    For test isolation only; production code never calls it.
    """
