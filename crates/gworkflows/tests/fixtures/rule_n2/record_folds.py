"""Record which cased characters CPython 3.14.3's re matches for each (?i) literal."""

import ast
import json
import platform
import re
import sys
import unicodedata
from pathlib import Path


def extra_cases() -> set[str]:
    # re folds these pairs beyond str.lower and str.upper; read the table from re's source.
    source = Path(re.__file__).with_name("_casefix.py").read_text(encoding="utf-8")
    for node in ast.parse(source).body:
        if isinstance(node, ast.Assign) and [ast.unparse(t) for t in node.targets] == [
            "_EXTRA_CASES"
        ]:
            table = ast.literal_eval(node.value)
            return {chr(code) for key, values in table.items() for code in (key, *values)}
    raise SystemExit("re/_casefix.py has no _EXTRA_CASES table")


def main() -> None:
    if platform.python_implementation() != "CPython" or sys.version_info[:3] != (3, 14, 3):
        raise SystemExit("record_folds.py requires the CPython 3.14.3 oracle")

    cased = {
        char
        for code in range(sys.maxunicode + 1)
        if not 0xD800 <= code <= 0xDFFF
        and ((char := chr(code)).lower() != char or char.upper() != char or char.casefold() != char)
    }
    candidates = sorted(cased | extra_cases())
    rows = []
    for char in candidates:
        pattern = "(?i)" + re.escape(char)
        compiled = re.compile(pattern)
        folds = [subject for subject in candidates if compiled.fullmatch(subject)]
        if char not in folds:
            raise SystemExit(f"{pattern!r} does not match itself")
        rows.append({"char": char, "pattern": pattern, "folds": folds})

    header = {
        "cpython_version": platform.python_version(),
        "unicode_version": unicodedata.unidata_version,
    }
    lines = [f"  {json.dumps(key)}: {json.dumps(value)}" for key, value in header.items()]
    records = ",\n".join(f"    {json.dumps(row, ensure_ascii=True)}" for row in rows)
    lines.append(f'  "rows": [\n{records}\n  ]')
    Path(__file__).with_name("folds.json").write_text(
        "{\n" + ",\n".join(lines) + "\n}\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
