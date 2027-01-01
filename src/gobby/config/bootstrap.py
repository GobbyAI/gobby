"""Bootstrap configuration for pre-database settings.

These settings are needed before the PostgreSQL hub is available: daemon_port,
bind_host, websocket_port, ui_port, database_url, managed-service bind address,
and PostgreSQL client pool settings.

All other configuration is managed via the PostgreSQL hub (config_store) +
Pydantic defaults.
"""

from __future__ import annotations

import ipaddress
import os
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Literal, cast
from urllib.parse import urlparse, urlsplit

from gobby.paths import get_gobby_home

from .bootstrap_io import bootstrap_path as default_bootstrap_path
from .bootstrap_io import read_present_bootstrap_mapping
from .postgres_pool import (
    DEFAULT_POSTGRES_POOL_CONFIG,
    PostgresPoolConfig,
    postgres_pool_config_from_mapping,
)

# Default bootstrap file location. Kept as a string for compatibility with callers
# that import the constant; load_bootstrap() resolves GOBBY_HOME dynamically.
DEFAULT_BOOTSTRAP_PATH = "~/.gobby/bootstrap.yaml"
# Keep the Rust bootstrap default and local client dial URLs on the same address family.
DEFAULT_DAEMON_BIND_HOST = "127.0.0.1"
DEFAULT_DAEMON_PORT = 60887
DEFAULT_WEBSOCKET_PORT = 60888
DEFAULT_UI_PORT = 60889
DEFAULT_SERVICES_BIND_ADDRESS = "127.0.0.1"

BACKEND_PORT_OFFSET = 100

DatastoreMode = Literal["local", "remote"]
RunMode = Literal["standalone", "hub", "node"]
FrontDoorRouteBackend = Literal["proxy", "native", "compare"]
FRONT_DOOR_ROUTE_BACKENDS: tuple[FrontDoorRouteBackend, ...] = ("proxy", "native", "compare")
_FRONT_DOOR_KEYS = frozenset({"enabled", "routes", "tls"})
FrontDoorTlsMode = Literal["off", "self-signed", "files"]
FRONT_DOOR_TLS_MODES: tuple[FrontDoorTlsMode, ...] = ("off", "self-signed", "files")
_FRONT_DOOR_TLS_KEYS = frozenset({"mode", "cert", "key", "sans"})
DEFAULT_FRONT_DOOR_CERT = "~/.gobby/tls/front_door.crt"
DEFAULT_FRONT_DOOR_KEY = "~/.gobby/tls/front_door.key"
_YAML_TRUE_WORDS = frozenset({"true", "yes", "on"})
_YAML_FALSE_WORDS = frozenset({"false", "no", "off"})
HUB_BACKEND_MIGRATION_DOCS = "docs/guides/configuration.md#bootstrap"
HUB_BACKEND_DATABASE_URL_REQUIRED = (
    "database_url is required in bootstrap.yaml. "
    f"Run `gobby postgres install`; see {HUB_BACKEND_MIGRATION_DOCS}."
)


class BootstrapConfigError(Exception):
    """Raised when bootstrap.yaml contains an invalid setting."""


@dataclass(frozen=True)
class FrontDoorTlsConfig:
    """The `front_door.tls` block: how gdaemon terminates TLS for remote peers.

    `off` is the default on a loopback `bind_host` and refused on any other.
    `self-signed` generates the pair at `cert`/`key` on first serve; `files`
    loads an operator pair. `sans` adds DNS names or IP literals to a
    generated certificate.
    """

    mode: FrontDoorTlsMode = "off"
    cert: str = DEFAULT_FRONT_DOOR_CERT
    key: str = DEFAULT_FRONT_DOOR_KEY
    sans: tuple[str, ...] = ()


@dataclass(frozen=True)
class FrontDoorConfig:
    """The `front_door` bootstrap block read by `gdaemon serve` and `gobby start`.

    `routes` maps a route family name to its backend. Families absent from the
    map are proxied. Unknown family names are accepted because Stage 2 leaves
    introduce families; unknown backend values are rejected.
    """

    enabled: bool = True
    routes: Mapping[str, FrontDoorRouteBackend] = field(default_factory=dict, hash=False)
    tls: FrontDoorTlsConfig = FrontDoorTlsConfig()


@dataclass(frozen=True)
class BootstrapConfig:
    """Minimal settings needed before the database is available."""

    daemon_port: int = DEFAULT_DAEMON_PORT
    bind_host: str = DEFAULT_DAEMON_BIND_HOST
    websocket_port: int = DEFAULT_WEBSOCKET_PORT
    ui_port: int = DEFAULT_UI_PORT
    datastore_mode: DatastoreMode = "local"
    hub: bool = False
    services_bind_address: str = DEFAULT_SERVICES_BIND_ADDRESS
    database_url: str | None = None
    postgres_pool: PostgresPoolConfig = DEFAULT_POSTGRES_POOL_CONFIG
    daemon_url: str | None = None
    files_home: str | None = None
    hub_daemon_url: str | None = None
    front_door: FrontDoorConfig = FrontDoorConfig()
    api_key: str | None = None
    api_key_id: str | None = None
    hub_cert: str | None = None

    def run_mode(self) -> RunMode:
        """Derive the run mode from the ``datastore_mode``/``hub`` pair."""
        if self.datastore_mode == "remote":
            return "node"
        return "hub" if self.hub else "standalone"

    def to_config_dict(self) -> dict[str, Any]:
        """Convert to a dict suitable for DaemonConfig construction.

        Maps bootstrap fields into the nested structure DaemonConfig expects.
        """
        data: dict[str, Any] = {
            "daemon_port": self.daemon_port,
            "bind_host": self.bind_host,
            "websocket": {"port": self.websocket_port},
            "ui": {"port": self.ui_port},
            "datastore_mode": self.datastore_mode,
            "database_url": self.database_url,
            "postgres_pool": self.postgres_pool.to_dict(),
            "files_home": self.files_home,
            "hub_daemon_url": self.hub_daemon_url,
        }
        return data


_worker_bootstrap: ContextVar[Path | None] = ContextVar("worker_bootstrap", default=None)


@contextmanager
def worker_bootstrap_selection(path: Path | None) -> Iterator[None]:
    """Bind the literal bootstrap for this supervised worker and its startup tasks."""
    token = _worker_bootstrap.set(path)
    try:
        yield
    finally:
        _worker_bootstrap.reset(token)


def resolve_bootstrap_path(config_path: str | None) -> Path:
    """Return the bootstrap file a daemon launched with ``config_path`` reads.

    A non-bootstrap path (e.g. legacy config.yaml) resolves to its sibling
    bootstrap.yaml when that exists, otherwise to itself.
    """
    if config_path is None:
        return default_bootstrap_path()
    path = Path(config_path).expanduser()
    if path == _worker_bootstrap.get():
        return path
    if path.name != "bootstrap.yaml":
        candidate = path.parent / "bootstrap.yaml"
        if candidate.exists():
            return candidate
    return path


def load_bootstrap(
    path: str | None = None, *, resolve_database_url: bool = False
) -> BootstrapConfig:
    """Load bootstrap config from YAML, falling back to defaults if missing.

    Args:
        path: Path to bootstrap.yaml. Defaults to ~/.gobby/bootstrap.yaml.
              Also accepts a path to the legacy config.yaml (ignored — defaults used).
        resolve_database_url: Require database_url for runtime DB startup when true. Keep
              false for callers that only need pre-DB fields such as ports and daemon URL.

    Returns:
        BootstrapConfig with values from file or defaults.
    """
    bootstrap_path = resolve_bootstrap_path(path)
    if bootstrap_path == _worker_bootstrap.get():
        data = read_present_bootstrap_mapping(bootstrap_path, private=True)
        return bootstrap_from_mapping(data, resolve_database_url=resolve_database_url)
    if not bootstrap_path.exists():
        if resolve_database_url:
            raise BootstrapConfigError(HUB_BACKEND_DATABASE_URL_REQUIRED)
        return _default_bootstrap_config()

    try:
        stat_result = bootstrap_path.stat()
    except OSError as exc:
        raise BootstrapConfigError(f"cannot stat bootstrap.yaml: {exc}") from exc
    if bootstrap_path.name == "bootstrap.yaml":
        _validate_bootstrap_file_mode(stat_result.st_mode)
    data = read_present_bootstrap_mapping(bootstrap_path)
    return bootstrap_from_mapping(data, resolve_database_url=resolve_database_url)


def _default_bootstrap_config() -> BootstrapConfig:
    return BootstrapConfig()


def node_daemon_refusal(bootstrap: BootstrapConfig) -> str | None:
    """Name why this bootstrap must not run the Python daemon, or None."""
    if bootstrap.datastore_mode != "remote":
        return None
    return (
        "datastore_mode: remote is a node; a node runs no Python daemon and never takes "
        "the hub lease. See docs/guides/shared-stack.md (Client setup)."
    )


def bootstrap_from_mapping(
    data: dict[str, Any], *, resolve_database_url: bool = False
) -> BootstrapConfig:
    """Validate a present bootstrap mapping. Never invent files_home."""
    database_url = _parse_optional_str(data.get("database_url"), "database_url")
    if "database_url_ref" in data:
        raise BootstrapConfigError(
            "database_url_ref is no longer supported. Rewrite bootstrap.yaml with database_url."
        )
    if "postgres_install_mode" in data:
        raise BootstrapConfigError(
            "postgres_install_mode has been removed; PostgreSQL is always Docker-managed"
        )
    if "ui_expose" in data:
        raise BootstrapConfigError(
            "ui_expose has moved to hub-backed config. Remove it from bootstrap.yaml, "
            "then run 'gobby ui expose --port <port>' to record the choice."
        )
    postgres_pool = _parse_postgres_pool(data.get("postgres_pool"))
    datastore_mode = _parse_datastore_mode(
        data.get("datastore_mode", BootstrapConfig.datastore_mode)
    )
    hub = _parse_yaml_bool(data.get("hub", BootstrapConfig.hub), "hub")
    bind_host = _parse_str(data.get("bind_host", BootstrapConfig.bind_host), "bind_host")
    daemon_port = _parse_int(data.get("daemon_port", BootstrapConfig.daemon_port), "daemon_port")
    daemon_url = _parse_optional_daemon_url(data.get("daemon_url"))
    files_home, hub_daemon_url = _parse_mode_owner_fields(
        data,
        datastore_mode=datastore_mode,
        hub=hub,
        bind_host=bind_host,
        daemon_port=daemon_port,
        daemon_url=daemon_url,
    )
    if resolve_database_url and not database_url:
        raise BootstrapConfigError(HUB_BACKEND_DATABASE_URL_REQUIRED)
    if resolve_database_url and database_url:
        _validate_managed_database_url(database_url, datastore_mode)

    return BootstrapConfig(
        daemon_port=daemon_port,
        # A resolver could answer the raw spelling of a loopback host with another address.
        bind_host=_loopback_host(bind_host) or bind_host,
        websocket_port=_parse_int(
            data.get("websocket_port", BootstrapConfig.websocket_port), "websocket_port"
        ),
        ui_port=_parse_int(data.get("ui_port", BootstrapConfig.ui_port), "ui_port"),
        datastore_mode=datastore_mode,
        hub=hub,
        services_bind_address=_parse_str(
            data.get(
                "services_bind_address",
                BootstrapConfig.services_bind_address,
            ),
            "services_bind_address",
        ),
        database_url=database_url,
        postgres_pool=postgres_pool,
        daemon_url=daemon_url,
        files_home=files_home,
        hub_daemon_url=hub_daemon_url,
        front_door=_parse_front_door(data.get("front_door"), bind_host),
        api_key=_parse_optional_str(data.get("api_key"), "api_key"),
        api_key_id=_parse_optional_raw_str(data.get("api_key_id"), "api_key_id"),
        hub_cert=_parse_optional_raw_str(data.get("hub_cert"), "hub_cert"),
    )


def backend_ports(daemon_port: int, websocket_port: int) -> tuple[int, int]:
    """Return the loopback (http, ws) ports Python binds behind the front door."""
    http_port = daemon_port + BACKEND_PORT_OFFSET
    ws_port = websocket_port + BACKEND_PORT_OFFSET
    if http_port > 65535 or ws_port > 65535:
        raise BootstrapConfigError(
            f"backend ports {http_port}/{ws_port} exceed 65535; "
            f"daemon_port and websocket_port must leave room for +{BACKEND_PORT_OFFSET}"
        )
    return http_port, ws_port


def _parse_yaml_bool(value: object, field_name: str) -> bool:
    """Parse a boolean the same way gcore's bootstrap parser does.

    PyYAML resolves plain YAML 1.1 words such as `yes` to bool while serde_yaml
    keeps them as strings, so both parsers accept a bool or one of these words.
    """
    if isinstance(value, bool):
        return value
    if isinstance(value, str):
        word = value.strip().lower()
        if word in _YAML_TRUE_WORDS:
            return True
        if word in _YAML_FALSE_WORDS:
            return False
    raise BootstrapConfigError(f"{field_name} must be a boolean")


def _loopback_host(host: str) -> str | None:
    """Return the `localhost` or loopback IP literal that `host` spells, or None."""
    stripped = host.strip()
    if stripped.lower() == "localhost":
        return stripped
    literal = stripped.removeprefix("[").removesuffix("]")
    try:
        return literal if ipaddress.ip_address(literal).is_loopback else None
    except ValueError:
        return None


def is_loopback_host(host: str) -> bool:
    """True for `localhost` or a loopback IP literal, bracketed or not."""
    return _loopback_host(host) is not None


def _parse_front_door(value: object, bind_host: str) -> FrontDoorConfig:
    front_door = _parse_front_door_block(value)
    if is_loopback_host(bind_host):
        return front_door
    # A disabled front door binds the Python daemon directly, so a TLS block
    # would secure nothing; an enabled one serves plaintext only to loopback.
    if not front_door.enabled:
        raise BootstrapConfigError(
            f"front_door.enabled: false requires a loopback bind_host (got {bind_host!r}); "
            "set bind_host to a loopback address, or enable the front door"
        )
    if front_door.tls.mode == "off":
        raise BootstrapConfigError(
            f"front_door.tls.mode must be self-signed or files when bind_host {bind_host!r} "
            "is not loopback"
        )
    return front_door


def _parse_front_door_block(value: object) -> FrontDoorConfig:
    if value is None:
        return FrontDoorConfig()
    if not isinstance(value, dict):
        raise BootstrapConfigError("front_door must be a mapping")
    unknown = sorted(str(key) for key in value if key not in _FRONT_DOOR_KEYS)
    if unknown:
        raise BootstrapConfigError(
            f"front_door has unknown keys: {', '.join(unknown)} (allowed: enabled, routes, tls)"
        )
    enabled = _parse_yaml_bool(value.get("enabled", True), "front_door.enabled")
    raw_routes = value.get("routes")
    if raw_routes is None:
        raw_routes = {}
    if not isinstance(raw_routes, dict):
        raise BootstrapConfigError("front_door.routes must be a mapping")
    routes: dict[str, FrontDoorRouteBackend] = {}
    for family, backend in raw_routes.items():
        if not isinstance(family, str) or not family:
            raise BootstrapConfigError("front_door.routes keys must be non-empty strings")
        if backend not in FRONT_DOOR_ROUTE_BACKENDS:
            raise BootstrapConfigError(
                f"front_door.routes.{family} must be one of: {', '.join(FRONT_DOOR_ROUTE_BACKENDS)}"
            )
        routes[family] = cast(FrontDoorRouteBackend, backend)
    return FrontDoorConfig(
        enabled=enabled, routes=routes, tls=_parse_front_door_tls(value.get("tls"))
    )


def _parse_front_door_tls(value: object) -> FrontDoorTlsConfig:
    if value is None:
        return FrontDoorTlsConfig()
    if not isinstance(value, dict):
        raise BootstrapConfigError("front_door.tls must be a mapping")
    unknown = sorted(str(key) for key in value if key not in _FRONT_DOOR_TLS_KEYS)
    if unknown:
        raise BootstrapConfigError(
            f"front_door.tls has unknown keys: {', '.join(unknown)} "
            "(allowed: mode, cert, key, sans)"
        )
    # An unquoted YAML `off` loads as boolean false.
    mode = value.get("mode", "off")
    if mode is False:
        mode = "off"
    if mode not in FRONT_DOOR_TLS_MODES:
        raise BootstrapConfigError(
            f"front_door.tls.mode must be one of: {', '.join(FRONT_DOOR_TLS_MODES)}"
        )
    return FrontDoorTlsConfig(
        mode=cast(FrontDoorTlsMode, mode),
        cert=_parse_str(value.get("cert", DEFAULT_FRONT_DOOR_CERT), "front_door.tls.cert"),
        key=_parse_str(value.get("key", DEFAULT_FRONT_DOOR_KEY), "front_door.tls.key"),
        sans=_parse_tls_sans(value.get("sans")),
    )


def _parse_tls_sans(value: object) -> tuple[str, ...]:
    if value is None:
        return ()
    if not isinstance(value, list):
        raise BootstrapConfigError("front_door.tls.sans must be a list of DNS names or IP literals")
    sans: list[str] = []
    for entry in value:
        if not isinstance(entry, str) or not entry.strip():
            raise BootstrapConfigError("front_door.tls.sans entries must be non-empty strings")
        name = entry.strip()
        try:
            unspecified = ipaddress.ip_address(name).is_unspecified
        except ValueError:
            unspecified = False
        if unspecified:
            raise BootstrapConfigError(
                f"front_door.tls.sans cannot name the unspecified address {name}"
            )
        sans.append(name)
    return tuple(sans)


def validate_existing_files_home(files_home: str | Path) -> Path:
    """Require an existing absolute files_home directory for writers."""
    path = Path(_parse_files_home_value(str(files_home)))
    if path.is_symlink() or not path.is_dir():
        raise BootstrapConfigError("files_home must be an existing directory")
    return path.resolve()


def _parse_mode_owner_fields(
    data: dict[str, Any],
    *,
    datastore_mode: DatastoreMode,
    hub: bool,
    bind_host: str,
    daemon_port: int,
    daemon_url: str | None,
) -> tuple[str | None, str | None]:
    if datastore_mode == "local":
        if _has_configured_value(data, "hub_daemon_url"):
            raise BootstrapConfigError(
                "hub_daemon_url is not allowed on a local bootstrap; this process is the owner"
            )
        if not _has_configured_value(data, "files_home"):
            raise BootstrapConfigError("files_home is required for datastore_mode: local")
        return _parse_files_home_value(data.get("files_home")), None
    if hub:
        raise BootstrapConfigError("hub: true requires datastore_mode: local")
    if _has_configured_value(data, "files_home"):
        raise BootstrapConfigError("files_home is not allowed on a remote bootstrap")
    if not _has_configured_value(data, "hub_daemon_url"):
        raise BootstrapConfigError("hub_daemon_url is required for datastore_mode: remote")
    origin = _parse_hub_daemon_url(data.get("hub_daemon_url"))
    if origin in _own_origins(bind_host, daemon_port, daemon_url):
        raise BootstrapConfigError("hub_daemon_url must not be this process's own origin")
    return None, origin


def _parse_files_home_value(value: object) -> str:
    text = _parse_str(value, "files_home").strip()
    if not text:
        raise BootstrapConfigError("files_home is required")
    if text.startswith("~") or not Path(text).is_absolute():
        raise BootstrapConfigError("files_home must be an absolute path without ~")
    path = Path(text)
    if path.parent == path:
        raise BootstrapConfigError("files_home must not be a filesystem root")
    _assert_disjoint_files_home(path)
    return text


def _parse_hub_daemon_url(value: object) -> str:
    text = _parse_str(value, "hub_daemon_url").strip()
    try:
        parsed = urlsplit(text)
    except ValueError as exc:
        raise BootstrapConfigError("hub_daemon_url must be an http(s) origin with a host") from exc
    if parsed.scheme not in {"http", "https"} or not parsed.hostname:
        raise BootstrapConfigError("hub_daemon_url must be an http(s) origin with a host")
    if parsed.username is not None or parsed.password is not None:
        raise BootstrapConfigError("hub_daemon_url must not include userinfo")
    if parsed.query or parsed.fragment:
        raise BootstrapConfigError("hub_daemon_url must not include a query or fragment")
    if parsed.path not in {"", "/"}:
        raise BootstrapConfigError("hub_daemon_url path must be empty or /")
    host = parsed.hostname
    if ":" in host or parsed.netloc.startswith("["):
        host = f"[{host}]"
    try:
        port = parsed.port
    except ValueError as exc:
        raise BootstrapConfigError(
            "hub_daemon_url port must be an integer between 0 and 65535"
        ) from exc
    netloc = host if port is None else f"{host}:{port}"
    return f"{parsed.scheme}://{netloc}"


def _own_origins(bind_host: str, daemon_port: int, daemon_url: str | None) -> set[str]:
    origins: set[str] = set()
    for scheme in ("http", "https"):
        try:
            origins.add(_parse_hub_daemon_url(f"{scheme}://{bind_host}:{daemon_port}"))
        except BootstrapConfigError:
            continue
    if daemon_url:
        try:
            origins.add(_parse_hub_daemon_url(daemon_url))
        except BootstrapConfigError:
            pass
    return origins


def _assert_disjoint_files_home(files_home: Path) -> None:
    forbidden = (
        get_gobby_home() / "personal",
        get_gobby_home() / "projects",
    )
    candidate = files_home
    for other in forbidden:
        if _paths_overlap(candidate, other):
            raise BootstrapConfigError(
                "files_home must be disjoint from $GOBBY_HOME/personal, $GOBBY_HOME/projects"
            )


def _paths_overlap(left: Path, right: Path) -> bool:
    try:
        left_resolved = left.resolve()
    except OSError:
        left_resolved = left
    try:
        right_resolved = right.resolve()
    except OSError:
        right_resolved = right
    return (
        left_resolved == right_resolved
        or left_resolved in right_resolved.parents
        or right_resolved in left_resolved.parents
    )


def _has_configured_value(data: dict[str, Any], key: str) -> bool:
    if key not in data:
        return False
    value = data[key]
    if value is None:
        return False
    return not (isinstance(value, str) and not value.strip())


def _parse_datastore_mode(value: object) -> DatastoreMode:
    if value in ("local", "remote"):
        return cast(DatastoreMode, value)
    raise BootstrapConfigError("datastore_mode must be one of: local, remote")


def _validate_managed_database_url(
    database_url: str,
    datastore_mode: DatastoreMode,
) -> None:
    parsed = urlparse(database_url)
    if parsed.scheme not in {"postgres", "postgresql"}:
        raise BootstrapConfigError("database_url must use postgresql://")
    hostname = parsed.hostname
    if datastore_mode == "remote" and (
        not hostname or not parsed.username or parsed.password is None
    ):
        raise BootstrapConfigError(
            "remote database_url must include a hostname, username, and password"
        )
    if hostname and hostname.lower() == "localhost":
        is_loopback = True
    else:
        try:
            is_loopback = bool(hostname and ipaddress.ip_address(hostname).is_loopback)
        except ValueError:
            is_loopback = False
    if datastore_mode == "remote":
        if is_loopback:
            raise BootstrapConfigError(
                "remote database_url must target the hub; use datastore_mode: local "
                "for localhost or loopback PostgreSQL"
            )
        return
    if not is_loopback:
        raise BootstrapConfigError(
            "database_url must target local Docker-managed PostgreSQL "
            "(localhost or a loopback address)"
        )


def _parse_postgres_pool(value: object) -> PostgresPoolConfig:
    try:
        return postgres_pool_config_from_mapping(value)
    except ValueError as exc:
        raise BootstrapConfigError(str(exc)) from exc


def _parse_int(value: object, field_name: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise BootstrapConfigError(f"{field_name} must be an integer")
    return value


def _parse_str(value: object, field_name: str) -> str:
    if not isinstance(value, str):
        raise BootstrapConfigError(f"{field_name} must be a string")
    return value


def _parse_optional_str(value: object, field_name: str) -> str | None:
    """Strip Python whitespace, including U+001C..U+001F; blank means absent."""
    text = _parse_optional_raw_str(value, field_name)
    return text.strip() if text is not None else None


def _parse_optional_raw_str(value: object, field_name: str) -> str | None:
    if value is None:
        return None
    text = _parse_str(value, field_name)
    return text if text.strip() else None


def _parse_optional_daemon_url(value: object) -> str | None:
    return _parse_optional_str(value, "daemon_url")


def _validate_bootstrap_file_permissions(path: Path) -> None:
    try:
        mode = path.stat().st_mode
    except OSError as exc:
        raise BootstrapConfigError(f"cannot stat bootstrap.yaml: {exc}") from exc
    _validate_bootstrap_file_mode(mode)


def _validate_bootstrap_file_mode(mode: int, *, mask: int = 0o777) -> None:
    if os.name == "nt":
        return
    bits = mode & mask
    if bits != 0o600:
        raise BootstrapConfigError(
            f"bootstrap.yaml permissions must be 0600 (owner read/write only): file has {bits:#04o}"
        )
