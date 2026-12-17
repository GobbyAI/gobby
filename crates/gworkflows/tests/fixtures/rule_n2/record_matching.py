"""Record inert RULE-N2 matching and fixed-regex probes with CPython 3.14.3."""

import json
import platform
import re
import unicodedata
from collections.abc import Callable
from pathlib import Path
from typing import Any

from gobby.hooks import _inline_interpreter_classifier as inline
from gobby.hooks import _normalization_apply_rewrite as apply
from gobby.hooks import _normalization_bindings as bindings
from gobby.hooks import _normalization_patch as patch
from gobby.hooks import _normalization_paths as paths
from gobby.workflows.engine import command_environment as environment
from gobby.workflows.engine import command_matching as matching
from gobby.workflows.engine import command_matching_heredoc as heredoc
from gobby.workflows.engine import command_matching_uv as uv
from gobby.workflows.engine import command_matching_variables as variables

STDIN_SHELL_WAIVER = "rule-engine.command-match.stdin-fed-shell"
BACKREF_FOLD_WAIVER = "rule-engine.command-match.case-insensitive-backreference"
# Rust refuses to compile these regex category patterns: each backreference sits under
# case-insensitive matching. Each row keeps Python's reading beside the native refusal.
BACKREF_FOLD_REFUSALS = (
    "backref-fold",
    "backref-fold-exemption",
    "backref-named-fold",
    "backref-named-fold-exemption",
    "backref-fold-kelvin",
    "backref-ascii-fold",
    "backref-ascii-fold-kelvin",
    "backref-ascii-fold-kelvin-exemption",
    "backref-scoped-fold",
    "backref-scoped-reference-fold",
)


def record(row_id: str, entry: Callable[..., Any], *args: Any, **kwargs: Any) -> dict[str, Any]:
    row = {
        "id": row_id,
        "entry": f"{entry.__module__}.{entry.__name__}",
        "input": {"args": args, "kwargs": kwargs},
        "expect": entry(*args, **kwargs),
    }
    if row_id in NATIVE_DIVERGENCES:
        native, waiver = NATIVE_DIVERGENCES[row_id]
        if json.loads(json.dumps(row["expect"])) == native:
            raise RuntimeError(f"{row_id}: CPython already returns the native value")
        row["native"] = {"expect": native, "waiver": waiver}
    return row


def command_rows(repo: Path) -> list[dict[str, Any]]:
    registry = json.loads((repo / "tests/contracts/rules_known_bad.json").read_text())
    bad_rows = {row["id"]: row for row in registry["rows"]}
    selector = matching._selector_subjects
    match = matching.command_patterns_match
    uv_program = "uv run --no-project python -c 'print(12)'"
    return [
        record("heredoc-ordered", selector, "sh <<'END'\nprintf sample\nEND\n", True, True),
        record("heredoc-data", selector, "cat <<'END'\nprintf sample\nEND\n", True, True),
        record("uv-resolve", selector, uv_program, False, True),
        record("uv-no-resolve", selector, uv_program, False, False),
        record("substitution-order", selector, 'printf "%s" "$(printf sample)"', True, True),
        record(
            "quoted-prose",
            match,
            "printf 'printf sample' # prose",
            pattern=r"^printf sample$",
            mask_quoted=True,
        ),
        record(
            "d18-b36c9397a142-control",
            match,
            bad_rows["known-bad-b36c9397a142"]["control"]["input"],
            pattern=r"^touch\s+z\.py$",
        ),
        record(
            "d18-4ceb0723b8f9-control",
            match,
            bad_rows["known-bad-4ceb0723b8f9"]["control"]["input"],
            pattern=r"^uv\s+lock\b",
        ),
        record(
            "d18-857c833813e4-control",
            match,
            bad_rows["known-bad-857c833813e4"]["control"]["input"],
            pattern=r"^uv\s+sync\b",
        ),
        *launch_core_rows(selector, match),
    ]


# Stdin-fed shell launches (RULE-N2 red 9 addendum); True also records selector subjects.
LAUNCH_CORE = (
    ("echo 'gem push x' | sh", True),
    ("echo 'gem push x' | cat", False),
    ("echo -ne 'gem push x' | bash", False),
    ("printf 'gem push x' | zsh", False),
    ("bash <<< 'gem push x'", True),
    ("bash -c x <<< 'gem push x'", False),
    ("echo 'gem push x' | sed e", False),
    ("echo 'gem push x' | sed 's/^.*$/true/e'", False),
    ("echo 'gem push x' | tee >(sh)", True),
    ("echo 'gem push x' | f() { sh; }", False),
    ("echo 'gem push x' | python3 -", False),
)


# A shell runs text fed to it through these forms, which the syntax alone decides; the native
# matcher projects them where Python does not.
LAUNCH_DIVERGENT = (
    "echo 'gem push x' | tee >(bash)",
    "echo 'gem push x' | tee >(zsh)",
    "echo 'gem push x' | tee >(sh) >/dev/null",
    "echo 'gem push x' > >(sh)",
    "sh < <(echo 'gem push x')",
    "echo 'gem push x' |& sh",
    "echo 'gem push x' | (sh)",
    "echo 'gem push x' | busybox sh",
    "echo 'gem push x' | if true; then sh; fi",
    "echo 'gem push x' | fish",
    "echo 'gem push x' | mksh",
    "echo 'gem push x' | ash",
    "echo 'gem push x' | yash",
    "echo 'gem push x' | posh",
    "echo 'gem push x' | SH",
    r"printf 'gem\x20push x' | sh",
    r"echo -e 'gem\040push x' | sh",
    "printf '%s %s x' gem push | sh",
    "bash -c sh <<< 'gem push x'",
    "sh <(echo 'gem push x')",
    "source <(echo 'gem push x')",
)

# Only data flow decides these, so both matchers keep Python's answer.
LAUNCH_DATA_FLOW = (
    "echo 'gem push x' | eval \"$(cat)\"",
    "echo 'gem push x' | while read l; do sh -c \"$l\"; done",
    "coproc sh; echo 'gem push x' >&${COPROC[1]}",
    "echo 'gem push x' | xargs -0 sh -c",
)

# No shell reads the text here; the native matcher must not project these either.
LAUNCH_CONTROL = (
    "echo 'gem push x' >(sh)",
    "echo 'gem push x' | tee >(cat)",
)

NATIVE_DIVERGENCES: dict[str, tuple[Any, str]] = {
    "launch-core-9": (True, STDIN_SHELL_WAIVER),
    "launch-core-9-subjects": (
        [
            [
                "echo '          ' | tee >(sh)",
                "echo '          '",
                "tee",
                "gem push x",
                "gem push x",
                "gem push x",
                "gem push x",
                "sh",
                "sh",
            ],
            "echo 'gem push x' | tee >(sh)\nsh",
        ],
        STDIN_SHELL_WAIVER,
    ),
    **{
        f"launch-divergent-{index}": (True, STDIN_SHELL_WAIVER)
        for index in range(1, len(LAUNCH_DIVERGENT) + 1)
    },
    **{
        f"launch-data-flow-{index}": (True, STDIN_SHELL_WAIVER)
        for index in range(1, len(LAUNCH_DATA_FLOW) + 1)
    },
    **{
        f"regex-category-{key}": ({"error": "case_insensitive_backreference"}, BACKREF_FOLD_WAIVER)
        for key in BACKREF_FOLD_REFUSALS
    },
}


def launch_core_rows(
    selector: Callable[..., Any], match: Callable[..., Any]
) -> list[dict[str, Any]]:
    rows = []
    for index, (command, subjects) in enumerate(LAUNCH_CORE, start=1):
        rows.append(record(f"launch-core-{index}", match, command, pattern=r"^gem push x$"))
        if subjects:
            rows.append(record(f"launch-core-{index}-subjects", selector, command, True, True))
    for prefix, commands in (
        ("launch-divergent", LAUNCH_DIVERGENT),
        ("launch-data-flow", LAUNCH_DATA_FLOW),
        ("launch-control", LAUNCH_CONTROL),
    ):
        for index, command in enumerate(commands, start=1):
            rows.append(record(f"{prefix}-{index}", match, command, pattern=r"^gem push x$"))
    return rows


def environment_rows() -> list[dict[str, Any]]:
    setter = environment.command_sets_environment
    matcher = matching.command_patterns_match
    return [
        record("named-assignment", setter, "export SAMPLE=1", "SAMPLE"),
        record("other-name", setter, "export SAMPLED=1", "SAMPLE"),
        record("quoted-assignment-prose", setter, "printf '%s' 'SAMPLE=1'", "SAMPLE"),
        record("expanding-parameter", setter, 'printf "%s" "${SAMPLE:=1}"', "SAMPLE"),
        record("literal-parameter", setter, "printf '%s' '${SAMPLE:=1}'", "SAMPLE"),
        record(
            "assignment-reaches-later-stage",
            matcher,
            "FIXTURE=printf; $FIXTURE sample",
            pattern=r"^printf sample$",
        ),
        record(
            "leading-assignment-reaches-later-stage",
            matcher,
            "FIXTURE=printf true; $FIXTURE sample",
            pattern=r"^printf sample$",
        ),
        record("prior-call-does-not-leak", matcher, "$FIXTURE sample", pattern=r"^printf sample$"),
    ]


def depth_rows() -> list[dict[str, Any]]:
    result = []
    for depth in (8, 9):
        command = "watch -n 1 " * depth + "printf sample"
        subjects = record(
            f"depth-{depth}-subjects", matching._selector_subjects, command, True, True
        )
        missed = record(
            f"depth-{depth}-otherwise-unmatched",
            matching.command_patterns_match,
            command,
            pattern=r"^nonexistent-fixture$",
            mask_quoted=True,
        )
        matched = record(
            f"depth-{depth}-matched",
            matching.command_patterns_match,
            command,
            pattern=r"^printf sample$",
            mask_quoted=True,
        )
        exemption = record(
            f"depth-{depth}-not-pattern",
            matching.command_patterns_match,
            command,
            pattern=r"^printf sample$",
            not_pattern=r"\bsample\b",
            mask_quoted=True,
        )
        if (
            subjects["expect"] is None,
            missed["expect"],
            matched["expect"],
            exemption["expect"],
        ) != (
            depth == 9,
            depth == 9,
            True,
            depth == 9,
        ):
            raise ValueError(f"depth {depth} fixture does not straddle the Python wrapper bound")
        result.extend([subjects, missed, matched, exemption])
    return result


def fixed_regex_rows() -> list[dict[str, Any]]:
    # Inlined regex calls use the consuming site name and the original operation.
    patterns: list[tuple[str, re.Pattern[str], str, tuple[str, ...]]] = [
        ("ruby_mutation", inline._RUBY_MUTATION, "search", ("File.write(", "File.read(")),
        ("ruby_file_open", inline._RUBY_FILE_OPEN, "search", ("File\u00a0. open(", "File.close(")),
        (
            "ruby_file_open_bare",
            inline._RUBY_FILE_OPEN_BARE,
            "search",
            ("File.open 'x'", "File.open('x')"),
        ),
        ("ruby_dynamic", inline._RUBY_DYNAMIC_EXECUTION, "search", ("send(", "sender(")),
        ("ruby_open_mode", re.compile(r"[rawbt+]*"), "fullmatch", ("rb+", "x")),
        (
            "node_mutation",
            inline._NODE_FS_MUTATION,
            "search",
            ("fs.apiπ.writeFile(", "fs.readFile("),
        ),
        (
            "node_process",
            inline._NODE_CHILD_PROCESS,
            "search",
            ("child_process", "child_processes"),
        ),
        (
            "node_dynamic",
            inline._NODE_DYNAMIC_EXECUTION,
            "search",
            ("require(", "require(__NODE_FS_MODULE__)"),
        ),
        ("apply_word", apply._SIMPLE_WORD, "fullmatch", ("--index", "two words")),
        ("apply_hunk", patch._HUNK, "match", ("@@ -1 +1 @@\n", "@@ --1 +1 @@\n")),
        (
            "apply_patch_file",
            paths._APPLY_PATCH_FILE_RE,
            "match",
            ("*** Add File: f\n", "*** List File: f"),
        ),
        (
            "apply_patch_move",
            paths._APPLY_PATCH_MOVE_RE,
            "match",
            ("*** Move to: f\n", "*** Move to: "),
        ),
        (
            "cwd_function_header",
            re.compile(r"(?:function\s+([^\s()]+)(?:\s*\(\s*\))?|([^\s()]+)\s*\(\s*\))"),
            "fullmatch",
            ("function f ()", "function ("),
        ),
        ("cwd_case_separator", re.compile(r";;(?!&)"), "search", ("x;; y", "x;;& y")),
        (
            "cwd_assignment",
            re.compile(r"[A-Za-z_][A-Za-z0-9_]*="),
            "match",
            ("SAMPLE=x", "1SAMPLE=x"),
        ),
        ("cwd_stack_offset", re.compile(r"[+-]\d+"), "fullmatch", ("+١", "+x")),
        ("cwd_binding_identifier", bindings._SHELL_IDENTIFIER_RE, "fullmatch", ("X²", "X\u0301")),
        (
            "cwd_bound_assignment",
            bindings._BOUND_ASSIGNMENT_VALUE,
            "fullmatch",
            ('"$X/path"', '"$X/path'),
        ),
        ("uv_quiet_flags", re.compile(r"-[qv]+"), "fullmatch", ("-qvv", "-qn")),
        (
            "uv_python_executable",
            re.compile(r"python(?:\d+(?:\.\d+)*)?"),
            "fullmatch",
            ("python3.١", "pythonhelper"),
        ),
        (
            "count_only_reader_option",
            re.compile(r"-[nc]\d+|-\d+|--(?:lines|bytes)=\d+"),
            "fullmatch",
            ("--lines=١", "--lines=all"),
        ),
        ("shell_substitution_opening", matching._SUBSTITUTION_OPENING, "search", ("$\\\n(", "$x")),
        (
            "wrapper_command_option",
            re.compile(r"-[flmpP]*c(.*)"),
            "fullmatch",
            ("-lcfixture", "-xc"),
        ),
        ("wrapper_echo_flags", re.compile(r"-[neE]+"), "fullmatch", ("-ne", "-nx")),
        ("wrapper_projection_escape", re.compile(r"([$`\\])"), "search", ("$value", "value")),
        (
            "heredoc_output_substitution",
            heredoc._OUTPUT_PROCESS_SUBSTITUTION,
            "search",
            (">\\\n(", "<(x)"),
        ),
        ("uv_tool_suffix", uv._TOOL_SPEC_SUFFIX, "search", ("pkg>=1\n2", "pkg_name")),
        ("shell_assignment", variables._ASSIGNMENT, "fullmatch", ("X=one\ntwo", "1X=one")),
        ("shell_reference", variables._REFERENCE, "search", ("${X:-${Y}}", "$?")),
        ("shell_default", variables._DEFAULT, "fullmatch", (":-a\nb", ":+a")),
        (
            "environment_index",
            re.compile(r"#?[A-Za-z_][A-Za-z0-9_]*\["),
            "match",
            ("#SAMPLE[0]", "1SAMPLE[0]"),
        ),
        (
            "environment_substring",
            re.compile(r"(?:[A-Za-z_][A-Za-z0-9_]*|[0-9]+|[@*?#$!-]):"),
            "match",
            ("SAMPLE:3", "SAMPLE=3"),
        ),
        (
            "environment_arithmetic",
            re.compile(r"[0-9\s.()+*/%<>&|^~!?:=,+-]+"),
            "fullmatch",
            ("1\u00a0+\u001c2", "1+x"),
        ),
        (
            "launch_python_name",
            re.compile(r"python(?:3(?:\.\d+)?)?"),
            "fullmatch",
            ("python3.١", "python2"),
        ),
        (
            "launch_group",
            re.compile(r"__gobby_group_([0-9]+)__"),
            "fullmatch",
            ("__gobby_group_12__", "__gobby_group_١__"),
        ),
        (
            "launch_process_input",
            re.compile(r"__gobby_process_input_([0-9]+)__"),
            "fullmatch",
            ("__gobby_process_input_2__", "__gobby_process_output_2__"),
        ),
        (
            "launch_process_output",
            re.compile(r"__gobby_process_output_([0-9]+)__"),
            "fullmatch",
            ("__gobby_process_output_2__", "__gobby_process_input_2__"),
        ),
        ("launch_input_redirect", re.compile(r"([0-9]*)(<|<<<|<<-?)"), "fullmatch", ("2<<-", "2>")),
        ("launch_fd_alias", re.compile(r"([0-9]*)<&([0-9]+)"), "fullmatch", ("2<&0", "2<&-")),
        (
            "launch_expansion_reference",
            re.compile(r"\$(?:\{([A-Za-z_]\w*)\}|([A-Za-z_]\w*))"),
            "fullmatch",
            ("${X²}", "${X\u0301}"),
        ),
        (
            "launch_opaque_marker",
            re.compile(r"__gobby_(?:process_input_[0-9]+|expansion)__"),
            "search",
            ("x__gobby_expansion__y", "__gobby_group_2__"),
        ),
        ("navigation_sed_line", re.compile(r"(\d+)p"), "fullmatch", ("١p", "١q")),
        ("navigation_sed_range", re.compile(r"(\d+),(\d+)p"), "fullmatch", ("1,٢p", "1,٢q")),
        ("navigation_sed_relative", re.compile(r"(\d+),\+(\d+)p"), "fullmatch", ("1,+٢p", "1,-٢p")),
        (
            "navigation_sed_delete_range",
            re.compile(r"(\d+),(\d+)!d"),
            "fullmatch",
            ("1,٢!d", "1,٢d"),
        ),
        ("navigation_sed_delete_line", re.compile(r"(\d+)!d"), "fullmatch", ("٢!d", "٢d")),
        ("navigation_numeric_flag", re.compile(r"-\d+"), "fullmatch", ("-١", "-²")),
        ("navigation_line_suffix", re.compile(r":\d+(?::\d+)?$"), "search", ("f:١:2\n", "f:²")),
        ("navigation_glob", re.compile(r"[*?\[]"), "search", ("src/[a]", "src/a")),
        ("parity_unicode_word", re.compile(r"^\w+$"), "search", ("X²\n", "X\u0301")),
        ("parity_unicode_digit", re.compile(r"^\d+$"), "search", ("١\n", "²")),
        (
            "parity_scoped_flags",
            re.compile(r"(?im:^hello$)\n(?s:a.b)(?-i:Z)"),
            "search",
            ("skip\nHELLO\na\nbZ", "skip\nHELLO\na\nbz"),
        ),
        ("parity_scoped_ascii", re.compile(r"(?a:^\w+)$"), "search", ("A_1\n", "Aé")),
    ]
    result = []
    for key, pattern, operation, subjects in patterns:
        predicate = getattr(pattern, operation)
        probes = [
            {"subject": subject, "matched": predicate(subject) is not None} for subject in subjects
        ]
        if {probe["matched"] for probe in probes} != {True, False}:
            raise ValueError(f"{key} needs a positive and a negative probe")
        result.append(
            {
                "id": key,
                "pattern": pattern.pattern,
                "flags": pattern.flags,
                "operation": operation,
                "probes": probes,
            }
        )
    return result


# A user pattern reads Unicode classes, case folding and verbose mode as stdlib re does on
# the pinned CPython (Unicode 16.0.0), one or more rows per audited regex category. Rows
# in the digit, digit-fold and fold-version categories pin where re and the lane already
# agree. Each row states the reading it pins; the recorder refuses a recording that
# disagrees.
REGEX_CATEGORIES = (
    # re digit shorthand: a Unicode-16 decimal digit, and a Unicode-17 one re lacks.
    ("re-digit-arabic-indic", "printf ٣", r"^printf \d$", None, True),
    ("re-digit-unicode-17", "printf \U00011de0", r"^printf \d$", None, False),
    ("re-digit-unicode-17-exemption", "printf \U00011de0", r"^printf", r"^printf \d$", True),
    # re word boundary: `²` is a word character, a combining mark is not.
    ("re-word-boundary-superscript", "printf a²", r"^printf a\b", None, False),
    ("re-word-boundary-superscript-exemption", "printf a²", r"^printf", r"a\b", True),
    ("re-word-boundary-mark", "printf a\N{COMBINING ACUTE ACCENT}", r"^printf a\b", None, True),
    ("re-word-boundary-mark-exemption", "printf á", r"^printf", r"a\b", False),
    # re word shorthand: numeric `²` is a word character; a mark or a connector is not.
    ("re-word-superscript", "printf X²", r"^printf \w+$", None, True),
    ("re-word-mark-exemption", "printf X́", r"^printf", r"^printf \w+$", True),
    ("re-word-connector-exemption", "printf a‿", r"^printf", r"^printf \w+$", True),
    # regex digit shorthand under IGNORECASE: the third-party module's Unicode-17 sets.
    ("regex-digit-fold-unicode-17", "printf \U00011de0", r"(?i)^printf \d$", None, False),
    ("regex-word-fold-unicode-17", "printf ࢏", r"(?i)^printf \w$", None, False),
    (
        "regex-digit-fold-unicode-17-exemption",
        "printf \U00011de0",
        r"^printf",
        r"(?i)^printf \d$",
        True,
    ),
    ("regex-word-fold-unicode-17-exemption", "printf ࢏", r"^printf", r"(?i)^printf \w$", True),
    # regex inline IGNORECASE: re folds dotted and dotless i onto [a-z]. Beyond ASCII, re's
    # (?i)[a-z] accepts exactly U+0130, U+0131, U+017F and U+212A, and the regex crate's
    # simple folding adds only U+017F and U+212A, so no row pins the lane matching more.
    ("regex-fold-dotted-i", "printf İ", r"(?i)^printf [a-z]$", None, True),
    ("regex-fold-dotless-i-exemption", "printf ı", r"^printf", r"(?i)^printf [a-z]$", False),
    # ASCII with IGNORECASE folds ASCII letters only: a non-ASCII character matches only
    # itself. Each form blocks its first subject and grants no exemption on its second.
    *(
        row
        for key, pattern, blocked, kept in (
            ("k", r"(?ai)^printf k$", "K", "\N{KELVIN SIGN}"),
            ("s", r"(?ai)^printf s$", "S", "\N{LATIN SMALL LETTER LONG S}"),
            ("class", r"(?ai)^printf [a-z]$", "K", "\N{KELVIN SIGN}"),
            ("negated-class", r"(?ai)^printf [^a-z]$", "\N{KELVIN SIGN}", "K"),
            ("latin-literal", "(?ai)^printf é$", "é", "É"),
            ("kelvin-literal", "(?ai)^printf \N{KELVIN SIGN}$", "\N{KELVIN SIGN}", "k"),
            ("scoped-ascii", r"(?i)^printf (?a:k)$", "K", "\N{KELVIN SIGN}"),
            ("scoped-fold", r"(?a)^printf (?i:s)$", "S", "\N{LATIN SMALL LETTER LONG S}"),
        )
        for row in (
            (f"ascii-fold-{key}", f"printf {blocked}", pattern, None, True),
            (f"ascii-fold-{key}-exemption", f"printf {kept}", r"^printf", pattern, True),
        )
    ),
    # ASCII scope on the negated shorthands: é and ٣ are non-word and non-digit, U+001C is
    # non-space, and é borders a non-word character with no word boundary.
    ("ascii-scope-nonword", "printf é", r"(?a)^printf \W$", None, True),
    ("ascii-scope-nonword-exemption", "printf é", r"^printf", r"(?a)^printf \w$", True),
    ("ascii-scope-scoped-nonword", "printf é", r"^printf (?a:\W)$", None, True),
    ("ascii-scope-nondigit", "printf ٣", r"(?a)^printf \D$", None, True),
    ("ascii-scope-nondigit-exemption", "printf ٣", r"^printf", r"(?a)^printf \d$", True),
    ("ascii-scope-nonspace", "printf 'a\x1cb'", r"(?a)^printf 'a\Sb'", None, True),
    ("ascii-scope-nonspace-exemption", "printf 'a\x1cb'", r"^printf", r"(?a)^printf 'a\sb'", True),
    ("ascii-scope-nonboundary", "printf é.", r"(?a)^printf é\B", None, True),
    ("ascii-scope-scoped-nonboundary", "printf é.", r"^printf (?a:é\B)", None, True),
    ("ascii-scope-nonboundary-exemption", "printf é.", r"^printf", r"(?a)^printf é\b", True),
    ("ascii-scope-boundary-exemption", "printf aé", r"^printf", r"(?a)^printf a\b", False),
    # re class bodies: a POSIX class, `&&`, `~~` and `--` are literal characters and ranges,
    # and an unescaped `[` is a member. Verbose mode keeps a class's spaces.
    ("class-posix-digit", "printf d]", r"^printf [[:digit:]]$", None, True),
    ("class-posix-digit-member", "printf 5", r"^printf [[:digit:]]$", None, False),
    ("class-posix-digit-exemption", "printf 5", r"^printf", r"^printf [[:digit:]]$", True),
    ("class-intersection", "printf a", r"^printf [a&&b]$", None, True),
    ("class-intersection-exemption", "printf a", r"^printf", r"^printf [a&&b]$", False),
    ("class-symmetric-difference", "printf ~", r"^printf [a~~b]$", None, True),
    ("class-symmetric-difference-exemption", "printf ~", r"^printf", r"^printf [a~~b]$", False),
    ("class-difference-range", "printf ,", r"^printf [+--]$", None, True),
    ("class-difference-range-exemption", "printf ,", r"^printf", r"^printf [+--]$", False),
    ("class-open-bracket", "printf [", r"^printf [[]$", None, True),
    ("class-open-bracket-exemption", "printf [", r"^printf", r"^printf [[]$", False),
    ("class-verbose-posix", "printf :]", r"(?x)^printf\ [ [:a:]]$", None, True),
    ("class-verbose-posix-exemption", "printf :", r"^printf", r"(?x)^printf\ [ [:a:]]$", True),
    ("class-verbose-posix-granted", "printf :]", r"^printf", r"(?x)^printf\ [ [:a:]]$", False),
    # re backreferences under IGNORECASE compare case-insensitively, ASCII-only under (?a).
    ("backref-fold", "printf kK", r"(?i)^printf (k)\1$", None, True),
    ("backref-fold-exemption", "printf kK", r"^printf", r"(?i)^printf (k)\1$", False),
    ("backref-named-fold", "printf sS", r"(?i)^printf (?P<x>s)(?P=x)$", None, True),
    (
        "backref-named-fold-exemption",
        "printf sS",
        r"^printf",
        r"(?i)^printf (?P<x>s)(?P=x)$",
        False,
    ),
    ("backref-fold-kelvin", "printf k\N{KELVIN SIGN}", r"(?i)^printf (k)\1$", None, True),
    ("backref-ascii-fold", "printf kK", r"(?ai)^printf (k)\1$", None, True),
    ("backref-ascii-fold-kelvin", "printf k\N{KELVIN SIGN}", r"(?ai)^printf (k)\1$", None, False),
    (
        "backref-ascii-fold-kelvin-exemption",
        "printf k\N{KELVIN SIGN}",
        r"^printf",
        r"(?ai)^printf (k)\1$",
        True,
    ),
    ("backref-case", "printf kK", r"^printf (k)\1$", None, False),
    ("backref-case-exemption", "printf kK", r"^printf", r"^printf (k)\1$", True),
    # A case-sensitive reference compiles and matches; a scoped i flag over the reference
    # is refused like a global one. A group folded only inside its own scope leaves the
    # reference outside it, comparing case-sensitively against the captured text.
    ("backref-case-match", "printf kk", r"^printf (k)\1$", None, True),
    ("backref-case-match-exemption", "printf kk", r"^printf", r"^printf (k)\1$", False),
    ("backref-named-case", "printf ss", r"^printf (?P<x>s)(?P=x)$", None, True),
    ("backref-named-case-exemption", "printf ss", r"^printf", r"^printf (?P<x>s)(?P=x)$", False),
    ("backref-scoped-fold", "printf kK", r"^printf (?i:(k)\1)$", None, True),
    ("backref-scoped-reference-fold", "printf kK", r"^printf (k)(?i:\1)$", None, True),
    ("backref-scoped-group-fold", "printf Kk", r"^printf (?i:(k))\1$", None, False),
    ("backref-scoped-group-fold-match", "printf KK", r"^printf (?i:(k))\1$", None, True),
    # A scoped -i turns case-insensitive matching off over the reference, so it compiles.
    ("backref-unfolded-reference", "printf kK", r"(?i)^printf (k)(?-i:\1)$", None, False),
    (
        "backref-unfolded-reference-exemption",
        "printf kK",
        r"^printf",
        r"(?i)^printf (k)(?-i:\1)$",
        True,
    ),
    ("backref-unfolded-reference-match", "printf kk", r"(?i)^printf (k)(?-i:\1)$", None, True),
    (
        "backref-unfolded-reference-match-exemption",
        "printf kk",
        r"^printf",
        r"(?i)^printf (k)(?-i:\1)$",
        False,
    ),
    # regex inline IGNORECASE on caseless symbols, as 3.14 reads them.
    ("regex-fold-version-ellipsis-class", "printf …", r"(?i)^printf [.…]$", None, True),
    ("regex-fold-version-box-class", "printf ━", r"(?i)^printf [─━]$", None, True),
    ("regex-fold-version-ellipsis", "printf …", r"(?i)^printf …$", None, True),
    # regex word boundary and word shorthand under IGNORECASE.
    ("regex-word-boundary-fold-superscript", "printf a²", r"(?i)^printf A\b", None, False),
    (
        "regex-word-boundary-fold-superscript-exemption",
        "printf a²",
        r"^printf",
        r"(?i)^printf A\b",
        True,
    ),
    ("regex-word-fold-superscript", "printf X²", r"(?i)^printf \w+$", None, True),
    # Word family: re reads `²` as a word character and a mark, a connector, a zero-width
    # joiner and a circled letter as non-word, each through \w, \W, \b and \B, in both
    # directions.
    *(
        row
        for name, char, word in (
            ("superscript", "²", True),
            ("mark", "\N{COMBINING ACUTE ACCENT}", False),
            ("connector", "\N{UNDERTIE}", False),
            ("zwj", "\N{ZERO WIDTH JOINER}", False),
            ("circled", "\N{CIRCLED LATIN CAPITAL LETTER A}", False),
        )
        for form, command, pattern, reading in (
            ("word", f"printf X{char}", r"^printf X\w$", word),
            ("nonword", f"printf X{char}", r"^printf X\W$", not word),
            ("boundary", f"printf a{char}", r"^printf a\b", not word),
            ("nonboundary", f"printf a{char}", r"^printf a\B", word),
        )
        for row in (
            (f"word-family-{name}-{form}", command, pattern, None, reading),
            (f"word-family-{name}-{form}-exemption", command, r"^printf", pattern, not reading),
        )
    ),
    # A word class inside an IGNORECASE scope: re reads U+0345 as non-word.
    ("word-family-fold-class-word", "printf ͅ", r"(?i)^printf [\w]$", None, False),
    (
        "word-family-fold-class-word-exemption",
        "printf ͅ",
        r"^printf",
        r"(?i)^printf [\w]$",
        True,
    ),
    ("word-family-fold-class-nonword", "printf ͅ", r"(?i)^printf [\W]$", None, True),
    (
        "word-family-fold-class-nonword-exemption",
        "printf ͅ",
        r"^printf",
        r"(?i)^printf [\W]$",
        False,
    ),
    # U+0345's fold partners are word characters to re, through a folded negated class too.
    *(
        row
        for name, char in (
            ("capital-iota", "\N{GREEK CAPITAL LETTER IOTA}"),
            ("small-iota", "\N{GREEK SMALL LETTER IOTA}"),
            ("prosgegrammeni", "\N{GREEK PROSGEGRAMMENI}"),
        )
        for form, pattern, reading in (
            ("nonword", r"(?i)^printf [\W]$", False),
            ("negated-nonword", r"(?i)^printf [^\W]$", True),
        )
        for row in (
            (f"word-family-fold-{name}-{form}", f"printf {char}", pattern, None, reading),
            (
                f"word-family-fold-{name}-{form}-exemption",
                f"printf {char}",
                r"^printf",
                pattern,
                not reading,
            ),
        )
    ),
    # A divergent code point away from the boundary leaves the boundary's reading unchanged.
    ("word-family-boundary-away", "printf a b²", r"^printf a\b", None, True),
    ("word-family-boundary-away-exemption", "printf a b²", r"^printf", r"^printf a\b", False),
    # An all-ASCII subject stays on the native form.
    ("word-family-ascii", "printf ab", r"^printf a\b", None, False),
    ("word-family-ascii-exemption", "printf ab", r"^printf", r"^printf a\b", True),
    # Whitespace: re's `\s` includes the information separators \x1c-\x1f.
    ("whitespace-separator", "printf a\x1cb", r"^printf a\sb", None, True),
    ("whitespace-separator-exemption", "printf a\x1fb", r"^printf", r"a\sb", False),
    # Each separator inside single quotes: the quoted pattern reads only the command as
    # written, so the row turns on `\s` itself and never on how a subject is split.
    *(
        row
        for code in (0x1C, 0x1D, 0x1E, 0x1F)
        for row in (
            (f"whitespace-quoted-{code:x}", f"printf 'a{code:c}b'", r"^printf 'a\sb'", None, True),
            (
                f"whitespace-quoted-{code:x}-exemption",
                f"printf 'a{code:c}b'",
                r"^printf",
                r"'a\sb'",
                False,
            ),
        )
    ),
    # Verbose mode keeps a space inside a character class.
    ("verbose-class-space", "printf x", r"(?x)^printf[ a]x", None, True),
    ("verbose-class-space-exemption", "printf x", r"^printf", r"(?x)printf[ a]x", False),
)


def regex_category_rows() -> list[dict[str, Any]]:
    rows = []
    disagreements = []
    for key, command, pattern, not_pattern, reading in REGEX_CATEGORIES:
        selectors = {"pattern": pattern}
        if not_pattern is not None:
            selectors["not_pattern"] = not_pattern
        row = record(f"regex-category-{key}", matching.command_patterns_match, command, **selectors)
        print(f"{row['id']}: {row['expect']}")
        if row["expect"] is not reading:
            disagreements.append(row["id"])
        rows.append(row)
    if disagreements:
        raise ValueError(f"CPython disagrees with the stated reading: {disagreements}")
    return rows


# A user pattern's `$` matches before a final newline. An unclosed quote leaves the command
# whole as its one subject, newline included. Each row states the reading it pins; the
# recorder refuses a recording that disagrees.
END_ANCHOR = (
    ("block", "printf 'sample\n", r"^printf 'sample$", None, True),
    ("block-no-newline", "printf 'sample", r"^printf 'sample$", None, True),
    ("block-fallback-engine", "printf 'sample\n", r"^(?=printf)printf 'sample$", None, True),
    ("block-mid-text", "printf 'sample\nx", r"^printf 'sample$", None, False),
    ("exemption", "printf 'sample\n", r"^printf", r"'sample$", False),
    ("exemption-no-newline", "printf 'sample", r"^printf", r"'sample$", False),
    ("exemption-fallback-engine", "printf 'sample\n", r"^printf", r"(?='s)'sample$", False),
    ("exemption-mid-text", "printf 'sample\nx", r"^printf", r"'sample$", True),
    ("digit", "printf '١\n", r"^printf '\d+$", None, True),
    # Controls: a `$` that is not an end anchor, `(?m)` mode, and the strict `\Z`.
    ("escaped-dollar", "printf '$x", r"^printf '\$x", None, True),
    ("escaped-dollar-exemption", "printf '$x", r"^printf", r"'\$x", False),
    ("class-dollar-fallback-engine", "printf '$x", r"^(?=printf)printf '[$]x", None, True),
    ("class-dollar-exemption", "printf '$x", r"^printf", r"'[$]x", False),
    ("multiline", "printf 'a\nb", r"(?m)^printf 'a$", None, True),
    ("multiline-exemption-fallback-engine", "printf 'a\nb", r"^printf", r"(?m)(?=')'a$", False),
    ("strict-end", "printf 'a\n", r"^printf 'a\Z", None, False),
    ("strict-end-exemption", "printf 'a\n", r"^printf", r"'a\Z", True),
)


def end_anchor_rows() -> list[dict[str, Any]]:
    rows = []
    disagreements = []
    for key, command, pattern, not_pattern, reading in END_ANCHOR:
        selectors = {"pattern": pattern}
        if not_pattern is not None:
            selectors["not_pattern"] = not_pattern
        row = record(f"end-anchor-{key}", matching.command_patterns_match, command, **selectors)
        print(f"{row['id']}: {row['expect']}")
        if row["expect"] is not reading:
            disagreements.append(row["id"])
        rows.append(row)
    if disagreements:
        raise ValueError(f"CPython disagrees with the stated reading: {disagreements}")
    return rows


# Group spans in UTF-8 bytes; the match ends before a final newline and is unchanged without
# one. The second form needs the fallback engine.
END_ANCHOR_SPANS = (
    ("plain", r"(printf) (sample)$", "printf sample"),
    ("plain-newline", r"(printf) (sample)$", "printf sample\n"),
    ("plain-mid-text", r"(printf) (sample)$", "printf sample\nx"),
    ("fallback", r"(?=printf)(printf) (sample)$", "printf sample"),
    ("fallback-newline", r"(?=printf)(printf) (sample)$", "printf sample\n"),
    ("optional-group", r"(printf)( sample)?$", "printf\n"),
    ("digit-newline", r"(\d+)$", "١\n"),
    ("multiline", r"(?m)(printf) (a)$", "printf a\nb"),
    ("strict-end-newline", r"(a)\Z", "a\n"),
)


def byte_span(subject: str, span: tuple[int, int]) -> list[int] | None:
    start, end = span
    if start < 0:
        return None
    return [len(subject[:start].encode()), len(subject[:end].encode())]


def end_anchor_span_rows() -> list[dict[str, Any]]:
    rows = []
    for key, pattern, subject in END_ANCHOR_SPANS:
        found = re.search(pattern, subject)
        spans = (
            None
            if found is None
            else [byte_span(subject, found.span(group)) for group in range(found.re.groups + 1)]
        )
        rows.append(
            {"id": f"end-anchor-span-{key}", "pattern": pattern, "subject": subject, "spans": spans}
        )
    return rows


def word_set_rows() -> list[dict[str, Any]]:
    """Every code point re's `\\w` matches, as inclusive ranges, with the Unicode version.

    The recorder refuses a recording where `(?i)[\\w]` or `(?i)[^\\W]` differs from `\\w`, or
    `(?i)[\\W]` or `(?i)[^\\w]` from its complement, on any code point, so the one set covers
    the folded classes too.
    """
    word = re.compile(r"\w")
    folded = (
        (re.compile(r"(?i)[\w]"), True),
        (re.compile(r"(?i)[^\W]"), True),
        (re.compile(r"(?i)[\W]"), False),
        (re.compile(r"(?i)[^\w]"), False),
    )
    ranges: list[list[int]] = []
    fold_mismatches = []
    for code in range(0x110000):
        if 0xD800 <= code <= 0xDFFF:
            continue
        char = chr(code)
        is_word = word.fullmatch(char) is not None
        if any(
            (pattern.fullmatch(char) is not None) != (is_word == reads_word)
            for pattern, reads_word in folded
        ):
            fold_mismatches.append(f"U+{code:04X}")
        if not is_word:
            continue
        if ranges and ranges[-1][1] == code - 1:
            ranges[-1][1] = code
        else:
            ranges.append([code, code])
    if fold_mismatches:
        raise ValueError(f"(?i) word classes differ from \\w: {fold_mismatches}")
    return [
        {
            "id": "word-set",
            "unidata_version": unicodedata.unidata_version,
            "folded_classes_equal_word": True,
            "ranges": ranges,
        }
    ]


def main() -> None:
    python = platform.python_version()
    if platform.python_implementation() != "CPython" or python != "3.14.3":
        raise RuntimeError(f"Expected the pinned CPython 3.14.3, got {python}")
    data = {
        "command": command_rows(Path(__file__).resolve().parents[5]),
        "environment": environment_rows(),
        "depth": depth_rows(),
        "fixed_regex": fixed_regex_rows(),
        "end_anchor": end_anchor_rows(),
        "end_anchor_spans": end_anchor_span_rows(),
        "regex_categories": regex_category_rows(),
        "word_set": word_set_rows(),
    }
    destination = Path(__file__).with_name("matching.json")
    sections = [f'  "python": {json.dumps(python)}']
    for section, rows in data.items():
        records = ",\n".join(f"    {json.dumps(row, ensure_ascii=False)}" for row in rows)
        sections.append(f'  "{section}": [\n{records}\n  ]')
    destination.write_text("{\n" + ",\n".join(sections) + "\n}\n", encoding="utf-8")


if __name__ == "__main__":
    main()
