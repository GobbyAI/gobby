"""Rendered-read replays for the sessions transcripts corpus: windows, search and status.

- ``window`` (by ``operation``): ``tail`` and ``head`` page a provider fixture through
  ``render_window`` at the production window span until every group is returned, advancing
  by ``returned_count``; ``incremental`` feeds ``render_incremental`` in batches against
  ``render_transcript``; ``reader_limit`` reads ``TranscriptReader.get_rendered_messages`` per
  limit; ``gzip`` windows a blocked gzip archive, directly and through the reader's archive
  fallback; ``budget`` windows a transcript larger than the case's required ``max_span``; a
  window query may carry its own ``max_span`` in place of the case's, and the head and tail
  pages page at the case's ``max_span``.
- ``search``: ``search_rendered_messages`` per query over the full render.
- ``status``: ``TranscriptReader.get_transcript_status`` per queried session id.

Reader replays run against ``SessionManagerDouble`` rows with the ownership guard reporting
``LOCAL_MACHINE``. Rendered groups are recorded by their wire form, ``to_dict()``.
"""

from __future__ import annotations

import asyncio
import shutil
from collections.abc import Callable, Mapping
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

from gobby.sessions import transcript_window
from gobby.sessions.gzip_seek_index import (
    GZIP_BLOCK_SEEK_MODE,
    GzipBlockIndex,
    iter_gzip_block_raw_lines,
    write_blocked_gzip_archive,
)
from gobby.sessions.transcript_archive import get_archive_dir
from gobby.sessions.transcript_index import (
    TranscriptIndex,
    build_index_from_file,
    build_index_from_raw_lines,
)
from gobby.sessions.transcript_normalization import normalize_transcript_records
from gobby.sessions.transcript_reader import TranscriptReader
from gobby.sessions.transcript_renderer import (
    RenderedMessage,
    RenderState,
    render_incremental,
    render_transcript,
)
from gobby.sessions.transcript_search import search_rendered_messages
from gobby.sessions.transcripts.base import ParsedMessage
from tests.contracts.sessions_transcripts_doubles import (
    SessionManagerDouble,
    case_sessions,
    local_machine,
)
from tests.contracts.sessions_transcripts_support import (
    SESSION_ID,
    case_cli_format,
    case_text,
    fixed_mtime_ns,
    parse_case,
    write_files,
)
from tests.contracts.vector_support import CallLog

if TYPE_CHECKING:
    from gobby.sessions.transcript_window import WindowResult
    from gobby.storage.sessions import SessionManager

Operation = Callable[[Mapping[str, Any], Path], dict[str, Any]]
# A page loop that has not covered every group after this many pages is recorded as stuck.
PAGE_GUARD = 1000


def _error(exc: Exception) -> dict[str, str]:
    return {"error": type(exc).__name__, "message": str(exc)}


def _groups(groups: list[RenderedMessage]) -> list[dict[str, Any]]:
    return [group.to_dict() for group in groups]


def _window_json(result: WindowResult) -> dict[str, Any]:
    return {
        "groups": _groups(result.groups),
        "returned_count": result.returned_count,
        "total_groups": result.total_groups,
        "parsed_message_count": result.parsed_message_count,
        "degraded": result.degraded,
        "degraded_reason": result.degraded_reason,
    }


def _full_render(case: Mapping[str, Any]) -> list[RenderedMessage]:
    source = case_cli_format(case)
    records = normalize_transcript_records(parse_case(case), source)
    messages = [record for record in records if isinstance(record, ParsedMessage)]
    return render_transcript(messages, session_id=SESSION_ID, source=source)


def _transcript(case: Mapping[str, Any], home: Path) -> Path:
    """The fixture in place (a Droid fixture reads the sidecar beside it), or the case text."""
    fixture_path = case.get("fixture_path")
    if fixture_path is not None:
        return Path(str(fixture_path))
    path = home / "transcripts" / "window.jsonl"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(case_text(case).encode("utf-8"))
    return path


def _file_index(case: Mapping[str, Any], path: Path) -> TranscriptIndex:
    return build_index_from_file(
        str(path),
        case_cli_format(case),
        SESSION_ID,
        mtime_ns=fixed_mtime_ns(),
        size=path.stat().st_size,
    )


def _pages(
    path: Path,
    source: str,
    index: TranscriptIndex,
    *,
    order: str,
    limit: int,
    max_span: int,
    gzip_index: GzipBlockIndex | None = None,
) -> tuple[list[dict[str, Any]], list[RenderedMessage]]:
    """Every page in ``order``, and the groups they cover, oldest first."""
    pages: list[dict[str, Any]] = []
    covered: list[RenderedMessage] = []
    offset = 0
    while offset < index.total_groups and len(pages) < PAGE_GUARD:
        result = transcript_window.render_window(
            str(path),
            source,
            SESSION_ID,
            index,
            limit=limit,
            offset=offset,
            order=order,
            gzip_index=gzip_index,
            max_span=max_span,
        )
        pages.append({"offset": offset, **_window_json(result)})
        covered = covered + result.groups if order == "head" else result.groups + covered
        if result.returned_count == 0:
            break
        offset += result.returned_count
    return pages, covered


def _same_render(left: list[RenderedMessage], right: list[RenderedMessage]) -> bool:
    return _groups(left) == _groups(right)


def _window_paged(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    path = _transcript(case, home)
    index = _file_index(case, path)
    pages, covered = _pages(
        path,
        case_cli_format(case),
        index,
        order=str(case["operation"]),
        limit=int(case["limit"]),
        max_span=transcript_window.MAX_WINDOW_SPAN_BYTES,
    )
    return {
        "total_groups": index.total_groups,
        "pages": pages,
        "pages_equal_full_render": _same_render(covered, _full_render(case)),
    }


def _window_incremental(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    source = case_cli_format(case)
    records = normalize_transcript_records(parse_case(case), source)
    messages = [record for record in records if isinstance(record, ParsedMessage)]
    full = render_transcript(messages, session_id=SESSION_ID, source=source)
    batches: list[dict[str, Any]] = []
    for size in case["batch_sizes"]:
        state = RenderState()
        rendered: list[RenderedMessage] = []
        seen: set[int] = set()
        completions: list[int] = []
        for start in range(0, len(messages), int(size)):
            done, state = render_incremental(
                messages[start : start + int(size)], state, session_id=SESSION_ID, source=source
            )
            completions.append(len(done))
            for message in done:
                if id(message) not in seen:
                    rendered.append(message)
                    seen.add(id(message))
        pending = state.current_message
        if pending is not None and id(pending) not in seen:
            rendered.append(pending)
        batches.append(
            {
                "batch_size": size,
                "completed_per_batch": completions,
                "pending_group": None if pending is None else pending.id,
                "equals_full_render": _same_render(rendered, full),
            }
        )
    return {"message_count": len(messages), "full_render": _groups(full), "batches": batches}


def _reader(case: Mapping[str, Any], home: Path) -> TranscriptReader:
    sessions = case_sessions(home, case.get("sessions", {}))
    manager = SessionManagerDouble(CallLog(), sessions)
    return TranscriptReader(cast("SessionManager", manager))


def _window_reader_limit(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    write_files(home, case.get("files", []))
    reader = _reader(case, home)
    answers: list[dict[str, Any]] = []
    for query in case["queries"]:
        try:
            groups = asyncio.run(
                reader.get_rendered_messages(
                    str(query.get("session_id", SESSION_ID)),
                    query.get("limit"),
                    int(query.get("offset", 0)),
                )
            )
            answer: Any = {
                "returned": len(groups),
                "first_id": groups[0].id if groups else None,
                "last_id": groups[-1].id if groups else None,
            }
        except PermissionError as exc:
            answer = _error(exc)
        answers.append({"query": query, "answer": answer})
    return {"answers": answers}


def _gzip_archive(case: Mapping[str, Any], home: Path) -> tuple[Path, GzipBlockIndex]:
    source = home / "transcripts" / "archived.jsonl"
    source.parent.mkdir(parents=True, exist_ok=True)
    source.write_bytes(case_text(case).encode("utf-8"))
    archive = home / "archive" / "archived.jsonl.gz"
    gzip_index = write_blocked_gzip_archive(
        str(source), str(archive), block_size=int(case["block_size"])
    )
    return archive, gzip_index


def _window_gzip(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    source = case_cli_format(case)
    archive, gzip_index = _gzip_archive(case, home)
    index = build_index_from_raw_lines(
        iter_gzip_block_raw_lines(str(archive), gzip_index, 0, 0),
        source,
        SESSION_ID,
        seek_mode=GZIP_BLOCK_SEEK_MODE,
        mtime_ns=fixed_mtime_ns(),
        size=archive.stat().st_size,
        transcript_path=str(archive),
        logical_size=gzip_index.uncompressed_size,
    )
    full = _full_render(case)
    pages, covered = _pages(
        archive,
        source,
        index,
        order="tail",
        limit=int(case["limit"]),
        max_span=transcript_window.MAX_WINDOW_SPAN_BYTES,
        gzip_index=gzip_index,
    )
    external_id = str(case["external_id"])
    shutil.copyfile(archive, get_archive_dir() / f"{external_id}.jsonl.gz")
    reader = _reader(case, home)
    windows: list[dict[str, Any]] = []
    for query in case["reader_windows"]:
        result = asyncio.run(
            reader.get_rendered_window(
                SESSION_ID, int(query["limit"]), int(query["offset"]), order=str(query["order"])
            )
        )
        windows.append({"query": query, **_window_json(result)})
    return {
        "blocks": len(gzip_index.blocks),
        "total_groups": index.total_groups,
        "pages": pages,
        "pages_equal_full_render": _same_render(covered, full),
        "reader_windows": windows,
    }


def _window_budget(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    """A transcript larger than ``max_span``: a degraded window and shrinking pages."""
    path = _transcript(case, home)
    source = case_cli_format(case)
    index = _file_index(case, path)
    max_span = int(case["max_span"])
    windows: list[dict[str, Any]] = []
    for query in case["windows"]:
        span = int(query.get("max_span", max_span))
        result = transcript_window.render_window(
            str(path),
            source,
            SESSION_ID,
            index,
            limit=int(query["limit"]),
            offset=int(query["offset"]),
            order=str(query["order"]),
            max_span=span,
        )
        windows.append({"query": query, **_window_json(result)})
    paged: dict[str, Any] = {}
    for order in ("head", "tail"):
        pages, covered = _pages(
            path, source, index, order=order, limit=int(case["limit"]), max_span=max_span
        )
        paged[order] = {
            "returned_counts": [page["returned_count"] for page in pages],
            "degraded_pages": [page["offset"] for page in pages if page["degraded"]],
            "covers_every_group": len(covered) == index.total_groups,
        }
    return {
        "text_bytes": path.stat().st_size,
        "total_groups": index.total_groups,
        "windows": windows,
        "paged": paged,
    }


WINDOW_OPERATIONS: dict[str, Operation] = {
    "tail": _window_paged,
    "head": _window_paged,
    "incremental": _window_incremental,
    "reader_limit": _window_reader_limit,
    "gzip": _window_gzip,
    "budget": _window_budget,
}


def replay_window(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    with local_machine():
        return WINDOW_OPERATIONS[str(case["operation"])](case, home)


def replay_search(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    rendered = _full_render(case)
    answers = [
        {
            "query": query,
            "results": search_rendered_messages(
                session_id=SESSION_ID,
                messages=rendered,
                query=str(query["query"]),
                limit=query["limit"],
                full_content=bool(query.get("full_content", False)),
            ),
        }
        for query in case["queries"]
    ]
    return {"rendered_groups": len(rendered), "answers": answers}


def replay_status(case: Mapping[str, Any], home: Path) -> dict[str, Any]:
    write_files(home, case.get("files", []))
    answers: list[dict[str, Any]] = []
    with local_machine():
        sessions = case_sessions(home, case.get("sessions", {}))
        calls = CallLog()
        reader = TranscriptReader(cast("SessionManager", SessionManagerDouble(calls, sessions)))
        for session_id in case["queries"]:
            try:
                status: Any = asyncio.run(reader.get_transcript_status(str(session_id)))
            except PermissionError as exc:
                status = _error(exc)
            answers.append({"session_id": session_id, "status": status})
    writes = [entry for entry in calls.entries() if entry["method"] != "get"]
    return {"answers": answers, "session_writes": writes, "archive_dir": str(get_archive_dir())}
