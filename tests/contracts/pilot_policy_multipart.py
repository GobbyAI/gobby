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

The one exception is the policy's reviewed ``multipart_part_allowed`` list. Each entry names one
committed part by file and JSON pointer with the digest of its name, file name, content type and
bytes, and admits exactly that part, for the case its file is named after only. A part that
differs by one byte, or the same part under another case, must pass every check above.
"""

from __future__ import annotations

import base64
import hashlib
import json
import os
import re
from collections.abc import Collection, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from tests.contracts.pilot_policy import SendRefusedError

REPO_ROOT = Path(__file__).resolve().parents[2]
ALLOWED_KEY = "multipart_part_allowed"
_ENTRY_KEYS = ("file", "pointer", "sha256", "reason")
_PART_POINTER = re.compile(r"/request/multipart/(0|[1-9][0-9]*)")
_SHA256 = re.compile(r"[0-9a-f]{64}")
# A Content-Disposition parameter as httpx writes it: ``; name="..."`` or ``; filename="..."``.
_FORM_PARAM = re.compile(r';\s*(name|filename)="((?:[^"\\]|\\.)*)"')
# Two dots standing as a whole path segment.
_PARENT_SEGMENT = re.compile(r"(?:^|(?<=[/\\\s]))\.\.(?=[/\\\s]|$)")


@dataclass(frozen=True)
class PartAllowance:
    """One reviewed exemption: a committed part, by file and pointer, and its digest."""

    file: str
    pointer: str
    sha256: str
    reason: str

    @property
    def case(self) -> str:
        """The one case the exemption covers: the case its file is named after."""
        return Path(self.file).stem


def part_digest(name: str, filename: str | None, content_type: str | None, data: bytes) -> str:
    """The sha256 of a part's name, file name, content type and bytes, as canonical JSON."""
    canonical = json.dumps(
        {
            "name": name,
            "filename": filename,
            "content_type": content_type,
            "data_base64": base64.b64encode(data).decode("ascii"),
        },
        sort_keys=True,
        separators=(",", ":"),
    )
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def declared_part_digest(part: Mapping[str, Any]) -> str:
    """The digest of a declared part as the client sends it (``http_corpus`` part shapes)."""
    if "filename" in part:
        data = base64.b64decode(str(part["content_base64"]), validate=True)
        return part_digest(
            str(part["name"]), str(part["filename"]), str(part["content_type"]), data
        )
    return part_digest(str(part["name"]), None, None, str(part["value"]).encode("utf-8"))


def load_part_allowed(
    policy: Mapping[str, Any], root: Path | None = None
) -> tuple[PartAllowance, ...]:
    """The reviewed part exemptions; an entry whose digest is not its committed part's is refused.

    ``root`` is the checkout the entries' files are read from, this repository when None.
    """
    # Imported here: the scan's import chain reaches the corpus loader, which reads this policy.
    from tests.contracts.pilot_scan import PolicyFileError

    base = REPO_ROOT if root is None else root
    raw = policy.get(ALLOWED_KEY, [])
    if not isinstance(raw, list):
        raise PolicyFileError(f"{ALLOWED_KEY} must be a list")
    entries: list[PartAllowance] = []
    for item in raw:
        if not isinstance(item, Mapping) or set(item) != set(_ENTRY_KEYS):
            raise PolicyFileError(f"a {ALLOWED_KEY} entry needs file, pointer, sha256, reason")
        if not all(isinstance(item[key], str) and item[key] for key in _ENTRY_KEYS):
            raise PolicyFileError(f"a {ALLOWED_KEY} entry has an empty field")
        entry = PartAllowance(*(str(item[key]) for key in _ENTRY_KEYS))
        where = f"the {ALLOWED_KEY} entry for {entry.file}#{entry.pointer}"
        if not _SHA256.fullmatch(entry.sha256):
            raise PolicyFileError(f"{where} has a bad digest")
        if entry in entries:
            raise PolicyFileError(f"{where} is listed twice")
        relative = Path(entry.file)
        if relative.is_absolute() or ".." in relative.parts or relative.suffix != ".json":
            raise PolicyFileError(f"{where} names no committed case file")
        try:
            document = json.loads((base / relative).read_text())
        except (OSError, ValueError) as error:
            raise PolicyFileError(f"{where}: its file cannot be read") from error
        request = document.get("request") if isinstance(document, Mapping) else None
        parts = request.get("multipart") if isinstance(request, Mapping) else None
        pointer = _PART_POINTER.fullmatch(entry.pointer)
        if pointer is None or not isinstance(parts, list) or int(pointer[1]) >= len(parts):
            raise PolicyFileError(f"{where}: its pointer names no multipart part")
        try:
            digest = declared_part_digest(parts[int(pointer[1])])
        except (KeyError, TypeError, ValueError) as error:
            raise PolicyFileError(f"{where}: its part has no digest") from error
        if digest != entry.sha256:
            raise PolicyFileError(f"{where}: its digest is not its part's")
        entries.append(entry)
    return tuple(entries)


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
    allowed: Collection[PartAllowance] = (),
) -> None:
    """Refuse a multipart body unless every part passes.

    ``params`` are the content type's parameters after the media type, and ``operator`` is the
    run's bootstrap key, refused as a literal anywhere in a part's text. A part whose digest an
    ``allowed`` entry for this case names is admitted as it is.
    """
    run = _Run(case=case, root=run_root, operator=operator)
    exempt = {entry.sha256 for entry in allowed if entry.case == case.get("name")}
    for index, (headers, data) in enumerate(_parts(content, params, case), start=1):
        where = f"multipart part {index}"
        disposition = headers.get("content-disposition", "")
        fields = dict(_FORM_PARAM.findall(disposition))
        if disposition.split(";", 1)[0].strip().lower() != "form-data" or "name" not in fields:
            raise _refuse(case, f"the {where} has no form-data name")
        digest = part_digest(
            fields["name"], fields.get("filename"), headers.get("content-type"), data
        )
        if digest in exempt:
            continue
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
