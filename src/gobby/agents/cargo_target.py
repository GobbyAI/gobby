"""Checkout-specific Cargo build directories.

Each checkout builds into a deterministic directory below the agent build root
(``~/.gobby/cache`` unless ``agent_build.build_root`` names another canonical
directory): ``<build root>/cargo-target-v2/<project_id>/``. The checkout path
participates in the cache key, so a main checkout, worktree, and clone never
exchange build artifacts. Interactive shells reach the directory through a
``target`` symlink and build with the operator's own Cargo home. Unsandboxed
spawned agents build with Gobby's shared ``CARGO_HOME``, and fingerprints embed
that home's registry source paths, so they receive a sibling ``<checkout>-agent``
directory as ``CARGO_TARGET_DIR`` instead of the operator's target. Sandboxed runs
build with their own Cargo home into ``<build root>/sandbox/cargo-target``, which
no unsandboxed build reads. Checkout cleanup removes all three targets, and
artifact readers resolve the release directory through ``cargo_release_dir`` so
they follow whichever target a build used.

The link is added to the repository's local exclude file because the conventional
``target/`` ignore pattern matches directories and leaves a symlink untracked.
Existing real directories and foreign symlinks are preserved. A ``target`` link
that Gobby wrote under an earlier build root is re-pointed; nothing else is moved.
"""

from __future__ import annotations

import hashlib
import logging
import os
import re
import shutil
import stat
import uuid
from collections.abc import Mapping
from contextlib import ExitStack
from pathlib import Path

from gobby.agents.build_root import agent_build_root

logger = logging.getLogger(__name__)

_UNSAFE_CHARS = re.compile(r"[^a-zA-Z0-9_-]")

# `.gitignore` conventionally carries `target/`, which matches directories only,
# so the symlink Gobby creates would show up as untracked in every checkout.
# The pattern is anchored at the working-tree root and lives in the repository's
# local exclude file, which every linked worktree of that repository shares.
_TARGET_EXCLUDE_PATTERN = "/target"
_PATH_HASH_LENGTH = 16
_PROJECT_COMPONENT_LENGTH = 80
_CHECKOUT_COMPONENT_LENGTH = 64
# Written inside each operator target Gobby creates, naming the checkout it belongs to.
_CHECKOUT_MARKER = ".gobby-checkout"


def _safe_component(value: str, *, limit: int, fallback: str) -> str:
    return _UNSAFE_CHARS.sub("-", value).strip("-")[:limit] or fallback


def _project_cache_root(project_id: str) -> Path:
    safe_id = _safe_component(
        project_id,
        limit=_PROJECT_COMPONENT_LENGTH,
        fallback="unknown-project",
    )
    return agent_build_root() / "cargo-target-v2" / safe_id


def checkout_component(checkout: Path) -> str:
    canonical = checkout.expanduser().resolve(strict=False)
    safe_name = _safe_component(
        canonical.name,
        limit=_CHECKOUT_COMPONENT_LENGTH,
        fallback="checkout",
    )
    path_hash = hashlib.sha256(os.fsencode(canonical)).hexdigest()[:_PATH_HASH_LENGTH]
    return f"{safe_name}-{path_hash}"


def checkout_cargo_target_dir(checkout: Path, project_id: str) -> Path:
    """Return the deterministic Cargo target directory for one checkout."""
    return _project_cache_root(project_id) / checkout_component(checkout)


def _sandbox_target_root() -> Path:
    return agent_build_root() / "sandbox" / "cargo-target"


def sandbox_checkout_cargo_target_dir(checkout: Path) -> Path:
    """Return the Cargo target that sandboxed runs in one checkout build into.

    Sandboxed runs build with their own ``CARGO_HOME``, and fingerprints embed
    that home's registry source paths, so sharing the checkout's target with
    unsandboxed builds would rebuild every dependency on each alternation. Keyed
    by checkout path alone: a run knows its workspace but not always its project.
    """
    return _sandbox_target_root() / checkout_component(checkout)


def agent_checkout_cargo_target_dir(checkout: Path, project_id: str) -> Path:
    """Return the Cargo target that unsandboxed agents in one checkout build into.

    Agents build with Gobby's shared ``CARGO_HOME`` while the operator's shell
    keeps its own, and a target shared between two homes rebuilds every
    dependency on each alternation (#23198). The suffix cannot collide with a
    checkout component, which always ends in a hexadecimal path hash.
    """
    return _project_cache_root(project_id) / f"{checkout_component(checkout)}-agent"


def ensure_agent_cargo_target_dir(checkout: Path, project_id: str) -> str:
    """Create one checkout's unsandboxed-agent Cargo target and return its path."""
    target_dir = agent_checkout_cargo_target_dir(checkout, project_id)
    target_dir.mkdir(parents=True, exist_ok=True)
    return str(target_dir)


def cargo_release_dir(
    workspace: Path,
    *,
    cwd: Path | None = None,
    env: Mapping[str, str] | None = None,
) -> Path:
    """Return the release directory a Cargo build of ``workspace`` wrote into.

    Cargo honours ``CARGO_TARGET_DIR`` relative to the directory it ran in, and
    otherwise builds into the workspace's ``target`` entry.
    """
    values = os.environ if env is None else env
    configured = values.get("CARGO_TARGET_DIR", "").strip()
    build_configured = values.get("CARGO_BUILD_TARGET_DIR", "").strip()
    # The sandbox's Cargo launcher routes reviewed checkouts beneath the seat's
    # writable target. Artifact readers must follow the same route after a build.
    sandbox_target = values.get("GOBBY_SANDBOX_CARGO_TARGET")
    sandbox_workspace = values.get("GOBBY_SANDBOX_CARGO_WORKSPACE")
    if (
        sandbox_target
        and sandbox_workspace
        and configured in ("", sandbox_target)
        and build_configured in ("", sandbox_target)
    ):
        checkout = workspace.resolve()
        checkout = next(
            (parent for parent in (checkout, *checkout.parents) if (parent / ".git").exists()),
            checkout,
        )
        target = Path(sandbox_target)
        if str(checkout) != sandbox_workspace:
            path_hash = hashlib.sha256(os.fsencode(checkout)).hexdigest()
            target = target / "reviewed-checkouts" / path_hash
        return target / "release"
    configured = configured or build_configured
    target = (cwd or Path.cwd()) / configured if configured else workspace / "target"
    return target / "release"


def cleanup_checkout_cargo_target_dir(checkout: Path, project_id: str) -> str | None:
    """Remove one checkout's Gobby-owned targets, returning an error message on failure."""
    errors = [
        error
        for error in (
            _remove_target_dir(
                _project_cache_root(project_id), checkout_cargo_target_dir(checkout, project_id)
            ),
            _remove_target_dir(
                _project_cache_root(project_id),
                agent_checkout_cargo_target_dir(checkout, project_id),
            ),
            _remove_target_dir(_sandbox_target_root(), sandbox_checkout_cargo_target_dir(checkout)),
        )
        if error is not None
    ]
    # Both project-cache targets report the same refusal for a symlinked root.
    return "; ".join(dict.fromkeys(errors)) or None


def _remove_target_dir(cache_root: Path, target_dir: Path) -> str | None:
    build_root = agent_build_root()
    if (
        target_dir.parent != cache_root
        or cache_root == build_root
        or not cache_root.is_relative_to(build_root)
    ):
        return f"Refusing to remove unguarded Cargo target path: {target_dir}"
    if cache_root.is_symlink():
        return f"Refusing to remove Cargo target below symlinked project cache: {cache_root}"
    try:
        if target_dir.is_symlink():
            return f"Refusing to remove symlinked Cargo target path: {target_dir}"
        flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
        with ExitStack() as opened:
            parent_fd = os.open(build_root, flags)
            opened.callback(os.close, parent_fd)
            for part in cache_root.relative_to(build_root).parts:
                parent_fd = os.open(part, flags, dir_fd=parent_fd)
                opened.callback(os.close, parent_fd)
            try:
                shutil.rmtree(target_dir.name, dir_fd=parent_fd)
            except PermissionError:
                # Unlinking files needs write access to their directories only.
                for _, _, _, directory_fd in os.fwalk(
                    target_dir.name, dir_fd=parent_fd, follow_symlinks=False
                ):
                    mode = stat.S_IMODE(os.fstat(directory_fd).st_mode)
                    if not mode & stat.S_IWUSR:
                        os.fchmod(directory_fd, mode | stat.S_IWUSR)
                shutil.rmtree(target_dir.name, dir_fd=parent_fd)
    except FileNotFoundError:
        return None
    except OSError as exc:
        logger.warning("Failed to remove Cargo target %s", target_dir, exc_info=True)
        return str(exc)
    return None


def _replace_target_symlink(target: Path, destination: Path) -> None:
    temporary = target.with_name(f".{target.name}.gobby-{uuid.uuid4().hex}")
    try:
        os.symlink(destination, temporary, target_is_directory=True)
        os.replace(temporary, target)
    finally:
        temporary.unlink(missing_ok=True)


def _canonical_checkout(checkout: Path) -> str:
    return str(checkout.expanduser().resolve(strict=False))


def _claim_target_dir(directory: Path, checkout: Path) -> None:
    """Create a checkout's target directory and record that Gobby created it.

    The marker is what proves ownership later: a directory's name cannot, because a
    hand-made link can copy the layout Gobby uses.
    """
    directory.mkdir(parents=True, exist_ok=True)
    marker = directory / _CHECKOUT_MARKER
    if not marker.exists():
        marker.write_text(_canonical_checkout(checkout), encoding="utf-8")


def _is_gobby_checkout_target(destination: Path, checkout: Path) -> bool:
    """True when a link names a target Gobby created for this checkout, under any root.

    The root may differ from the configured one, so a target left under an earlier build
    root is re-pointed. The marker inside the target names the checkout it was created
    for; a link to a directory without a matching marker is foreign and never claimed.
    """
    try:
        owner = (destination / _CHECKOUT_MARKER).read_text(encoding="utf-8")
    except OSError:
        return False
    return owner == _canonical_checkout(checkout)


def link_checkout_cargo_target(checkout: Path, project_id: str) -> bool:
    """Point ``<checkout>/target`` at its checkout-specific Cargo target.

    Returns True when the link exists afterwards. A checkout without a
    ``Cargo.toml`` is left alone, as is any existing ``target`` entry that is
    neither the desired link nor one Gobby wrote under an earlier build root.
    Nothing raises.
    """
    if not (checkout / "Cargo.toml").is_file():
        return False
    target = checkout / "target"
    try:
        desired = checkout_cargo_target_dir(checkout, project_id)
        if target.is_symlink():
            destination = os.readlink(target)
            if destination == str(desired):
                _claim_target_dir(desired, checkout)
            elif _is_gobby_checkout_target(Path(destination), checkout):
                _claim_target_dir(desired, checkout)
                _replace_target_symlink(target, desired)
            else:
                logger.debug("Leaving foreign target symlink at %s", target)
                return False
        elif target.exists():
            logger.debug("Leaving existing target directory at %s", target)
            return False
        else:
            _claim_target_dir(desired, checkout)
            _replace_target_symlink(target, desired)
    except (OSError, ValueError):
        logger.warning("Failed to link Cargo target for %s", checkout, exc_info=True)
        return False
    exclude_checkout_target(checkout)
    return True


def exclude_checkout_target(checkout: Path) -> bool:
    """Add the checkout-target link to the repository's local exclude file.

    Returns True when the pattern is present afterwards. A checkout that is not
    a work tree is left alone, and no failure propagates.
    """
    common_dir = _git_common_dir(checkout)
    if common_dir is None or not common_dir.is_dir():
        return False
    exclude_path = common_dir / "info" / "exclude"
    try:
        existing = exclude_path.read_text(encoding="utf-8") if exclude_path.is_file() else ""
        if _TARGET_EXCLUDE_PATTERN in {line.strip() for line in existing.splitlines()}:
            return True
        exclude_path.parent.mkdir(parents=True, exist_ok=True)
        separator = "" if not existing or existing.endswith("\n") else "\n"
        exclude_path.write_text(
            f"{existing}{separator}{_TARGET_EXCLUDE_PATTERN}\n", encoding="utf-8"
        )
    except OSError:
        logger.warning("Failed to exclude the checkout target link in %s", checkout, exc_info=True)
        return False
    return True


def _git_common_dir(checkout: Path) -> Path | None:
    """Resolve the repository directory shared by a checkout and its worktrees.

    Reads the documented repository layout rather than spawning git: the daemon
    calls this on session activation and worktree setup, where a subprocess per
    call is unnecessary for this deterministic cache routing.
    """
    git_path = checkout / ".git"
    if git_path.is_dir():
        return git_path
    if not git_path.is_file():
        return None
    try:
        pointer = git_path.read_text(encoding="utf-8").strip()
    except OSError:
        return None
    if not pointer.startswith("gitdir:"):
        return None
    git_dir = _resolve_against(checkout, pointer.removeprefix("gitdir:").strip())
    if git_dir is None:
        return None
    common_pointer = git_dir / "commondir"
    if not common_pointer.is_file():
        return git_dir
    try:
        return _resolve_against(git_dir, common_pointer.read_text(encoding="utf-8").strip())
    except OSError:
        return git_dir


def _resolve_against(base: Path, raw_path: str) -> Path | None:
    if not raw_path:
        return None
    candidate = Path(raw_path)
    if candidate.is_absolute():
        return candidate
    return (base / candidate).resolve()
