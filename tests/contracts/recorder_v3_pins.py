"""Pin modules of the v3 corpus: one tuple of a family's case file names in manifest order.

``write_pins`` writes ``tests/contracts/v3_pins/<module>.py`` through the one writer. The recorder
runs it as ``--pins`` with ``--family``; it reads the manifest and the case templates only and
starts no daemon. A family's module is its own name unless ``PIN_MODULES`` maps it to another
module; a module holds the case files of every family that maps to it, in manifest order. The
module's constant is the module name in upper case.
"""

from __future__ import annotations

import json
from pathlib import Path

from tests.contracts import corpus_v3, pilot_writer
from tests.contracts.recorder_v3_redact import SecretRegistry

PIN_DIR = Path(__file__).resolve().parent / "v3_pins"
# Families pinned in another family's module: family to module.
PIN_MODULES = {
    "a1_config": "a1",
    "a1_publisher": "a1",
    "a1_runtime": "a1",
    "closure_nodefault": "closure",
}


class PinError(ValueError):
    """The family is not in the manifest; no pin module was written."""


def pin_module(family: str) -> str:
    """The pin module a family's case files are written to."""
    return PIN_MODULES.get(family, family)


def pin_text(family: str, file_names: list[str]) -> str:
    """The source of a family's pin module."""
    constant = family.upper()
    summary = (
        f"Case files of the {family} family in manifest order, written by the recorder's --pins."
    )
    lines = [f'"""{summary}"""', ""]
    if file_names:
        lines.append(f"{constant}: tuple[str, ...] = (")
        line_length = 100
        chunk_width = line_length - len('        ""')
        for name in file_names:
            line = f'    "{name}",'
            if len(line) <= line_length:
                lines.append(line)
                continue
            lines.append("    (")
            for offset in range(0, len(name), chunk_width):
                chunk = name[offset : offset + chunk_width]
                lines.append(f'        "{chunk}"')
            lines.append("    ),")
        lines.append(")")
    else:
        lines.append(f"{constant}: tuple[str, ...] = ()")
    return "\n".join(lines) + "\n"


def write_pins(
    family: str, *, corpus_dir: Path = corpus_v3.V3_DIR, out_dir: Path = PIN_DIR
) -> Path:
    """Write the pin module that holds ``family`` into ``out_dir`` and return its path."""
    manifest = json.loads((corpus_dir / "manifest.json").read_text())
    if family not in manifest.get("families", {}):
        raise PinError(f"family {family} is not in the manifest")
    module = pin_module(family)
    file_names = [
        str(name)
        for name in manifest.get("cases", [])
        if pin_module(
            str(json.loads((corpus_dir / "templates" / str(name)).read_text()).get("family"))
        )
        == module
    ]
    path = out_dir / f"{module}.py"
    pilot_writer.write_committed(
        path, pin_text(module, file_names), registry=SecretRegistry(), scratch_root=out_dir
    )
    return path
