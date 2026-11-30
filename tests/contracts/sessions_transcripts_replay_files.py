"""File-level replays for the sessions transcripts corpus: paths, archives and indexes.

A case lays its ``files`` out under its temporary home (``sessions_transcripts_support.
write_files``) and names an ``operation``. Path discovery reads the wall clock through
``transcript_paths.time``; it reads the vector clock's fixed instant here, and each file's
mtime is set relative to that instant, so recency answers do not move with the date.

Values that change per run are redacted: transcript-index sidecar generations, the source
file's device and inode, and gzip archive mtimes. Compressed gzip offsets and sizes depend on
the zlib build, so a gzip block index is recorded by its uncompressed layout, with a check
that its compressed members tile the archive.
"""

from __future__ import annotations

import asyncio
import gzip
import hashlib
import json
import os
from collections.abc import Callable, Mapping
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest import mock

from gobby.sessions import transcript_paths
from gobby.sessions.gzip_seek_index import (
    GzipBlockIndex,
    ensure_gzip_block_index,
    gzip_block_sidecar_path,
    iter_gzip_block_raw_lines,
    load_gzip_block_index,
    write_blocked_gzip_archive,
)
from gobby.sessions.transcript_archive import (
    backup_transcript,
    get_archive_dir,
    restore_transcript,
)
from gobby.sessions.transcript_index import (
    TranscriptIndex,
    build_index_from_file,
    rebuild_and_persist_index,
)
from gobby.sessions.transcript_index_resume import extend_index_from_file
from gobby.sessions.transcript_index_sidecar import INDEX_SIDECAR_SUFFIX, load_index_sidecar
from gobby.sessions.transcript_paths import (
    detect_source_from_path,
    find_supplemental_transcripts_on_disk,
    find_transcript_on_disk,
)
from gobby.sessions.transcript_source import _resolve_effective_source
from tests.contracts.sessions_transcripts_support import (
    SESSION_ID,
    case_cli_format,
    case_text,
    fixed_mtime,
    fixed_mtime_ns,
    home_path,
    redact,
    sha256_file,
    to_json,
    tree,
    write_files,
)
from tests.contracts.vector_clock import FIXED_INSTANT

if TYPE_CHECKING:
    from gobby.storage.session_models import Session

LOCAL_MACHINE = "synthetic-machine"
INDEX_REDACTED = ("generation", "source_device", "source_inode")
GZIP_REDACTED = ("mtime_ns", "size", "compressed_start", "compressed_end")

Operation = Callable[[Mapping[str, Any], Path], dict[str, Any]]


def _error(exc: Exception) -> dict[str, str]:
    return {"error": type(exc).__name__, "message": str(exc)}


def _fixed_time() -> float:
    return FIXED_INSTANT.timestamp()


# --------------------------------------------------------------------------- #
# Paths
# --------------------------------------------------------------------------- #


def _path_detect(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    return {"detected": [[path, detect_source_from_path(path)] for path in case["paths"]]}


def _path_find(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    answers: list[Any] = []
    for query in case["queries"]:
        owner = query.get("owner_machine_id", LOCAL_MACHINE)
        kwargs: dict[str, Any] = {
            "owner_machine_id": owner,
            "local_machine_id": LOCAL_MACHINE,
            "caller_context": query.get("caller_context", "recovery"),
            "cwd": query.get("cwd"),
        }
        if "max_days" in query:
            kwargs["max_days"] = query["max_days"]
        try:
            found: Any = find_transcript_on_disk(query["source"], query["external_id"], **kwargs)
        except ValueError as exc:
            found = _error(exc)
        answers.append({"query": query, "found": found})
    return {"answers": answers}


def _path_supplemental(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    answers = [
        {
            "query": query,
            "supplemental": find_supplemental_transcripts_on_disk(
                query["source"], str(home_path(home, query["transcript"]))
            ),
        }
        for query in case["queries"]
    ]
    return {"answers": answers}


def _path_effective_source(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    answers: list[dict[str, Any]] = []
    for query in case["queries"]:
        session = cast("Session", SimpleNamespace(source=query.get("session_source")))
        path = query.get("transcript_path")
        effective, detected = _resolve_effective_source(
            session,
            transcript_path=str(Path(path).expanduser()) if path else None,
            lines=query.get("lines"),
            session_id=SESSION_ID,
        )
        answers.append({"query": query, "effective": effective, "detected": detected})
    return {"answers": answers}


PATH_OPERATIONS: dict[str, Operation] = {
    "detect": _path_detect,
    "find": _path_find,
    "supplemental": _path_supplemental,
    "effective_source": _path_effective_source,
}


def replay_path(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    write_files(home, case.get("files", []))
    with mock.patch.object(transcript_paths, "time", _fixed_time):
        return PATH_OPERATIONS[str(case["operation"])](case, home)


# --------------------------------------------------------------------------- #
# Gzip block indexes
# --------------------------------------------------------------------------- #


def _gzip_layout(path: Path, index: GzipBlockIndex | None) -> dict[str, Any] | None:
    """A block index without its zlib-dependent fields, plus how its members tile the file."""
    if index is None:
        return None
    blocks = list(index.blocks)
    tiles = bool(blocks) and blocks[0].compressed_start == 0
    tiles = tiles and all(
        later.compressed_start == earlier.compressed_end
        for earlier, later in zip(blocks, blocks[1:], strict=False)
    )
    tiles = tiles and blocks[-1].compressed_end == path.stat().st_size
    return {
        **redact(to_json(index), GZIP_REDACTED),
        "members_tile_archive": tiles,
        "size_matches_archive": index.size == path.stat().st_size,
    }


def _gzip_sidecar(path: Path) -> Any:
    sidecar = Path(gzip_block_sidecar_path(str(path)))
    if not sidecar.is_file():
        return None
    return redact(json.loads(sidecar.read_text()), GZIP_REDACTED)


def _decompressed(path: Path) -> dict[str, Any]:
    with gzip.open(path, "rb") as handle:
        body = handle.read()
    return {"sha256": hashlib.sha256(body).hexdigest(), "bytes": len(body)}


def _write_archive(case: Mapping[str, Any], home: Path) -> tuple[Path, Path, GzipBlockIndex]:
    source = home / "transcripts" / "source.jsonl"
    source.parent.mkdir(parents=True, exist_ok=True)
    source.write_bytes(case_text(case).encode("utf-8"))
    archive = home / "archive" / "source.jsonl.gz"
    index = write_blocked_gzip_archive(
        str(source), str(archive), block_size=int(case["block_size"])
    )
    return source, archive, index


def _index_gzip_seek(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    source, archive, index = _write_archive(case, home)
    full = source.read_bytes().splitlines(keepends=True)
    seeks: list[dict[str, Any]] = []
    for block in index.blocks:
        lines = list(
            iter_gzip_block_raw_lines(
                str(archive), index, block.uncompressed_start, block.raw_line_start
            )
        )
        seeks.append(
            {
                "start_byte": block.uncompressed_start,
                "start_line": block.raw_line_start,
                "lines": len(lines),
                "first": to_json(lines[0]) if lines else None,
                "equals_full_scan": [line.text.encode("utf-8") for line in lines]
                == full[block.raw_line_start :],
            }
        )
    return {
        "layout": _gzip_layout(archive, index),
        "sidecar": _gzip_sidecar(archive),
        "decompressed_equals_source": _decompressed(archive)["sha256"] == sha256_file(source),
        "seeks": seeks,
    }


def _index_gzip_stale(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    """A stale or corrupt block sidecar is refused; ensuring an index rewrites the archive."""
    _source, archive, index = _write_archive(case, home)
    answer: dict[str, Any] = {"written": _gzip_layout(archive, index)}
    before = _decompressed(archive)
    answer["stale_size"] = _gzip_layout(
        archive, load_gzip_block_index(str(archive), mtime_ns=index.mtime_ns, size=index.size + 1)
    )
    answer["stale_mtime"] = _gzip_layout(
        archive, load_gzip_block_index(str(archive), mtime_ns=index.mtime_ns + 1, size=index.size)
    )
    answer["matching"] = _gzip_layout(
        archive, load_gzip_block_index(str(archive), mtime_ns=index.mtime_ns, size=index.size)
    )
    reblocked = asyncio.run(
        ensure_gzip_block_index(str(archive), block_size=int(case["reblock_size"]))
    )
    answer["reblocked"] = _gzip_layout(archive, reblocked)
    answer["reblock_kept_content"] = _decompressed(archive) == before
    Path(gzip_block_sidecar_path(str(archive))).write_text("{not json", encoding="utf-8")
    answer["corrupt_sidecar"] = _gzip_layout(archive, load_gzip_block_index(str(archive)))
    rebuilt = asyncio.run(ensure_gzip_block_index(str(archive), block_size=int(case["block_size"])))
    answer["rebuilt"] = _gzip_layout(archive, rebuilt)
    answer["rebuilt_sidecar"] = _gzip_sidecar(archive)
    answer["rebuild_kept_content"] = _decompressed(archive) == before
    return answer


# --------------------------------------------------------------------------- #
# Transcript indexes and sidecars
# --------------------------------------------------------------------------- #


def _index_json(index: TranscriptIndex | None) -> Any:
    return None if index is None else redact(to_json(index), INDEX_REDACTED)


def _case_transcript(case: Mapping[str, Any], home: Path, name: str, age_days: float) -> Path:
    """The case's transcript copied under the home, with an mtime ``age_days`` before now."""
    path = home / "transcripts" / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(case_text(case).encode("utf-8"))
    os.utime(path, (fixed_mtime(age_days), fixed_mtime(age_days)))
    return path


def _index_build(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    path = Path(str(case["fixture_path"]))
    index = build_index_from_file(
        str(path),
        case_cli_format(case),
        SESSION_ID,
        mtime_ns=fixed_mtime_ns(),
        size=path.stat().st_size,
    )
    return {"index": _index_json(index)}


def _sidecar_listing(cache: Path, source: Path) -> list[str]:
    """Sidecar cache files, with the source path's sha256 written as a placeholder."""
    key = hashlib.sha256(os.path.abspath(source).encode("utf-8")).hexdigest()
    return [name.replace(key, "<sha256 of source path>") for name in tree(cache)]


def _read_json(path: Path) -> Any:
    return redact(json.loads(path.read_text(encoding="utf-8")), INDEX_REDACTED)


def _index_sidecar(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    source = case_cli_format(case)
    path = _case_transcript(case, home, "sidecar.jsonl", 0)
    st = path.stat()
    index = rebuild_and_persist_index(
        str(path), source, SESSION_ID, mtime_ns=st.st_mtime_ns, size=st.st_size
    )
    cache = home / ".gobby" / "cache" / "transcript-indexes"
    key = hashlib.sha256(os.path.abspath(path).encode("utf-8")).hexdigest()
    sidecar = cache / f"{key}{INDEX_SIDECAR_SUFFIX}"
    loaded = load_index_sidecar(
        str(path), source, SESSION_ID, seek_mode="byte", mtime_ns=st.st_mtime_ns, size=st.st_size
    )
    return {
        "files": _sidecar_listing(cache, path),
        "sidecar": _read_json(sidecar),
        "checkpoint": _read_json(Path(f"{sidecar}.checkpoint")),
        "index": _index_json(index),
        "reloaded_equals_built": _index_json(loaded) == _index_json(index),
    }


def _index_resume(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    """Index a prefix, append the rest to the same file, extend the index and rebuild it."""
    source = case_cli_format(case)
    path = _case_transcript(case, home, "resume.jsonl", 1)
    prefix = path.stat()
    rebuild_and_persist_index(
        str(path), source, SESSION_ID, mtime_ns=prefix.st_mtime_ns, size=prefix.st_size
    )
    with path.open("ab") as handle:
        handle.write(str(case["appended_text"]).encode("utf-8"))
    os.utime(path, (fixed_mtime(), fixed_mtime()))
    grown = path.stat()
    extended = extend_index_from_file(
        str(path), source, SESSION_ID, mtime_ns=grown.st_mtime_ns, size=grown.st_size
    )
    rebuilt = build_index_from_file(
        str(path), source, SESSION_ID, mtime_ns=grown.st_mtime_ns, size=grown.st_size
    )
    return {
        "prefix_size": prefix.st_size,
        "grown_size": grown.st_size,
        "extended": _index_json(extended),
        "rebuilt": _index_json(rebuilt),
        "extended_equals_rebuilt": _index_json(extended) == _index_json(rebuilt),
    }


INDEX_OPERATIONS: dict[str, Operation] = {
    "build": _index_build,
    "sidecar": _index_sidecar,
    "resume": _index_resume,
    "gzip_seek": _index_gzip_seek,
    "gzip_stale": _index_gzip_stale,
}


def replay_index(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    return INDEX_OPERATIONS[str(case["operation"])](case, home)


# --------------------------------------------------------------------------- #
# Archives
# --------------------------------------------------------------------------- #


def _archive_override(home: Path, entry: Mapping[str, Any]) -> str | None:
    override = entry.get("archive_dir")
    return None if override is None else str(home_path(home, str(override)))


def _archive_backup(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    answers: list[dict[str, Any]] = []
    for entry in case["backups"]:
        transcript = home_path(home, str(entry["transcript"]))
        if "text" in entry:
            transcript.parent.mkdir(parents=True, exist_ok=True)
            transcript.write_bytes(str(entry["text"]).encode("utf-8"))
        dest = backup_transcript(
            str(entry["external_id"]), str(transcript), _archive_override(home, entry)
        )
        answer: dict[str, Any] = {"backup": entry, "dest": dest}
        if dest is not None:
            archive = Path(dest)
            answer["decompressed_equals_source"] = _decompressed(archive)["sha256"] == sha256_file(
                transcript
            )
            answer["block_index"] = _gzip_sidecar(archive)
        answers.append(answer)
    return {"answers": answers, "home_files": tree(home)}


def _archive_restore(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    answers: list[dict[str, Any]] = []
    for entry in case["restores"]:
        target = home_path(home, str(entry["target"]))
        before = target.read_bytes() if target.is_file() else None
        restored = restore_transcript(
            str(entry["external_id"]), str(target), _archive_override(home, entry)
        )
        after = target.read_bytes() if target.is_file() else None
        answers.append(
            {
                "restore": entry,
                "restored": restored,
                "target_text": None if after is None else after.decode("utf-8", "replace"),
                "target_unchanged": before == after,
            }
        )
    return {"answers": answers, "home_files": tree(home)}


def _contained_dir_override(home: Path, override: Any) -> str | None:
    """A raw ``get_archive_dir`` override that stays under the case home.

    ``None`` and the empty string select the default directory. Any other override must be
    ``~/<relative path>``, which the production call expands against the case ``HOME``, and
    its relative part passes the same containment check as every other case path. The raw
    string is returned so the call still expands it.
    """
    if override is None:
        return None
    text = str(override)
    if text == "":
        return text
    if not text.startswith("~/"):
        raise ValueError(f"archive_dir override {text!r} is not under the case home (~/...)")
    home_path(home, text[2:])
    return text


def _archive_dir(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    answers: list[dict[str, Any]] = []
    for override in case["overrides"]:
        resolved = get_archive_dir(_contained_dir_override(home, override))
        answers.append({"override": override, "dir": resolved, "is_dir": resolved.is_dir()})
    return {"answers": answers, "home_files": tree(home)}


ARCHIVE_OPERATIONS: dict[str, Operation] = {
    "backup": _archive_backup,
    "restore": _archive_restore,
    "archive_dir": _archive_dir,
}


def replay_archive(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    write_files(home, case.get("files", []))
    return ARCHIVE_OPERATIONS[str(case["operation"])](case, home)
