"""Validation-classifier vectors for the native ``gruntime::classifier`` port.

Every expectation comes from calling ``gobby.config.validation_detection`` and
``gobby.config.shell_lexing`` under the repository's Python, except the rows in
``KNOWN_BAD``: a redirection right before a newline and another command. There
``_SHELL_REDIRECTION_RE`` ends in ``$``, which matches before a trailing newline, and a
newline token is skipped as the redirection's target, so Python folds the next command into
the segment, or drops its first word. Python keeps those answers, recorded known-bad, while
native keeps the next command. Where Python folds and drops no word, as with only newlines
after the redirection, native answers as Python does. A quoted or escaped redirection
character is the same token as an unquoted one, so it has the same rows.

For those rows the vector carries Python's live answer under ``python_parsed`` and
``python_matches`` and the native expectation under ``parsed`` and ``matches``, marked
``python_known_bad``. The native expectation is Python's answer for an equivalent input
without the redirection, with the original command kept and ``redirected`` set.

``python_lexing`` holds, by topic, the commands whose Python tokens lose quoting, escaping
or newline runs; native answers them as Python does. ``python_config`` holds the
configurations Python trims and the ones it refuses, with its reason. ``accepted`` and
``mistyped`` there are JSON texts: the values Python takes for every field with what it
reads from them, and the ones its type checks refuse with the field they name.
``accepted_only_by_python`` holds the JSON texts Python accepts and native refuses.

Inputs are drawn from ``tests/config/test_validation_detection.py``,
``tests/config/test_shell_lexing.py`` and ``tests/tasks/test_transcript_outcomes.py``.
The output is deterministic: sorted keys, ASCII escapes and a trailing newline.

Run: ``uv run --no-sync python -m tests.config.generate_classifier_vectors``.
"""

from __future__ import annotations

import dataclasses
import json
from pathlib import Path
from typing import Any

from pydantic import ValidationError

from gobby.config.shell_lexing import ParsedShellCommand, parse_shell_command, safe_split
from gobby.config.validation_detection import (
    ValidationCommandMatch,
    ValidationDetectionConfig,
    classify_validation_segments,
    default_validation_wrapper_rules,
    unwrap_env_tokens,
    unwrap_validation_launcher_tokens,
)
from gobby.config.validation_matchers import builtin_validation_matchers

REPO_ROOT = Path(__file__).resolve().parents[2]
OUTPUT = REPO_ROOT / "crates" / "gruntime" / "tests" / "fixtures" / "classifier_vectors.json"

_UV_RUN_OPTIONS = (
    "--directory /tmp/worktree",
    "--project /tmp/worktree",
    "--with pytest-cov",
    "-w pytest-cov",
    "--with-requirements dev.txt",
    "--with-editable .",
    "--extra dev",
    "--group test",
    "--package gobby",
    "--env-file .env",
    "--python 3.13",
    "-p 3.13",
    "--cache-dir /tmp/cache",
    "--color never",
    "--config-setting editable_mode=compat",
    "-C editable_mode=compat",
    "--directory /tmp/worktree --with pytest-cov",
)
_UV_GLOBAL_OPTIONS = (
    "--directory /tmp/worktree",
    "--directory=/tmp/worktree",
    "--project /tmp/worktree",
    "--config-file uv.toml",
    "--cache-dir /tmp/cache",
    "-q --directory /tmp/worktree --offline",
)
_NPX_OPTIONS = ("--no-install", "--no", "--yes", "-y", "-p vitest", "--package vitest")
_NPM_EXEC_LAUNCHERS = (
    "npm exec",
    "npm exec --",
    "npm exec --package vitest --",
    "npm exec -w web --",
    "npm --workspace web exec --",
)
_PIP_AUDIT_ARGS = (
    "--desc --aliases --strict --verbose",
    "--format=json --cache-dir=cache --output=audit.json",
    "--output requirements.txt --cache-dir ./project",
    "-orequirements.txt",
    "--",
    "--help",
    "-dl",
    "-vd",
    "-lS",
    "--dry",
    "--ignore-v=CVE-2026-104851",
    "-vrrequirements.txt",
    "--requ requirements.txt",
    "--pa site-packages",
    ".",
    "-- ./project",
    "-o audit.json ./project",
    "--desc on ./project",
    "--desc ./project",
    "--format json --path site-packages",
)
_LAUNCHERS_CREDITED = (
    "setsid -w",
    "setsid --wait",
    "setsid -w --",
    "ionice -c 3 -n 7",
    "ionice --class=2 --classdata=4",
    "ionice -c2 -n4",
    "unbuffer",
    "chronic",
    "arch -arm64",
    "arch -x86_64",
    "setsid -w ionice -c 3 arch -arm64",
    "/usr/bin/setsid -w",
    "chronic -v --",
)
_LAUNCHERS_REFUSED = (
    "setsid --unknown",
    "setsid",
    "setsid -c",
    "setsid --",
    "setsid -w setsid",
    "ionice --unknown",
    "ionice -c",
    "ionice -c bogus",
    "ionice -p 123",
    "unbuffer --unknown",
    "unbuffer -p",
    "chronic --unknown",
    "arch --unknown",
)
_NEXTEST_STRESS = (
    "cargo nextest run -p gobby-client --status-level pass --stress-count 30 "
    "-E 'binary(loop_liveness)'"
)

CLASSIFY_INPUTS: tuple[str, ...] = (
    "",
    "   ",
    "GOBBY_TEST_PROTECT=1 uv run pytest tests/workflows/test_hooks.py -v",
    "python -m coverage run -m pytest tests/foo.py",
    "python -m flake8 src tests",
    "npm run test -- --watch=false",
    "npx playwright test tests/terminal-colors.spec.ts --workers=1",
    "deno lint",
    "pnpm run lint",
    "cargo check --no-default-features",
    "cargo nextest run",
    "cargo clippy --no-default-features -- -D warnings",
    "cargo fmt --all -- --check",
    "ruff format --check src tests",
    "uv run ruff format --check src/",
    "uv run ruff check src/",
    "rust-token-killer -- cargo check",
    "rust-token-killer -- 'cargo check --no-default-features'",
    "timeout 30 -- npm test",
    "bash -lc 'GOBBY_TEST_PROTECT=1 uv run pytest tests/config'",
    "env RUSTFLAGS=-Awarnings -- cargo check",
    "go test ./...",
    "dotnet format --verify-no-changes",
    "mix format --check-formatted",
    "prettier . --check",
    "swift test",
    "jq empty .gobby/project.json",
    "jq -e '.verification' .gobby/project.json",
    "jq --exit-status '.verification' .gobby/project.json",
    "git diff --check",
    "git diff HEAD~2..HEAD --check",
    "git diff --check origin/main...HEAD -- src tests",
    "actionlint .github/workflows/rust-ci.yml",
    "shellcheck -s sh scripts/install-py-spy-sudo.sh",
    "shfmt -d scripts/install-py-spy-sudo.sh",
    "bats tests/shell",
    _NEXTEST_STRESS,
    f"env RUST_BACKTRACE=1 {_NEXTEST_STRESS}",
    f"cd crates/gobby-client && {_NEXTEST_STRESS}",
    "cargo test -p gobby-core",
    "RUSTFLAGS=-Awarnings cargo test -p gobby-core",
    "cd crates && cargo clippy --all-targets -- -D warnings",
    "cd cmd && go test -count=1 ./...",
    "go vet ./...",
    "golangci-lint run ./...",
    "staticcheck ./...",
    "phpunit tests/",
    "vendor/bin/phpunit",
    "composer test",
    "phpstan analyse src",
    "dart test",
    "flutter test",
    "dart analyze lib",
    "dotnet test",
    "dotnet build",
    "ctest --output-on-failure",
    "cmake --build build",
    "mix test",
    "bundle exec rspec",
    "rake test",
    "make test",
    "make lint",
    "gobby test-types suppressions . --baseline suppressions.json",
    "uv run gobby test-types suppressions . --baseline suppressions.json",
    "gobby test-types suppressions .",
    "gobby test-types suppressions . --baseline suppressions.json --help",
    "git status",
    "git diff",
    "git diff --stat",
    "git diff --check --output=whitespace.txt",
    "git diff --check --ext-diff",
    "git add --all",
    "cargo build",
    "npm install",
    "prettier . --write",
    "ruff format src tests",
    "ruff check --fix src",
    "eslint . --fix",
    "dotnet format",
    "rust-token-killer -- 'git status'",
    "python script.py",
    "pytest --collect-only",
    "pytest --co",
    "pytest --version",
    "pytest --help",
    "pytest --fixtures",
    "mypy --install-types",
    "jq '.verification' .gobby/project.json",
    "actionlint -help",
    "actionlint --version",
    "actionlint -init-config",
    "shellcheck --version",
    "shellcheck --list-optional scripts/install-py-spy-sudo.sh",
    "shfmt scripts/install-py-spy-sudo.sh",
    "shfmt -w scripts/install-py-spy-sudo.sh",
    "shfmt -d -w scripts/install-py-spy-sudo.sh",
    "pip-audit",
    *(f"uv run pip-audit {args}" for args in _PIP_AUDIT_ARGS),
    "actionlint",
    "uv run gobby plans validate .gobby/plans/demo.md -p /project --mode standard",
    "gobby plans validate --help",
    "gobby plans register plan.md",
    *(f"GOBBY_TEST_PROTECT=1 uv run {options} pytest tests/x.py -q" for options in _UV_RUN_OPTIONS),
    *(f"uv {options} run pytest tests/x.py -q" for options in _UV_GLOBAL_OPTIONS),
    "uv --directory /tmp/worktree pip list",
    "uv --project /tmp/worktree sync",
    "uv --directory run pip list",
    *(f"npx {options} vitest run src/hooks" for options in _NPX_OPTIONS),
    "npx --workspace web -y vitest run src/hooks",
    *(f"{launcher} vitest related src/a.tsx --run" for launcher in _NPM_EXEC_LAUNCHERS),
    "./node_modules/.bin/vitest run src/hooks",
    "./tools/deploy.sh",
    "./tools/deploy.sh run src/hooks",
    "cat > notes.md <<'EOF'\nuv run pytest tests/\nEOF",
    "cat > notes.md <<-EOF\n\tGOBBY_TEST_PROTECT=1 uv run pytest tests/\n\tEOF",
    "cat <<'EOF-2'\nuv run pytest tests/\nEOF-2",
    "cat <<-END.SQL\n\tGOBBY_TEST_PROTECT=1 uv run pytest tests/\n\tEND.SQL",
    "cat <<'EOF'\nnot a test\nEOF\npytest tests/after.py",
    "cd /tmp/repo\nGOBBY_TEST_PROTECT=1 uv run pytest tests/x.py -q",
    "pytest || echo ok",
    "true; pytest",
    "bash -lc 'pytest || echo ok'",
    "bash -lc 'echo ok; pytest'",
    "pytest |& tee pytest.log",
    "git stash push src/x.py && pytest tests/x.py && git stash pop",
    "pytest tests/a.py; cargo test; go vet ./...",
    "pytest -k nonexistent",
    "go test ./... -run nonexistent",
    "cargo test nonexistent",
    "cargo nextest run nonexistent",
    "python -m pytest tests/config",
    "python3 -m pytest tests/config",
    "python -m pytest -m slow tests/config",
    "pytest -m slow tests/config",
    "GOBBY_TEST_PROTECT=1 uv run rtk pytest tests/config",
    "rtk proxy pytest tests/config",
    "poetry run pytest",
    "pdm run pytest",
    "pipenv run pytest",
    "pnpm exec vitest run",
    "bunx vitest run",
    "command -- pytest tests/a.py",
    "sh -c 'pytest tests/a.py'",
    "zsh -c 'cargo test'",
    "fish -c 'go test ./...'",
    "bash -c ''",
    "env A=1 B=2 uv run pytest tests/a.py",
    "env A=1 B=2 -- uv run pytest tests/a.py",
    "/usr/bin/env A=1 B=2 uv run pytest tests/a.py",
    "env -i A=1 uv run pytest tests/a.py",
    "env -i A=1 -- uv run pytest tests/a.py",
    "env -u A uv run pytest tests/a.py",
    "env -u A -- uv run pytest tests/a.py",
    "env -C /tmp uv run pytest tests/a.py",
    "env --chdir=/tmp uv run pytest tests/a.py",
    "env --unset=A pytest",
    "env -S 'uv run pytest tests/a.py'",
    "env A=1",
    "env -- -x pytest",
    "A=1 B=2 uv run pytest tests/a.py",
    "nice -n 10 env A=1 B=2 uv run pytest tests/a.py",
    "nice -n 10 env A=1 B=2 -- uv run pytest tests/a.py",
    "nice -n 10 -- env A=1 uv run pytest tests/a.py",
    "env A=1 nice -n 10 uv run pytest tests/a.py",
    "A=1 nice -n 10 uv run pytest tests/a.py",
    "env A=1 nice -n 10 env B=2 uv run pytest tests/a.py",
    "nice -n 15 cargo clippy -p gobby-code",
    "nice -n 15 -- cargo clippy -p gobby-code",
    "/usr/bin/nice -5 -- cargo clippy -p gobby-code",
    "nice -n x pytest",
    "nice -n+5 pytest",
    # `\d` takes decimal digits only; env names refuse a leading `str.isdigit` digit and
    # any character outside `str.isalnum` (combining marks included).
    "nice -n ٣ pytest",
    "nice -n٣ pytest",
    "nice -n ² pytest",
    "nice -n² pytest",
    "nice -½ pytest",
    "½=1 pytest",
    "Ⅻ=1 pytest",
    "²=1 pytest",
    "٣=1 pytest",
    "Aͅ=1 pytest",
    "का=1 pytest",
    *(f"{launcher} uv run pytest tests/a.py -q" for launcher in _LAUNCHERS_CREDITED),
    *(f"{launcher} uv run pytest tests/a.py -q" for launcher in _LAUNCHERS_REFUSED),
    "pytest>/dev/null",
    "pytest 2>/dev/null",
    "pytest 2>&1 | tee out.log",
    "pytest -k 'value<3'",
    "pytest >",
    'git commit -m "$(pytest)"',
    "pytest 'unbalanced",
    'bash -lc \'bash -lc "bash -lc \\"pytest\\""\'',
)


# A redirection right before a newline, each with an input without the redirection whose
# Python answer is the native one apart from ``redirected``.
KNOWN_BAD: dict[str, str] = {
    "pytest >\nrm -rf x": "pytest\nrm -rf x",
    "pytest > \nrm -rf x": "pytest \nrm -rf x",
    "pytest 2>\nrm x": "pytest\nrm x",
    "pytest >\n \nrm -rf x": "pytest\n \nrm -rf x",
    "pytest >\n > out.log": "pytest\n > out.log",
    "pytest > \n > out.log rm -rf x": "pytest \n > out.log rm -rf x",
    ">\nrm pytest": "\nrm pytest",
    "pytest '>'\nrm -rf x": "pytest\nrm -rf x",
    "pytest \\>\nrm -rf x": "pytest\nrm -rf x",
}

PYTHON_LEXING: dict[str, tuple[str, ...]] = {
    # An escaped operator character is the same token as an unescaped one.
    "escaped_operators": (
        "find . -name x -exec pytest {} \\; -print",
        "echo ok \\; pytest",
        "pytest \\; rm -rf x",
        "echo ok \\&\\& pytest",
        "pytest \\&\\& rm -rf x",
        "echo ok \\| pytest",
        "echo ok \\& pytest",
        "echo ok \\> pytest",
        "pytest 2 \\> out.log",
        "echo a\\;pytest",
        "echo \\&& pytest",
    ),
    # The token after a redirection is its target, an operator included.
    "operator_after_redirection": (
        "pytest > ; rm -rf x",
        "echo ok > ; pytest",
        "echo ok > && pytest",
        "echo ok < || pytest",
        "echo ok > | pytest",
        "echo ok 2> & pytest",
        "echo ok &> ; pytest",
        "pytest > > out.log",
        "pytest > \n\nrm -rf x",
        "pytest >; rm -rf x",
        "pytest > '&&' rm -rf x",
        # No command follows the newline, so there is none to fold or to keep.
        "pytest >\n",
        "pytest > \n",
        "pytest 2>\n",
    ),
    # Python takes a newline after a redirection as its target, or the token after that
    # newline. No word of a later command is folded or dropped here.
    "newline_after_redirection": (
        "pytest >\n \n",
        "pytest > \n \n",
        "pytest > \n \nrm -rf x",
        "pytest > \n ; rm -rf x",
        "pytest >\n ;",
        "pytest >\n ';'",
        "pytest >\n \n ; rm -rf x",
        "pytest > \n \n\n",
        "pytest > \n > out.log",
        "pytest > \n 2> out.log",
        "pytest >\n 2> out.log",
        "pytest >\n >",
        "> \npytest",
        ">\n \npytest",
        "cd web; > \npytest",
        "bash -c 'pytest >\n \n'",
    ),
    # An unquoted backslash-newline is a newline character in a word; inside double
    # quotes both characters stay.
    "backslash_newline": (
        "echo ok > \\\n pytest",
        "echo ok >\\\n pytest",
        "echo ok < \\\n pytest",
        "pytest > \\\n out.log",
        "echo ok \\\n pytest",
        "echo ok \\\npytest",
        "echo ok \\\n",
        "py\\\ntest tests/a.py",
        "a\\\nb",
        'echo "a\\\nb"',
        'echo ok "\\\n" pytest',
        '"py\\\ntest" tests/a.py',
        'pytest "tests/\\\na.py" -q',
        'echo ok > "\\\n" pytest',
        'bash -c "pytest \\\n tests/a.py"',
    ),
    # Adjacent operator characters, newlines included, are one token; only an exact
    # separator ends a segment.
    "newline_runs": (
        "pytest &\nrm -rf x",
        "pytest & \nrm -rf x",
        "pytest;\nrm -rf x",
        "pytest |\ntee out.log",
        "cd web &&\npytest",
        "pytest >\n\nrm -rf x",
        "pytest\n\nrm -rf x",
        "pytest\n \nrm -rf x",
        "cd web\n\npytest",
        "a\nb\n\nc",
        "\npytest",
        "\n\npytest",
        "pytest\n",
        "pytest\n\n",
    ),
    # A quoted operator is the same token as an unquoted one.
    "quoted_operators": (
        "echo '&&' pytest",
        'echo "||" pytest',
        "echo ';' pytest",
        "echo '>' pytest",
        "pytest 2 '>' out.log",
        'echo "\n" pytest',
        "echo '>\n' pytest",
        "echo '&'& pytest",
    ),
}

# Every built-in matcher and default wrapper rule, configured again under its own id.
# Each matcher copy is configured alone, with the built-ins off, and run on its first
# prefix followed by a project path.
_BUILTIN_ROW_CASES: tuple[tuple[dict[str, Any], tuple[str, ...]], ...] = tuple(
    (
        {"builtin_matchers_enabled": False, "custom_matchers": [matcher.model_dump(mode="json")]},
        (f"{matcher.prefixes[0]} requirements.txt",),
    )
    for matcher in builtin_validation_matchers()
)
_DEFAULT_WRAPPER_COPIES: list[dict[str, Any]] = [
    wrapper.model_dump(mode="json") for wrapper in default_validation_wrapper_rules()
]

_CUSTOM_MATCHER: dict[str, Any] = {
    "id": "project-ci",
    "label": "Project CI",
    "categories": ["test"],
    "prefixes": ["./scripts/ci"],
}

CONFIG_CASES: tuple[tuple[dict[str, Any], tuple[str, ...]], ...] = (
    ({}, ("rust-token-killer -- 'cargo check'", "uv run pytest tests/a.py", "rtk pytest")),
    ({"enabled": False}, ("pytest tests/a.py",)),
    ({"disabled_builtin_matcher_ids": ["rust-checks"]}, ("cargo check", "cargo test")),
    (
        {"builtin_matchers_enabled": False, "custom_matchers": [_CUSTOM_MATCHER]},
        ("./scripts/ci --fast", "pytest tests/a.py"),
    ),
    (
        {
            "builtin_matchers_enabled": False,
            "wrapper_rules": [
                {
                    "id": "project-wrapper",
                    "label": "Project wrapper",
                    "kind": "command_string",
                    "prefixes": ["project-wrapper --"],
                }
            ],
            "custom_matchers": [_CUSTOM_MATCHER],
        },
        ("project-wrapper -- './scripts/ci --fast'",),
    ),
    (
        {"recognized_wrappers": ["uv run", "just run", " just run ", "my-tool --"]},
        (
            "just run pytest tests/a.py",
            "uv run --directory /tmp/w pytest",
            "my-tool -- cargo test",
        ),
    ),
    (
        {
            "custom_matchers": [
                {**_CUSTOM_MATCHER, "enabled": False},
                {
                    "id": "scoped",
                    "label": "Scoped",
                    "languages": ["python"],
                    "bounded_inputs": True,
                    "categories": ["lint"],
                    "prefixes": ["scoped check"],
                    "required_args_all": ["--strict"],
                    "required_args_any": ["--a", "--b"],
                    "forbidden_args_any": ["--fix"],
                    "evidence_weakening_args_any": ["--only"],
                    "evidence_weakening_bare_args_after": ["scoped check --strict --a"],
                },
            ]
        },
        (
            "./scripts/ci --fast",
            "scoped check --strict --a",
            "scoped check --strict --b --only=x",
            "scoped check --strict --a target",
            "scoped check --strict",
            "scoped check --strict --a --fix",
        ),
    ),
    # A configured row that reuses a built-in id follows that built-in's grammar.
    *_BUILTIN_ROW_CASES,
    (
        {"wrapper_rules": _DEFAULT_WRAPPER_COPIES},
        ("env --bogus -- pytest", "nice -n x -- pytest", "nice -n 5 -- pytest"),
    ),
)

_CUSTOM_WRAPPER: dict[str, Any] = {
    "id": "project-wrapper",
    "label": "Project wrapper",
    "prefixes": ["project-wrapper"],
}

# Ids and labels Python trims with `str.strip`, each run on a command that records them.
TRIMMED_CONFIGS: tuple[dict[str, Any], ...] = tuple(
    {
        "custom_matchers": [{**_CUSTOM_MATCHER, **matcher}],
        "wrapper_rules": [{**_CUSTOM_WRAPPER, **wrapper}],
    }
    for matcher, wrapper in (
        ({"id": "  project-ci\t"}, {}),
        ({"label": "\nProject CI "}, {}),
        ({"id": "\x1fproject-ci\xa0", "label": "\x85Project CI\x1c"}, {}),
        ({}, {"id": " project-wrapper "}),
        ({}, {"label": "\tProject wrapper\r\n"}),
        (
            {},
            {
                "id": "\x1dproject-wrapper\N{IDEOGRAPHIC SPACE}",
                "label": "\x1eProject wrapper\N{LINE SEPARATOR}",
            },
        ),
    )
)
TRIMMED_CONFIG_COMMAND = "project-wrapper ./scripts/ci --fast"

REFUSED_CONFIGS: tuple[dict[str, Any], ...] = (
    *(
        {key: [{**row, field: blank}]}
        for key, row in (("custom_matchers", _CUSTOM_MATCHER), ("wrapper_rules", _CUSTOM_WRAPPER))
        for field in ("id", "label")
        for blank in ("", " \t\n", "\x1f\xa0")
    ),
    {"custom_matchers": [{**_CUSTOM_MATCHER, "bounded_inputs": True}]},
    {"custom_matchers": [{**_CUSTOM_MATCHER, "bounded_inputs": True, "languages": []}]},
)

# The values pydantic reads as a boolean, and near misses it refuses.
_TRUE_WORDS = ("1", "on", "t", "true", "y", "yes")
_FALSE_WORDS = ("0", "off", "f", "false", "n", "no")
_BOOLEANS: tuple[Any, ...] = (
    True,
    False,
    1,
    0,
    1.0,
    0.0,
    -0.0,
    *_TRUE_WORDS,
    *_FALSE_WORDS,
    "Yes",
    "TRUE",
    "oN",
    "No",
    "FALSE",
    "oFf",
)
_NOT_BOOLEANS: tuple[Any, ...] = (
    None,
    2,
    -1,
    2**63,
    10**30,
    0.5,
    1.0000000000000002,
    1e300,
    "",
    " ",
    " yes",
    "yes ",
    "yes\n",
    "maybe",
    "01",
    "1.0",
    "+1",
    "-0",
    "ye\N{LATIN SMALL LETTER LONG S}",
    "\N{FULLWIDTH DIGIT ONE}",
    [],
    [True],
    {},
)
_NOT_STRINGS: tuple[Any, ...] = (None, 1, 1.5, True, ["a"], {})
_NOT_STRING_LISTS: tuple[Any, ...] = (None, "a", 1, True, {}, {"a": 1}, [1], [None], [["a"]])
_NOT_ROWS: tuple[Any, ...] = (None, "a", {}, [None], ["a"], [["a", "A"]], [{}], [{"id": "a"}])

_BOUNDED_MATCHER: dict[str, Any] = {**_CUSTOM_MATCHER, "languages": ["python"]}
_MATCHER_LISTS = (
    "languages",
    "categories",
    "prefixes",
    "required_args_all",
    "required_args_any",
    "forbidden_args_any",
    "non_executing_args_any",
    "evidence_weakening_args_any",
    "evidence_weakening_bare_args_after",
)


def _with_boolean(value: Any) -> tuple[dict[str, Any], ...]:
    """Return one configuration per boolean field, with ``value`` in it."""
    return (
        {"enabled": value},
        {"builtin_matchers_enabled": value},
        {"custom_matchers": [{**_BOUNDED_MATCHER, "enabled": value}]},
        {"custom_matchers": [{**_BOUNDED_MATCHER, "bounded_inputs": value}]},
    )


def _with_strings(value: Any) -> tuple[dict[str, Any], ...]:
    """Return one configuration per string-list field, with ``value`` in it."""
    return (
        {"disabled_builtin_matcher_ids": value},
        {"recognized_wrappers": value},
        {"wrapper_rules": [{**_CUSTOM_WRAPPER, "prefixes": value}]},
        {"wrapper_rules": [{**_CUSTOM_WRAPPER, "strip_options_with_values": value}]},
        *({"custom_matchers": [{**_CUSTOM_MATCHER, field: value}]} for field in _MATCHER_LISTS),
    )


ACCEPTED_CONFIGS: tuple[dict[str, Any], ...] = (
    {},
    *(config for value in _BOOLEANS for config in _with_boolean(value)),
    *(config for value in ([], [" a ", "", "a", "a"]) for config in _with_strings(value)),
    *(
        {"wrapper_rules": [{**_CUSTOM_WRAPPER, "kind": kind}]}
        for kind in ("prefix", "delimiter", "command_string")
    ),
    *({"wrapper_rules": [{**_CUSTOM_WRAPPER, "delimiter": text}]} for text in ("", " x ")),
)

# Configurations pydantic's own type checks refuse, before or without a validator's reason.
MISTYPED_CONFIGS: tuple[Any, ...] = (
    None,
    "a",
    1,
    [],
    [True],
    {"unknown": 1},
    {"Enabled": True},
    {"custom_matchers": [{**_CUSTOM_MATCHER, "unknown": 1}]},
    {"wrapper_rules": [{**_CUSTOM_WRAPPER, "enabled": True}]},
    *(config for value in _NOT_BOOLEANS for config in _with_boolean(value)),
    *(config for value in _NOT_STRING_LISTS for config in _with_strings(value)),
    *({key: value} for key in ("custom_matchers", "wrapper_rules") for value in _NOT_ROWS),
    *(
        {key: [{**row, field: value}]}
        for key, row in (("custom_matchers", _CUSTOM_MATCHER), ("wrapper_rules", _CUSTOM_WRAPPER))
        for field in ("id", "label")
        for value in _NOT_STRINGS
    ),
    *({"wrapper_rules": [{**_CUSTOM_WRAPPER, "delimiter": value}]} for value in _NOT_STRINGS),
    *(
        {"wrapper_rules": [{**_CUSTOM_WRAPPER, "kind": value}]}
        for value in (*_NOT_STRINGS, "", "Prefix", " prefix", {"prefix": None})
    ),
)

# Python keeps a repeated key's last value and never checks the earlier ones.
REPEATED_KEY_CONFIGS: tuple[str, ...] = (
    '{"enabled": true, "enabled": false}',
    '{"enabled": "maybe", "enabled": false}',
    '{"custom_matchers": [{"id": "", "id": "b", "label": "B", "label": " C "}]}',
    '{"wrapper_rules": [{"id": "a", "label": "A", "kind": 1, "kind": "delimiter"}]}',
)

# Native refuses a lone surrogate escape in a string, and a number that is no finite
# double even under a key that is repeated later.
PYTHON_ONLY_CONFIGS: tuple[str, ...] = (
    '{"recognized_wrappers": ["\\ud800"]}',
    '{"enabled": NaN, "enabled": true}',
    '{"enabled": Infinity, "enabled": true}',
    '{"enabled": -Infinity, "enabled": true}',
    '{"enabled": 1e999, "enabled": true}',
)

PARSE_INPUTS: tuple[str, ...] = (
    "",
    "pytest",
    "pytest; true",
    "pytest>/dev/null",
    "pytest 2>/dev/null",
    "pytest -k 'value<3'",
    "pytest |& tee pytest.log",
    "a && b || c ; d | e & f",
    "pytest >",
    "cmd 2>&1 >out <in",
    "cmd &>all.log",
    "cmd >&2",
    "cmd 10>file next",
    "cat > notes.md <<'EOF'\nuv run pytest tests/\nEOF",
    "cat > notes.md <<-EOF\n\tuv run pytest tests/\n\tEOF",
    "cat <<'EOF-2'\nuv run pytest tests/\nEOF-2\ntrue",
    'cat <<"END.SQL"\nuv run pytest tests/\nEND.SQL\ntrue',
    "cat <<END-MARKER\nuv run pytest tests/\nEND-MARKER\ntrue",
    "cat <<'END MARK;1'\nuv run pytest tests/\nEND MARK;1\ntrue",
    "cat <<E'ND-'2\nuv run pytest tests/\nEND-2\ntrue",
    "cat <<END\\ MARK\nuv run pytest tests/\nEND MARK\ntrue",
    "cat <<-END/MARK+1\n\tuv run pytest tests/\n\tEND/MARK+1\ntrue",
    "cat <<-'END;MARK'\n\tuv run pytest tests/\n\tEND;MARK\ntrue",
    'cat > a <<"ONE" > b <<TWO\npytest a\nONE\npytest b\nTWO\ntrue',
    "pytest <<<'inline input'",
    "echo '<<EOF'\npytest",
    "# <<EOF\npytest",
    "cat <<",
    "cat << 'unterminated",
    *(
        f"git commit {flag} {quote}x\n<<EOF {quote}\ntouch pwned\nEOF"
        for quote in ('"', "'")
        for flag in ("-m", "-F")
    ),
    'git commit -m "$(touch unrelated.txt)"',
    'git commit -m "`touch unrelated.txt`"',
    'git commit -m "$\\\n(touch unrelated.txt)"',
    'git commit -m "$((1 + $(printf 0)))"',
    'git commit -m "${MESSAGE:-$(touch unrelated.txt)}"',
    'git commit -m "$MESSAGE"',
    "git commit -m '$(literal)'",
    "git commit -m '`literal`'",
    'git commit -m "\\$(literal)"',
    'git commit -m "\\`literal\\`"',
    'git commit -m "\\\\$(printf 0)"',
    "git commit -m 'quoted'\"$(printf 0)\"",
    "git commit -m #'\ntouch unrelated.txt\n'",
    "git commit -m '#literal'",
    "git commit -m \\#literal",
    "a#b",
    "a;#b",
    "(#x)",
    "echo 'unbalanced",
    'echo "unbalanced',
    "echo trailing\\",
    "café 'naïve über' \U0001f600",
    "a\tb\rc",
    # Only `str.isdigit` words are file-descriptor numbers: superscripts are, fractions
    # and Roman numerals are not.
    "echo ²>x",
    "echo ٣>x",
    "echo ½>x",
    "echo Ⅻ>x",
)

SAFE_SPLIT_INPUTS: tuple[str, ...] = (
    "",
    "uv run pytest tests/one.py -q",
    "echo 'unbalanced",
    'echo "a b" c',
    "a\\ b c",
    "trailing\\",
    "a\\\nb",
    "  spaced   out  ",
    "a\nb",
    "#x y",
)

ENV_TOKENS: tuple[tuple[str, ...], ...] = (
    (),
    ("pytest",),
    ("env",),
    ("env", "pytest"),
    ("/usr/bin/env", "A=1", "pytest"),
    ("env", "A=1", "B=2", "--", "pytest", "-q"),
    ("env", "-i", "A=1", "pytest"),
    ("env", "--ignore-environment", "pytest"),
    ("env", "-u", "A", "pytest"),
    ("env", "--unset=A", "pytest"),
    ("env", "-u=A", "pytest"),
    ("env", "--unset", "A", "pytest"),
    ("env", "-u"),
    ("env", "-u", ""),
    ("env", "--unset=", "pytest"),
    ("env", "-C", "/tmp", "pytest"),
    ("env", "-C", "/a", "-C", "/b", "pytest"),
    ("env", "--chdir=/tmp", "pytest"),
    ("env", "-C", "/tmp", "A=1", "--", "pytest"),
    ("env", "--", "A=1", "pytest"),
    ("env", "-", "pytest"),
    ("env", "--", "--", "pytest"),
    ("env", "-S", "pytest"),
    ("env", "A=1"),
    ("env", "A=1", "-x"),
    ("env", "1A=1", "pytest"),
    ("env", "=1", "pytest"),
    ("env", "A-B=1", "pytest"),
    ("envy", "pytest"),
)

LAUNCHER_TOKENS: tuple[tuple[str, ...], ...] = (
    (),
    ("pytest",),
    ("setsid",),
    ("setsid", "pytest"),
    ("setsid", "-w", "pytest"),
    ("setsid", "--wait", "--", "pytest"),
    ("setsid", "-c", "-w", "pytest"),
    ("setsid", "-w", "--"),
    ("/usr/bin/SETSID", "-w", "pytest"),
    ("setsid", "--unknown", "pytest"),
    ("ionice", "-c", "3", "-n", "7", "pytest"),
    ("ionice", "--class=2", "--classdata=4", "pytest"),
    ("ionice", "-c2", "-n4", "pytest"),
    ("ionice", "-c", "idle", "pytest"),
    ("ionice", "--class", "best-effort", "pytest"),
    ("ionice", "-c", "bogus", "pytest"),
    ("ionice", "-n", "8", "pytest"),
    ("ionice", "-c"),
    ("ionice", "-t", "pytest"),
    ("ionice", "-p", "123", "pytest"),
    ("ionice", "-c=3", "pytest"),
    ("unbuffer", "pytest"),
    ("unbuffer", "-p", "pytest"),
    ("unbuffer",),
    ("chronic", "-v", "pytest"),
    ("chronic", "--unknown", "pytest"),
    ("arch", "-arm64", "pytest"),
    ("arch", "-x86_64h", "pytest"),
    ("arch", "--unknown", "pytest"),
    ("arch", "-arm64", "--", "pytest", "-q"),
)


def _plain(value: Any) -> Any:
    """Render tuples as lists, recursively, for JSON."""
    if isinstance(value, tuple | list):
        return [_plain(item) for item in value]
    if isinstance(value, dict):
        return {key: _plain(item) for key, item in value.items()}
    return value


def _parsed(parsed: ParsedShellCommand) -> dict[str, Any]:
    return dict(_plain(dataclasses.asdict(parsed)))


def _matches(matches: tuple[ValidationCommandMatch, ...]) -> list[dict[str, Any]]:
    return [dict(_plain(dataclasses.asdict(match))) for match in matches]


def _native_parsed(text: str) -> dict[str, Any]:
    return {**_parsed(parse_shell_command(KNOWN_BAD[text])), "redirected": True}


def _native_matches(text: str) -> list[dict[str, Any]]:
    matches = _matches(classify_validation_segments(KNOWN_BAD[text]))
    return [{**match, "command": text} for match in matches]


def _parse_case(text: str) -> dict[str, Any]:
    case: dict[str, Any] = {"input": text, "parsed": _parsed(parse_shell_command(text))}
    if text in KNOWN_BAD:
        native = _native_parsed(text)
        if native == case["parsed"]:
            raise AssertionError(f"known-bad input now parses as native expects: {text!r}")
        case.update(python_known_bad=True, python_parsed=case["parsed"], parsed=native)
    return case


def _classify_case(text: str, config: dict[str, Any] | None = None) -> dict[str, Any]:
    detection = None if config is None else ValidationDetectionConfig.model_validate(config)
    case: dict[str, Any] = {
        "input": text,
        "matches": _matches(classify_validation_segments(text, detection)),
    }
    if config is not None:
        case["config"] = config
    elif text in KNOWN_BAD:
        native = _native_matches(text)
        if native == case["matches"]:
            raise AssertionError(f"known-bad input now classifies as native expects: {text!r}")
        case.update(python_known_bad=True, python_matches=case["matches"], matches=native)
    return case


def _lexing_case(text: str) -> dict[str, Any]:
    return {
        "input": text,
        "matches": _matches(classify_validation_segments(text)),
        "parsed": _parsed(parse_shell_command(text)),
    }


def _trimmed_config_case(config: dict[str, Any]) -> dict[str, Any]:
    detection = ValidationDetectionConfig.model_validate(config)
    return {
        "config": config,
        "input": TRIMMED_CONFIG_COMMAND,
        "matches": _matches(classify_validation_segments(TRIMMED_CONFIG_COMMAND, detection)),
        "normalized": detection.model_dump(mode="json"),
    }


def _refused_config_case(config: dict[str, Any]) -> dict[str, Any]:
    try:
        ValidationDetectionConfig.model_validate(config)
    except ValidationError as exc:
        (error,) = exc.errors()
        return {"config": config, "reason": str(error["ctx"]["error"])}
    raise AssertionError(f"Python accepts this configuration: {config!r}")


def _accepted_config_case(text: str) -> dict[str, str]:
    detection = ValidationDetectionConfig.model_validate(json.loads(text))
    return {"config": text, "normalized": json.dumps(detection.model_dump(mode="json"))}


def _mistyped_config_case(text: str) -> dict[str, str]:
    """Return the refused ``text`` and the last field name of its first error, if any."""
    try:
        ValidationDetectionConfig.model_validate(json.loads(text))
    except ValidationError as exc:
        names = [part for part in exc.errors()[0]["loc"] if isinstance(part, str)]
        return {"config": text, "field": names[-1] if names else ""}
    raise AssertionError(f"Python accepts this configuration: {text}")


def _env_case(tokens: tuple[str, ...]) -> dict[str, Any]:
    directories: list[str] = []
    result = unwrap_env_tokens(list(tokens), directories=directories)
    return {"tokens": list(tokens), "result": result, "directories": directories}


def _launcher_case(tokens: tuple[str, ...]) -> dict[str, Any]:
    return {"tokens": list(tokens), "result": unwrap_validation_launcher_tokens(list(tokens))}


def build_document() -> dict[str, Any]:
    """Return the vector document from the Python classifier."""
    classify_inputs = (*CLASSIFY_INPUTS, *KNOWN_BAD)
    return {
        "classify": [
            *(_classify_case(text) for text in classify_inputs),
            *(_classify_case(text, config) for config, texts in CONFIG_CASES for text in texts),
        ],
        "parse": [_parse_case(text) for text in (*PARSE_INPUTS, *KNOWN_BAD)],
        "python_config": {
            "accepted": [
                _accepted_config_case(text)
                for text in (*map(json.dumps, ACCEPTED_CONFIGS), *REPEATED_KEY_CONFIGS)
            ],
            "accepted_only_by_python": [
                _accepted_config_case(text) for text in PYTHON_ONLY_CONFIGS
            ],
            "mistyped": [_mistyped_config_case(json.dumps(config)) for config in MISTYPED_CONFIGS],
            "refused": [_refused_config_case(config) for config in REFUSED_CONFIGS],
            "trimmed": [_trimmed_config_case(config) for config in TRIMMED_CONFIGS],
        },
        "python_lexing": {
            topic: [_lexing_case(text) for text in inputs]
            for topic, inputs in PYTHON_LEXING.items()
        },
        "safe_split": [{"input": text, "tokens": safe_split(text)} for text in SAFE_SPLIT_INPUTS],
        "unwrap_env": [_env_case(tokens) for tokens in ENV_TOKENS],
        "unwrap_launcher": [_launcher_case(tokens) for tokens in LAUNCHER_TOKENS],
    }


def render(document: dict[str, Any]) -> str:
    """Serialize the document deterministically."""
    # One space of indent keeps the fixture readable and under the 512000-byte large-file
    # check.
    return json.dumps(document, ensure_ascii=True, indent=1, sort_keys=True) + "\n"


def main() -> None:
    OUTPUT.write_text(render(build_document()), encoding="utf-8")


if __name__ == "__main__":
    main()
