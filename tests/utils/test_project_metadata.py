"""Locking, atomic publication and strict refusal for ``.gobby/project.json`` writers."""

from __future__ import annotations

import json
import stat
import threading
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from unittest.mock import MagicMock, patch

import pytest
from click.testing import CliRunner, Result

from gobby.cli.extensions import hooks
from gobby.config.validation_detection import (
    load_project_validation_detection,
    save_project_validation_detection,
)
from gobby.project_verification.evidence import MAX_FILE_BYTES
from gobby.project_verification.refresh import ProjectVerificationReadError, _write_verification
from gobby.servers.tool_approvals import (
    clear_project_approval_rules,
    load_project_approval_rules,
    migrate_project_approval_rules,
    save_project_approval_rules,
)
from gobby.utils import project_metadata
from gobby.utils.checkout_root import MarkerMismatchError
from gobby.utils.durable_file import exclusive_file_lock
from gobby.utils.project_init import (
    VerificationCommands,
    _read_marker_file,
    _update_project_json_verification,
    refresh_marker_expected_id,
    update_project_json_fields,
)
from gobby.utils.project_metadata import (
    ProjectMetadataInvalidError,
    ProjectMetadataUnavailableError,
    project_metadata_lock,
    read_strict,
)

pytestmark = pytest.mark.unit

# Long enough for an unlocked writer to finish, well under the 2 s lock deadline.
_HOLD_SECONDS = 0.3
_SHORT_DEADLINE = 0.05
_RULE = "tool:Bash"
_VERIFICATION = {"unit": "uv run pytest"}


def _sorted_lines(payload: dict[str, Any]) -> str:
    return f"{json.dumps(payload, indent=2, sort_keys=True)}\n"


def _cli_bytes(payload: dict[str, Any]) -> str:
    return json.dumps(payload, indent=2)


def _approval_save(root: Path) -> None:
    save_project_approval_rules(str(root), [_RULE])


def _approval_migrate(root: Path) -> None:
    source = root.parent / f"{root.name}-source"
    (source / ".gobby").mkdir(parents=True, exist_ok=True)
    (source / ".gobby" / "project.json").write_text('{"name": "source"}\n', encoding="utf-8")
    migrate_project_approval_rules(str(source), str(root), rules=[_RULE])


def _approval_clear(root: Path) -> None:
    clear_project_approval_rules(str(root))


def _validation_save(root: Path) -> None:
    save_project_validation_detection(str(root), {"enabled": False})


def _invoke_hooks(root: Path, command: str) -> Result:
    with patch("pathlib.Path.cwd", return_value=root):
        return CliRunner().invoke(hooks, [command])


def _hooks_disable(root: Path) -> Result:
    return _invoke_hooks(root, "disable")


def _hooks_enable(root: Path) -> Result:
    return _invoke_hooks(root, "enable")


def _verification_write(root: Path) -> None:
    _write_verification(root / ".gobby" / "project.json", dict(_VERIFICATION))


def _init_fields(root: Path) -> None:
    update_project_json_fields(root, hooks={"mode": "default"})


def _has_rule(payload: dict[str, Any]) -> bool:
    approvals = payload.get("tool_approvals")
    return isinstance(approvals, dict) and approvals.get("allow") == [_RULE]


@dataclass(frozen=True)
class Writer:
    """One project.json writer, the payload it starts from and the change it makes."""

    name: str
    seed: dict[str, Any]
    run: Callable[[Path], Result | None]
    applied: Callable[[dict[str, Any]], bool]
    serialize: Callable[[dict[str, Any]], str] | None = None


APPROVAL_SAVE = Writer("approval_save", {"name": "demo"}, _approval_save, _has_rule, _sorted_lines)
APPROVAL_MIGRATE = Writer(
    "approval_migrate", {"name": "demo"}, _approval_migrate, _has_rule, _sorted_lines
)
APPROVAL_CLEAR = Writer(
    "approval_clear",
    {"name": "demo", "tool_approvals": {"allow": [_RULE]}},
    _approval_clear,
    lambda payload: "tool_approvals" not in payload,
    _sorted_lines,
)
VALIDATION_SAVE = Writer(
    "validation_save",
    {"name": "demo"},
    _validation_save,
    lambda payload: payload.get("validation_detection", {}).get("enabled") is False,
    _sorted_lines,
)
HOOKS_DISABLE = Writer(
    "hooks_disable",
    {"name": "demo"},
    _hooks_disable,
    lambda payload: payload.get("hooks_disabled") is True,
    _cli_bytes,
)
HOOKS_ENABLE = Writer(
    "hooks_enable",
    {"name": "demo", "hooks_disabled": True},
    _hooks_enable,
    lambda payload: "hooks_disabled" not in payload,
    _cli_bytes,
)
VERIFICATION_WRITE = Writer(
    "verification_write",
    {"name": "demo"},
    _verification_write,
    lambda payload: payload.get("verification") == _VERIFICATION,
)
INIT_FIELDS = Writer(
    "init_fields",
    {"name": "demo"},
    _init_fields,
    lambda payload: payload.get("hooks") == {"mode": "default"},
)

LIBRARY_SAVERS = [APPROVAL_SAVE, APPROVAL_MIGRATE, APPROVAL_CLEAR, VALIDATION_SAVE]
CLI_TOGGLES = [HOOKS_DISABLE, HOOKS_ENABLE]
ALL_WRITERS = [*LIBRARY_SAVERS, *CLI_TOGGLES, VERIFICATION_WRITE, INIT_FIELDS]

INVALID_CONTENTS = {
    "malformed": b"{not json",
    "list_root": b"[]",
    "string_root": b'"x"',
    "null_root": b"null",
    "invalid_utf8": b"\xff",
}
# A malformed file already refuses through the CLI's own read; the rest do not.
CLI_INVALID_CONTENTS = {k: v for k, v in INVALID_CONTENTS.items() if k != "malformed"}
# Nested deeper than the JSON decoder's recursion limit.
NESTED_JSON = b"[" * 200_000 + b"]" * 200_000
# Contents a lenient reader cannot decode, which it must read as it reads malformed JSON.
UNDECODABLE_CONTENTS = {"invalid_utf8": b"\xff", "nested": NESTED_JSON}
LENIENT_READERS: dict[str, Callable[[str | None], object]] = {
    "approval_rules": load_project_approval_rules,
    "validation_detection": load_project_validation_detection,
}


def _writer_id(writer: Writer) -> str:
    return writer.name


def _seed(root: Path, payload: dict[str, Any], *, mode: int = 0o755) -> Path:
    project_file = root / ".gobby" / "project.json"
    project_file.parent.mkdir(parents=True, exist_ok=True)
    project_file.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    project_file.chmod(mode)
    return project_file


def _seed_bytes(root: Path, content: bytes, *, mode: int = 0o755) -> Path:
    project_file = root / ".gobby" / "project.json"
    project_file.parent.mkdir(parents=True, exist_ok=True)
    project_file.write_bytes(content)
    project_file.chmod(mode)
    return project_file


def _mode(path: Path) -> int:
    return stat.S_IMODE(path.stat().st_mode)


def _leftovers(project_file: Path) -> list[str]:
    return sorted(
        entry.name
        for entry in project_file.parent.iterdir()
        if entry.name.endswith((".tmp", ".bak"))
    )


def _assert_cli_ok(result: Result | None) -> None:
    if isinstance(result, Result):
        assert result.exit_code == 0, result.output


def _expect_unavailable(writer: Writer, root: Path) -> None:
    """Run ``writer`` and assert it refused because metadata was unavailable."""
    if writer in CLI_TOGGLES:
        result = writer.run(root)
        assert isinstance(result, Result)
        assert result.exit_code == 1, result.output
        assert "Failed to update project.json:" in result.output
        return
    if writer is VERIFICATION_WRITE:
        with pytest.raises(ProjectVerificationReadError):
            writer.run(root)
        return
    with pytest.raises(OSError) as excinfo:
        writer.run(root)
    assert isinstance(excinfo.value, ProjectMetadataUnavailableError), repr(excinfo.value)


@pytest.mark.parametrize("writer", ALL_WRITERS, ids=_writer_id)
def test_writer_waits_for_the_lock_and_keeps_a_concurrent_key(
    writer: Writer, tmp_path: Path
) -> None:
    """A writer merges under the sidecar lock, so a key written by the holder survives."""
    root = tmp_path / "repo"
    project_file = _seed(root, writer.seed)
    errors: list[BaseException] = []
    results: list[Result | None] = []

    def _run() -> None:
        try:
            results.append(writer.run(root))
        except BaseException as exc:
            errors.append(exc)

    with exclusive_file_lock(project_file):
        before = project_file.read_bytes()
        thread = threading.Thread(target=_run)
        thread.start()
        thread.join(timeout=_HOLD_SECONDS)
        blocked = thread.is_alive()
        during_hold = project_file.read_bytes()
        competitor = json.loads(before)
        competitor["competitor"] = "kept"
        project_file.write_text(json.dumps(competitor, indent=2) + "\n", encoding="utf-8")
    thread.join(timeout=10)

    assert blocked, f"{writer.name} published without waiting for the project.json lock"
    assert during_hold == before
    assert not thread.is_alive()
    assert errors == []
    _assert_cli_ok(results[0])
    payload = json.loads(project_file.read_text(encoding="utf-8"))
    assert payload["competitor"] == "kept"
    assert writer.applied(payload), payload


@pytest.mark.parametrize("writer", ALL_WRITERS, ids=_writer_id)
def test_writer_refuses_at_the_lock_deadline_keeping_bytes_and_mode(
    writer: Writer, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A lock held past the deadline refuses the write and leaves the file untouched."""
    monkeypatch.setattr(project_metadata, "LOCK_TIMEOUT_SECONDS", _SHORT_DEADLINE)
    root = tmp_path / "repo"
    project_file = _seed(root, writer.seed)
    before = project_file.read_bytes()

    with exclusive_file_lock(project_file):
        _expect_unavailable(writer, root)

    assert project_file.read_bytes() == before
    assert _mode(project_file) == 0o755
    assert _leftovers(project_file) == []


@pytest.mark.parametrize("writer", [*LIBRARY_SAVERS, *CLI_TOGGLES], ids=_writer_id)
def test_writer_publishes_by_replace_so_no_reader_sees_a_partial_file(
    writer: Writer, tmp_path: Path
) -> None:
    """The old inode keeps its complete bytes; the new file keeps its mode and format."""
    root = tmp_path / "repo"
    project_file = _seed(root, writer.seed)
    before = project_file.read_bytes()

    with project_file.open("rb") as reader:
        _assert_cli_ok(writer.run(root))
        reader.seek(0)
        seen_by_open_reader = reader.read()

    assert seen_by_open_reader == before, (
        f"{writer.name} rewrote project.json in place, so a concurrent reader can see "
        "an empty or partial file"
    )
    assert _mode(project_file) == 0o755
    published = project_file.read_text(encoding="utf-8")
    payload = json.loads(published)
    assert writer.applied(payload), payload
    assert writer.serialize is not None
    assert published == writer.serialize(payload)
    assert _leftovers(project_file) == []


@pytest.mark.parametrize("content", INVALID_CONTENTS.values(), ids=INVALID_CONTENTS.keys())
@pytest.mark.parametrize("writer", LIBRARY_SAVERS, ids=_writer_id)
def test_saver_refuses_invalid_metadata_keeping_bytes_and_mode(
    writer: Writer, content: bytes, tmp_path: Path
) -> None:
    """Malformed, non-object or non-UTF-8 metadata refuses instead of becoming ``{}``."""
    root = tmp_path / "repo"
    project_file = _seed_bytes(root, content)

    with pytest.raises(ValueError) as excinfo:
        writer.run(root)

    assert isinstance(excinfo.value, ProjectMetadataInvalidError), repr(excinfo.value)
    assert project_file.read_bytes() == content
    assert _mode(project_file) == 0o755
    assert _leftovers(project_file) == []


@pytest.mark.parametrize("writer", LIBRARY_SAVERS, ids=_writer_id)
def test_saver_refuses_unreadable_metadata_keeping_the_path(writer: Writer, tmp_path: Path) -> None:
    """An unreadable project.json (a directory here) refuses as unavailable."""
    root = tmp_path / "repo"
    project_file = root / ".gobby" / "project.json"
    project_file.mkdir(parents=True)
    project_file.chmod(0o755)

    with pytest.raises(OSError) as excinfo:
        writer.run(root)

    assert isinstance(excinfo.value, ProjectMetadataUnavailableError), repr(excinfo.value)
    assert project_file.is_dir()
    assert _mode(project_file) == 0o755
    assert list(project_file.iterdir()) == []
    assert _leftovers(project_file) == []


@pytest.mark.parametrize("content", CLI_INVALID_CONTENTS.values(), ids=CLI_INVALID_CONTENTS.keys())
@pytest.mark.parametrize("writer", CLI_TOGGLES, ids=_writer_id)
def test_hooks_toggle_refuses_invalid_metadata_keeping_bytes_and_mode(
    writer: Writer, content: bytes, tmp_path: Path
) -> None:
    """A non-object or non-UTF-8 project.json fails the toggle as a read failure."""
    root = tmp_path / "repo"
    project_file = _seed_bytes(root, content)

    result = writer.run(root)

    assert isinstance(result, Result)
    assert result.exit_code == 1, result.output
    assert "Failed to read project.json:" in result.output
    assert project_file.read_bytes() == content
    assert _mode(project_file) == 0o755
    assert _leftovers(project_file) == []


@pytest.mark.parametrize("writer", CLI_TOGGLES, ids=_writer_id)
def test_hooks_toggle_reports_unreadable_metadata_as_an_update_failure(
    writer: Writer, tmp_path: Path
) -> None:
    """An unreadable project.json fails the toggle as unavailable, not as a bad read."""
    root = tmp_path / "repo"
    project_file = root / ".gobby" / "project.json"
    project_file.mkdir(parents=True)

    _expect_unavailable(writer, root)

    assert project_file.is_dir()
    assert list(project_file.iterdir()) == []


@pytest.mark.parametrize("content", INVALID_CONTENTS.values(), ids=INVALID_CONTENTS.keys())
def test_read_strict_refuses_invalid_metadata(content: bytes, tmp_path: Path) -> None:
    """The strict read never substitutes ``{}`` for metadata it cannot parse as an object."""
    project_file = _seed_bytes(tmp_path, content)

    with project_metadata_lock(project_file), pytest.raises(ValueError) as excinfo:
        read_strict(project_file)

    assert isinstance(excinfo.value, ProjectMetadataInvalidError), repr(excinfo.value)
    assert project_file.read_bytes() == content


def test_read_strict_refuses_nested_json_as_invalid(tmp_path: Path) -> None:
    """JSON nested past the decoder's recursion limit is invalid metadata, not a crash."""
    project_file = _seed_bytes(tmp_path, NESTED_JSON)

    with (
        project_metadata_lock(project_file),
        pytest.raises((ValueError, RecursionError)) as excinfo,
    ):
        read_strict(project_file)

    assert isinstance(excinfo.value, ProjectMetadataInvalidError), repr(excinfo.value)
    assert project_file.read_bytes() == NESTED_JSON


@pytest.mark.parametrize("writer", LIBRARY_SAVERS, ids=_writer_id)
def test_saver_refuses_nested_json_as_invalid_keeping_bytes_and_mode(
    writer: Writer, tmp_path: Path
) -> None:
    """A saver refuses deeply nested metadata as invalid and leaves the file untouched."""
    root = tmp_path / "repo"
    project_file = _seed_bytes(root, NESTED_JSON)

    with pytest.raises((ValueError, RecursionError)) as excinfo:
        writer.run(root)

    assert isinstance(excinfo.value, ProjectMetadataInvalidError), repr(excinfo.value)
    assert project_file.read_bytes() == NESTED_JSON
    assert _mode(project_file) == 0o755
    assert _leftovers(project_file) == []


@pytest.mark.parametrize("writer", CLI_TOGGLES, ids=_writer_id)
def test_hooks_toggle_refuses_nested_json_as_a_read_failure(writer: Writer, tmp_path: Path) -> None:
    """A toggle reports deeply nested metadata as a read failure and keeps its bytes."""
    root = tmp_path / "repo"
    project_file = _seed_bytes(root, NESTED_JSON)

    result = writer.run(root)

    assert isinstance(result, Result)
    assert result.exit_code == 1, result.output
    assert "Failed to read project.json:" in result.output, repr(result.exception)
    assert project_file.read_bytes() == NESTED_JSON
    assert _mode(project_file) == 0o755
    assert _leftovers(project_file) == []


def _lenient_answer(reader: Callable[[str | None], object], root: Path) -> object:
    """Return the reader's answer, or the decode error it let escape."""
    try:
        return reader(str(root))
    except (UnicodeDecodeError, RecursionError) as exc:
        return exc


@pytest.mark.parametrize("content", UNDECODABLE_CONTENTS.values(), ids=UNDECODABLE_CONTENTS.keys())
@pytest.mark.parametrize("reader", sorted(LENIENT_READERS))
def test_lenient_reader_reads_undecodable_metadata_as_malformed(
    reader: str, content: bytes, tmp_path: Path
) -> None:
    """Non-UTF-8 or deeply nested metadata reads exactly as malformed JSON does."""
    read = LENIENT_READERS[reader]
    malformed_root = tmp_path / "malformed"
    _seed_bytes(malformed_root, b"{not json")
    undecodable_root = tmp_path / "undecodable"
    project_file = _seed_bytes(undecodable_root, content)

    answer = _lenient_answer(read, undecodable_root)

    assert answer == read(str(malformed_root)), repr(answer)
    assert project_file.read_bytes() == content


def _marker_read(root: Path) -> object:
    return _read_marker_file(root / ".gobby" / "project.json")


def _marker_refresh(root: Path) -> object:
    refresh_marker_expected_id(root, "demo-project-id", "renamed")
    return None


def _fields_update(root: Path) -> object:
    update_project_json_fields(root, hooks={"mode": "default"})
    return None


def _verification_update(root: Path) -> object:
    _update_project_json_verification(root, VerificationCommands(unit_tests="uv run pytest"))
    return None


def _hooks_status(root: Path) -> object:
    with (
        patch("pathlib.Path.cwd", return_value=root),
        patch.dict("os.environ", {"GOBBY_HOOKS_DIR": str(root / "hooks")}),
        patch("gobby.utils.project_context.get_verification_config", return_value=None),
        patch("gobby.utils.project_context.get_hooks_config", return_value=None),
        patch("gobby.cli.runtime.get_cli_runtime", return_value=MagicMock()),
        patch(
            "gobby.cli.install_setup_rtk.get_rtk_status",
            side_effect=RuntimeError("status unavailable"),
        ),
    ):
        result = CliRunner().invoke(hooks, ["status", "--json"])
    if result.exit_code != 0:
        return (result.exit_code, repr(result.exception))
    return (result.exit_code, json.loads(result.output))


# Each project.json reader in the policy writers' modules, called the way its callers call it.
READER_SITES: dict[str, Callable[[Path], object]] = {
    "marker_read": _marker_read,
    "marker_refresh": _marker_refresh,
    "fields_update": _fields_update,
    "verification_update": _verification_update,
    "hooks_status": _hooks_status,
}


def _site_answer(site: Callable[[Path], object], root: Path) -> object:
    """Return the site's answer, or the name of the error it raised."""
    try:
        return site(root)
    except (MarkerMismatchError, UnicodeDecodeError, RecursionError) as exc:
        return ("raised", type(exc).__name__)


@pytest.mark.parametrize("content", UNDECODABLE_CONTENTS.values(), ids=UNDECODABLE_CONTENTS.keys())
@pytest.mark.parametrize("site", sorted(READER_SITES))
def test_reader_site_reads_undecodable_metadata_as_malformed(
    site: str, content: bytes, tmp_path: Path
) -> None:
    """Non-UTF-8 or deeply nested metadata answers as malformed JSON does and keeps its bytes."""
    read = READER_SITES[site]
    malformed_root = tmp_path / "malformed"
    _seed_bytes(malformed_root, b"{not json")
    undecodable_root = tmp_path / "undecodable"
    project_file = _seed_bytes(undecodable_root, content)
    expected = _site_answer(read, malformed_root)

    answer = _site_answer(read, undecodable_root)

    assert answer == expected, f"{site}: {answer!r} != {expected!r}"
    assert project_file.read_bytes() == content
    assert _mode(project_file) == 0o755
    assert _leftovers(project_file) == []


# The deepest nesting the verification writer's size cap admits.
CAPPED_NESTED_JSON = b"[" * (MAX_FILE_BYTES // 2) + b"]" * (MAX_FILE_BYTES // 2)


def test_verification_write_repairs_metadata_its_decoder_refuses_as_too_deep(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A recursion refusal from the decoder is backed up and repaired as malformed JSON is."""
    # Within the size cap the real decoder copes on this interpreter, so its refusal is simulated.
    real_loads = json.loads

    def _loads(text: str | bytes, *args: Any, **kwargs: Any) -> Any:
        if text == CAPPED_NESTED_JSON:
            raise RecursionError("maximum recursion depth exceeded while decoding a JSON array")
        return real_loads(text, *args, **kwargs)

    monkeypatch.setattr(json, "loads", _loads)
    root = tmp_path / "repo"
    project_file = _seed_bytes(root, CAPPED_NESTED_JSON, mode=0o750)

    escaped = _site_answer(_verification_write, root)

    assert escaped is None, repr(escaped)
    assert real_loads(project_file.read_bytes()) == {"verification": _VERIFICATION}
    assert _mode(project_file) == 0o750
    assert project_file.with_suffix(".json.bak").read_bytes() == CAPPED_NESTED_JSON


def test_read_strict_reports_unreadable_metadata_as_unavailable(tmp_path: Path) -> None:
    """A read OSError surfaces as unavailable metadata."""
    project_file = tmp_path / ".gobby" / "project.json"
    project_file.mkdir(parents=True)

    with project_metadata_lock(project_file), pytest.raises(OSError) as excinfo:
        read_strict(project_file)

    assert isinstance(excinfo.value, ProjectMetadataUnavailableError), repr(excinfo.value)


def test_read_strict_returns_the_payload_and_its_permission_bits(tmp_path: Path) -> None:
    """The strict read hands back the parsed object and the mode a publish must keep."""
    project_file = _seed(tmp_path, {"name": "demo"}, mode=0o750)

    with project_metadata_lock(project_file):
        assert read_strict(project_file) == ({"name": "demo"}, 0o750)


def test_lock_refuses_as_unavailable_at_its_deadline(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A held sidecar lock turns into unavailable metadata once the deadline passes."""
    monkeypatch.setattr(project_metadata, "LOCK_TIMEOUT_SECONDS", _SHORT_DEADLINE)
    project_file = _seed(tmp_path, {"name": "demo"})

    with (
        exclusive_file_lock(project_file),
        pytest.raises(OSError) as excinfo,
        project_metadata_lock(project_file),
    ):
        pass

    assert isinstance(excinfo.value, ProjectMetadataUnavailableError), repr(excinfo.value)


def test_update_creates_a_missing_file_with_the_default_mode(tmp_path: Path) -> None:
    """A creating update publishes the mutated payload with the saver's 0o644 mode."""
    project_file = tmp_path / ".gobby" / "project.json"

    published = project_metadata.update(
        project_file,
        lambda payload: {**payload, "name": "demo"},
        serialize=_sorted_lines,
        create=True,
    )

    assert published == {"name": "demo"}
    assert project_file.read_text(encoding="utf-8") == _sorted_lines({"name": "demo"})
    assert _mode(project_file) == 0o644
    assert _leftovers(project_file) == []


# Valid JSON whose root is not an object, which every reader must read as malformed JSON.
NON_OBJECT_CONTENTS = {"array": b"[]", "string": b'"demo"', "number": b"1", "null": b"null"}


def _site_outcome(site: Callable[[Path], object], root: Path) -> object:
    """Return the site's answer, or the name of any error it let escape."""
    try:
        return site(root)
    except Exception as exc:  # the escape itself is the finding, whatever its type
        return ("raised", type(exc).__name__)


@pytest.mark.parametrize("content", NON_OBJECT_CONTENTS.values(), ids=NON_OBJECT_CONTENTS.keys())
@pytest.mark.parametrize("site", sorted(READER_SITES))
def test_reader_site_reads_a_non_object_root_as_malformed(
    site: str, content: bytes, tmp_path: Path
) -> None:
    """A JSON array, string, number or null answers as malformed JSON does and keeps its bytes."""
    read = READER_SITES[site]
    malformed_root = tmp_path / "malformed"
    _seed_bytes(malformed_root, b"{not json")
    non_object_root = tmp_path / "non_object"
    project_file = _seed_bytes(non_object_root, content)
    expected = _site_outcome(read, malformed_root)

    answer = _site_outcome(read, non_object_root)

    assert answer == expected, f"{site}: {answer!r} != {expected!r}"
    assert project_file.read_bytes() == content
    assert _mode(project_file) == 0o755
    assert _leftovers(project_file) == []


# A verification block or its custom map that is not an object holds no entry to keep.
NON_OBJECT_VERIFICATION = {
    "verification_array": {"name": "demo", "verification": []},
    "custom_array": {"name": "demo", "verification": {"lint": "ruff", "custom": []}},
}


@pytest.mark.parametrize(
    "payload", NON_OBJECT_VERIFICATION.values(), ids=NON_OBJECT_VERIFICATION.keys()
)
def test_verification_update_replaces_a_non_object_verification_block(
    payload: dict[str, Any], tmp_path: Path
) -> None:
    """The detected commands replace a non-object block, and the other keys are kept."""
    root = tmp_path / "repo"
    project_file = _seed(root, payload)

    escaped = _site_outcome(_verification_update, root)

    assert escaped is None, repr(escaped)
    assert json.loads(project_file.read_text(encoding="utf-8")) == {
        "name": "demo",
        "verification": VerificationCommands(unit_tests="uv run pytest").to_dict(),
    }


@pytest.mark.parametrize("content", NON_OBJECT_CONTENTS.values(), ids=NON_OBJECT_CONTENTS.keys())
@pytest.mark.parametrize("reader", sorted(LENIENT_READERS))
def test_lenient_reader_reads_a_non_object_root_as_malformed(
    reader: str, content: bytes, tmp_path: Path
) -> None:
    """A JSON array, string, number or null reads exactly as malformed JSON does."""
    read = LENIENT_READERS[reader]
    malformed_root = tmp_path / "malformed"
    _seed_bytes(malformed_root, b"{not json")
    non_object_root = tmp_path / "non_object"
    project_file = _seed_bytes(non_object_root, content)

    answer = _site_outcome(lambda root: read(str(root)), non_object_root)

    assert answer == read(str(malformed_root)), repr(answer)
    assert project_file.read_bytes() == content
