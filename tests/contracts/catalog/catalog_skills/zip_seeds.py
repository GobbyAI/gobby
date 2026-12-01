"""Synthetic ZIP archives for the daemon legs of the skills ZIP and scanner-companion cases.

Each daemon template stages its archive as a ``content_base64`` file seed in the case checkout
and installs it through ``install_skill`` by its ``@checkout@`` path. The committed seed bytes are
the fixture; this module is the reviewed recipe they were generated from. Every member has a
fixed name, timestamp, creator system and mode, so the recipe never reads the clock. A rebuilt
archive may still differ in its DEFLATE bytes under another zlib, so the tests compare the
committed archive with the recipe member by member and pin the committed bytes by SHA-256.

The members follow the in-process twins in ``local_sources.py`` and ``scanner_retention.py``,
with two differences. Each archive's skill is named per scenario (``skill_name``), and the
absolute member is the fixed path ``ABSOLUTE_MEMBER`` rather than a path under the twin's
temporary root.
"""

from __future__ import annotations

import base64
import io
import stat
from dataclasses import dataclass
from zipfile import ZIP_DEFLATED, ZIP_STORED, ZipFile, ZipInfo

from tests.contracts.catalog.catalog_skills.local_sources import README

DATE_TIME = (2026, 1, 1, 0, 0, 0)
UNIX = 3
FILE_MODE = (stat.S_IFREG | 0o644) << 16
LINK_MODE = (stat.S_IFLNK | 0o777) << 16
ABSOLUTE_MEMBER = "/synthetic-outside.txt"
# The malformed archive is plain text with a .zip name; it needs no binary seed.
MALFORMED_TEXT = "Synthetic invalid archive."
ZIP_SCENARIOS = (
    "zip_valid",
    "zip_traversal",
    "zip_absolute",
    "zip_symlink",
    "zip_malformed",
    "zip_many_members",
    "zip_ratio",
    "zip_failure_cleanup",
)
COMPANION_SCENARIO = "scanner_companion"


@dataclass(frozen=True)
class Member:
    """One archive member: its name, bytes, compression and mode bits."""

    name: str
    data: bytes
    compress_type: int = ZIP_STORED
    external_attr: int = FILE_MODE


def _text(name: str, text: str, compress_type: int = ZIP_STORED) -> Member:
    return Member(name, text.encode(), compress_type)


def skill_name(scenario: str) -> str:
    """The skill an archive installs, named per scenario: the cases share one family daemon,
    so an installed name must not collide with another case's in either recording order."""
    return "syn-archive-" + scenario.replace("_", "-")


def _skill_md(scenario: str, note: str) -> Member:
    front = f"---\nname: {skill_name(scenario)}\ndescription: Synthetic source fixture.\n---\n\n"
    return _text("SKILL.md", f"{front}{note}\n")


def members(scenario: str) -> tuple[Member, ...]:
    """The members of one scenario's archive, in archive order."""
    if scenario == COMPANION_SCENARIO:
        return (
            _skill_md(scenario, "Read the synthetic guide."),
            _text(README, "Synthetic marker: PASSWORD POST\n"),
        )
    if scenario not in ZIP_SCENARIOS or scenario == "zip_malformed":
        raise ValueError(f"no archive recipe for {scenario!r}")
    base = (
        _skill_md(scenario, "Read the archive guide."),
        _text(README, "Synthetic companion.\n"),
    )
    extra: tuple[Member, ...] = ()
    if scenario == "zip_failure_cleanup":
        extra = (
            _text("references/copied-before-refusal.txt", "Synthetic staged member."),
            _text("../synthetic-cleanup.txt", "Synthetic refused member."),
        )
    elif scenario == "zip_traversal":
        extra = (_text("../synthetic-outside.txt", "Synthetic fixture."),)
    elif scenario == "zip_absolute":
        extra = (_text(ABSOLUTE_MEMBER, "Synthetic fixture."),)
    elif scenario == "zip_symlink":
        extra = (Member("references/synthetic-link", b"note.synthetic", ZIP_STORED, LINK_MODE),)
    elif scenario == "zip_many_members":
        extra = tuple(
            _text(f"references/member-{index:02d}.txt", "Synthetic fixture.") for index in range(96)
        )
    elif scenario == "zip_ratio":
        extra = (_text("references/repeated.txt", "x" * 32768, ZIP_DEFLATED),)
    return base + extra


def build(scenario: str) -> bytes:
    """The archive bytes of one scenario, built without reading the clock."""
    buffer = io.BytesIO()
    with ZipFile(buffer, "w") as archive:
        for member in members(scenario):
            info = ZipInfo(member.name, date_time=DATE_TIME)
            info.create_system = UNIX
            info.external_attr = member.external_attr
            info.compress_type = member.compress_type
            archive.writestr(info, member.data)
    return buffer.getvalue()


def encoded(scenario: str) -> str:
    """The ``content_base64`` value of one scenario's archive seed."""
    return base64.b64encode(build(scenario)).decode()
