"""A minted attachment id is compared as its placeholder wherever an upload answers it."""

from __future__ import annotations

from typing import Any

from tests.contracts.recorder_v3_minted import (
    attachment_ids_as_placeholders,
    minted_attachment_ids,
)

MINTED = "ca5b5a16-9814-481c-8f80-86b7cb3f0b4b"
PROJECT = "b376f17c-6926-50b7-99f0-1c676c07820d"
UPLOAD = {"request": {"method": "POST", "path": "/api/chat/attachments"}}


def _answer(status: int, body: Any) -> dict[str, Any]:
    return {"status": status, "headers": {"content-type": "application/json"}, "body": body}


def test_only_a_successful_upload_mints_an_attachment_id() -> None:
    found = {
        "upload": minted_attachment_ids(UPLOAD, _answer(200, {"id": MINTED})),
        "refused": minted_attachment_ids(UPLOAD, _answer(415, {"detail": "x"})),
        "other_route": minted_attachment_ids(
            {"request": {"method": "GET", "path": f"/api/chat/attachments/{MINTED}/content"}},
            _answer(200, {"id": MINTED}),
        ),
    }
    assert found == {"upload": [MINTED], "refused": [], "other_route": []}, (
        f"the minted ids are {found}"
    )


def test_the_minted_id_and_its_own_directory_are_written_as_placeholders() -> None:
    answer = {
        "response": _answer(
            200,
            {
                "id": MINTED,
                "project_id": PROJECT,
                "content_url": f"/api/chat/attachments/{MINTED}/content",
            },
        ),
        "captures": [
            {
                "change": "created",
                "path": f"_personal/attachments/{PROJECT}/{MINTED[:2]}/{MINTED}/hello.txt",
            },
            {"change": "created", "path": f"_personal/attachments/{PROJECT}/zz/{MINTED}/x.txt"},
        ],
    }
    written = attachment_ids_as_placeholders(answer, minted=[MINTED])
    expected = {
        "response": _answer(
            200,
            {
                "id": "@attachment:1@",
                "project_id": PROJECT,
                "content_url": "/api/chat/attachments/@attachment:1@/content",
            },
        ),
        "captures": [
            {
                "change": "created",
                "path": f"_personal/attachments/{PROJECT}/@attachment_dir:1@/@attachment:1@/hello.txt",
            },
            {
                "change": "created",
                "path": f"_personal/attachments/{PROJECT}/zz/@attachment:1@/x.txt",
            },
        ],
    }
    assert written == expected, f"the minted id is written as {written}"
