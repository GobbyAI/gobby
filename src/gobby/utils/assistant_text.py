"""Bound the latest assistant text for readers of session activity summaries."""

from __future__ import annotations


def assistant_text_tail(text: object) -> str | None:
    """Keep the historical 500-character view, including leading spaces in the tail."""
    return text[-500:] if isinstance(text, str) else None
