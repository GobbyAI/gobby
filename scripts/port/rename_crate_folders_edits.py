"""The reviewed edits of rename_crate_folders.py: places that name a crate folder without `crates/`.

Each row is a file, its text, the new text and how often the text occurs. Most are tables in
which one word is a program in one column and a folder in the next.
"""

FOLDERS = {
    "gclient": "gobby-client",
    "gcode": "gobby-code",
    "gcore": "gobby-core",
    "gdaemon": "gobby-daemon",
    "ghook": "gobby-hooks",
    "gmcp": "gobby-mcp",
    "gterminal": "gobby-terminal",
    "gtest-support": "gobby-test-support",
}
PROGRAMS = {
    "gcode": "gcode",
    "gdaemon": "gdaemon",
    "ghook": "ghook",
    "gclient": "gclient",
    "gmcp": "gmcp",
    "gterm": "gterminal",
}
HASHES = (
    (
        "2d51d9d6e0ea216605b899821ef29630a62231abd9bab0087a044e12a7aa7c40",
        "f897df6091bd2bd90e80e523e77f8d52a11bfa2e02202d45b1ae23b5990dd3b4",
    ),
    (
        "04f71cb7435ba9c5595b1b1e755a1d86c12a5523920b2e4a882241561eb2e157",
        "fb0b95c55a9d60740faea31f19e32788da1b4758385b64e12791182b472f6784",
    ),
    (
        "01d60c3d3923bccab099c8c82633c7525734b5b99f585cf74354b28c73b43d36",
        "7de0fcdc1fb4b90018c710a0ea42b226cd1fdb75f4632ebd8b5f001b791873d9",
    ),
    (
        "2452997e5fff0daf6832ddbbfc689f1badc8a349d1222307544d9a71c9ebbc16",
        "adda23fa1c3eac7110c5c2f37b216a59cdc813a2a3e417e8eb31067e5063ccf2",
    ),
    (
        "bbea242649543747cbe0f9ac9fc3ee0d0c3578b512db57103e37dbd778b5e34f",
        "5caf260e7e50a46f4e4f0d7bfb1d7c1399713faf57130ca973fdf74938fdc0c2",
    ),
    (
        "9ee556709bceff51af217f93436f8a8ab933d92b29bab6f1930b8d035106d254",
        "d5ebbee53ecd1ada76da81420242aebb5aa4bb2614733ceae524b5191b130f54",
    ),
)


def _named(text: str) -> str:
    """`text` with every quoted old folder name replaced."""
    for old, new in FOLDERS.items():
        text = text.replace(f'"{old}"', f'"{new}"')
    return text


IDENTITY = "src/gobby/install/bin_release_identity.py"
FRESHNESS = "src/gobby/install/bin_freshness_promotion.py"
RECEIPTS = "crates/gtasks/src/close/version_receipts.rs"
WORKSPACE = "crates/gcore/src/installed_set/promotion/release/workspace.rs"
WORKSPACE_TESTS = "crates/gcore/src/installed_set/promotion/release/workspace/tests.rs"
CUTOVER_TESTS = "crates/gclient/src/command/cutover/tests/verb.rs"
STATUS_TESTS = "crates/gclient/src/command/status/tests.rs"
FENCE = "crates/gdaemon/tests/write_fence_scan.rs"
COMPONENT_TESTS = "tests/cli/test_install_binary_components.py"
CUTOVER_PY = "tests/cli/test_cutover.py"
CONTRACTS_PY = "tests/test_cli_contracts.py"
GENERATIONS_PY = "tests/install/test_bin_generations.py"
RESTORE_PY = "tests/install/test_bin_restore.py"
VERSIONS_PY = "tests/install/test_binary_release_versions.py"
GOLDENS_PY = "tests/install/test_promotion_goldens.py"
HOLD_PY = "tests/install/test_promotion_hold.py"
SIDECAR_PY = "tests/install/test_promotion_sidecar_lock.py"
SWAP_PY = "tests/install/test_receipt_after_swap.py"

CRATE_TUPLE = '("gcode", "gdaemon", "ghook", "gclient", "gmcp", "gterminal", "gcore")'
MEMBER_MANIFEST = 'manifest = workspace / "crates" / name / "Cargo.toml"'
SYNTHETIC = (GENERATIONS_PY, RESTORE_PY, VERSIONS_PY, GOLDENS_PY, HOLD_PY, SIDECAR_PY, SWAP_PY)

EDITS: list[tuple[str, str, str, int]] = [
    # Production tables.
    *(
        (IDENTITY, f'    "{program}": "{old}",\n', f'    "{program}": "{FOLDERS[old]}",\n', 1)
        for program, old in PROGRAMS.items()
    ),
    (FRESHNESS, '("gclient", "gcore")', '("gobby-client", "gobby-core")', 1),
    (FRESHNESS, '("gmcp", "gcore")', '("gobby-mcp", "gobby-core")', 1),
    (FRESHNESS, '("gterminal",)', '("gobby-terminal",)', 1),
    (
        "src/gobby/cli/install_components.py",
        '{"gclient": "gclient", "gmcp": "gmcp", "gterm": "gterminal"}',
        '{"gclient": "gobby-client", "gmcp": "gobby-mcp", "gterm": "gobby-terminal"}',
        1,
    ),
    *(
        (
            f"src/gobby/cli/install_setup_{program}.py",
            f'_CRATE_DIR = "{PROGRAMS[program]}"',
            f'_CRATE_DIR = "{FOLDERS[PROGRAMS[program]]}"',
            1,
        )
        for program in ("gclient", "gmcp", "gterm")
    ),
    *(
        (RECEIPTS, f'("{program}", "{old}")', f'("{program}", "{FOLDERS[old]}")', 1)
        for program, old in PROGRAMS.items()
    ),
    (
        WORKSPACE,
        '    let crate_name = if name == "gterm" { "gterminal" } else { name };\n',
        "    let crate_name = match name {\n"
        + "".join(f'        "{p}" => "{FOLDERS[old]}",\n' for p, old in PROGRAMS.items())
        + '        _ => return Err(format!("no crate folder is known for {name}")),\n'
        + "    };\n",
        1,
    ),
    # Rust tests.
    *(
        (WORKSPACE_TESTS, f'        "{old}",\n', f'        "{FOLDERS[old]}",\n', 1)
        for old in ("gterminal", "gcore")
    ),
    (
        WORKSPACE_TESTS,
        '        "gcode",\n        "gdaemon",\n        "ghook",\n        "gclient",\n        "gmcp",\n',
        '        "gobby-code",\n        "gobby-daemon",\n        "gobby-hooks",\n'
        '        "gobby-client",\n        "gobby-mcp",\n',
        1,
    ),
    (WORKSPACE_TESTS, '"gcore" => "",', '"gobby-core" => "",', 1),
    (WORKSPACE_TESTS, '"gclient" => {', '"gobby-client" => {', 1),
    *(
        (CUTOVER_TESTS, f'("{program}", "{old}", ', f'("{program}", "{FOLDERS[old]}", ', 1)
        for program, old in PROGRAMS.items()
    ),
    *(
        (STATUS_TESTS, f'("{old}", "{FOLDERS[old]}")', f'("{FOLDERS[old]}", "{FOLDERS[old]}")', 1)
        for old in ("gclient", "gterminal", "gcore")
    ),
    (
        "crates/gcore/src/ai/tests.rs",
        '["gcode", "gcore", "gdaemon", "ghook"]',
        '["gobby-code", "gobby-core", "gobby-daemon", "gobby-hooks"]',
        1,
    ),
    *(
        (FENCE, f'    "{old}",\n', f'    "{new}",\n', 1)
        for old, new in {
            "gagents": "gobby-agents",
            "gai": "gobby-ai",
            "gchat": "gobby-chat",
            "gcodeindex": "gobby-codeindex",
            "gcomms": "gobby-comms",
            "gcore": "gobby-core",
            "gcron": "gobby-cron",
            "gdaemon": "gobby-daemon",
            "gingress": "gobby-ingress",
            "gmemory": "gobby-memory",
            "gobs": "gobby-obs",
            "gpipelines": "gobby-pipelines",
            "gplans": "gobby-plans",
            "gprojects": "gobby-projects",
            "gruntime": "gobby-runtime",
            "gsessions": "gobby-sessions",
            "gskills": "gobby-skills",
            "gsource": "gobby-source",
            "gtasks": "gobby-tasks",
            "gterminals": "gobby-terminal-host",
            "gtpl": "gobby-templates",
            "gworkflows": "gobby-workflows",
        }.items()
    ),
    # Python tests.
    (
        COMPONENT_TESTS,
        '[("gclient", "gclient", "0.7.8"), ("gterm", "gterminal", "0.9.2")]',
        '[("gclient", "gobby-client", "0.7.8"), ("gterm", "gobby-terminal", "0.9.2")]',
        1,
    ),
    (
        COMPONENT_TESTS,
        '            "gclient",\n            "gclient",\n',
        '            "gclient",\n            "gobby-client",\n',
        1,
    ),
    (
        COMPONENT_TESTS,
        '            "gterm",\n            "gterminal",\n',
        '            "gterm",\n            "gobby-terminal",\n',
        1,
    ),
    (
        COMPONENT_TESTS,
        '{"gclient": "gclient", "gmcp": "gmcp", "gterm": "gterminal"}',
        '{"gclient": "gobby-client", "gmcp": "gobby-mcp", "gterm": "gobby-terminal"}',
        1,
    ),
    (COMPONENT_TESTS, 'name = "gobby-{crate_dir}"', 'name = "{crate_dir}"', 2),
    (
        CUTOVER_PY,
        'for name in ("gcore", "gtest-support"):',
        _named('for name in ("gcore", "gtest-support"):'),
        1,
    ),
    (CUTOVER_PY, 'root / "crates" / member\n', 'root / "crates" / RELEASE_CRATES[member]\n', 1),
    (
        CUTOVER_PY,
        '{"gmcp": ("gmcp", "gobby-mcp"), "gterm": ("gterminal", "gobby-terminal")}',
        '{"gmcp": ("gobby-mcp", "gobby-mcp"), "gterm": ("gobby-terminal", "gobby-terminal")}',
        1,
    ),
    (
        CUTOVER_PY,
        "import current_hold_token, release_identity_path\n",
        "import (\n    RELEASE_CRATES,\n    current_hold_token,\n    release_identity_path,\n)\n",
        1,
    ),
    (CONTRACTS_PY, 'f"crates/{tool}/', 'f"crates/{RELEASE_CRATES[tool]}/', 3),
    (
        CONTRACTS_PY,
        "from gobby.code_index.gcode_gateway import GcodeGateway\n",
        "from gobby.code_index.gcode_gateway import GcodeGateway\n"
        "from gobby.install.bin_release_identity import RELEASE_CRATES\n",
        1,
    ),
    (
        "tests/code_index/test_gcode_phase7_contract.py",
        '("gcode", "gcore", "gdaemon", "ghook")',
        _named('("gcode", "gcore", "gdaemon", "ghook")'),
        1,
    ),
    (
        "tests/install/test_bin_freshness.py",
        '("gclient", "gcore")',
        '("gobby-client", "gobby-core")',
        6,
    ),
    ("tests/install/test_bin_freshness.py", '("gmcp", "gcore")', '("gobby-mcp", "gobby-core")', 1),
    ("tests/install/test_bin_freshness.py", '("gterminal",)', '("gobby-terminal",)', 1),
    # The synthetic workspaces: folder and package carry one name there too.
    *((name, CRATE_TUPLE, _named(CRATE_TUPLE), 1) for name in SYNTHETIC),
    *((name, 'if name != "gcore" else', 'if name != "gobby-core" else', 1) for name in SYNTHETIC),
    *((name, 'if name == "gclient":', 'if name == "gobby-client":', 1) for name in SYNTHETIC),
    *(
        (name, MEMBER_MANIFEST, MEMBER_MANIFEST.replace("name", f"{table}[name]"), 1)
        for name, table in {
            GENERATIONS_PY: "release.RELEASE_CRATES",
            GOLDENS_PY: "release.RELEASE_CRATES",
            VERSIONS_PY: "release.RELEASE_CRATES",
            HOLD_PY: "RELEASE_CRATES",
        }.items()
    ),
    (
        HOLD_PY,
        "from gobby.install.bin_release_identity import (\n",
        "from gobby.install.bin_release_identity import (\n    RELEASE_CRATES,\n",
        1,
    ),
    (
        VERSIONS_PY,
        CRATE_TUPLE.replace("(", "[").replace(")", "]"),
        _named(CRATE_TUPLE).replace("(", "[").replace(")", "]"),
        1,
    ),
    (
        VERSIONS_PY,
        '            ["gcode"],\n            SHIPPED',
        '            ["gobby-code"],\n            SHIPPED',
        1,
    ),
    (VERSIONS_PY, 'name = "gcore"\\nversion', 'name = "gobby-core"\\nversion', 1),
    (VERSIONS_PY, '_bump(workspace, "gcode", ', '_bump(workspace, "gobby-code", ', 1),
    (
        VERSIONS_PY,
        '_gobby_metadata(workspace, "gcode", ',
        '_gobby_metadata(workspace, "gobby-code", ',
        3,
    ),
    (VERSIONS_PY, 'match="gcode: embedded"', 'match="gobby-code: embedded"', 1),
    (
        VERSIONS_PY,
        '_declare_embedded(workspace, "gcore", ',
        '_declare_embedded(workspace, "gobby-core", ',
        1,
    ),
    (
        VERSIONS_PY,
        '_declare_embedded(workspace, "gdaemon", ',
        '_declare_embedded(workspace, "gobby-daemon", ',
        7,
    ),
    # The source identity hashes of the synthetic workspaces cover the folder names.
    *((name, was, now, 1) for name in (GOLDENS_PY, WORKSPACE_TESTS) for was, now in HASHES),
    # The manifests and lock files that single tests write into that workspace.
    (WORKSPACE_TESTS, r"name = \"gdaemon\"", r"name = \"gobby-daemon\"", 5),
    (WORKSPACE_TESTS, '\nname = "gdaemon"\n', '\nname = "gobby-daemon"\n', 1),
    # Both values come from the Python implementation, run on the renamed input.
    (
        WORKSPACE_TESTS,
        "f2b20747f3d5a3ca745e79acb45b5a837b591058284946ea5cdf3068fa903c60",
        "69ebf402d604fbb7202c3b06e5d98e3e5a50eae5952905e27eba0a4ad08999cd",
        1,
    ),
    (
        "crates/gcode/src/models.rs",
        "70a283ea-e1d2-50cd-99cb-854f35df711b",
        "b6033016-f889-53ff-a7e2-2ac0ddd88763",
        1,
    ),
    (
        "crates/AGENTS.md",
        "the rebuild/reinstall new-inode requirement) live in `AGENTS.md`.\n",
        "the rebuild/reinstall new-inode requirement) live in `AGENTS.md`. Older plans use\n"
        "earlier folder and crate names; `docs/port/crate-names.md` maps them.\n",
        1,
    ),
    # A rename makes the commit hooks look at every moved file. This one is test data.
    (
        ".pre-commit-config.yaml",
        r"docs/port/map-v2\.md$|",
        r"docs/port/map-v2\.md$|"
        r"crates/gobby-terminal/tests/fixtures/keyboard_protocol_corpus\.tsv$|",
        1,
    ),
    (
        "crates/gterminal/src/ghostty/render_pre.rs",
        "    Ok(Some(String::from_utf8_lossy(&buffer).into_owned()))\n}\n\n",
        "    Ok(Some(String::from_utf8_lossy(&buffer).into_owned()))\n}\n",
        1,
    ),
    (
        "crates/gterminal/src/ghostty/terminal_ops.rs",
        "    raw: ffi::GhosttyKittyGraphicsPlacementIterator,\n}\n\n",
        "    raw: ffi::GhosttyKittyGraphicsPlacementIterator,\n}\n",
        1,
    ),
]
