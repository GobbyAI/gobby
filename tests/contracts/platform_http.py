"""The platform families' opt-in recording forms.

An http case with ``platform_http: true`` records what the pilot's form drops:

- the seven ``PLATFORM_RESPONSE_HEADERS``, after the allowlisted (and CORS) headers;
- the ``gobby_session`` cookie a response sets, as a ``session_cookie`` object
  ``{name, value, attributes}`` after ``body``. Set-Cookie itself is never recorded, and the
  value must be redacted before a recording is written (``unredacted_session_cookie``);
- a body that is neither JSON nor text, as ``{"base64": ...}``.

A request may declare a ``multipart`` list or a raw ``content`` object in place of its JSON
``body``, and a REST tool invocation may declare its ``expected_status``. Every form is opt-in,
so a case without these keys records and sends the same bytes as before. This module imports no
other harness module, so the corpus loader, the corpus helpers and the sender can all use it.
"""

from __future__ import annotations

import base64
import re
from collections.abc import Mapping
from typing import Any

import httpx

CASE_KEY = "platform_http"
SESSION_COOKIE = "gobby_session"
COOKIE_KEY = "session_cookie"
PLATFORM_RESPONSE_HEADERS = (
    "location",
    "referrer-policy",
    "content-disposition",
    "etag",
    "accept-ranges",
    "content-range",
    "content-length",
)
BODY_FORMS = ("multipart", "content")
_PART_KEYS = frozenset({"name", "filename", "content_type", "text", "base64"})
_CONTENT_KEYS = frozenset({"content_type", "base64"})
_REDACTED = re.compile(r"@redacted:[a-z][a-z0-9_]*@")
_TEXT_SUFFIXES = ("+json", "+xml")
_TEXT_TYPES = frozenset({"application/xml", "application/javascript"})


def opted_in(case: Mapping[str, Any]) -> bool:
    """Whether the case records the platform response form."""
    return case.get(CASE_KEY) is True


def extra_headers(response: httpx.Response) -> dict[str, str]:
    """The platform headers the response carries, in ``PLATFORM_RESPONSE_HEADERS`` order."""
    return {
        name: response.headers[name]
        for name in PLATFORM_RESPONSE_HEADERS
        if name in response.headers
    }


def _is_text(content_type: str) -> bool:
    media = content_type.split(";", 1)[0].strip().lower()
    return media.startswith("text/") or media in _TEXT_TYPES or media.endswith(_TEXT_SUFFIXES)


def response_body(response: httpx.Response) -> Any:
    """The recorded body, decided by the content type alone: JSON, text, else base64."""
    if not response.content:
        return None
    content_type = response.headers.get("content-type", "")
    if content_type.startswith("application/json"):
        return response.json()
    if _is_text(content_type):
        return response.text
    return {"base64": base64.b64encode(response.content).decode("ascii")}


def session_cookie(response: httpx.Response) -> dict[str, Any] | None:
    """The ``gobby_session`` cookie the response sets, or None when it sets none.

    Each Set-Cookie header is read whole and split on ``;`` only, because an ``expires``
    attribute holds a comma. A quoted value is unquoted, so a cleared cookie records ``""``.
    When the response sets the cookie more than once the last one is kept, as a browser keeps it.
    """
    found: dict[str, Any] | None = None
    for header in response.headers.get_list("set-cookie"):
        first, *attributes = (part.strip() for part in header.split(";"))
        name, separator, value = first.partition("=")
        if not separator or name.strip() != SESSION_COOKIE:
            continue
        value = value.strip()
        if len(value) >= 2 and value.startswith('"') and value.endswith('"'):
            value = value[1:-1]
        found = {
            "name": SESSION_COOKIE,
            "value": value,
            "attributes": [part for part in attributes if part],
        }
    return found


def unredacted_session_cookie(response: Any) -> bool:
    """Whether a redacted answer still holds a session cookie value that is not a placeholder.

    A route that sets a non-empty cookie must list ``/session_cookie/value`` in its response
    secret fields; otherwise the raw value would reach the recording.
    """
    cookie = response.get(COOKIE_KEY) if isinstance(response, Mapping) else None
    if not isinstance(cookie, Mapping):
        return False
    value = cookie.get("value")
    return not (value == "" or (isinstance(value, str) and _REDACTED.fullmatch(value)))


def body_arguments(request: Mapping[str, Any], headers: Mapping[str, str]) -> dict[str, Any]:
    """The ``httpx`` keyword arguments that send a declared request body, headers included.

    A JSON ``body`` is sent as before. Every ``multipart`` part goes through ``files`` so the
    declared order holds; a part without a filename is a plain form field. A raw ``content``
    body is sent as its decoded bytes with its declared content type.
    """
    if "multipart" in request:
        files = [
            (
                str(part["name"]),
                (part.get("filename"), _part_bytes(part), part.get("content_type")),
            )
            for part in request["multipart"]
        ]
        return {"headers": dict(headers), "files": files}
    if "content" in request:
        content = request["content"]
        return {
            "headers": {**dict(headers), "content-type": str(content["content_type"])},
            "content": base64.b64decode(str(content["base64"]), validate=True),
        }
    return {"headers": dict(headers), "json": request["body"]}


def _part_bytes(part: Mapping[str, Any]) -> bytes:
    if "text" in part:
        return str(part["text"]).encode()
    return base64.b64decode(str(part["base64"]), validate=True)


def declared_body_form(case: Mapping[str, Any]) -> str | None:
    """Which non-JSON body form the case's request declares, or None."""
    request = case.get("request")
    if not isinstance(request, Mapping):
        return None
    for form in BODY_FORMS:
        if form in request:
            return form
    return None


def _check_part(part: Any) -> str | None:
    if not isinstance(part, Mapping) or not set(part) <= _PART_KEYS:
        return "each multipart part is an object of name, filename, content_type, text or base64"
    if not isinstance(part.get("name"), str) or not part["name"]:
        return "each multipart part needs a name"
    for key in ("filename", "content_type"):
        if key in part and not isinstance(part[key], str):
            return f"a multipart part's {key} is a string"
    if ("text" in part) == ("base64" in part):
        return "each multipart part holds exactly one of text or base64"
    payload = part.get("text", part.get("base64"))
    if not isinstance(payload, str):
        return "a multipart part's text or base64 is a string"
    if "base64" in part and not _is_base64(payload):
        return "a multipart part's base64 is not valid base64"
    return None


def _is_base64(text: str) -> bool:
    """Whether ``text`` decodes as the send path decodes it (strict alphabet and padding)."""
    try:
        base64.b64decode(text, validate=True)
    except ValueError:
        return False
    return True


def _check_request(request: Any) -> str | None:
    if not isinstance(request, Mapping):
        return None
    forms = [form for form in BODY_FORMS if form in request]
    if not forms:
        return None
    if len(forms) > 1:
        return "a request declares multipart or content, not both"
    if request.get("body") is not None:
        return f"a request with {forms[0]} has a null body"
    if forms[0] == "multipart":
        parts = request["multipart"]
        if not isinstance(parts, list) or not parts:
            return "multipart is a non-empty list of parts"
        for part in parts:
            refusal = _check_part(part)
            if refusal is not None:
                return refusal
        return None
    content = request["content"]
    if (
        not isinstance(content, Mapping)
        or set(content) != _CONTENT_KEYS
        or not all(isinstance(content[key], str) for key in _CONTENT_KEYS)
    ):
        return "content is an object of a content_type and a base64 string"
    if not _is_base64(content["base64"]):
        return "content's base64 is not valid base64"
    return None


def _check_invocation(case: Mapping[str, Any]) -> str | None:
    invocation = case.get("invocation")
    if not isinstance(invocation, Mapping) or "expected_status" not in invocation:
        return None
    if case.get("kind") != "mcp" or invocation.get("transport") != "rest":
        return "expected_status is only for a REST tool invocation"
    status = invocation["expected_status"]
    if not isinstance(status, int) or isinstance(status, bool) or not 100 <= status <= 599:
        return "expected_status is an HTTP status integer"
    return None


def case_key_refusal(case: Mapping[str, Any]) -> str | None:
    """Why the case's platform keys are malformed, or None. Both loaders apply these rules."""
    if CASE_KEY in case and (case[CASE_KEY] is not True or case.get("kind") != "http"):
        return f"{CASE_KEY}, when present, is true on an http case"
    refusal = _check_request(case.get("request"))
    if refusal is not None:
        return refusal
    return _check_invocation(case)
