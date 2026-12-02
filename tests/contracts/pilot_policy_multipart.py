"""The send policy's check of a multipart/form-data write body, part by part.

This check lives in its own helper module beside ``pilot_policy`` so that module gains only the
content-type dispatch and the multipart parsing and part rules stay together in one place;
``pilot_policy`` imports it lazily, since this module imports the policy's refusal type.

``pilot_policy.check_send`` hands a write request's body here when its content type is
``multipart/form-data``. This is a check, never a bypass: each part's field name, each file name
and each text part's content pass the string checks a JSON body's strings pass (literal
credentials, parent segments, run-root confinement, host paths). A text part is a field part or
a file part whose content type is ``text/*``; every other file part is a binary part, admitted
only when the case declares it in its ``multipart`` list and a seed file under the run root holds
its bytes. A refusal names the part by position, never by its text.
"""

from __future__ import annotations

import base64
import os
import re
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from tests.contracts.pilot_policy import SendRefusedError

# A Content-Disposition parameter as httpx writes it: ``; name="..."`` or ``; filename="..."``.
_FORM_PARAM = re.compile(r';\s*(name|filename)="((?:[^"\\]|\\.)*)"')
# Two dots standing as a whole path segment.
_PARENT_SEGMENT = re.compile(r"(?:^|(?<=[/\\\s]))\.\.(?=[/\\\s]|$)")


def _refuse(case: Mapping[str, Any], why: str) -> SendRefusedError:
    return SendRefusedError(f"{case.get('name', '?')}: {why}")


def _parts(
    content: bytes, params: str, case: Mapping[str, Any]
) -> list[tuple[dict[str, str], bytes]]:
    """Each part's lowercased headers and its exact bytes; a malformed body is refused."""
    boundary = ""
    for param in params.split(";"):
        key, _, value = param.strip().partition("=")
        if key.lower() == "boundary":
            boundary = value.strip('"')
    if not boundary:
        raise _refuse(case, "the multipart body declares no boundary")
    pieces = (b"\r\n" + content).split(b"\r\n--" + boundary.encode("ascii", "replace"))
    malformed = _refuse(case, "the multipart body is malformed")
    if len(pieces) < 3 or pieces[0] != b"" or pieces[-1] not in (b"--", b"--\r\n"):
        raise malformed
    parts: list[tuple[dict[str, str], bytes]] = []
    for piece in pieces[1:-1]:
        head, separator, data = piece.removeprefix(b"\r\n").partition(b"\r\n\r\n")
        if not piece.startswith(b"\r\n") or not separator:
            raise malformed
        headers: dict[str, str] = {}
        try:
            lines = head.decode("utf-8").split("\r\n")
        except UnicodeDecodeError as error:
            raise malformed from error
        for line in lines:
            name, colon, value = line.partition(":")
            if not colon:
                raise malformed
            headers[name.strip().lower()] = value.strip()
        parts.append((headers, data))
    return parts


@dataclass(frozen=True)
class _Run:
    """What the string checks compare against: the case, the run root and its operator key."""

    case: Mapping[str, Any]
    root: Path
    operator: str | None


def _check_text(text: str, where: str, run: _Run) -> None:
    """The string checks a field name, file name or text part passes."""
    # Imported here: the scan's import chain reaches the corpus loader, which reads this policy.
    from tests.contracts.pilot_scan import text_shapes

    case, run_root, operator = run.case, run.root, run.operator
    shapes = text_shapes(text)
    if (operator is not None and operator in text) or any(s != "host_path" for s in shapes):
        raise _refuse(case, f"the {where} holds a literal credential")
    if _PARENT_SEGMENT.search(text):
        raise _refuse(case, f"the {where} has a parent segment")
    root = run_root.resolve()
    if text.startswith("/") and not Path(text).resolve().is_relative_to(root):
        raise _refuse(case, f"the {where} lies outside the run root")
    # A path under the run root is confined; any other host path is refused.
    confined = text.replace(str(root), "").replace(str(run_root), "")
    if "host_path" in text_shapes(confined):
        raise _refuse(case, f"the {where} holds a host path")


def _declared(
    case: Mapping[str, Any], fields: Mapping[str, str], content_type: str, data: bytes
) -> bool:
    """Whether the case's ``multipart`` list declares this file part with these bytes."""
    for part in (case.get("request") or {}).get("multipart") or []:
        if not isinstance(part, Mapping) or "filename" not in part:
            continue
        try:
            declared = base64.b64decode(str(part.get("content_base64", "")), validate=True)
        except ValueError:
            continue
        if (
            part.get("name") == fields.get("name")
            and part.get("filename") == fields.get("filename")
            and str(part.get("content_type", "")).lower() == content_type
            and declared == data
        ):
            return True
    return False


def _seed_file_holds(run_root: Path, data: bytes) -> bool:
    """Whether a regular file under the run root, not a symlink, holds exactly ``data``."""
    root = run_root.resolve()
    for directory, _subdirs, names in os.walk(root):
        for name in names:
            path = Path(directory) / name
            try:
                if path.is_symlink() or not path.resolve().is_relative_to(root):
                    continue
                if path.stat().st_size == len(data) and path.read_bytes() == data:
                    return True
            except OSError:
                continue
    return False


def check_multipart_body(
    content: bytes,
    params: str,
    *,
    case: Mapping[str, Any],
    run_root: Path,
    operator: str | None,
) -> None:
    """Refuse a multipart body unless every part passes.

    ``params`` are the content type's parameters after the media type, and ``operator`` is the
    run's bootstrap key, refused as a literal anywhere in a part's text.
    """
    run = _Run(case=case, root=run_root, operator=operator)
    for index, (headers, data) in enumerate(_parts(content, params, case), start=1):
        where = f"multipart part {index}"
        disposition = headers.get("content-disposition", "")
        fields = dict(_FORM_PARAM.findall(disposition))
        if disposition.split(";", 1)[0].strip().lower() != "form-data" or "name" not in fields:
            raise _refuse(case, f"the {where} has no form-data name")
        _check_text(fields["name"], f"{where} field name", run)
        if "filename" in fields:
            _check_text(fields["filename"], f"{where} file name", run)
        content_type = headers.get("content-type", "").split(";", 1)[0].strip().lower()
        if "filename" not in fields or content_type.startswith("text/"):
            try:
                text = data.decode("utf-8")
            except UnicodeDecodeError as error:
                raise _refuse(case, f"the {where} is a text part that is not UTF-8") from error
            _check_text(text, f"{where} content", run)
        elif not _declared(case, fields, content_type, data):
            raise _refuse(case, f"the {where} is a binary part the case does not declare")
        elif not _seed_file_holds(run_root, data):
            raise _refuse(
                case, f"the {where} is a binary part no seed file under the run root holds"
            )
