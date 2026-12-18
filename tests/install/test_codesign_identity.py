"""The optional codesign_identity of bootstrap.yaml and the macOS signer that uses it (#26814).

The vector table below is inlined, byte for byte, in the Rust twin
(crates/gcore/src/installed_set/promotion/signing/tests.rs). Change both together.
Expected outcomes: "adhoc", "id:<value>", or "refused:<kind>".
"""

from __future__ import annotations

import logging
import os
import shutil
import stat
import subprocess
import sys
import traceback
from collections.abc import Callable
from pathlib import Path
from types import ModuleType
from typing import Any

import pytest

from gobby.config import codesign
from gobby.config.codesign import (
    MAX_IDENTITY_CHARS,
    PROMOTION_INPUT_LIMIT,
    CodesignIdentity,
    CodesignIdentityError,
    read_codesign_identity,
)
from gobby.install.bin_set_coherence import BinarySetCoherenceError, _codesign_workspace_binary

SENTINEL = "Developer ID Application: Sentinel Example (SENTINEL99)"
MANAGED_MEMBERS = ("gcode", "gdaemon", "ghook", "gclient", "gmcp", "gterm")
BOOL_WORDS = (
    "yes", "Yes", "YES", "no", "No", "NO", "true", "True", "TRUE",
    "false", "False", "FALSE", "on", "On", "ON", "off", "Off", "OFF",
)  # fmt: skip

VECTORS: list[tuple[str, bytes, str]] = [
    # Streams, documents and roots.
    ("empty_file", b"", "adhoc"),
    ("comment_only", b"# nothing here\n", "adhoc"),
    ("bare_document_start", b"---\n", "adhoc"),
    ("root_tilde", b"~\n", "adhoc"),
    ("root_null", b"null\n", "adhoc"),
    ("root_explicit_null", b"!!null ''\n", "adhoc"),
    ("root_scalar", b"A\n", "refused:unreadable"),
    ("root_sequence", b"- a\n", "refused:unreadable"),
    ("root_custom_tag", b"!foo {codesign_identity: A}\n", "refused:unreadable"),
    ("root_nonspecific_tag", b"! {codesign_identity: A}\n", "refused:unreadable"),
    ("root_map_tag", b"!!map {codesign_identity: A}\n", "id:A"),
    ("flow_root", b"{codesign_identity: A, other: 1}\n", "id:A"),
    ("explicit_document", b"---\ncodesign_identity: A\n...\n", "id:A"),
    ("second_document", b"codesign_identity: A\n---\nx: 1\n", "refused:unreadable"),
    ("second_empty_document", b"codesign_identity: A\n---\n", "refused:unreadable"),
    ("later_parse_error", b"codesign_identity: A\nother: [\n", "refused:unreadable"),
    ("no_key", b"other: 1\n", "adhoc"),
    # String values.
    ("plain", b"codesign_identity: Gobby Test\n", "id:Gobby Test"),
    (
        "double_quoted_real",
        b'codesign_identity: "Developer ID Application: Gobby Test (TEAM123456)"\n',
        "id:Developer ID Application: Gobby Test (TEAM123456)",
    ),
    ("single_quoted", b"codesign_identity: 'A B'\n", "id:A B"),
    ("verbatim_spaces", b'codesign_identity: " A "\n', "id: A "),
    ("literal_keep_newline", b"codesign_identity: |\n  A\n", "refused:control_character"),
    ("literal_strip", b"codesign_identity: |-\n  A\n", "id:A"),
    ("folded_strip", b"codesign_identity: >-\n  A\n  B\n", "id:A B"),
    ("str_tag_number", b"codesign_identity: !!str 12\n", "id:12"),
    ("verbatim_str_tag", b"codesign_identity: !<tag:yaml.org,2002:str> A\n", "id:A"),
    ("quoted_yes", b'codesign_identity: "yes"\n', "id:yes"),
    ("quoted_one", b"codesign_identity: '1'\n", "id:1"),
    ("multibyte", b"codesign_identity: \xc3\xa9\n", "id:\u00e9"),
    ("c1_is_not_control", b'codesign_identity: "\\u0080"\n', "id:\u0080"),
    # Null forms mean unset, so signing stays ad-hoc.
    ("null_tilde", b"codesign_identity: ~\n", "adhoc"),
    ("null_word", b"codesign_identity: null\n", "adhoc"),
    ("null_title", b"codesign_identity: Null\n", "adhoc"),
    ("null_upper", b"codesign_identity: NULL\n", "adhoc"),
    ("null_empty", b"codesign_identity:\n", "adhoc"),
    ("null_tag_empty", b"codesign_identity: !!null ''\n", "adhoc"),
    ("null_tag_text", b"codesign_identity: !!null x\n", "adhoc"),
    ("null_mixed_case_is_text", b"codesign_identity: nUll\n", "id:nUll"),
    ("tilde_inside_text", b"codesign_identity: a~b\n", "id:a~b"),
    # PyYAML 1.1 implicit resolvers on plain untagged values.
    ("int_hex", b"codesign_identity: 0x1F\n", "refused:not_string"),
    ("int_negative_hex", b"codesign_identity: -0x1F\n", "refused:not_string"),
    ("int_octal", b"codesign_identity: 012\n", "refused:not_string"),
    ("int_binary", b"codesign_identity: 0b101\n", "refused:not_string"),
    ("int_underscore", b"codesign_identity: 1_000\n", "refused:not_string"),
    ("int_plus", b"codesign_identity: +1\n", "refused:not_string"),
    ("int_zero", b"codesign_identity: 0\n", "refused:not_string"),
    ("int_sexagesimal", b"codesign_identity: 1:30\n", "refused:not_string"),
    ("float_exponent", b"codesign_identity: 1.0e+3\n", "refused:not_string"),
    ("float_underscore", b"codesign_identity: 1_0.5\n", "refused:not_string"),
    ("float_trailing_dot", b"codesign_identity: 1.\n", "refused:not_string"),
    ("float_leading_dot", b"codesign_identity: .5\n", "refused:not_string"),
    ("float_inf", b"codesign_identity: .inf\n", "refused:not_string"),
    ("float_negative_inf", b"codesign_identity: -.Inf\n", "refused:not_string"),
    ("float_plus_inf", b"codesign_identity: +.INF\n", "refused:not_string"),
    ("float_nan", b"codesign_identity: .NaN\n", "refused:not_string"),
    ("float_sexagesimal", b"codesign_identity: 190:20:30.15\n", "refused:not_string"),
    ("timestamp_date", b"codesign_identity: 2001-12-14\n", "refused:not_string"),
    ("timestamp_impossible_date", b"codesign_identity: 2001-13-45\n", "refused:not_string"),
    (
        "timestamp_spaced",
        b"codesign_identity: 2001-12-14 21:59:43.10 -5\n",
        "refused:not_string",
    ),
    (
        "timestamp_lower_t",
        b"codesign_identity: 2001-12-14t21:59:43.10-05:00\n",
        "refused:not_string",
    ),
    ("value_equals", b"codesign_identity: =\n", "refused:not_string"),
    ("merge_as_value", b"codesign_identity: <<\n", "refused:not_string"),
    ("plain_y", b"codesign_identity: y\n", "id:y"),
    ("plain_upper_y", b"codesign_identity: Y\n", "id:Y"),
    ("plain_n", b"codesign_identity: n\n", "id:n"),
    ("exponent_without_dot", b"codesign_identity: 1e3\n", "id:1e3"),
    ("yaml12_octal_is_text", b"codesign_identity: 0o17\n", "id:0o17"),
    ("lone_dot", b"codesign_identity: .\n", "id:."),
    ("bare_hex_prefix", b"codesign_identity: 0x\n", "id:0x"),
    ("sexagesimal_out_of_range", b"codesign_identity: 1:60\n", "id:1:60"),
    ("short_date", b"codesign_identity: 2001-1-1\n", "id:2001-1-1"),
    # Explicit tags other than !!str, including the non-specific '!'.
    ("tag_int", b"codesign_identity: !!int 5\n", "refused:not_string"),
    ("tag_float", b"codesign_identity: !!float 1\n", "refused:not_string"),
    ("tag_bool", b"codesign_identity: !!bool yes\n", "refused:not_string"),
    ("tag_binary", b"codesign_identity: !!binary QQ==\n", "refused:not_string"),
    ("tag_timestamp", b"codesign_identity: !!timestamp 2001-12-14\n", "refused:not_string"),
    (
        "tag_python",
        b"codesign_identity: !!python/name:builtins.len\n",
        "refused:not_string",
    ),
    ("tag_custom", b"codesign_identity: !custom A\n", "refused:not_string"),
    ("tag_nonspecific_text", b"codesign_identity: ! A\n", "refused:not_string"),
    ("tag_nonspecific_plain_bool", b"codesign_identity: ! yes\n", "refused:not_string"),
    ("tag_nonspecific_quoted_bool", b'codesign_identity: ! "yes"\n', "refused:not_string"),
    (
        "tag_handle_redirected",
        b"%TAG !! tag:example.com,2000:\n---\ncodesign_identity: !!str A\n",
        "refused:not_string",
    ),
    # Collections.
    ("flow_sequence", b"codesign_identity: [a]\n", "refused:not_string"),
    ("empty_flow_sequence", b"codesign_identity: []\n", "refused:not_string"),
    ("flow_mapping", b"codesign_identity: {a: 1}\n", "refused:not_string"),
    ("block_sequence", b"codesign_identity:\n  - a\n", "refused:not_string"),
    ("anchored_sequence", b"codesign_identity: &a [x]\n", "refused:not_string"),
    # Anchors and aliases.
    ("anchor_on_value", b"codesign_identity: &a A\n", "id:A"),
    ("alias_value", b"x: &a A\ncodesign_identity: *a\n", "refused:unreadable"),
    (
        "alias_under_unrelated_key",
        b"other: &b 1\nlist: [*b]\ncodesign_identity: A\n",
        "id:A",
    ),
    # Keys.
    ("single_quoted_key", b"'codesign_identity': A\n", "id:A"),
    ("double_quoted_key", b'"codesign_identity": A\n', "id:A"),
    ("str_tagged_key", b"!!str codesign_identity: A\n", "id:A"),
    ("complex_key_form", b"? codesign_identity\n: A\n", "id:A"),
    ("space_before_colon", b"codesign_identity : A\n", "id:A"),
    ("case_variant_key", b"Codesign_identity: A\n", "adhoc"),
    ("nested_flow_key", b"other: {codesign_identity: A}\n", "adhoc"),
    ("nested_block_key", b"other:\n  codesign_identity: A\n", "adhoc"),
    ("alias_key_matching", b"x: &a codesign_identity\n*a : A\n", "refused:unreadable"),
    (
        "alias_key_unrelated",
        b"x: &a y\n*a : 1\ncodesign_identity: A\n",
        "refused:unreadable",
    ),
    ("sequence_key", b"[codesign_identity]: A\n", "refused:unreadable"),
    ("mapping_key", b"? {a: 1}\n: x\ncodesign_identity: A\n", "refused:unreadable"),
    ("int_tagged_key", b"!!int codesign_identity: A\n", "refused:unreadable"),
    ("nonspecific_tagged_key", b"! codesign_identity: A\n", "refused:unreadable"),
    (
        "redirected_str_key",
        b"%TAG !! tag:example.com,2000:\n---\n!!str codesign_identity: A\n",
        "refused:unreadable",
    ),
    ("tagged_unrelated_key", b"!!int 5: x\ncodesign_identity: A\n", "id:A"),
    # Duplicates and merges.
    (
        "duplicate_key",
        b"codesign_identity: A\ncodesign_identity: B\n",
        "refused:unreadable",
    ),
    (
        "duplicate_key_quoted",
        b"codesign_identity: A\n'codesign_identity': B\n",
        "refused:unreadable",
    ),
    ("merge_carrying_key", b"<<: {codesign_identity: A}\n", "refused:unreadable"),
    ("merge_unrelated", b"<<: {x: 1}\ncodesign_identity: A\n", "refused:unreadable"),
    ("tagged_merge", b"!!merge <<: {x: 1}\ncodesign_identity: A\n", "refused:unreadable"),
    ("quoted_merge_is_text", b"'<<': x\ncodesign_identity: A\n", "id:A"),
    # Values under unrelated keys are never resolved.
    ("unrelated_impossible_date", b"other: 2001-13-45\ncodesign_identity: A\n", "id:A"),
    ("unrelated_equals", b"other: =\ncodesign_identity: A\n", "id:A"),
    ("unrelated_bad_int_tag", b"other: !!int x\ncodesign_identity: A\n", "id:A"),
    (
        "unrelated_python_tag",
        b"other: !!python/name:builtins.len\ncodesign_identity: A\n",
        "id:A",
    ),
    ("unrelated_custom_tag", b"other: !custom [1]\ncodesign_identity: A\n", "id:A"),
    # Encoding.
    ("utf8_bom", b"\xef\xbb\xbfcodesign_identity: A\n", "id:A"),
    ("latin1_byte", b"codesign_identity: \xe9\n", "refused:unreadable"),
    ("nul_byte", b"codesign_identity: A\x00\n", "refused:unreadable"),
    # Validation of the string, in precedence order:
    # control_character, empty, leading_dash, too_long.
    ("empty_string", b"codesign_identity: ''\n", "refused:empty"),
    ("spaces_only", b'codesign_identity: "   "\n', "refused:empty"),
    ("nbsp_only", b'codesign_identity: "\\u00a0"\n', "refused:empty"),
    ("nel_only", b'codesign_identity: "\\u0085"\n', "refused:empty"),
    ("line_separator_only", b'codesign_identity: "\\u2028"\n', "refused:empty"),
    ("ideographic_space_only", b'codesign_identity: "\\u3000"\n', "refused:empty"),
    ("tab_only", b'codesign_identity: "\\t"\n', "refused:control_character"),
    ("tab_inside", b'codesign_identity: "a\\tb"\n', "refused:control_character"),
    ("delete", b'codesign_identity: "a\\x7f"\n', "refused:control_character"),
    ("nul_escape", b'codesign_identity: "a\\0"\n', "refused:control_character"),
    ("start_of_heading", b'codesign_identity: "a\\x01"\n', "refused:control_character"),
    ("unit_separator", b'codesign_identity: "\\x1f"\n', "refused:control_character"),
    ("leading_dash", b"codesign_identity: -A\n", "refused:leading_dash"),
    ("lone_dash", b'codesign_identity: "-"\n', "refused:leading_dash"),
    ("dash_and_control", b'codesign_identity: "-A\\x01"\n', "refused:control_character"),
    ("space_then_dash", b'codesign_identity: " -A"\n', "id: -A"),
]


def _generated_vectors() -> list[tuple[str, bytes, str]]:
    """Vectors too long to inline; the Rust twin builds the same ones the same way."""
    vectors = [
        (f"bool_{word}", f"codesign_identity: {word}\n".encode(), "refused:not_string")
        for word in BOOL_WORDS
    ]
    digits = "9" * 5000
    vectors += [
        ("int_5000_digits", f"codesign_identity: {digits}\n".encode(), "refused:not_string"),
        ("unrelated_5000_digits", f"other: {digits}\ncodesign_identity: A\n".encode(), "id:A"),
    ]
    for name, char in (("ascii", "a"), ("multibyte", "\u00e9")):
        at_limit = char * MAX_IDENTITY_CHARS
        over = char * (MAX_IDENTITY_CHARS + 1)
        vectors += [
            (
                f"length_{name}_at_limit",
                f"codesign_identity: {at_limit}\n".encode(),
                f"id:{at_limit}",
            ),
            (f"length_{name}_over", f"codesign_identity: {over}\n".encode(), "refused:too_long"),
        ]
    long_dash = "-" + "a" * (MAX_IDENTITY_CHARS + 44)
    vectors.append(
        ("dash_and_too_long", f"codesign_identity: {long_dash}\n".encode(), "refused:leading_dash")
    )
    text = "\ufeffcodesign_identity: A\n"
    vectors += [
        ("utf16_le_bom", text.encode("utf-16-le"), "refused:unreadable"),
        ("utf16_be_bom", text.encode("utf-16-be"), "refused:unreadable"),
    ]
    return vectors


ALL_VECTORS = VECTORS + _generated_vectors()


def _write_bootstrap(directory: Path, content: bytes, mode: int = 0o600) -> Path:
    path = directory / "bootstrap.yaml"
    path.write_bytes(content)
    path.chmod(mode)
    return path


def _outcome(path: Path) -> str:
    try:
        identity = read_codesign_identity(path)
    except CodesignIdentityError as exc:
        return f"refused:{exc.kind}"
    return "adhoc" if identity is None else f"id:{identity.value}"


def test_vector_names_are_unique() -> None:
    names = [name for name, _content, _expected in ALL_VECTORS]
    assert len(names) == len(set(names))


@pytest.mark.parametrize(
    ("content", "expected"),
    [pytest.param(content, expected, id=name) for name, content, expected in ALL_VECTORS],
)
def test_vector(tmp_path: Path, content: bytes, expected: str) -> None:
    assert _outcome(_write_bootstrap(tmp_path, content)) == expected


def test_refusals_never_carry_the_value(tmp_path: Path, caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.DEBUG)
    secret = "-SECRETVALUE\x01" + "x" * MAX_IDENTITY_CHARS
    path = _write_bootstrap(tmp_path, f'codesign_identity: "{secret}"\nother: [\n'.encode())
    with pytest.raises(CodesignIdentityError) as caught:
        read_codesign_identity(path)
    assert str(caught.value) == "bootstrap.yaml codesign_identity refused: unreadable"
    rendered = "".join(traceback.format_exception(caught.value))
    assert "SECRETVALUE" not in rendered
    assert "SECRETVALUE" not in caplog.text


def test_identity_repr_is_redacted() -> None:
    identity = CodesignIdentity(SENTINEL)
    assert SENTINEL not in repr(identity)
    assert SENTINEL not in str(identity)
    assert SENTINEL not in repr([identity])


# --- The file itself -------------------------------------------------------------------------


def test_missing_file_is_adhoc(tmp_path: Path) -> None:
    assert read_codesign_identity(tmp_path / "bootstrap.yaml") is None


def test_owner_only_read_only_file_is_read(tmp_path: Path) -> None:
    path = _write_bootstrap(tmp_path, b"codesign_identity: A\n", mode=0o400)
    assert _outcome(path) == "id:A"


@pytest.mark.parametrize("mode", [0o640, 0o604, 0o602, 0o620, 0o610, 0o601])
def test_group_or_other_bits_are_unreadable(tmp_path: Path, mode: int) -> None:
    assert _outcome(_write_bootstrap(tmp_path, b"codesign_identity: A\n", mode=mode)) == (
        "refused:unreadable"
    )


def test_symlink_is_unreadable(tmp_path: Path) -> None:
    target = tmp_path / "real.yaml"
    target.write_bytes(b"codesign_identity: A\n")
    target.chmod(0o600)
    (tmp_path / "bootstrap.yaml").symlink_to(target)
    assert _outcome(tmp_path / "bootstrap.yaml") == "refused:unreadable"


def test_dangling_symlink_is_unreadable(tmp_path: Path) -> None:
    (tmp_path / "bootstrap.yaml").symlink_to(tmp_path / "absent.yaml")
    assert _outcome(tmp_path / "bootstrap.yaml") == "refused:unreadable"


def test_directory_is_unreadable(tmp_path: Path) -> None:
    (tmp_path / "bootstrap.yaml").mkdir(mode=0o700)
    assert _outcome(tmp_path / "bootstrap.yaml") == "refused:unreadable"


@pytest.mark.timeout(10)
def test_fifo_is_unreadable_without_blocking(tmp_path: Path) -> None:
    os.mkfifo(tmp_path / "bootstrap.yaml", 0o600)
    assert _outcome(tmp_path / "bootstrap.yaml") == "refused:unreadable"


@pytest.mark.skipif(os.geteuid() == 0, reason="root reads a mode-0 file")
def test_permission_denied_is_unreadable(tmp_path: Path) -> None:
    path = _write_bootstrap(tmp_path, b"codesign_identity: A\n", mode=0o000)
    try:
        assert _outcome(path) == "refused:unreadable"
    finally:
        path.chmod(0o600)


class _ForeignOwnerOs(ModuleType):
    """Delegates to os, but reports every fstat as owned by another uid."""

    def __init__(self) -> None:
        super().__init__("os")

    def __getattr__(self, name: str) -> Any:
        return getattr(os, name)

    def fstat(self, fd: int) -> os.stat_result:
        real = os.fstat(fd)
        fields = list(real[:10])
        fields[stat.ST_UID] = os.geteuid() + 1
        return os.stat_result(fields)


def test_foreign_owner_is_unreadable(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    path = _write_bootstrap(tmp_path, b"codesign_identity: A\n")
    monkeypatch.setattr(codesign, "os", _ForeignOwnerOs())
    assert _outcome(path) == "refused:unreadable"


def _padded(size: int) -> bytes:
    head = b"codesign_identity: A\n#"
    return head + b"x" * (size - len(head) - 1) + b"\n"


def test_file_at_the_read_cap_is_read(tmp_path: Path) -> None:
    content = _padded(PROMOTION_INPUT_LIMIT)
    assert len(content) == PROMOTION_INPUT_LIMIT
    assert _outcome(_write_bootstrap(tmp_path, content)) == "id:A"


def test_file_over_the_read_cap_is_unreadable(tmp_path: Path) -> None:
    content = _padded(PROMOTION_INPUT_LIMIT + 1)
    assert _outcome(_write_bootstrap(tmp_path, content)) == "refused:unreadable"


def test_read_cap_matches_the_rust_promotion_input_bound() -> None:
    # Rust `installed_set::OUTPUT_LIMIT`; a comment on each constant names the other.
    assert PROMOTION_INPUT_LIMIT == 64 * 1024


# --- The signer ------------------------------------------------------------------------------

darwin_only = pytest.mark.skipif(sys.platform != "darwin", reason="signing runs on macOS only")


class _Runner:
    """A fake process runner: records each argv and replays one outcome."""

    def __init__(self, outcome: subprocess.CompletedProcess[str] | BaseException) -> None:
        self.outcome = outcome
        self.calls: list[tuple[list[str], dict[str, Any]]] = []

    def __call__(self, argv: list[str], **kwargs: Any) -> subprocess.CompletedProcess[str]:
        self.calls.append((list(argv), kwargs))
        if isinstance(self.outcome, BaseException):
            raise self.outcome
        return self.outcome


def _completed(
    code: int, *, stdout: str = "", stderr: str = ""
) -> subprocess.CompletedProcess[str]:
    return subprocess.CompletedProcess(args=[], returncode=code, stdout=stdout, stderr=stderr)


def _staged(tmp_path: Path, member: str = "gdaemon") -> Path:
    staged = tmp_path / member
    staged.write_bytes(b"candidate")
    return staged


def _which(found: str | None) -> Callable[[str], str | None]:
    return lambda _name: found


@darwin_only
def test_adhoc_argv_is_unchanged(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(shutil, "which", _which("/usr/bin/codesign"))
    staged = _staged(tmp_path)
    run = _Runner(_completed(0))
    _codesign_workspace_binary(staged, None, run=run)
    assert [argv for argv, _kwargs in run.calls] == [["codesign", "-f", "-s", "-", str(staged)]]


@darwin_only
def test_adhoc_without_codesign_is_skipped(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(shutil, "which", _which(None))
    run = _Runner(AssertionError("no signing without codesign in ad-hoc mode"))
    _codesign_workspace_binary(_staged(tmp_path), None, run=run)
    assert run.calls == []


@darwin_only
@pytest.mark.parametrize("member", MANAGED_MEMBERS)
def test_identity_argv(tmp_path: Path, member: str) -> None:
    staged = _staged(tmp_path, member)
    run = _Runner(_completed(0))
    _codesign_workspace_binary(staged, CodesignIdentity(SENTINEL), run=run)
    assert len(run.calls) == 1
    argv, kwargs = run.calls[0]
    assert argv == [
        "/usr/bin/codesign", "-f", "-s", SENTINEL, "-i", f"com.gobby.{member}", str(staged),
    ]  # fmt: skip
    assert kwargs.get("shell", False) is False
    assert kwargs.get("capture_output") is True
    assert kwargs.get("check") is False
    assert kwargs.get("timeout") == 30


@darwin_only
def test_identity_mode_does_not_consult_path_lookup(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(shutil, "which", _which(None))
    run = _Runner(_completed(0))
    _codesign_workspace_binary(_staged(tmp_path), CodesignIdentity(SENTINEL), run=run)
    assert [argv[0] for argv, _kwargs in run.calls] == ["/usr/bin/codesign"]


@darwin_only
def test_identity_mode_refuses_an_unknown_member(tmp_path: Path) -> None:
    run = _Runner(AssertionError("an unknown member is never signed"))
    with pytest.raises(BinarySetCoherenceError) as caught:
        _codesign_workspace_binary(_staged(tmp_path, "Evil"), CodesignIdentity(SENTINEL), run=run)
    assert str(caught.value) == "identity signing refused: unknown_member"
    assert run.calls == []


def _refusal(
    tmp_path: Path, outcome: subprocess.CompletedProcess[str] | BaseException
) -> tuple[BinarySetCoherenceError, _Runner]:
    run = _Runner(outcome)
    with pytest.raises(BinarySetCoherenceError) as caught:
        _codesign_workspace_binary(_staged(tmp_path), CodesignIdentity(SENTINEL), run=run)
    return caught.value, run


def _assert_no_identity(error: BaseException, caplog: pytest.LogCaptureFixture) -> None:
    assert SENTINEL not in "".join(traceback.format_exception(error))
    assert "SENTINEL99" not in caplog.text


@darwin_only
def test_identity_failure_reports_the_exit_code_only(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    echoed = f"{SENTINEL}: no identity found in keychain"
    error, run = _refusal(tmp_path, _completed(1, stdout=echoed, stderr=echoed))
    assert str(error) == "gdaemon: identity signing failed (exit 1)"
    assert len(run.calls) == 1
    _assert_no_identity(error, caplog)


@darwin_only
def test_identity_timeout_refuses_without_retry_or_fallback(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    timeout = subprocess.TimeoutExpired(cmd=["/usr/bin/codesign", "-s", SENTINEL], timeout=30)
    error, run = _refusal(tmp_path, timeout)
    assert str(error) == "gdaemon: identity signing refused: timeout"
    assert len(run.calls) == 1
    _assert_no_identity(error, caplog)


@darwin_only
def test_identity_without_codesign_refuses(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    missing = FileNotFoundError(2, "No such file or directory", "/usr/bin/codesign")
    error, run = _refusal(tmp_path, missing)
    assert str(error) == "gdaemon: identity signing refused: codesign_unavailable"
    assert len(run.calls) == 1
    _assert_no_identity(error, caplog)


@darwin_only
def test_identity_launch_failure_refuses(tmp_path: Path, caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.DEBUG)
    error, run = _refusal(tmp_path, PermissionError(13, "Permission denied"))
    assert str(error) == "gdaemon: identity signing refused: launch_failed"
    assert len(run.calls) == 1
    _assert_no_identity(error, caplog)


@darwin_only
def test_identity_success_logs_no_identity(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    run = _Runner(_completed(0, stdout=SENTINEL, stderr=SENTINEL))
    _codesign_workspace_binary(_staged(tmp_path), CodesignIdentity(SENTINEL), run=run)
    assert "SENTINEL99" not in caplog.text
