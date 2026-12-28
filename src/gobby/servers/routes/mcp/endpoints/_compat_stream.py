"""Bound the response chunks sent by the MCP compatibility endpoint."""

from collections.abc import Iterator

from starlette.responses import StreamingResponse

_CHUNK_BYTES = 64 * 1024


def _coalesce(fragments: Iterator[bytes]) -> Iterator[bytes]:
    """Pack JSON fragments so each small token does not need a threadpool hop."""
    pending = bytearray()
    for fragment in fragments:
        offset = 0
        while len(fragment) - offset >= _CHUNK_BYTES - len(pending):
            end = offset + _CHUNK_BYTES - len(pending)
            pending.extend(fragment[offset:end])
            yield bytes(pending)
            pending.clear()
            offset = end
        pending.extend(fragment[offset:])
    if pending:
        yield bytes(pending)


def stream_json_reply(fragments: Iterator[bytes], size: int) -> StreamingResponse:
    return StreamingResponse(
        _coalesce(fragments), media_type="application/json", headers={"content-length": str(size)}
    )
