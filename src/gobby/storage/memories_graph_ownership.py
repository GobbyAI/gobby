"""Process-wide ownership of memory ids for knowledge-graph extraction.

Placeholder: no ownership is recorded here yet. Rebuild holds and queue claims
still live on each memory storage instance, so they are not yet shared by every
storage instance in the process and do not survive a memory-services bundle
replacement.
"""

from __future__ import annotations


def reset_graph_ownership() -> None:
    """Reset process-wide graph ownership; a no-op while nothing is recorded here.

    With no process-wide holds or claims recorded yet, this drops nothing, so a
    test fixture that calls it isolates nothing until ownership lives in this
    module. For test isolation only; production code never calls it.
    """
