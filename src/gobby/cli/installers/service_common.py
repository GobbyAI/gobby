"""
Shared helpers for OS-level service installation.

This module owns template rendering and install-context resolution used by
the launchd, systemd, and Windows service backends.
"""

import json
import os
import re
import shlex
import shutil
import subprocess  # nosec B404 # subprocess needed for installer setup commands
import sys
from pathlib import Path
from typing import Any

import psycopg
from jinja2 import Environment, FileSystemLoader
from psycopg_pool import PoolTimeout

from gobby.config.bootstrap import BootstrapConfigError
from gobby.config.logging import RUNTIME_LOG_FILENAME, resolved_log_path
from gobby.paths import get_gobby_home, get_package_root
from gobby.storage.config_repository import ConfigRepositoryError
from gobby.utils.native_bin import resolve_native_bin_or_default

# Template directory
_TEMPLATES_DIR = Path(__file__).resolve().parents[2] / "install" / "shared" / "services"
_XML_TEMPLATE_SUFFIXES = (".plist.j2", ".xml.j2")
_TEMPLATE_OPTIONS: dict[str, Any] = {
    "loader": FileSystemLoader(str(_TEMPLATES_DIR)),
    "trim_blocks": True,
    "lstrip_blocks": True,
    "keep_trailing_newline": True,
}
# Launcher templates are plaintext and must not receive markup escaping.
_TEXT_TEMPLATE_ENV = Environment(  # nosec B701
    autoescape=False,
    **_TEMPLATE_OPTIONS,
)
_XML_TEMPLATE_ENV = Environment(autoescape=True, **_TEMPLATE_OPTIONS)

# Service identifiers
LAUNCHD_LABEL = "com.gobby.daemon"
LAUNCHD_PLIST_NAME = f"{LAUNCHD_LABEL}.plist"
SYSTEMD_UNIT_NAME = "gobby-daemon.service"
_LAUNCH_ENV_NAMES = frozenset(
    {
        "GOBBY_SERVICE_LAUNCH",
        "GOBBY_SERVICE_NONCE",
        "GOBBY_BACKEND_COMMAND",
        "GOBBY_PACKAGE_WEB_DIR",
    }
)
_LAUNCH_ENV_PATTERN = "|".join(sorted(_LAUNCH_ENV_NAMES))
_SYSTEMD_ENVIRONMENT_LINE = re.compile(r"^Environment=(.*)$", re.MULTILINE)
_PLIST_ENV_KEY = re.compile(rf"<key>({_LAUNCH_ENV_PATTERN})</key>")
_CMD_SET_ASSIGNMENT = re.compile(rf'(?im)^set\s+"?({_LAUNCH_ENV_PATTERN})=')


def _systemd_environment_keys(payload: str) -> set[str]:
    try:
        tokens = shlex.split(payload, posix=True)
    except ValueError:
        tokens = payload.split()
    keys: set[str] = set()
    for token in tokens:
        name, sep, _value = token.partition("=")
        if sep and name in _LAUNCH_ENV_NAMES:
            keys.add(name)
    return keys


def service_unit_has_launch_env(text: str) -> bool:
    """Return whether a service unit assigns the commanded-start env vars."""
    assigned = set(_PLIST_ENV_KEY.findall(text))
    assigned.update(_CMD_SET_ASSIGNMENT.findall(text))
    for match in _SYSTEMD_ENVIRONMENT_LINE.finditer(text):
        assigned.update(_systemd_environment_keys(match.group(1)))
    return _LAUNCH_ENV_NAMES <= assigned


def _render_template(template_name: str, **context: Any) -> str:
    """Render a Jinja2 template from the services directory."""
    env = (
        _XML_TEMPLATE_ENV if template_name.endswith(_XML_TEMPLATE_SUFFIXES) else _TEXT_TEMPLATE_ENV
    )
    env.filters["systemd_quote"] = _systemd_quote
    env.filters["cmd_env"] = _cmd_env
    template = env.get_template(template_name)
    context["package_web_dir"] = str(get_package_root() / "ui" / "web")
    return template.render(**context)


def _systemd_quote(value: str) -> str:
    return '"' + value.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%") + '"'


def _native_launch_context(exe: Path, verbose: bool) -> dict[str, str]:
    command = [str(exe), "-m", "gobby.runner"]
    if verbose:
        command.append("--verbose")
    return {
        "gdaemon_executable": resolve_native_bin_or_default("gdaemon"),
        "backend_command": json.dumps(command),
    }


def _cmd_env(value: str) -> str:
    """Escape an unquoted SET value, including JSON's embedded quotes."""
    return "".join(
        "%%" if char == "%" else f"^{char}" if char in '^&|<>()"' else char for char in value
    )


def _is_dev_mode() -> bool:
    """Check if running from a development install (source checkout with .venv).

    Returns True if:
    1. sys.executable is inside a gobby project directory, OR
    2. CWD is a gobby project directory with a .venv (covers globally
       installed CLI being run from the source checkout)

    Note: Uses has_gobby_pyproject (weaker check) rather than is_dev_mode()
    because service installation needs to work before the source tree is
    fully built (e.g., fresh checkout before first build).
    """
    from gobby.utils.dev import has_gobby_pyproject

    # Strategy 1: Check if sys.executable is inside a gobby project
    exe = Path(sys.executable).resolve()
    for parent in exe.parents:
        if has_gobby_pyproject(parent):
            return True
        if (parent / "pyproject.toml").exists():
            break  # Only check the first pyproject.toml we find

    # Strategy 2: Check if CWD is a gobby project with a .venv
    return _find_project_from_cwd() is not None


def _venv_python(project_root: Path) -> Path:
    """Return the venv python path, platform-aware."""
    if sys.platform == "win32":
        return project_root / ".venv" / "Scripts" / "python.exe"
    return project_root / ".venv" / "bin" / "python3"


def _find_project_from_cwd() -> Path | None:
    """Find a gobby project root from CWD (or parents).

    Returns the project root if CWD is inside a gobby source checkout
    that has a .venv with a python3 executable. Returns None otherwise.

    Note: Uses has_gobby_pyproject (weaker check) rather than
    is_gobby_project() because service installation needs to work even
    when src/gobby/install/shared/ doesn't exist yet.
    """
    from gobby.utils.dev import has_gobby_pyproject

    cwd = Path.cwd().resolve()
    for directory in [cwd, *cwd.parents]:
        venv_python = _venv_python(directory)
        if (directory / "pyproject.toml").exists() and venv_python.exists():
            if has_gobby_pyproject(directory):
                return directory
            break
    return None


def _runtime_log_file(gobby_home_path: Path) -> str:
    """Honor the configured logs directory; fall back when the hub is unreachable."""
    from gobby.cli.runtime import get_cli_runtime

    try:
        logging_settings = get_cli_runtime().require_config(apply_migrations=False).logging
    except (BootstrapConfigError, ConfigRepositoryError, psycopg.OperationalError, PoolTimeout):
        return str(gobby_home_path / "logs" / RUNTIME_LOG_FILENAME)
    except RuntimeError as exc:
        if "CLI runtime is unavailable" not in str(exc):
            raise
        return str(gobby_home_path / "logs" / RUNTIME_LOG_FILENAME)
    return str(resolved_log_path(logging_settings, RUNTIME_LOG_FILENAME))


def _resolve_install_context(*, verbose: bool = False) -> dict[str, str | bool]:
    """Resolve the execution context for service file generation.

    Returns dict with: python_executable, working_directory, mode,
    home_dir, path_env, runtime_log_file, gobby_home, verbose.
    """
    exe = Path(sys.executable).resolve()
    home_dir = str(Path.home())
    gobby_home_path = get_gobby_home()
    runtime_log_file = _runtime_log_file(gobby_home_path)
    gobby_home = str(gobby_home_path)

    if _is_dev_mode():
        # Dev mode: use the project .venv python, not the global one.
        # First check if sys.executable is already inside the project,
        # otherwise fall back to CWD-based detection.
        project_root = _find_project_root(exe)
        dev_exe = exe

        cwd_project = _find_project_from_cwd()
        if cwd_project and project_root == Path.home():
            # sys.executable is NOT in the project (global install),
            # but CWD IS the project — use the project's .venv python
            project_root = cwd_project
            dev_exe = _venv_python(cwd_project)

        return {
            **_native_launch_context(dev_exe, verbose),
            "python_executable": str(dev_exe),
            "working_directory": str(project_root),
            "mode": "dev",
            "home_dir": home_dir,
            "path_env": _build_path(dev_exe),
            "runtime_log_file": runtime_log_file,
            "gobby_home": gobby_home,
            "verbose": verbose,
        }

    # Installed mode: working directory is $HOME
    return {
        **_native_launch_context(exe, verbose),
        "python_executable": str(exe),
        "working_directory": home_dir,
        "mode": "installed",
        "home_dir": home_dir,
        "path_env": _build_path(exe),
        "runtime_log_file": runtime_log_file,
        "gobby_home": gobby_home,
        "verbose": verbose,
    }


def _find_project_root(exe: Path) -> Path:
    """Find the project root directory from the executable path."""
    for parent in exe.parents:
        if (parent / "pyproject.toml").exists():
            return parent
    return Path.home()


def _build_path(exe: Path) -> str:
    """Build a PATH that includes the executable's bin directory."""
    sep = os.pathsep
    exe_dir = str(exe.parent)
    if sys.platform == "win32":
        default_path = os.path.expandvars(r"%SystemRoot%\system32;%SystemRoot%")
    else:
        default_path = "/usr/bin:/bin:/usr/sbin:/sbin"
    system_path = os.environ.get("PATH", default_path)
    # Ensure exe dir is first so the right python/gobby is found
    parts = [exe_dir] + [p for p in system_path.split(sep) if p != exe_dir]
    return sep.join(parts)


def _ensure_cli_on_path(project_root: str) -> dict[str, Any]:
    """Ensure the gobby CLI is globally available via ``uv tool install -e``.

    Only needed in dev mode where the CLI isn't installed system-wide.
    Non-fatal — returns a status dict, never raises.
    """
    if shutil.which("gobby"):
        return {"cli_installed": False, "cli_note": "gobby already on PATH"}

    uv = shutil.which("uv")
    if not uv:
        return {"cli_installed": False, "cli_note": "uv not found — install manually"}

    try:
        result = subprocess.run(  # nosec B603 # resolved uv executable, no shell
            [uv, "tool", "install", "-e", project_root],
            capture_output=True,
            text=True,
            timeout=120,
        )
        if result.returncode == 0:
            return {"cli_installed": True, "cli_note": "installed via uv tool install -e"}
        return {
            "cli_installed": False,
            "cli_note": f"uv tool install failed: {result.stderr or result.stdout}",
        }
    except (subprocess.TimeoutExpired, OSError) as e:
        return {"cli_installed": False, "cli_note": f"uv tool install failed: {e}"}
