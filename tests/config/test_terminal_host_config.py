"""TerminalHostConfig range refusals (plan 3.2.33)."""

from __future__ import annotations

import pytest
from pydantic import ValidationError

from gobby.config.terminal_host import TerminalHostConfig

pytestmark = pytest.mark.unit


def test_host_config_ranges_reject_and_admit_maximum() -> None:
    ok = TerminalHostConfig(
        max_attachments_per_terminal=64,
        max_attachments_total=1024,
        native_scrollback_max_lines=50_000,
        native_scrollback_max_bytes=32 * 1024 * 1024,
    )
    assert ok.max_attachments_total == 1024
    assert ok.max_attachments_per_terminal == 64
    assert TerminalHostConfig().max_attachments_total is None
    assert TerminalHostConfig().max_attachments_per_terminal == 32

    with pytest.raises(ValidationError):
        TerminalHostConfig(max_attachments_per_terminal=0)
    with pytest.raises(ValidationError):
        TerminalHostConfig(max_attachments_total=3)
    with pytest.raises(ValidationError):
        TerminalHostConfig(native_scrollback_max_lines=499)


def test_launchd_job_defaults_off() -> None:
    assert TerminalHostConfig().launchd_job is False
    assert TerminalHostConfig.model_validate({"launchd_job": True}).launchd_job is True
    with pytest.raises(ValidationError):
        TerminalHostConfig.model_validate({"launchd_job": None})
