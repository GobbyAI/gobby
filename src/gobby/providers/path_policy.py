"""Provider-aware path policy for structured plan-mode scratch writes."""

from __future__ import annotations

import os
import tempfile
from collections.abc import Mapping
from pathlib import Path

from gobby.providers.registry import provider_metadata

_DEFAULT_POSIX_TMP_ROOT = Path("/tmp") if os.name == "posix" else None


def _resolve_path(path: Path) -> Path | None:
    try:
        return path.resolve(strict=False)
    except (OSError, RuntimeError):
        return None


def _resolve_candidate(path: str, home_root: Path) -> Path | None:
    value = path.strip()
    if not value:
        return None

    if value == "~":
        candidate = home_root
    elif value.startswith("~/") or (os.sep == "\\" and value.startswith("~\\")):
        candidate = home_root / value[2:]
    elif value.startswith("~"):
        return None
    else:
        candidate = Path(value)
        if not candidate.is_absolute():
            return None

    return _resolve_path(candidate)


def _provider_user_directory(provider: str | None) -> str | None:
    if not isinstance(provider, str):
        return None
    normalized = provider.strip().lower()
    if not normalized:
        return None
    return next(
        (
            metadata.user_directory
            for metadata in provider_metadata()
            if metadata.provider == normalized
        ),
        None,
    )


def _provider_user_directories() -> tuple[str, ...]:
    return tuple(dict.fromkeys(metadata.user_directory for metadata in provider_metadata()))


def _local_provider_roots(home: Path) -> dict[str, Path] | None:
    roots: dict[str, Path] = {}
    for user_directory in _provider_user_directories():
        root = _resolve_path(home / user_directory)
        if root is None:
            return None
        roots[user_directory] = root
    return roots


def _given_provider_roots(
    provider_roots: Mapping[str, str | Path] | None,
) -> dict[str, Path] | None:
    if provider_roots is None:
        return None
    roots: dict[str, Path] = {}
    for user_directory in _provider_user_directories():
        value = provider_roots.get(user_directory)
        if value is None or not Path(value).is_absolute():
            return None
        roots[user_directory] = Path(value)
    return roots


def _as_resolved(path: Path) -> Path | None:
    return path


# One listed plan file as path parts below its provider's directory. ``*`` and
# ``{conversation}`` stand for any one name, a last part ``*.md`` for any Markdown file.
PlanFile = tuple[str, ...]


def _plan_file(entry: object, directory: str) -> PlanFile | None:
    prefix = f"~/{directory}/"
    if not isinstance(entry, str) or not entry.startswith(prefix):
        return None
    *folders, file = entry.removeprefix(prefix).split("/")
    # A provider reads its settings and hooks from other files, so no entry names them.
    if not file.endswith(".md"):
        return None
    names = [part for part in folders if part not in ("*", "{conversation}")]
    if file != "*.md":
        names.append(file.removesuffix(".md"))
    if any(name in ("", ".", "..") or set(name) & set("*?[]{}\\\0") for name in names):
        return None
    return (*folders, file)


def listed_plan_files(plan_files: object, provider: str | None) -> tuple[PlanFile, ...] | None:
    """Return the active provider's entries of a rule's plan file list.

    One bad entry, for any provider, makes the whole list bad (``None``), so that a typing
    error is noticed.
    """
    if not isinstance(plan_files, Mapping):
        return None
    active = _provider_user_directory(provider)
    own: tuple[PlanFile, ...] = ()
    for name, entries in plan_files.items():
        directory = _provider_user_directory(name)
        if directory is None or not isinstance(entries, list | tuple):
            return None
        parsed = [_plan_file(entry, directory) for entry in entries]
        files = tuple(file for file in parsed if file is not None)
        if len(files) != len(parsed):
            return None
        if directory == active:
            own = files
    return own


def _is_listed(parts: tuple[str, ...], plan_file: PlanFile) -> bool:
    return len(parts) == len(plan_file) and all(
        part in ("*", "{conversation}")
        or part == name
        or (part == "*.md" and name.endswith(".md") and name != ".md")
        for part, name in zip(plan_file, parts, strict=True)
    )


def is_plan_scratch_path(
    path: str,
    provider: str | None,
    *,
    home_root: str | Path | None = None,
    temp_root: str | Path | None = None,
    posix_tmp_root: str | Path | None = _DEFAULT_POSIX_TMP_ROOT,
    provider_roots: Mapping[str, str | Path] | None = None,
    resolved: bool = False,
    plan_files: tuple[PlanFile, ...] | None = None,
) -> bool:
    """Return whether *path* is an approved plan-mode scratch location.

    Accepted locations are the active provider's canonical user directory,
    or only its ``plan_files`` when given,
    the OS temporary directory, and resolved ``/tmp`` on POSIX. Relative
    project paths and paths that escape an approved root through symlinks or
    traversal fail closed.

    With ``resolved``, *path*, every root, and every provider root were already
    resolved on one filesystem, the node's. They are compared as given and no
    local path is read, so a local symlink cannot change the answer.
    ``home_root``, ``temp_root``, and a ``provider_roots`` mapping covering every
    provider user directory are then required.
    """
    user_directory = _provider_user_directory(provider)
    if not isinstance(path, str) or user_directory is None:
        return False
    if resolved and (home_root is None or temp_root is None):
        return False

    resolve_path = _as_resolved if resolved else _resolve_path
    resolved_home = resolve_path(Path.home() if home_root is None else Path(home_root))
    if resolved_home is None:
        return False
    if resolved:
        candidate = Path(path) if Path(path).is_absolute() else None
    else:
        candidate = _resolve_candidate(path, resolved_home)
    if candidate is None:
        return False

    known_roots = (
        _given_provider_roots(provider_roots) if resolved else _local_provider_roots(resolved_home)
    )
    if known_roots is None:
        return False
    provider_root = known_roots.get(user_directory)
    if provider_root is None or not provider_root.is_relative_to(resolved_home):
        return False

    # Provider directories take precedence over the general temp allowance, inside
    # HOME or not. An isolated test HOME may itself live under the OS temp directory,
    # and an inactive provider directory may be a symlink into temp; neither may
    # become writable merely because it is also beneath that broader root.
    for known_root in known_roots.values():
        if candidate == known_root or candidate.is_relative_to(known_root):
            if known_root != provider_root or plan_files is None:
                return known_root == provider_root
            below = candidate.relative_to(known_root).parts
            return any(_is_listed(below, plan_file) for plan_file in plan_files)

    roots: list[Path] = []
    configured_temp = Path(tempfile.gettempdir()) if temp_root is None else Path(temp_root)
    resolved_temp = resolve_path(configured_temp)
    if resolved_temp is not None:
        roots.append(resolved_temp)

    if posix_tmp_root is not None:
        resolved_posix_tmp = resolve_path(Path(posix_tmp_root))
        if resolved_posix_tmp is not None:
            roots.append(resolved_posix_tmp)

    return any(candidate == root or candidate.is_relative_to(root) for root in roots)


def _project_relative_path(path: str, project_root: str | Path | None) -> Path | None:
    """The resolved `path` relative to the project root, or None when it lies outside."""
    if not isinstance(path, str) or not path.strip() or project_root is None:
        return None

    resolved_project = _resolve_path(Path(project_root).expanduser())
    if resolved_project is None:
        return None

    candidate = Path(path.strip()).expanduser()
    if not candidate.is_absolute():
        candidate = resolved_project / candidate
    resolved_candidate = _resolve_path(candidate)
    if resolved_candidate is None:
        return None

    try:
        return resolved_candidate.relative_to(resolved_project)
    except ValueError:
        return None


def is_project_plan_artifact_path(
    path: str,
    project_root: str | Path | None,
    *,
    include_coverage: bool = False,
) -> bool:
    """Recognize project Markdown plans and optionally their coverage artifacts."""
    relative = _project_relative_path(path, project_root)
    if relative is None:
        return False

    return (
        len(relative.parts) >= 3
        and relative.parts[:2] == (".gobby", "plans")
        and (
            relative.suffix == ".md"
            or (include_coverage and len(relative.parts) >= 4 and relative.parts[2] == "coverage")
        )
    )
