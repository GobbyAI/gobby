"""Shared bootstrap.yaml path and atomic file helpers."""

from __future__ import annotations

import os
import stat
from collections.abc import Callable
from copy import deepcopy
from pathlib import Path
from typing import Any

import yaml

from gobby.paths import get_gobby_home
from gobby.utils.durable_file import durable_replace_text, exclusive_file_lock


def bootstrap_path(gobby_home: Path | None = None) -> Path:
    return (gobby_home or get_gobby_home()) / "bootstrap.yaml"


def read_bootstrap_yaml(path: Path) -> dict[str, Any]:
    if not path.exists():
        return {}
    return read_present_bootstrap_mapping(path)


def read_present_bootstrap_mapping(path: Path, *, private: bool = False) -> dict[str, Any]:
    """Read a present bootstrap file. Fail closed on any I/O or parse error."""
    from gobby.config.bootstrap import BootstrapConfigError

    try:
        if private:
            from gobby.config.bootstrap import _validate_bootstrap_file_mode

            def open_private(file: str, flags: int) -> int:
                return os.open(file, flags | os.O_NOFOLLOW | os.O_NONBLOCK)

            with open(path, "rb", opener=open_private) as file:
                mode = os.fstat(file.fileno()).st_mode
                if not stat.S_ISREG(mode):
                    raise BootstrapConfigError("bootstrap.yaml must be a regular file")
                _validate_bootstrap_file_mode(mode & 0o7777, mask=0o7777)
                raw = file.read()
        else:
            raw = path.read_bytes()
    except OSError as exc:
        raise BootstrapConfigError(f"cannot read bootstrap.yaml: {exc}") from exc
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise BootstrapConfigError("bootstrap.yaml is not valid UTF-8") from exc
    try:
        loaded = yaml.safe_load(text)
    except yaml.YAMLError as exc:
        raise BootstrapConfigError("bootstrap.yaml is not valid YAML") from exc
    if not isinstance(loaded, dict):
        raise BootstrapConfigError("bootstrap.yaml must contain a YAML mapping")
    return dict(loaded)


def write_bootstrap_yaml(path: Path, data: dict[str, Any]) -> None:
    with exclusive_file_lock(path):
        publish_bootstrap_yaml_locked(path, data)


def update_bootstrap_yaml(
    path: Path,
    updater: Callable[[dict[str, Any]], None],
) -> None:
    with exclusive_file_lock(path):
        data = read_bootstrap_yaml(path)
        expected = deepcopy(data)
        updater(data)
        from gobby.config.bootstrap import BootstrapConfigError

        if expected.get("credential_rotation") is not None and (
            _credential_state(data) != _credential_state(expected)
            or data.get("datastore_mode", "local") != "local"
        ):
            raise BootstrapConfigError(
                "pending credential rotation must be preserved; "
                "run `gobby datastores rotate-password postgres` to resume"
            )
        publish_bootstrap_yaml_locked(path, data, expected_credentials=expected)


def inject_local_files_home(path: Path, files_home: str | Path) -> None:
    """Upgrade a present local mapping without calling load_bootstrap."""
    from gobby.config.bootstrap import validate_existing_files_home

    validated = validate_existing_files_home(files_home)
    with exclusive_file_lock(path):
        data = read_bootstrap_yaml(path)
        data["files_home"] = str(validated)
        data.setdefault("datastore_mode", "local")
        data.setdefault("hub", False)
        publish_bootstrap_yaml_locked(path, data)


def _credential_state(data: dict[str, Any]) -> tuple[Any, Any]:
    return data.get("database_url"), data.get("credential_rotation")


def publish_bootstrap_yaml_locked(
    path: Path,
    data: dict[str, Any],
    *,
    expected_credentials: dict[str, Any] | None = None,
) -> None:
    """Validate and durably replace ``path``. Caller must hold the sidecar lock."""
    from gobby.config.bootstrap import BootstrapConfigError

    existing = read_bootstrap_yaml(path) if path.exists() else {}
    expected = data if expected_credentials is None else expected_credentials
    if (path.exists() or expected_credentials is not None) and (
        _credential_state(existing) != _credential_state(expected)
    ):
        raise BootstrapConfigError(
            "credential state changed; reread bootstrap before writing; "
            "run `gobby datastores rotate-password postgres` to resume pending rotation"
        )
    merged = validated_bootstrap_payload(existing, data)
    payload = yaml.safe_dump(merged, default_flow_style=False, sort_keys=False)
    durable_replace_text(path, payload, mode=0o600)


def validated_bootstrap_payload(existing: dict[str, Any], data: dict[str, Any]) -> dict[str, Any]:
    """Return the mapping that publishing ``data`` over ``existing`` writes, or raise."""
    from gobby.config.bootstrap import bootstrap_from_mapping
    from gobby.config.postgres_bootstrap import pending_credential_rotation_from_mapping

    merged = _merge_owner_fields(existing, dict(data))
    pending_credential_rotation_from_mapping(merged)
    config = bootstrap_from_mapping(merged)
    if config.files_home:
        merged["files_home"] = config.files_home
    else:
        merged.pop("files_home", None)
    if config.hub_daemon_url:
        merged["hub_daemon_url"] = config.hub_daemon_url
    else:
        merged.pop("hub_daemon_url", None)
    return merged


def _merge_owner_fields(existing: dict[str, Any], incoming: dict[str, Any]) -> dict[str, Any]:
    merged = dict(incoming)
    mode = merged.get("datastore_mode", existing.get("datastore_mode", "local"))
    if mode == "remote":
        if merged.get("hub_daemon_url") in (None, "") and existing.get("hub_daemon_url") not in (
            None,
            "",
        ):
            merged["hub_daemon_url"] = existing["hub_daemon_url"]
        merged.pop("files_home", None)
        merged.pop("hub", None)
        return merged
    if merged.get("files_home") in (None, "") and existing.get("files_home") not in (None, ""):
        merged["files_home"] = existing["files_home"]
    merged.pop("hub_daemon_url", None)
    return merged
