"""Fail-closed worker handoff when the native owner checked bundled content."""

import subprocess
from pathlib import Path

import pytest

from gobby.runner_init import StartRefusal
from gobby.sync.integrity import dirty_bundled_content_refusal
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import should_check_bundled_content
from gobby.worker.ops import OPS
from gobby.worker.phase_ids import InitPhase
from tests.worker.test_worker_protocol import (
    CREDENTIAL,
    FIXED_MESSAGES,
    INVALID_REQUEST_ERROR,
    PHASES,
    envelope,
    fake_create,
    handshake_bytes,
    initialize_bytes,
    send,
)


async def bind_worker(facade: WorkerFacade) -> None:
    assert "result" in await send(facade, handshake_bytes())
    storage = await send(facade, initialize_bytes("storage_and_config"))
    assert storage["result"]["status"] == "ready"


@pytest.mark.parametrize("bundled", [{}, {"sync_bundled": True}], ids=["absent", "true"])
async def test_skipped_content_check_refuses_bundled_worker_sync_without_publish(
    bundled: dict[str, bool],
) -> None:
    content_calls: list[InitPhase] = []

    async def enter_content() -> None:
        content_calls.append(InitPhase.STARTUP_CONTENT)

    facade = WorkerFacade(
        credential=CREDENTIAL,
        ops=OPS,
        create=fake_create({InitPhase.STARTUP_CONTENT: enter_content}),
    )
    await bind_worker(facade)
    skip = await send(
        facade,
        envelope("initialize", {"phase": "content_refusal", "check_bundled_content": False}),
    )
    assert skip.get("result", {}).get("status") == "ready", skip
    assert facade._driver.content_check_skipped

    refused = await send(facade, envelope("initialize", {"phase": "startup_content", **bundled}))
    assert refused.get("error") == INVALID_REQUEST_ERROR, refused
    assert content_calls == []

    accepted = await send(
        facade, envelope("initialize", {"phase": "startup_content", "sync_bundled": False})
    )
    assert accepted["result"]["status"] == "ready"
    assert content_calls == [InitPhase.STARTUP_CONTENT]
    for phase in PHASES[3:]:
        reply = await send(facade, initialize_bytes(phase))
        assert reply["result"]["status"] == "ready"


@pytest.mark.parametrize("body", [None, {"check_bundled_content": True}], ids=["absent", "true"])
async def test_content_refusal_default_still_refuses_dirty_checkout(
    body: dict[str, bool] | None,
) -> None:
    async def refuse_dirty_checkout() -> None:
        raise StartRefusal("synthetic dirty checkout")

    facade = WorkerFacade(
        credential=CREDENTIAL,
        ops=OPS,
        create=fake_create({InitPhase.CONTENT_REFUSAL: refuse_dirty_checkout}),
    )
    await bind_worker(facade)
    reply = await send(facade, envelope("initialize", {"phase": "content_refusal", **(body or {})}))
    assert reply.get("result", {}).get("status") == "refused", reply
    assert reply["result"]["message"] == "synthetic dirty checkout"


async def test_native_content_owner_keeps_worker_boot_unrefused_with_dirty_templates(
    tmp_path: Path,
) -> None:
    git_config = [
        "git",
        "-c",
        "user.name=Gobby Tests",
        "-c",
        "user.email=tests@gobby.local",
        "-c",
        f"core.hooksPath={tmp_path / 'no-hooks'}",
    ]
    subprocess.run([*git_config, "init", "-q"], cwd=tmp_path, check=True, timeout=10)
    subprocess.run(
        [*git_config, "commit", "--allow-empty", "--no-gpg-sign", "-qm", "fixture"],
        cwd=tmp_path,
        check=True,
        timeout=10,
    )
    dirty = tmp_path / "shared" / "workflows" / "pipelines" / "fixture.yaml"
    dirty.parent.mkdir(parents=True)
    dirty.write_text("name: fixture\n", encoding="utf-8")

    async def check_checkout() -> None:
        if should_check_bundled_content() and (
            refusal := dirty_bundled_content_refusal(tmp_path, environ={})
        ):
            raise StartRefusal(refusal)

    def worker() -> WorkerFacade:
        return WorkerFacade(
            credential=CREDENTIAL,
            ops=OPS,
            create=fake_create({InitPhase.CONTENT_REFUSAL: check_checkout}),
        )

    python_owner = worker()
    await bind_worker(python_owner)
    refused = await send(python_owner, initialize_bytes("content_refusal"))
    assert refused["result"]["status"] == "refused", refused
    assert "untracked: shared/workflows/pipelines/fixture.yaml" in refused["result"]["message"]

    native_owner = worker()
    await bind_worker(native_owner)
    content = (
        {"phase": "content_refusal", "check_bundled_content": False},
        {"phase": "startup_content", "sync_bundled": False},
        *({"phase": phase} for phase in PHASES[3:]),
    )
    for body in content:
        ready = await send(native_owner, envelope("initialize", body))
        assert ready["result"]["status"] == "ready", ready


async def test_failed_content_refusal_does_not_record_a_skipped_check() -> None:
    content_calls: list[InitPhase] = []

    async def fail_refusal() -> None:
        raise RuntimeError("synthetic content refusal phase failure")

    async def enter_content() -> None:
        content_calls.append(InitPhase.STARTUP_CONTENT)

    facade = WorkerFacade(
        credential=CREDENTIAL,
        ops=OPS,
        create=fake_create(
            {InitPhase.CONTENT_REFUSAL: fail_refusal, InitPhase.STARTUP_CONTENT: enter_content}
        ),
    )
    await bind_worker(facade)
    failed = await send(
        facade,
        envelope("initialize", {"phase": "content_refusal", "check_bundled_content": False}),
    )
    if "error" in failed:
        # Drain the legacy runner's failing refusal phase before the Red assertion.
        await send(facade, initialize_bytes("content_refusal"))
    assert failed.get("result", {}).get("status") == "failed", failed
    assert failed["result"]["error_type"] == "RuntimeError"
    assert failed["result"]["next_phase"] is None
    assert not facade._driver.content_check_skipped

    later = await send(facade, initialize_bytes("startup_content"))
    assert later.get("error") == {
        "code": "worker_unusable",
        "message": FIXED_MESSAGES["worker_unusable"],
    }
    assert content_calls == []


async def test_content_refusal_rejects_unknown_body_members_without_advancing() -> None:
    facade = WorkerFacade(credential=CREDENTIAL, ops=OPS, create=fake_create())
    await bind_worker(facade)
    refused = await send(
        facade,
        envelope("initialize", {"phase": "content_refusal", "unknown_member": False}),
    )
    assert refused.get("error") == INVALID_REQUEST_ERROR, refused

    for phase in PHASES[1:]:
        accepted = await send(facade, initialize_bytes(phase))
        assert accepted["result"]["status"] == "ready"


@pytest.mark.parametrize("phase", [phase for phase in PHASES if phase != "content_refusal"])
async def test_content_refusal_flag_is_rejected_on_other_phases(phase: str) -> None:
    facade = WorkerFacade(credential=CREDENTIAL, ops=OPS, create=fake_create())
    assert "result" in await send(facade, handshake_bytes())

    reply = await send(
        facade, envelope("initialize", {"phase": phase, "check_bundled_content": False})
    )

    assert reply.get("error") == INVALID_REQUEST_ERROR, reply


@pytest.mark.parametrize("value", [0, "false", None], ids=["zero", "string", "null"])
async def test_content_refusal_flag_must_be_a_strict_boolean(value: object) -> None:
    facade = WorkerFacade(credential=CREDENTIAL, ops=OPS, create=fake_create())
    assert "result" in await send(facade, handshake_bytes())

    reply = await send(
        facade, envelope("initialize", {"phase": "content_refusal", "check_bundled_content": value})
    )

    assert reply.get("error") == INVALID_REQUEST_ERROR, reply
