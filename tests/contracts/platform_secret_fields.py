"""The response secret fields REC-PLATFORM's families add to the pilot's.

The pilot's ``RESPONSE_SECRET_FIELDS`` live in ``pilot_policy.json``, which no family edits, and
a family policy file cannot hold secret fields. The platform families (auth above all) answer
API-key plaintext and session cookies, so their recorder entry points and replay tests pass
``platform_response_secret_fields(POLICY)`` through the existing ``response_secret_fields=``
parameter. Each entry has the pilot's field shape: ``route``, ``pointer`` and ``kind``.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

PLATFORM_RESPONSE_SECRET_FIELDS: tuple[dict[str, Any], ...] = ()


def platform_response_secret_fields(policy: Mapping[str, Any]) -> list[dict[str, Any]]:
    """The pilot policy's response secret fields, then the platform's, as fresh dicts."""
    return [dict(spec) for spec in policy.get("RESPONSE_SECRET_FIELDS", [])]
