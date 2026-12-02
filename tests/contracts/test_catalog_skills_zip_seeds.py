"""The archive seeds of the skills ZIP and scanner-companion daemon legs.

Each template stages its archive with a ``content_base64`` file seed and installs it by its
``@checkout@`` path. The committed bytes are pinned by SHA-256 and compared with the recipe in
``zip_seeds.py`` member by member; an archive with only stored members must also rebuild byte
for byte. The deflated member of the ratio archive is compared by content, since DEFLATE output
may differ under another zlib.
"""

from __future__ import annotations

import hashlib
import json
import zipfile
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import pilot_scan
from tests.contracts.catalog.catalog_skills import zip_seeds
from tests.contracts.recorder_v3_seeds import (
    CHECKOUT_PLACEHOLDER,
    MAX_FILE_SEED_BYTES,
    apply_file_seed,
)
from tests.contracts.test_catalog_replay_skills import ARCHIVE_SCENARIOS, FAMILY, MCP_ROWS

pytestmark = pytest.mark.unit

REPO_ROOT = Path(__file__).resolve().parents[2]
TEMPLATES = Path(__file__).resolve().parent / "v3" / "templates"
SEED_INDEX = 2
# SHA-256 of each committed archive's decoded bytes.
ARCHIVE_DIGESTS = {
    "zip_valid": "5f2947bf76e8649380a95286bacc6c77a98d73534bc69fe0d6b7bb90f233fc5d",
    "zip_traversal": "6e84e16c6b56d5e9d0b1b793a388ed14a64a997a5a99c4285010e8853c44ab01",
    "zip_absolute": "0d46471eaadeb6c1cd17a2679ba0155cd9391d49b096a1f7d3334fb07ffd73d3",
    "zip_symlink": "9ddfb8fe52b892c9bfc350132f41da51055f7809c8c30702e5fe033b47e7cba7",
    "zip_many_members": "d193876fdef4a5b1e47aa6b52773d89f0837913021120fb30ec0b738170a2c39",
    "zip_ratio": "6624c38eff146ac40eabc38f0389531c58bf5ebf6a1b6f70f47df44418d19715",
    "zip_failure_cleanup": "68676ecea1ee7aa0ed5b614572b60c59d8f52fc292057da593f6e7ccce081509",
    "scanner_companion": "749648405284dcc909c0b03605eac9f876d38697e4b4ed6b80b564b99be53e79",
}
BINARY = tuple(scenario for scenario in ARCHIVE_SCENARIOS if scenario != "zip_malformed")


def _template(scenario: str) -> tuple[Path, dict[str, Any]]:
    path = TEMPLATES / f"{FAMILY}_mcp_install_skill_{scenario}.json"
    return path, json.loads(path.read_text())


def _staged(scenario: str, checkout: Path) -> Path:
    _, template = _template(scenario)
    return apply_file_seed("file", template["seed"][SEED_INDEX]["file"], checkout=checkout)


def test_every_binary_archive_has_a_digest() -> None:
    assert set(ARCHIVE_DIGESTS) == set(BINARY)


@pytest.mark.parametrize("scenario", ARCHIVE_SCENARIOS)
def test_template_installs_its_seeded_archive(scenario: str) -> None:
    _, template = _template(scenario)
    assert template["name"] == f"{FAMILY}_mcp_install_skill_{scenario}"
    assert template["ledger_key"] == MCP_ROWS["install_skill"]
    assert [next(iter(step)) for step in template["seed"]] == ["project", "principal", "file"]
    seed = template["seed"][SEED_INDEX]["file"]
    assert seed["path"].endswith(".zip")
    assert template["invocation"]["tool"] == "install_skill"
    source = template["invocation"]["arguments"]["source"]
    assert source == f"{CHECKOUT_PLACEHOLDER}/{seed['path']}"
    tables = [delta["table"] for delta in template["db_delta"]]
    assert tables == ["skills", "skill_files"]


@pytest.mark.parametrize("scenario", BINARY)
def test_archive_seed_matches_its_pin_and_recipe(scenario: str, tmp_path: Path) -> None:
    data = _staged(scenario, tmp_path).read_bytes()
    assert len(data) <= MAX_FILE_SEED_BYTES
    assert hashlib.sha256(data).hexdigest() == ARCHIVE_DIGESTS[scenario]
    with zipfile.ZipFile(_staged(scenario, tmp_path)) as archive:
        observed = [
            (
                info.filename,
                archive.read(info),
                info.compress_type,
                info.external_attr,
                info.create_system,
                info.date_time,
            )
            for info in archive.infolist()
        ]
    expected = [
        (
            member.name,
            member.data,
            member.compress_type,
            member.external_attr,
            zip_seeds.UNIX,
            zip_seeds.DATE_TIME,
        )
        for member in zip_seeds.members(scenario)
    ]
    assert observed == expected
    if all(member.compress_type == zipfile.ZIP_STORED for member in zip_seeds.members(scenario)):
        assert zip_seeds.build(scenario) == data


def test_each_archive_installs_its_own_skill_name() -> None:
    names = [
        member.data.decode().split("\n", 2)[1]
        for scenario in BINARY
        for member in zip_seeds.members(scenario)
        if member.name == "SKILL.md"
    ]
    assert names == [f"name: {zip_seeds.skill_name(scenario)}" for scenario in BINARY]
    assert len(set(names)) == len(BINARY)


def test_ratio_archive_deflates_its_repeated_member(tmp_path: Path) -> None:
    with zipfile.ZipFile(_staged("zip_ratio", tmp_path)) as archive:
        info = archive.getinfo("references/repeated.txt")
    assert info.compress_type == zipfile.ZIP_DEFLATED
    assert info.file_size == 32768
    assert info.file_size >= 100 * info.compress_size


def test_malformed_archive_is_a_text_seed(tmp_path: Path) -> None:
    _, template = _template("zip_malformed")
    seed = template["seed"][SEED_INDEX]["file"]
    assert seed["text"] == zip_seeds.MALFORMED_TEXT
    assert not zipfile.is_zipfile(_staged("zip_malformed", tmp_path))


def test_absolute_member_is_no_host_path() -> None:
    assert zip_seeds.ABSOLUTE_MEMBER.startswith("/")
    assert not pilot_scan.text_shapes(zip_seeds.ABSOLUTE_MEMBER)


@pytest.mark.parametrize("scenario", ARCHIVE_SCENARIOS)
def test_template_passes_the_corpus_scan(scenario: str) -> None:
    path, template = _template(scenario)
    relative = str(path.relative_to(REPO_ROOT))
    assert pilot_scan.text_shapes(path.read_text()) == []
    hits = pilot_scan.proof_shape_hits(
        template, file=relative, allowed=pilot_scan.policy_exemptions()
    )
    assert hits == []
