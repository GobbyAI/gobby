"""Record interpreter classifier outcomes for the in-crate contrast tests.

The programs are classified as source only; none of them runs.
"""

import json
import platform
import sys
from pathlib import Path

from gobby.hooks._inline_interpreter_classifier import (
    _classify_inline_interpreter,
    _classify_interpreter_source,
)
from gobby.hooks._python_pipeline_classifier import (
    _classify_python_source_evidence,
    _inline_interpreter_parts,
)
from gobby.utils.python_source import parse_agent_source

PYTHON = {
    "bfs_nested_after_top": "from pathlib import Path as P\nif x:\n    P('a').touch()\nP('b').touch()",
    "ifexp_test_first": "import os\nos.remove('b') if os.remove('t') else os.remove('c')",
    "dict_keys_first": "import os\n{os.remove('k1'): os.remove('v1'), os.remove('k2'): os.remove('v2')}",
    "kw_defaults_before_defaults": "import os\ndef f(a=os.remove('A'), *, b=os.remove('B')):\n    pass",
    "elif_nests": (
        "import os\nif a:\n    pass\nelif b:\n    pass\nelif c:\n    os.remove('deep')\n"
        "x = [[os.remove('mid')]]"
    ),
    "else_inlines": "import os\nif a:\n    pass\nelse:\n    os.remove('e')\nx = [os.remove('m')]",
    "call_args_then_keywords": "import os\nf(k=[os.remove('kw')], *[os.remove('st')])",
    "decorator_after_body": (
        "import os\n@g(os.remove('d'))\ndef f(x=os.remove('p')):\n    os.remove('b')"
    ),
    "fstring_value": "import os\nf\"{os.remove('f')}\"",
    "fstring_spec": "import os\nf\"{x:{os.remove('s')}}\" ; os.remove('t')",
    "dedupe": "import os\nos.remove('a'); os.remove('b'); os.remove('a')",
    "rename_pair": "import os\nos.rename('s', 'd')",
    "shutil_copy_dest": "import shutil\nshutil.copy('s', 'd')",
    "path_value_bound": "from pathlib import Path\np = Path('a')\np.touch()",
    "path_value_rebound": "from pathlib import Path\np = Path('a')\np = Path('b')\np.touch()",
    "path_value_escape": "from pathlib import Path\np = Path('a')\nq = p\np.touch()",
    "path_replace_needs_path": "x.replace('a', 'b')",
    "path_open_write": "from pathlib import Path\nPath('o').open('w')",
    "path_open_read": "from pathlib import Path\nprint(Path('o').open().read())",
    "open_bytes_mode": "open('f', b'r')",
    "open_read_mode": "print(open('f', 'rb').read())",
    "open_keyword_mode": "open('f', mode='a')",
    "open_unknown_target": "open(name, 'w')",
    "io_open": "import io\nio.open('f', 'w')",
    "tar_read": "import tarfile\ntarfile.open('t.tgz', 'r:gz')",
    "tar_write": "import tarfile\ntarfile.open('t.tgz', 'w:gz')",
    "zip_write": "import zipfile\nzipfile.ZipFile('z.zip', 'w')",
    "zip_read": "import zipfile\nprint(zipfile.ZipFile('z.zip').namelist())",
    "extractall_dest": "import zipfile\nzipfile.ZipFile('z.zip').extractall('out')",
    "extract_without_archive": "x.extract('m', 'out')",
    "extract_with_archive": "import tarfile\nx.extract('m', path='out')",
    "subprocess_rm": "import subprocess\nsubprocess.run(['rm', 'x'])",
    "subprocess_git_commit": "import subprocess\nsubprocess.run(['git', 'commit'])",
    "subprocess_git_filtered": "import subprocess\nsubprocess.run(['git', 1, 'commit'])",
    "subprocess_git_status": "import subprocess\nsubprocess.run(['git', 'status'])",
    "os_system_info_separator": "import os\nos.system('\\x1crm x')",
    "os_system_blank": "import os\nos.system('   ')",
    "reflection_eval": "eval('1')",
    "dunder_attribute": "print(x.__class__)",
    "metadata_dunder": "import json\nprint(json.__name__)",
    "modules_attribute": "import sys\nsys.modules",
    "store_on_import": "import json\njson.x = 1",
    "pure_module_io": "import csv\ncsv.io",
    "alias_shadows_reserved": "import os as json",
    "fresh_alias": "import statistics as st\nprint(st.mean([1]))",
    "star_import": "from os import *",
    "conflicting_import": "import os\nimport shutil as os",
    "rebound_builtin": "print = 1",
    "open_not_called": "f = open",
    "read_only_json": "import json, sys\nprint(json.load(sys.stdin)['a'])",
    "json_load_bad_source": "import json\njson.load(x)",
    "json_load_open": "import json\nprint(json.load(open('a.json')))",
    "lambda_scope": "print(sorted([1], key=lambda v: v))",
    "lambda_unsafe": "print(sorted([1], key=lambda v: v.foo()))",
    "filter_none": "print(list(filter(None, [1])))",
    "map_bad_callable": "print(list(map(x.y, [1])))",
    "iter_sentinel": "import sys\nfor line in iter(sys.stdin.readline, ''):\n    print(line)",
    "with_open_read": "with open('a') as fh:\n    print(fh.read())",
    "with_open_write_trusted": "with open('a', 'w') as fh:\n    fh.write('x')",
    "with_open_write_reused": "with open('a', 'w') as fh:\n    fh.write('x')\nfh = 2",
    "async_def": "async def f():\n    pass",
    "async_for_mutation": "import os\nasync def f():\n    async for x in y:\n        os.remove('a')",
    "class_def": "class A:\n    pass",
    "functiondef_safe": "def f(v):\n    return v + 1\nprint(f(1))",
    "functiondef_type_params": "def f[T: os.remove('tp')](v):\n    return v\nprint(f(1))",
    "lambda_in_trusted": "import os\nf = lambda: 1\nos.remove('a')",
    "comprehension_async": "async def f():\n    return [x async for x in y]",
    "global_stmt": "global x",
    "delete_stmt": "del x",
    "namespace_escape": "from pathlib import Path\np = Path('a')\nglobals()\np.touch()",
    "path_inspection_ok": "from pathlib import Path\np = Path('a')\nprint(p.name)\np.touch()",
    "path_nonescaping_call": "from pathlib import Path\np = Path('a')\nprint(p.exists())\np.touch()",
    "path_method_reference": "from pathlib import Path\np = Path('a')\nm = p.exists\np.touch()",
    "private_attribute": "from pathlib import Path\np = Path('a')\nprint(x._y)\np.touch()",
    "subscript_store": "from pathlib import Path\np = Path('a')\nx[0] = 1\np.touch()",
    "walrus_path": "from pathlib import Path\n(p := Path('a')).touch()",
    "annassign_path": "from pathlib import Path\np: Path = Path('a')\np.touch()",
    "aug_assign_rebinds": "from pathlib import Path\np = Path('a')\np += 1\np.touch()",
    "type_alias": "type X = int",
    "match_binding": "match x:\n    case [a, *rest]:\n        print(a)\n    case {'k': v, **others}:\n        print(v)",
    "except_binding": "try:\n    pass\nexcept ValueError as err:\n    print(err)",
    "starred_call": "print(*x)",
    "kwargs_call": "print(**x)",
    "xml_fromstring": "import xml.etree.ElementTree as ET\nprint(ET.fromstring('<a/>').tag)",
    "pure_module_chain": "import csv\nprint(csv.reader.x)",
    "pure_module_call": "import re\nprint(re.compile('a').match('a'))",
    "stream_write": "import sys\nsys.stdout.write('x')",
    "syntax_error": "print(1",
    "empty": "",
    "tstring": "print(t'{x}')",
    "global_trusted_write": "import os\nos.remove('a')\nglobal y",
    "nonlocal_unicode_space": "import os\nos.system('\\u2003rm x')",
    # A left-deep BinOp chain: CPython parses both, and the classifier's recursive
    # walk raises RecursionError on the long one (first at about 495 operands under
    # the default recursion limit of 1,000).
    "binop_chain_control": "print(" + "+".join(["1"] * 300) + ")",
    "binop_chain_recursion": "print(" + "+".join(["1"] * 1000) + ")",
}


def cpython_parse(source: str) -> str:
    """The result tag of the classifier's own exec-mode parse of `source`."""
    try:
        parse_agent_source(source)
    except SyntaxError:
        return "SyntaxError"
    except RecursionError:
        return "RecursionError"
    except MemoryError:
        return "MemoryError"
    return "accepted"


def python_outcome(source: str) -> dict[str, object]:
    """The classifier's verdict and evidence, or the resource error it raised."""
    try:
        classification, evidence = _classify_python_source_evidence(source)
    except RecursionError:
        return {"error": "RecursionError"}
    except MemoryError:
        return {"error": "MemoryError"}
    return {
        "classification": str(classification),
        "mutation": (
            {"targets": evidence.targets, "unverified": evidence.unverified}
            if evidence is not None
            else None
        ),
    }


INLINE = {
    "node_nbsp": ("node", "require('fs')\u00a0.writeFileSync('a','b')"),
    "node_fs_word": ("node", "fs.writeFileSync('a','b')"),
    "node_fs_chain": ("node", "fs.promises.appendFile('a','b')"),
    "node_child_process": ("node", "require('child_process')"),
    "node_child_process_word": ("node", "const cp = child_process"),
    "node_template": ("node", "console.log(`${x}`)"),
    "node_template_plain": ("node", "console.log(`x`)"),
    "node_require_dynamic": ("node", "require(x)"),
    "node_require_string": ("node", "require('path')"),
    "node_require_fs_read": ("node", "require('fs').readFileSync('a')"),
    "node_fs_index": ("node", "fs['writeFileSync']('a')"),
    "node_eval": ("node", "eval('1')"),
    "node_function_ctor": ("node", "Function ('x')"),
    "node_block_comment_open": ("node", "/* unterminated"),
    "node_line_comment": ("node", "// fs.writeFileSync('a')\nconsole.log(1)"),
    "node_unterminated_string": ("node", "console.log('x"),
    "node_unicode_word_boundary": ("node", "éfs.writeFileSync('a')"),
    "node_zwj_boundary": ("node", "\u200dfs.writeFileSync('a')"),
    "node_info_separator_space": ("node", "fs\x1c.writeFileSync('a')"),
    "ruby_read": ("ruby", "puts File.read('a')"),
    "ruby_delete": ("ruby", "File.delete('a')"),
    "ruby_fileutils": ("ruby", "FileUtils.rm_rf('a')"),
    "ruby_system": ("ruby", "system 'ls'"),
    "ruby_backtick": ("ruby", "puts `ls`"),
    "ruby_open_write": ("ruby", "File.open('a', 'w') { |f| f.puts 1 }"),
    "ruby_open_read": ("ruby", "File.open('a', 'r') { |f| puts f.read }"),
    "ruby_open_no_mode": ("ruby", "File.open('a') { |f| puts f.read }"),
    "ruby_open_unclosed": ("ruby", "File.open('a', 'r'"),
    "ruby_open_dynamic_mode": ("ruby", "File.open('a', m)"),
    "ruby_open_bare_write": ("ruby", "File.open 'a', 'w' do |f| end"),
    "ruby_open_bare_single": ("ruby", "File.open 'a' do |f| end"),
    "ruby_open_bare_then_paren": ("ruby", "File.open 'a', 'r'; File.open('b', 'w')"),
    "ruby_interpolation": ("ruby", 'puts "#{x}"'),
    "ruby_eval": ("ruby", "eval('1')"),
    "ruby_comment": ("ruby", "# File.delete('a')\nputs 1"),
    "ruby_mode_plus": ("ruby", "File.open('a', 'r+')"),
    "ruby_escape": ("ruby", "puts 'it\\'s'"),
    "perl": ("perl", "print 1"),
}

ARGV = {
    "argv_eval_equals": ("node", ["--eval=console.log(1)"]),
    "argv_e_missing": ("ruby", ["-e"]),
    "argv_ruby_eval_flag": ("ruby", ["--eval", "puts 1"]),
    "argv_no_flag": ("node", ["script.js"]),
    "argv_first_flag_wins": ("node", ["-e", "console.log(1)", "-e", "fs.rmSync('a')"]),
}

PARTS = {
    "parts_empty": [],
    "parts_plain": ["python3", "-c", "x"],
    "parts_uv_run": ["uv", "run", "--with", "x", "/usr/bin/python3", "-c", "x"],
    "parts_uv_run_none": ["uv", "run", "pytest"],
    "parts_uv_other": ["uv", "pip", "python"],
    "parts_uv_path": ["/opt/uv", "run", "node", "-e", "x"],
}


def main() -> None:
    if platform.python_version() != "3.14.3":
        raise SystemExit("Run the recording with CPython 3.14.3")
    rows: list[dict[str, object]] = []
    for key, source in PYTHON.items():
        rows.append(
            {
                "id": key,
                "entry": "python_source",
                "input": {"source": source},
                "parse_mode": "exec",
                "cpython_parse": cpython_parse(source),
                "expected": python_outcome(source),
            }
        )
    for key, (interpreter, source) in INLINE.items():
        rows.append(
            {
                "id": key,
                "entry": "interpreter_source",
                "input": {"interpreter": interpreter, "source": source},
                "expected": str(_classify_interpreter_source(interpreter, source)),
            }
        )
    for key, (interpreter, arguments) in ARGV.items():
        rows.append(
            {
                "id": key,
                "entry": "inline_interpreter",
                "input": {"interpreter": interpreter, "arguments": arguments},
                "expected": str(_classify_inline_interpreter(interpreter, arguments)),
            }
        )
    for key, parts in PARTS.items():
        rows.append(
            {
                "id": key,
                "entry": "inline_interpreter_parts",
                "input": {"parts": parts},
                "expected": _inline_interpreter_parts(parts),
            }
        )
    payload = {
        "cpython_version": platform.python_version(),
        "recursion_limit": sys.getrecursionlimit(),
        "rows": rows,
    }
    Path(__file__).with_name("interpreter_contrasts.json").write_text(
        json.dumps(payload, indent=1, ensure_ascii=True) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
