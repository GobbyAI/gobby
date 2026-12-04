"""Content hashes that show a checkout path still holds the bytes a Gobby action left."""

from __future__ import annotations

import errno
import hashlib
import os
import stat
from collections.abc import Iterable
from pathlib import Path


def file_fingerprint(path: Path) -> str | None:
    """Hash regular file bytes or a link target. Absence is distinct from unreadability."""
    try:
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
        except OSError as exc:
            if exc.errno != errno.ELOOP:
                raise
            data = os.readlink(os.fsencode(path))
        else:
            try:
                if not stat.S_ISREG(os.fstat(fd).st_mode):
                    raise OSError(errno.EINVAL, "not a regular file", path)
                with open(fd, "rb", closefd=False) as stream:
                    data = stream.read()
            finally:
                os.close(fd)
    except FileNotFoundError:
        return None
    return hashlib.sha1(b"blob %d\0" % len(data) + data, usedforsecurity=False).hexdigest()


def path_fingerprints(root: Path, paths: Iterable[str]) -> dict[str, str | None]:
    """Return each path's fingerprint under ``root``, leaving out paths that are not files."""
    fingerprints: dict[str, str | None] = {}
    for path in paths:
        try:
            fingerprints[path] = file_fingerprint(root / path)
        except OSError:
            continue
    return fingerprints
