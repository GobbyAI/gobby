"""The files, hub document and chat attachment corpus: cases, rows, pins, daemons and answers.

Every test reads the committed corpus and first requires the family's cases to exist, so none
passes on an absent corpus. ``CASES`` names every case with its ledger key and the status a
forward and a reverse probe recording of the Python routes answered; a recording that answers
otherwise is recorded as Python answers, and the table changes with it.
"""

from __future__ import annotations

import base64
import json
import uuid
from collections.abc import Mapping
from typing import Any

import pytest

from tests.contracts import corpus_v3, pilot_family, pilot_policy, pilot_scan, rules_corpus
from tests.contracts.recorder_v3_files_seed import FILES_SEED_KIND
from tests.contracts.recorder_v3_seeds import CHECKOUT_PLACEHOLDER, PILOT_NS, case_project_id

FAMILY = "files_hub"
FAMILIES = (FAMILY,)
PREFIX = "files_hub_"
PIN = ("files_hub", "FILES_HUB")
PROJECTS = "HTTP GET /api/files/projects"
TREE = "HTTP GET /api/files/tree"
READ = "HTTP GET /api/files/read"
IMAGE = "HTTP GET /api/files/image"
WRITE = "HTTP POST /api/files/write"
STATUS = "HTTP GET /api/files/git-status"
DIFF = "HTTP GET /api/files/git-diff"
USER_GET = "HTTP GET /api/files/user-md"
USER_PUT = "HTTP PUT /api/files/user-md"
UPLOAD = "HTTP POST /api/chat/attachments"
LIMITS = "HTTP GET /api/chat/attachments/limits"
CONTENT = "HTTP GET /api/chat/attachments/{attachment_id}/content"
DELETE = "HTTP DELETE /api/chat/attachments/{attachment_id}"
ROWS = (
    PROJECTS,
    TREE,
    READ,
    IMAGE,
    WRITE,
    STATUS,
    DIFF,
    USER_GET,
    USER_PUT,
    UPLOAD,
    LIMITS,
    CONTENT,
    DELETE,
)
# The hub document and attachment surfaces a later namespace cutover replaces; each keeps plain,
# unwaived cases of its old path until the commit that turns that path off.
HUB_NAMESPACE_SURFACES = (USER_GET, USER_PUT, UPLOAD, LIMITS, CONTENT, DELETE)
_CASES: dict[str, tuple[str, int]] = {
    "projects_list": (PROJECTS, 200),
    "projects_none": (PROJECTS, 401),
    "tree_root": (TREE, 200),
    "tree_subdirectory": (TREE, 200),
    "tree_dotgit": (TREE, 200),
    "tree_symlink_outside": (TREE, 200),
    "tree_not_directory": (TREE, 400),
    "tree_missing_path": (TREE, 400),
    "tree_traversal": (TREE, 403),
    "tree_absolute_path": (TREE, 403),
    "tree_unknown_project": (TREE, 404),
    "tree_no_checkout": (TREE, 409),
    "tree_dangling_symlink": (TREE, 500),
    "tree_special_names": (TREE, 200),
    "tree_symlink_inside": (TREE, 200),
    "tree_none": (TREE, 401),
    "read_text": (READ, 200),
    "read_json": (READ, 200),
    "read_truncated": (READ, 200),
    "read_max_size_zero": (READ, 200),
    "read_binary_extension": (READ, 200),
    "read_image_extension": (READ, 200),
    "read_dotgit_head": (READ, 200),
    "read_gitignored": (READ, 200),
    "read_max_size_too_large": (READ, 422),
    "read_missing": (READ, 404),
    "read_directory": (READ, 404),
    "read_traversal": (READ, 403),
    "read_symlink_outside": (READ, 403),
    "read_symlink_inside": (READ, 200),
    "read_unknown_project": (READ, 404),
    "read_unreadable": (READ, 500),
    "read_none": (READ, 401),
    "image_svg": (IMAGE, 200),
    "image_png": (IMAGE, 200),
    "image_not_image": (IMAGE, 400),
    "image_missing": (IMAGE, 404),
    "image_traversal": (IMAGE, 403),
    "image_none": (IMAGE, 401),
    "write_new": (WRITE, 200),
    "write_overwrite": (WRITE, 200),
    "write_unicode_size": (WRITE, 200),
    "write_gitignore_allowed": (WRITE, 200),
    "write_dotgit": (WRITE, 403),
    "write_symlink_to_dotgit": (WRITE, 403),
    "write_traversal": (WRITE, 403),
    "write_missing_parent": (WRITE, 404),
    "write_directory_target": (WRITE, 500),
    "write_unknown_project": (WRITE, 404),
    "write_none": (WRITE, 401),
    "git_status_clean": (STATUS, 200),
    "git_status_mixed": (STATUS, 200),
    "git_status_unborn": (STATUS, 503),
    "git_status_unknown_project": (STATUS, 404),
    "git_status_none": (STATUS, 401),
    "git_diff_modified": (DIFF, 200),
    "git_diff_untracked": (DIFF, 200),
    "git_diff_missing_path": (DIFF, 200),
    "git_diff_option_like_path": (DIFF, 200),
    "git_diff_traversal": (DIFF, 403),
    "git_diff_unborn": (DIFF, 503),
    "git_diff_none": (DIFF, 401),
    "user_get_missing": (USER_GET, 200),
    "user_get_present_stripped": (USER_GET, 200),
    "user_get_invalid_utf8": (USER_GET, 500),
    "user_get_none": (USER_GET, 401),
    "user_put_roundtrip": (USER_PUT, 200),
    "user_put_empty_clears": (USER_PUT, 200),
    "user_put_extra_keys": (USER_PUT, 200),
    "user_put_not_object": (USER_PUT, 400),
    "user_put_content_not_string": (USER_PUT, 400),
    "user_put_not_json": (USER_PUT, 400),
    "user_put_over_decoded_ceiling": (USER_PUT, 413),
    "user_put_none": (USER_PUT, 401),
    "attachments_limits_default": (LIMITS, 200),
    "attachments_limits_configured": (LIMITS, 200),
    "attachments_limits_none": (LIMITS, 401),
    "upload_text": (UPLOAD, 200),
    "upload_png": (UPLOAD, 200),
    "upload_traversal_filename": (UPLOAD, 200),
    "upload_nul_bytes_declared_png": (UPLOAD, 200),
    "upload_mismatched_mime": (UPLOAD, 415),
    "upload_invalid_utf8_text": (UPLOAD, 415),
    "upload_late_invalid_utf8": (UPLOAD, 415),
    "upload_no_file_field": (UPLOAD, 400),
    "upload_file_as_text_field": (UPLOAD, 400),
    "upload_unknown_project": (UPLOAD, 400),
    "upload_over_limit": (UPLOAD, 413),
    "upload_none": (UPLOAD, 401),
    "content_text_attachment": (CONTENT, 200),
    "content_png_inline": (CONTENT, 200),
    "content_unpublished": (CONTENT, 404),
    "content_missing_bytes": (CONTENT, 404),
    "content_symlink_at_locator": (CONTENT, 409),
    "content_stored_host_path": (CONTENT, 200),
    "content_uuid_hyphenless": (CONTENT, 200),
    "content_uuid_braced": (CONTENT, 200),
    "content_uuid_urn": (CONTENT, 500),
    "content_unknown": (CONTENT, 404),
    "content_invalid_id": (CONTENT, 404),
    "content_none": (CONTENT, 401),
    "delete_unbound": (DELETE, 200),
    "delete_missing_bytes": (DELETE, 200),
    "delete_bound": (DELETE, 409),
    "delete_unknown": (DELETE, 404),
    "delete_invalid_id": (DELETE, 404),
    "delete_none": (DELETE, 401),
}
CASES = {f"{PREFIX}{name}": expected for name, expected in _CASES.items()}
# Cases that list every project or read and write the one files-home USER.md.
OWN_DAEMON = tuple(
    f"{PREFIX}{name}"
    for name in (
        "projects_list",
        "user_get_missing",
        "user_get_present_stripped",
        "user_get_invalid_utf8",
        "user_put_roundtrip",
        "user_put_empty_clears",
        "user_put_extra_keys",
    )
)
# Cases on the daemon whose attachment limit is configured small.
SMALL_LIMIT = ("files_hub_attachments_limits_configured", "files_hub_upload_over_limit")
GROUPS = {
    "small_limit": {
        "config": {
            "chat.attachment_max_file_bytes": 16,
            "chat.attachment_max_total_bytes_per_message": 320,
        }
    }
}
HISTORIES = ["files", "unborn"]
# Each successful upload with the stored filename it answers.
UPLOADS = {
    f"{PREFIX}upload_text": "hello.txt",
    f"{PREFIX}upload_png": "pixel.png",
    f"{PREFIX}upload_traversal_filename": "_.._etc_passwd.txt",
    f"{PREFIX}upload_nul_bytes_declared_png": "blob.png",
}
# An upload's minted id is compared as its placeholder, never masked.
MINTED = "@attachment:1@"
MINTED_DIRECTORY = "@attachment_dir:1@"
# A file response's etag hashes the file's mtime, which differs in every run.
ETAG_MASK = ["/response/headers/etag"]
FILE_RESPONSES = (
    "files_hub_image_svg",
    "files_hub_image_png",
    "files_hub_content_text_attachment",
    "files_hub_content_png_inline",
    "files_hub_content_stored_host_path",
    "files_hub_content_uuid_hyphenless",
    "files_hub_content_uuid_braced",
)
# Untracked names git quotes in its file listing, and the plain name listed beside them.
QUOTED_NAMES = ("line\nbreak.txt", "tab\there.txt", 'quote".txt', "back\\slash.txt", "café.txt")
PLAIN_NAME = "plain.txt"
LIST_MASK = [
    "/response/body/0/created_at",
    "/response/body/0/updated_at",
    "/response/body/2/created_at",
    "/response/body/2/updated_at",
    "/response/body/2/last_activity_at",
]
PNG = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"
TRAVERSAL = {"detail": "Path traversal not allowed"}
# Every request whose path resolves outside the checkout, a symlink's target included.
TRAVERSALS = tuple(
    f"{PREFIX}{name}"
    for name in (
        "tree_traversal",
        "tree_absolute_path",
        "read_traversal",
        "read_symlink_outside",
        "image_traversal",
        "write_traversal",
        "git_diff_traversal",
    )
)
DOTGIT = {"detail": "Cannot write to .git directory"}
ACTIVATION_ROUTES = ("/api/admin/restart", "/api/admin/shutdown")


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(*FAMILIES)
    assert cases, "the files_hub corpus has no recorded case"
    return cases


def _by_name() -> dict[str, dict[str, Any]]:
    return {str(case["name"]): case for case in _cases()}


def _pointer(document: Any, pointer: str) -> Any:
    node = document
    for part in pointer.strip("/").split("/"):
        if isinstance(node, Mapping) and part in node:
            node = node[part]
        elif isinstance(node, list) and part.isdigit() and int(part) < len(node):
            node = node[int(part)]
        else:
            return None
    return node


def _body(by_name: Mapping[str, Any], name: str) -> Any:
    return _pointer(by_name.get(f"{PREFIX}{name}"), "/response/body")


def _files_written(case: Mapping[str, Any] | None) -> list[tuple[str, str]]:
    return [
        (str(item.get("change")), str(item.get("path")))
        for effect in (case or {}).get("side_effects", [])
        if effect.get("channel") == "files_home_write"
        for item in effect.get("recorded", [])
    ]


def _rows(case: Mapping[str, Any] | None, part: str) -> list[Mapping[str, Any]]:
    return [
        row
        for table, row in pilot_family.recorded_rows(case or {}, part)
        if table == "chat_attachments"
    ]


def _attachment_locator(name: str, filename: str) -> str:
    ident = str(uuid.uuid5(PILOT_NS, f"{name}/attachment"))
    return f"_personal/attachments/{case_project_id(name)}/{ident[:2]}/{ident}/{filename}"


def test_files_hub_family_in_manifest() -> None:
    cases = _cases()
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest declares the files_hub family as {declared}, not a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "files_hub is not a shared family"
    wrong = [case["name"] for case in cases if not str(case["name"]).startswith(PREFIX)]
    assert not wrong, f"files_hub cases outside the family prefix: {wrong}"
    found = (
        sorted(pilot_family.startup(FAMILY).get("git_histories", {})),
        manifest.get("groups", {}).get(FAMILY),
    )
    assert found == (HISTORIES, GROUPS), f"files_hub declares (histories, groups) {found}"


def test_every_named_files_hub_case_is_recorded() -> None:
    recorded = set(_by_name())
    missing = sorted(set(CASES) - recorded)
    extra = sorted(recorded - set(CASES))
    assert not missing, f"named files_hub cases with no recording: {missing}"
    assert not extra, f"recorded files_hub cases this table does not name: {extra}"


def test_files_hub_cases_carry_their_row_and_status() -> None:
    by_name = _by_name()
    wrong = [
        f"{name}: {case.get('ledger_key')} {pilot_family.http_status(case)}"
        for name, case in by_name.items()
        if name in CASES and (case.get("ledger_key"), pilot_family.http_status(case)) != CASES[name]
    ]
    assert not wrong, f"files_hub cases off their ledger row or expected status: {wrong}"


def test_every_files_hub_ledger_row_has_success_and_refusal() -> None:
    cases = _cases()
    ledger = set(pilot_family.ledger_keys())
    assert set(ROWS) <= ledger, f"files_hub rows absent from the ledger: {set(ROWS) - ledger}"
    missing: list[str] = []
    for row in ROWS:
        matching = [case for case in cases if case.get("ledger_key") == row]
        if not any(pilot_family.succeeded(case) for case in matching):
            missing.append(f"{row}: no success")
        if not any(not pilot_family.succeeded(case) for case in matching):
            missing.append(f"{row}: no refusal")
    assert not missing, f"files_hub ledger rows short of their cases: {missing}"


def test_files_hub_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, "the files_hub pin module is absent"
    assert sorted(pinned) == sorted(files), "the files_hub pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "files_hub is not in the full pin"


def test_shared_state_cases_run_on_their_own_daemon_or_group() -> None:
    by_name = _by_name()
    found = (
        sorted(name for name, case in by_name.items() if case.get("daemon") == "own"),
        sorted(name for name, case in by_name.items() if case.get("group") == "small_limit"),
        sorted(
            name for name, case in by_name.items() if case.get("group") not in (None, "small_limit")
        ),
    )
    assert found == (sorted(OWN_DAEMON), sorted(SMALL_LIMIT), []), (
        f"files_hub cases on (their own daemon, the small-limit group, another group) {found}"
    )


def test_hub_namespace_surfaces_keep_plain_cases_of_their_old_paths() -> None:
    by_name = _by_name()
    waived = sorted(
        name for name, case in by_name.items() if "waiver" in case or "native_response" in case
    )
    surfaces: dict[str, list[str]] = {}
    for name, case in by_name.items():
        request = case.get("request") or {}
        key = case.get("ledger_key")
        if key in HUB_NAMESPACE_SURFACES and pilot_family.succeeded(case):
            template = str(key).split(" ", 2)[2]
            if pilot_policy.route_matches(template, str(request.get("path"))):
                surfaces.setdefault(str(key), []).append(name)
    uncovered = sorted(set(HUB_NAMESPACE_SURFACES) - set(surfaces))
    assert (waived, uncovered) == ([], []), (
        f"hub namespace surfaces (waived cases, surfaces with no plain success) {waived, uncovered}"
    )


def test_masks_cover_only_run_dependent_values() -> None:
    by_name = _by_name()
    expected = {
        **dict.fromkeys(FILE_RESPONSES, ETAG_MASK),
        "files_hub_projects_list": LIST_MASK,
    }
    found = {name: list(case.get("mask", [])) for name, case in by_name.items() if case.get("mask")}
    assert found == expected, f"files_hub masks {found}"


def test_uploads_answer_and_write_the_minted_id_at_the_project_locator() -> None:
    by_name = _by_name()
    found: dict[str, Any] = {}
    for name in UPLOADS:
        case = by_name.get(name)
        body = _pointer(case, "/response/body") or {}
        found[name] = (
            body.get("id"),
            body.get("content_url"),
            body.get("project_id"),
            _files_written(case),
            [(row.get("project_id"), row.get("published")) for row in _rows(case, "added")],
        )
    expected = {
        name: (
            MINTED,
            f"/api/chat/attachments/{MINTED}/content",
            case_project_id(name),
            [
                (
                    "created",
                    f"_personal/attachments/{case_project_id(name)}/{MINTED_DIRECTORY}/{MINTED}/"
                    f"{filename}",
                )
            ],
            [(case_project_id(name), True)],
        )
        for name, filename in UPLOADS.items()
    }
    refused = sorted(
        name
        for name, case in by_name.items()
        if case.get("ledger_key") == UPLOAD
        and not pilot_family.succeeded(case)
        and (_files_written(case) or _rows(case, "added"))
    )
    assert (found, refused) == (expected, []), (
        f"uploads record (id, url, project, files, rows) {found}; refused uploads that wrote "
        f"{refused}"
    )


UPLOAD_PREFIX = f"{PREFIX}upload_"
UPLOAD_CASE_COUNT = 12
FIELD_PART_KEYS = frozenset({"name", "value"})
FILE_PART_KEYS = frozenset({"name", "filename", "content_type", "content_base64"})


def test_upload_cases_and_templates_send_only_field_and_file_parts() -> None:
    recorded = {name: case for name, case in _by_name().items() if name.startswith(UPLOAD_PREFIX)}
    templates = {
        path.stem: json.loads(path.read_text())
        for path in sorted((pilot_family.V3_DIR / "templates").glob(f"{UPLOAD_PREFIX}*.json"))
    }
    found = (len(recorded), sorted(templates))
    assert found == (UPLOAD_CASE_COUNT, sorted(recorded)), (
        f"upload (recorded count, templates) {found}"
    )
    off_shape = {
        f"{source} {name}": [
            sorted(part)
            for part in case["request"].get("multipart", [])
            if frozenset(part) not in (FIELD_PART_KEYS, FILE_PART_KEYS)
        ]
        for source, cases in (("case", recorded), ("template", templates))
        for name, case in cases.items()
    }
    unshaped = {name: keys for name, keys in off_shape.items() if keys}
    assert unshaped == {}, f"upload parts off the field and file shapes: {unshaped}"


def test_the_loader_checks_every_upload_case_with_the_shared_multipart_check(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    checked: dict[str, Mapping[str, Any]] = {}

    def record_check(request: Mapping[str, Any], label: str) -> None:
        checked[label] = request

    monkeypatch.setattr(corpus_v3, "check_multipart", record_check, raising=False)
    loaded = corpus_v3.load_cases(pilot_family.V3_DIR)
    uploads = {
        f"{case['name']}.json": case["request"]
        for case in loaded
        if str(case["name"]).startswith(UPLOAD_PREFIX)
    }
    unchecked = sorted(
        file_name for file_name, request in uploads.items() if checked.get(file_name) != request
    )
    found = (len(uploads), unchecked)
    assert found == (UPLOAD_CASE_COUNT, []), (
        f"upload (loaded count, files the loader did not check with check_multipart) {found}"
    )


def test_attachment_content_answers_its_bytes_and_disposition() -> None:
    by_name = _by_name()
    found = {
        name: (
            _pointer(by_name.get(f"{PREFIX}{name}"), "/response/headers/content-disposition"),
            _body(by_name, name),
        )
        for name in ("content_png_inline", "content_text_attachment")
    }
    expected = {
        "content_png_inline": (
            'inline; filename="pixel.png"',
            {"base64": base64.b64encode(PNG).decode()},
        ),
        "content_text_attachment": ('attachment; filename="notes.txt"', "attachment text\n"),
    }
    assert found == expected, f"attachment content answers (disposition, body) {found}"
    symlinked = _body(by_name, "content_symlink_at_locator")
    assert symlinked == {"detail": "Attachment storage unavailable"}, (
        f"a symlink at the locator answers {symlinked}"
    )


def test_attachment_content_reads_the_locator_under_any_parsed_id_spelling() -> None:
    by_name = _by_name()
    names = (
        "content_stored_host_path",
        "content_uuid_hyphenless",
        "content_uuid_braced",
        "content_uuid_urn",
        "upload_late_invalid_utf8",
    )
    found = {name: _body(by_name, name) for name in names}
    expected = {
        "content_stored_host_path": "locator bytes\n",
        "content_uuid_hyphenless": "hyphenless\n",
        "content_uuid_braced": "braced\n",
        "content_uuid_urn": {
            "status": "error",
            "message": "Internal server error",
            "error_logged": True,
        },
        "upload_late_invalid_utf8": {"detail": "Uploaded file 'late.txt' is not valid UTF-8 text"},
    }
    assert found == expected, f"attachment id spellings, stored path and late UTF-8 {found}"


def test_delete_removes_an_unbound_row_and_its_bytes_only() -> None:
    by_name = _by_name()
    unbound = by_name.get("files_hub_delete_unbound")
    found = {
        "unbound": (
            _files_written(unbound),
            [row.get("project_id") for row in _rows(unbound, "removed")],
        ),
        "missing_bytes": (
            _files_written(by_name.get("files_hub_delete_missing_bytes")),
            len(_rows(by_name.get("files_hub_delete_missing_bytes"), "removed")),
        ),
        "bound": (
            _files_written(by_name.get("files_hub_delete_bound")),
            pilot_family.has_recorded_delta(by_name.get("files_hub_delete_bound") or {}),
        ),
    }
    expected = {
        "unbound": (
            [("removed", _attachment_locator("files_hub_delete_unbound", "notes.txt"))],
            [case_project_id("files_hub_delete_unbound")],
        ),
        "missing_bytes": ([], 1),
        "bound": ([], False),
    }
    assert found == expected, f"attachment deletes record {found}"


def test_user_md_reads_strip_and_writes_echo_what_they_store() -> None:
    by_name = _by_name()
    found = {
        "missing": _body(by_name, "user_get_missing"),
        "present": _body(by_name, "user_get_present_stripped"),
        "roundtrip": (
            _body(by_name, "user_put_roundtrip"),
            _files_written(by_name.get("files_hub_user_put_roundtrip")),
        ),
        "cleared": (
            _body(by_name, "user_put_empty_clears"),
            _files_written(by_name.get("files_hub_user_put_empty_clears")),
        ),
    }
    expected = {
        "missing": {"content": ""},
        "present": {"content": "Synthetic profile."},
        "roundtrip": ({"content": "  Synthetic profile.\n"}, [("created", "USER.md")]),
        "cleared": ({"content": ""}, [("modified", "USER.md")]),
    }
    assert found == expected, f"USER.md answers {found}"
    wrote = sorted(
        name
        for name, case in by_name.items()
        if case.get("ledger_key") == USER_PUT
        and not pilot_family.succeeded(case)
        and _files_written(case)
    )
    assert not wrote, f"refused USER.md writes that changed the file: {wrote}"


def test_checkout_confinement_and_error_details() -> None:
    by_name = _by_name()
    found = {
        "traversal": {name: _pointer(by_name.get(name), "/response/body") for name in TRAVERSALS},
        "dotgit": [_body(by_name, name) for name in ("write_dotgit", "write_symlink_to_dotgit")],
        "head": (_body(by_name, "read_dotgit_head") or {}).get("content"),
        "unreadable": _body(by_name, "read_unreadable"),
        "directory": _body(by_name, "write_directory_target"),
    }
    expected = {
        "traversal": dict.fromkeys(TRAVERSALS, TRAVERSAL),
        "dotgit": [DOTGIT, DOTGIT],
        "head": "ref: refs/heads/trunk\n",
        "unreadable": {
            "detail": f"Failed to read file: [Errno 13] Permission denied: "
            f"'{CHECKOUT_PLACEHOLDER}/locked.txt'"
        },
        "directory": {
            "detail": f"Failed to write file: [Errno 21] Is a directory: '{CHECKOUT_PLACEHOLDER}/src'"
        },
    }
    assert found == expected, f"checkout confinement answers {found}"


def test_tree_hides_quoted_names_and_follows_links_inside_the_checkout() -> None:
    by_name = _by_name()
    special = [entry.get("name") for entry in _body(by_name, "tree_special_names") or []]
    linked = {
        entry.get("name"): entry.get("size")
        for entry in _body(by_name, "tree_symlink_inside") or []
    }
    found = (
        PLAIN_NAME in special,
        [name for name in QUOTED_NAMES if name in special],
        linked.get("inside-link.txt"),
        (_body(by_name, "read_symlink_inside") or {}).get("content"),
    )
    expected: tuple[bool, list[str], int, str] = (True, [], 14, "Files corpus.\n")
    assert found == expected, (
        f"tree (plain listed, quoted names listed, link size) and linked read {found}"
    )


def test_git_status_codes_and_unborn_refusals() -> None:
    by_name = _by_name()
    found = (
        _body(by_name, "git_status_mixed"),
        _body(by_name, "git_status_unborn"),
        _body(by_name, "git_diff_unborn"),
    )
    expected = (
        {"branch": "trunk", "files": {"README.md": "M", "fresh.txt": "??", "src/extra.py": "??"}},
        {"detail": "Git status is unavailable"},
        {"detail": "Git diff is unavailable"},
    )
    assert found == expected, f"git status and the unborn refusals answer {found}"


def test_files_seed_steps_name_their_root() -> None:
    by_name = _by_name()
    steps = [
        (name, step[FILES_SEED_KIND])
        for name, case in by_name.items()
        for step in case.get("seed", [])
        if isinstance(step, Mapping) and FILES_SEED_KIND in step
    ]
    wrong = [name for name, step in steps if step.get("root") not in ("files_home", "checkout")]
    assert steps and not wrong, f"files seed steps ({len(steps)}) with an unknown root: {wrong}"


def test_files_hub_cases_pass_pilot_lint() -> None:
    cases = _cases()
    policy = pilot_policy.load_policy()
    problems = {
        str(case["name"]): found
        for case in cases
        if (found := pilot_scan.lint_pilot_case(case, policy=policy))
    }
    assert not problems, f"files_hub cases break the pilot lint: {problems}"


def test_files_hub_cases_pass_send_policy() -> None:
    cases = _cases()
    policy = pilot_policy.load_policy()
    families = pilot_policy.load_family_policies(policy=policy)
    assert FAMILY in families, "the files_hub family policy file is absent"
    named = json.dumps(families[FAMILY])
    assert not any(route in named for route in ACTIVATION_ROUTES), (
        "the files_hub family policy names an activation route"
    )
    effective = pilot_policy.effective_policy(policy, families)
    routes = [pair for pairs in effective.get("routes", {}).values() for pair in pairs]
    refused = [
        f"{case['name']}: {method} {path}"
        for case in cases
        for method, path in [(str(case["request"].get("method")), str(case["request"].get("path")))]
        if not any(
            pair.get("method") == method and pilot_policy.route_matches(pair["route"], path)
            for pair in routes
        )
    ]
    assert not refused, f"files_hub requests the send policy refuses: {refused}"


def test_files_hub_bundled_name_scan() -> None:
    cases = _cases()
    names = sorted(pilot_family.bundled_definition_names())
    assert names, "no bundled definition name was found"
    by_file = {f"{case['name']}.json": case for case in cases}
    texts = [
        (
            path.name,
            pilot_family.name_scan_text(by_file[path.name])
            if path.parent == pilot_family.V3_DIR and path.name in by_file
            else path.read_text(),
        )
        for path in pilot_family.family_files(cases, FAMILIES)
    ]
    findings = rules_corpus.find_bundled_name_mentions_in_texts(texts, names)
    assert not findings, f"files_hub files name bundled definitions: {findings}"


def test_sentinel_files_hub_family_holds_no_server_minted_value() -> None:
    cases = _cases()
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, FAMILIES))
    assert not hits, f"files_hub files hold refused shapes: {hits}"
