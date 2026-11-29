"""Manual pane labels and notifications for automatic resets."""

from __future__ import annotations

import re
from collections.abc import Callable
from threading import Lock
from unicodedata import category
from weakref import WeakKeyDictionary

from gobby.storage.hub.protocol import HubDatabase

_SESSION_PREFIX = re.compile(r"^(?:[\w.-]+)?#[0-9]+:")
_LINE_WHITESPACE = "\t\n\v\f\r\x85\u2028\u2029"
_observers: WeakKeyDictionary[HubDatabase, Callable[[str], None]] = WeakKeyDictionary()
_observers_lock = Lock()


def bare_pane_label(label: str | None) -> str | None:
    if label is None:
        return None
    flat = "".join(
        " " if char in _LINE_WHITESPACE else char
        for char in label.replace("\r\n", "\n")
        if char in _LINE_WHITESPACE or category(char) not in ("Cc", "Cf")
    )
    return _SESSION_PREFIX.sub("", flat.strip(), count=1).strip() or None


def set_pane_label_observer(db: HubDatabase, observer: Callable[[str], None]) -> None:
    """Observe automatic resets made by any storage manager using this hub."""
    with _observers_lock:
        _observers[db] = observer


def clear_pane_label(db: HubDatabase, terminal_id: str) -> None:
    """Clear a label in the caller's transaction and notify after commit."""
    row = db.fetchone(
        """
        UPDATE workspace_panes SET label = NULL, updated_at = now()
        WHERE terminal_id = %s AND label IS NOT NULL
        RETURNING id
        """,
        (terminal_id,),
    )
    if row is not None:
        pane_id = str(row["id"])
        with _observers_lock:
            observer = _observers.get(db)
        if observer is not None:
            db.after_commit(lambda: observer(pane_id))


def clear_session_pane_label(db: HubDatabase, session_id: str) -> None:
    """Clear labels only on placed terminals still bound to this session."""
    rows = db.fetchall(
        """
        SELECT t.id FROM terminals t JOIN workspace_panes p ON p.terminal_id = t.id
        WHERE t.session_id = %s AND t.state IN ('pending', 'live') AND p.label IS NOT NULL
        ORDER BY t.id FOR UPDATE OF t
        """,
        (session_id,),
    )
    for row in rows:
        clear_pane_label(db, str(row["id"]))
