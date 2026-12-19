"""gclient installer implementations used by install_setup compatibility wrappers."""

from __future__ import annotations

import json
from collections.abc import Callable
from pathlib import Path
from typing import Any
from urllib.error import URLError
from urllib.request import Request

from gobby.agents.cargo_target import cargo_release_dir
from gobby.cli.install_setup_versions import managed_version_satisfies_pin
from gobby.config.codesign import UNRESOLVED, IdentityChoice
from gobby.install.bin_freshness_locks import try_acquire_native_bin_lock
from gobby.install.bin_freshness_models import compare_versions
from gobby.install.bin_freshness_promotion import (
    BinaryStampsNotSettledError,
    clear_source_hash,
    file_sha256,
    install_staged_cargo_binary,
    stage_and_promote_binary_file,
    workspace_binary_is_current,
    write_source_hash,
)
from gobby.install.bin_generations import promotion_guard
from gobby.install.bin_release_identity import BinaryReleaseVersionError
from gobby.install.bin_set_coherence import BinarySetCoherenceError, _codesign_workspace_binary
from gobby.install.version_pins import MANAGED_BIN_VERSION_PINS, is_published
from gobby.install.version_probe import probe_native_bin_version
from gobby.paths import get_gobby_home

from . import install_release
from .install_setup_gterm import ManagedBinaryReleaseMissing

_CRATE_PACKAGE = "gobby-client"
_CRATE_DIR = "gclient"
_WORKSPACE_BUILD_TIMEOUT_SECONDS = 1800


def get_latest_gclient_version(module: Any) -> str | None:
    """Query crates.io for latest gclient version."""
    try:
        req = Request(
            module._GCLIENT_CRATES_API,
            headers={"User-Agent": "gobby-installer/1.0"},
        )
        with install_release._urlopen_https(req, timeout=10) as resp:
            data = json.loads(resp.read())
        return str(data["crate"]["max_version"])
    except (URLError, json.JSONDecodeError, KeyError, OSError) as e:
        module.logger.debug("gclient: could not check latest version: %s", e)
        return None


def get_installed_gclient_version(module: Any, bin_dir: Path) -> str | None:
    """Read installed gclient version, preferring the binary over the stamp."""
    gclient_path = bin_dir / module._GCLIENT_BIN_NAME
    if gclient_path.exists():
        probed_version = probe_gclient_version(module, gclient_path)
        if probed_version:
            return probed_version

    stamp = bin_dir / module._GCLIENT_VERSION_STAMP
    try:
        return stamp.read_text().strip() if stamp.exists() else None
    except OSError:
        return None


def probe_gclient_version(module: Any, gclient_path: Path) -> str | None:
    """Probe gclient binary for a version string."""
    return probe_native_bin_version(
        gclient_path,
        runner=module.subprocess.run,
        logger=module.logger,
        label="gclient",
    )


def write_gclient_version_stamp(module: Any, bin_dir: Path, version: str) -> None:
    """Write gclient version stamp atomically."""
    stamp = str(bin_dir / module._GCLIENT_VERSION_STAMP)
    fd, tmp_path = module.tempfile.mkstemp(
        dir=str(bin_dir),
        prefix=".gclient-version-",
        suffix=".tmp",
    )
    try:
        with module.os.fdopen(fd, "w") as f:
            f.write(version + "\n")
            f.flush()
            module.os.fsync(f.fileno())
        module.os.replace(tmp_path, stamp)
    except Exception:
        if module.os.path.exists(tmp_path):
            module.os.unlink(tmp_path)
        raise


def install_gclient_from_github(
    module: Any,
    bin_dir: Path,
    target: str,
    version: str | None = None,
) -> bool:
    """Download and extract gclient from GitHub Releases."""
    return bool(
        install_release._download_release_binary(
            bin_dir,
            binary_name=module._GCLIENT_BIN_NAME,
            artifact_name="gclient",
            target=target,
            version=version,
            tag_prefix=module._GCLIENT_RELEASE_TAG_PREFIX,
            label="gclient",
        )
    )


def install_gclient_from_submodule(
    module: Any,
    bin_dir: Path,
    *,
    prepare_staged: Callable[[Path], None] | None = None,
    after_swap: Callable[[], None] | None = None,
) -> str | None:
    """Build gclient from the local Rust workspace when available (Zig-free).

    `prepare_staged` and `after_swap` follow the rules of promote_gclient_workspace_artifact.
    """
    if not module.shutil.which("cargo"):
        return None

    search = Path(__file__).resolve().parent
    for _ in range(10):
        manifest = search / "Cargo.toml"
        crate_manifest = search / "crates" / _CRATE_DIR / "Cargo.toml"
        if manifest.exists() and crate_manifest.exists():
            break
        search = search.parent
    else:
        module.logger.debug(
            "gclient workspace not found after searching %d parents from %s",
            10,
            Path(__file__).resolve().parent,
        )
        return None

    try:
        module.click.echo(
            "  Building gclient from local workspace (this may take several minutes)..."
        )
        result = module.subprocess.run(
            [
                "cargo",
                "build",
                "--release",
                "-p",
                _CRATE_PACKAGE,
                "--manifest-path",
                str(manifest),
            ],
            capture_output=True,
            text=True,
            timeout=_WORKSPACE_BUILD_TIMEOUT_SECONDS,
        )
        if result.returncode != 0:
            return None

        release_dir = cargo_release_dir(manifest.parent)
        src_bin = release_dir / module._GCLIENT_BIN_NAME
        if not src_bin.exists():
            return None
        return promote_gclient_workspace_artifact(
            module,
            src_bin,
            bin_dir,
            manifest.parent,
            prepare_staged=prepare_staged,
            after_swap=after_swap,
        )
    except (FileNotFoundError, module.subprocess.TimeoutExpired, OSError) as e:
        module.logger.warning("gclient: local workspace build failed: %s", e)
        return None


def promote_gclient_workspace_artifact(
    module: Any,
    src_bin: Path,
    bin_dir: Path,
    workspace_root: Path,
    *,
    prepare_staged: Callable[[Path], None] | None = None,
    after_swap: Callable[[], None] | None = None,
    identity: IdentityChoice = UNRESOLVED,
) -> str | None:
    """Promote a built gclient through a signed new inode; None when another update holds it.

    `prepare_staged` runs on the staged copy after codesigning, before the swap. `after_swap`
    runs under the store lock with the source-hash stamp, so it should only write sidecars.
    The copy is signed with `identity`, read from bootstrap.yaml at signing when unresolved.
    """
    dest = bin_dir / module._GCLIENT_BIN_NAME
    if workspace_binary_is_current(
        bin_dir, "gclient", src_bin, dest, workspace_root=workspace_root
    ):
        return "current"
    lock = try_acquire_native_bin_lock("gclient", bin_dir=bin_dir)
    if lock is None:
        module.logger.warning("gclient: native binary update is already in progress")
        return None
    digest = file_sha256(src_bin)

    def prepare(staged: Path) -> None:
        _codesign_workspace_binary(staged, identity)
        if prepare_staged is not None:
            prepare_staged(staged)

    def settle() -> None:
        write_source_hash(bin_dir, "gclient", digest)
        if after_swap is not None:
            after_swap()

    with lock:
        stage_and_promote_binary_file(
            src_bin,
            destination=dest,
            prepare_staged=prepare,
            workspace_root=workspace_root,
            after_swap=settle,
        )
    return "promoted"


def install_gclient_from_cargo_git(
    module: Any,
    bin_dir: Path,
    *,
    prepare_staged: Callable[[Path], None] | None = None,
    after_swap: Callable[[], None] | None = None,
) -> bool:
    """Install gclient from source via cargo install --git."""
    if not module.shutil.which("cargo"):
        return False
    try:
        module.click.echo("  Compiling gclient from source (this may take 30-60 seconds)...")
        return install_staged_cargo_binary(
            [
                "cargo",
                "install",
                "--git",
                "https://github.com/GobbyAI/gobby",
                "-p",
                _CRATE_PACKAGE,
                "--root",
                str(bin_dir.parent),
            ],
            binary_name=module._GCLIENT_BIN_NAME,
            bin_dir=bin_dir,
            run=module.subprocess.run,
            timeout=180,
            prepare_staged=prepare_staged,
            after_swap=after_swap,
        )
    except (FileNotFoundError, module.subprocess.TimeoutExpired) as e:
        module.logger.warning("gclient: cargo install --git failed: %s", e)
        return False


def install_gclient_from_cargo_binstall(
    module: Any,
    bin_dir: Path,
    version: str | None = None,
    *,
    prepare_staged: Callable[[Path], None] | None = None,
    after_swap: Callable[[], None] | None = None,
) -> bool:
    """Install gclient via cargo-binstall."""
    if not module.shutil.which("cargo-binstall"):
        return False
    try:
        crate = f"{_CRATE_PACKAGE}@{version}" if version else _CRATE_PACKAGE
        return install_staged_cargo_binary(
            [
                "cargo-binstall",
                crate,
                "--install-path",
                str(bin_dir),
                "--no-confirm",
                "--no-symlinks",
            ],
            binary_name=module._GCLIENT_BIN_NAME,
            bin_dir=bin_dir,
            run=module.subprocess.run,
            timeout=60,
            prepare_staged=prepare_staged,
            after_swap=after_swap,
        )
    except (FileNotFoundError, module.subprocess.TimeoutExpired) as e:
        module.logger.warning("gclient: cargo-binstall failed: %s", e)
        return False


def install_gclient_from_cargo_install(
    module: Any,
    bin_dir: Path,
    version: str | None = None,
    *,
    prepare_staged: Callable[[Path], None] | None = None,
    after_swap: Callable[[], None] | None = None,
) -> bool:
    """Compile and install gclient from source via cargo install."""
    if not module.shutil.which("cargo"):
        return False
    try:
        cmd = ["cargo", "install", _CRATE_PACKAGE, "--root", str(bin_dir.parent)]
        if version:
            cmd.extend(["--version", version])
        module.click.echo("  Compiling gclient from source (this may take 30-60 seconds)...")
        return install_staged_cargo_binary(
            cmd,
            binary_name=module._GCLIENT_BIN_NAME,
            bin_dir=bin_dir,
            run=module.subprocess.run,
            timeout=180,
            prepare_staged=prepare_staged,
            after_swap=after_swap,
        )
    except (FileNotFoundError, module.subprocess.TimeoutExpired) as e:
        module.logger.warning("gclient: cargo install failed: %s", e)
        return False


def install_gclient(module: Any, force: bool = False) -> dict[str, Any]:
    """Install or upgrade gclient with the gcode fallback chain (Zig-free)."""
    bin_dir = get_gobby_home() / "bin"
    gclient_path = bin_dir / module._GCLIENT_BIN_NAME

    os_name = module.sys.platform
    machine = module.platform.machine().lower()
    target = module._GCLIENT_TARGETS.get((os_name, machine))
    if target is None:
        module.logger.warning("gclient: unsupported platform %s/%s", os_name, machine)
        return {
            "installed": False,
            "skipped": True,
            "reason": f"unsupported platform {os_name}/{machine}",
        }

    installed_version = module._get_installed_gclient_version(bin_dir)
    pinned_version = MANAGED_BIN_VERSION_PINS["gclient"]
    published = is_published("gclient")
    if gclient_path.exists() and not force and published:
        if installed_version and managed_version_satisfies_pin("gclient", installed_version):
            # No swap on this path, so the stamp takes the store lock itself.
            with promotion_guard(bin_dir, []):
                module._write_gclient_version_stamp(bin_dir, installed_version)
            return {"installed": False, "skipped": True, "version": installed_version}

    target_version = pinned_version
    if published and compare_versions(installed_version, pinned_version) == 1:
        target_version = installed_version
    bin_dir.mkdir(parents=True, exist_ok=True)
    method = None
    settled: dict[str, str] = {}

    def prepare(staged: Path) -> None:
        settled["version"] = probe_gclient_version(module, staged) or target_version or "unknown"

    def settle() -> None:
        module._write_gclient_version_stamp(bin_dir, settled["version"])

    try:
        if not published:
            if force:
                clear_source_hash(bin_dir, "gclient")
            outcome = module._install_gclient_from_submodule(
                bin_dir, prepare_staged=prepare, after_swap=settle
            )
            if not outcome:
                if force or not gclient_path.exists():
                    raise ManagedBinaryReleaseMissing("gclient")
                local_version = installed_version or "unknown"
                with promotion_guard(bin_dir, []):
                    module._write_gclient_version_stamp(bin_dir, local_version)
                return {
                    "installed": False,
                    "skipped": True,
                    "version": local_version,
                    "method": "local",
                    "reason": "unverified: local build unavailable",
                }
            if outcome == "current":
                local_version = installed_version or "unknown"
                with promotion_guard(bin_dir, []):
                    module._write_gclient_version_stamp(bin_dir, local_version)
                return {
                    "installed": False,
                    "skipped": True,
                    "version": local_version,
                    "method": "local",
                }
            method = "workspace"
        elif module._install_gclient_from_github(bin_dir, target, target_version):
            method = "github"
        elif module._install_gclient_from_cargo_binstall(
            bin_dir, target_version, prepare_staged=prepare, after_swap=settle
        ):
            method = "cargo-binstall"
        elif module._install_gclient_from_cargo_install(
            bin_dir, target_version, prepare_staged=prepare, after_swap=settle
        ):
            method = "cargo-install"
        elif module._install_gclient_from_cargo_git(
            bin_dir, prepare_staged=prepare, after_swap=settle
        ):
            method = "cargo-git"
        else:
            return {
                "installed": False,
                "skipped": False,
                "reason": "all installation methods failed",
            }
    except (BinarySetCoherenceError, BinaryReleaseVersionError, BinaryStampsNotSettledError) as exc:
        # The binary was replaced; its stamps were not, so no stamp is written here.
        return {"installed": False, "skipped": False, "reason": str(exc)}

    gclient_path.chmod(0o755)

    if method == "github":
        # Known residual: the release download swaps inside install_release, which takes no
        # hooks, so this stamp follows the swap outside the store lock. No client is published
        # today, so this branch is unreachable; threading hooks there is a follow-up.
        resolved_version = (
            probe_gclient_version(module, gclient_path) or target_version or "unknown"
        )
        module._write_gclient_version_stamp(bin_dir, resolved_version)
    else:
        resolved_version = settled["version"]

    module._ensure_gobby_bin_on_path(bin_dir)

    is_upgrade = installed_version is not None and installed_version != resolved_version
    return {
        "installed": True,
        "upgraded": is_upgrade,
        "version": resolved_version,
        "method": method,
    }
