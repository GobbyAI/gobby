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

from collections.abc import Mapping, Sequence
from typing import Any

ATTACHMENT_PLACEHOLDER = "@attachment:{n}@"
DIRECTORY_PLACEHOLDER = "@attachment_dir:{n}@"
UPLOAD_ROUTE = ("POST", "/api/chat/attachments")


def minted_attachment_ids(case: Mapping[str, Any], response: Mapping[str, Any]) -> list[str]:
    """The ids an answer minted: the body ``id`` of a successful upload, else none."""
    return []


def attachment_ids_as_placeholders(value: Any, *, minted: Sequence[str]) -> Any:
    """Return a copy of ``value`` with each minted id and its own directory as placeholders."""
    return value
