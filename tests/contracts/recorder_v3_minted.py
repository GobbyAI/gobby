"""Minted attachment ids, written as placeholders in a recorded answer.

An upload answers the attachment id it minted: in its body ``id``, inside its ``content_url``
and in the files-home locator it wrote, whose parent directory is the id's first two characters.
The id differs in every run, but the answer around it is the contract, so it is compared, not
masked. Each minted id is written as ``@attachment:<n>@``, ``n`` its first-appearance index from
1, and the two-character directory directly before the id's own path segment as
``@attachment_dir:<n>@``. A directory that is not the id's own prefix is left as it is, so an
answer that lays the locator out differently fails its comparison.
"""

from __future__ import annotations

import re
from collections.abc import Mapping, Sequence
from typing import Any

ATTACHMENT_PLACEHOLDER = "@attachment:{n}@"
DIRECTORY_PLACEHOLDER = "@attachment_dir:{n}@"
UPLOAD_ROUTE = ("POST", "/api/chat/attachments")
DIRECTORY_LENGTH = 2


def minted_attachment_ids(case: Mapping[str, Any], response: Mapping[str, Any]) -> list[str]:
    """The ids an answer minted: the body ``id`` of a successful upload, else none."""
    request = case.get("request")
    if not isinstance(request, Mapping):
        return []
    if (request.get("method"), request.get("path")) != UPLOAD_ROUTE:
        return []
    status = response.get("status")
    body = response.get("body")
    if not isinstance(status, int) or not 200 <= status < 300 or not isinstance(body, Mapping):
        return []
    minted = body.get("id")
    return [minted] if isinstance(minted, str) and len(minted) > DIRECTORY_LENGTH else []


def attachment_ids_as_placeholders(value: Any, *, minted: Sequence[str]) -> Any:
    """Return a copy of ``value`` with each minted id and its own directory as placeholders."""
    rewrites: list[tuple[re.Pattern[str], str, str, str]] = []
    for n, ident in enumerate(minted, start=1):
        placeholder = ATTACHMENT_PLACEHOLDER.format(n=n)
        directory = DIRECTORY_PLACEHOLDER.format(n=n)
        own = re.compile(
            r"(?:^|(?<=/))"
            + re.escape(ident[:DIRECTORY_LENGTH])
            + "/"
            + re.escape(ident)
            + r"(?=/|$)"
        )
        rewrites.append((own, f"{directory}/{placeholder}", ident, placeholder))

    def rewrite(node: Any) -> Any:
        if isinstance(node, str):
            for own, replacement, ident, placeholder in rewrites:
                node = own.sub(replacement, node).replace(ident, placeholder)
            return node
        if isinstance(node, Mapping):
            return {key: rewrite(item) for key, item in node.items()}
        if isinstance(node, list):
            return [rewrite(item) for item in node]
        return node

    return rewrite(value)
