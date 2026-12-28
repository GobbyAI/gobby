"""TerminalHostConfig is host-specific and reads in-doubt from TerminalConfig."""

from __future__ import annotations

import inspect

import pytest
from pydantic import ValidationError

from gobby.config.app import DaemonConfig
from gobby.config.terminal_host import TerminalHostConfig
from gobby.config.terminals import TerminalConfig

pytestmark = pytest.mark.unit


@pytest.mark.parametrize("drain", [True, False])
def test_ordinary_config_cannot_request_host_drain(drain: bool) -> None:
    with pytest.raises(ValidationError, match="Extra inputs are not permitted"):
        TerminalConfig.model_validate({"stop_host_on_shutdown": drain})
    with pytest.raises(ValidationError, match="Extra inputs are not permitted"):
        DaemonConfig.model_validate({"terminals": {"stop_host_on_shutdown": drain}})
    assert "stop_host_on_shutdown" not in TerminalConfig.model_fields


def test_terminal_host_config_defaults_and_shared_keys() -> None:
    host = TerminalHostConfig()
    assert host.enabled is True
    assert host.socket_dir == "~/.gobby"
    assert host.binary_path is None
    assert host.health_interval_seconds > 0
    assert host.shutdown_grace_seconds > 0
    assert host.commit_deadline_ms == 30_000
    assert host.frame_attach_ack_timeout_seconds == 5.0
    fields = set(TerminalHostConfig.model_fields)
    assert "spawn_in_doubt_seconds" not in fields
    assert "default_backend" not in fields

    daemon = DaemonConfig()
    assert type(daemon.terminal_host) is TerminalHostConfig
    assert type(daemon.terminals) is TerminalConfig
    assert type(daemon.terminals) is TerminalConfig
    assert daemon.terminal_host.socket_dir == host.socket_dir
    assert daemon.terminals.spawn_in_doubt_seconds > 0
    source = inspect.getsource(TerminalHostConfig)
    assert "spawn_in_doubt_seconds" not in source
    assert "default_backend" not in source


def test_terminal_host_commit_deadline_bounds() -> None:
    assert TerminalHostConfig(commit_deadline_ms=1_000).commit_deadline_ms == 1_000
    with pytest.raises(ValidationError):
        TerminalHostConfig(commit_deadline_ms=999)


def test_terminal_host_frame_attach_ack_timeout_is_positive() -> None:
    host = TerminalHostConfig(frame_attach_ack_timeout_seconds=0.25)
    assert host.frame_attach_ack_timeout_seconds == 0.25
    with pytest.raises(ValidationError, match="greater than 0"):
        TerminalHostConfig(frame_attach_ack_timeout_seconds=0)


def test_terminal_host_write_ack_timeout_is_configurable() -> None:
    assert TerminalHostConfig().model_dump().get("write_ack_timeout_seconds") == 6.0
    config = TerminalHostConfig.model_validate({"write_ack_timeout_seconds": 0.25})
    assert config.model_dump()["write_ack_timeout_seconds"] == 0.25


@pytest.mark.parametrize("value", [0, -1, 30.01, float("inf"), float("-inf"), float("nan")])
def test_terminal_host_rejects_invalid_write_ack_timeout(value: float) -> None:
    with pytest.raises(ValidationError, match="write_ack_timeout_seconds"):
        TerminalHostConfig.model_validate({"write_ack_timeout_seconds": value})
