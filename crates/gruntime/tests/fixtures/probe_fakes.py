"""Fake Codex program and HTTP endpoint for the generation-endpoint probe corpus.

Python's probe chains (``tests/ai/test_endpoint_probe_corpus.py``) and the native client
(``crates/gruntime/tests/endpoint_probe.rs``) run against this one program, so equal logs
mean equal requests. It uses the standard library only and listens on 127.0.0.1 only.

``probe_fakes.py codex <case dir> <argv...>`` is one ``codex`` process. Both suites write a
shim named ``codex`` that execs this with an absolute interpreter path, so the process the
client starts is this one and ``PATH`` can be reduced to the shim's directory.

``probe_fakes.py serve <case dir>`` is the HTTP endpoint. It writes its port to
``<case dir>/port``. With ``"tls": true`` in the scenario it serves HTTPS with a certificate
for 127.0.0.1 that a CA made at its start signs. The CA is ``<case dir>/ca.pem``, again
``<case dir>/certs/<subject hash>.0``, where OpenSSL's directory lookup finds it, and
``<case dir>/unhashed/ca.pem``, under a name that lookup skips. More directories test that
lookup, with OTHER the subject hash with every bit flipped and BAD a PEM block that holds no
certificate:

- ``empty/``, with no file;
- ``misnamed/<OTHER>.0``, the CA under another hash;
- ``mixed/<subject hash>.0``, the CA, beside ``mixed/<OTHER>.0``, BAD;
- ``second_index/<subject hash>.1``, the CA with no ``.0`` before it;
- ``bad_first/<subject hash>.0``, BAD, before ``bad_first/<subject hash>.1``, the CA.

More certificates carry the CA's subject and key, so they verify the server's certificate
and share its subject hash, but each lacks what strict OpenSSL wants of an issuer:
``not_ca`` says ``CA:FALSE``, ``no_constraints`` has no basic constraints,
``constraints_not_critical`` says ``CA:TRUE`` without marking it critical,
``no_key_usage`` has no key usage and ``no_cert_sign`` a key usage without
``keyCertSign``. Each is ``<case dir>/<name>.pem`` and
``<case dir>/<name>/<subject hash>.0``.

They are written before the port.

``<case dir>/scenario.json`` scripts both. The n-th ``codex`` process takes entry n of
``codex`` and the n-th HTTP request takes entry n of ``http``. A ``codex`` entry with
``term_delay`` (seconds) waits that long after ``SIGTERM`` before it exits:

- ``{"mode": "exec"}`` with optional ``delay`` (seconds), ``stdout``, ``stderr``, ``exit``,
  ``last_message`` and ``descendant`` (start a second process in the group that sleeps too
  and keeps the default action of ``SIGTERM``);
- ``{"mode": "app-server", "steps": [...]}``. A step names the ``method`` it expects next,
  with optional ``stderr``, ``delay``, ``before`` (lines to send first), ``requests``
  (server requests to send first, each answered before the step goes on), ``exit`` (exit
  without answering), ``result`` or ``error``, ``after`` (lines to send after the answer)
  and ``exit_after``. A line is a JSON object, or a string that is written as it stands;
- an HTTP entry with optional ``delay``, ``drop`` (close without an answer), ``status``,
  ``headers`` and a ``json`` or ``text`` body.

In scripted text ``{color}`` becomes the colour of the probe image in the request being
answered, or ``none`` without a valid one, and ``{other_color}`` another probe colour.

``<case dir>/log.jsonl`` gets one line per ``codex`` process, JSON-RPC line and HTTP
request. It holds no path, port or pid: ``--output-last-message`` is reduced to its file
name, ``CODEX_HOME`` is relative to ``<case dir>/home``, and a probe image becomes
``<probe image as FORM>``, or ``<invalid image as FORM>`` when it is not a 64x64 8-bit RGB PNG
of one probe colour whose rows use filter 0. FORM is how the client sent it: ``data URL``,
``base64`` or ``file``. Pids go to ``<case dir>/pids``, the pid of each ``codex`` process
the client started also to ``<case dir>/codex-pids``, and colours to ``<case dir>/colors``.

A request that comes through a proxy has its whole URL as ``path``, so the log shows whether
the client used the proxy that its environment names.
"""

from __future__ import annotations

import base64
import json
import os
import shutil
import signal
import ssl
import struct
import subprocess
import sys
import time
import zlib
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from typing import Any

COLORS = {b"\xff\x00\x00": "red", b"\x00\xff\x00": "green", b"\x00\x00\xff": "blue"}
OTHER_COLOR = {"red": "green", "green": "blue", "blue": "red"}
_PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
_DATA_URL = "data:image/png;base64,"
_SIZE = 64
# An absolute path: the fakes run with the case's reduced PATH.
_OPENSSL = "/usr/bin/openssl"
# A named curve: Python's default context refuses keys with explicit curve parameters.
_EC_KEY = (
    "-newkey",
    "ec",
    "-pkeyopt",
    "ec_paramgen_curve:prime256v1",
    "-pkeyopt",
    "ec_param_enc:named_curve",
    "-nodes",
)
# A PEM block whose content is no certificate ("not a certificate" in base64).
_BAD_PEM = "-----BEGIN CERTIFICATE-----\nbm90IGEgY2VydGlmaWNhdGU=\n-----END CERTIFICATE-----\n"


def _append(path: Path, line: str) -> None:
    # One write to an append-only descriptor, so a kill leaves whole lines.
    descriptor = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
    try:
        os.write(descriptor, f"{line}\n".encode())
    finally:
        os.close(descriptor)


def _log(case: Path, entry: dict[str, Any]) -> None:
    _append(case / "log.jsonl", json.dumps(entry))


def _claim(case: Path, kind: str) -> dict[str, Any] | None:
    """Return this process's or request's scenario entry, or None past the last one."""
    entries = json.loads((case / "scenario.json").read_text(encoding="utf-8"))[kind]
    index = 0
    while True:
        try:
            (case / f"{kind}-{index}").touch(exist_ok=False)
            break
        except FileExistsError:
            index += 1
    entry: dict[str, Any] | None = entries[index] if index < len(entries) else None
    return entry


def _png_color(data: bytes) -> str | None:
    """Return the probe colour of a 64x64 8-bit RGB PNG of one colour, else None."""
    if not data.startswith(_PNG_SIGNATURE):
        return None
    chunks: list[tuple[bytes, bytes]] = []
    offset = len(_PNG_SIGNATURE)
    while offset < len(data):
        if offset + 12 > len(data):
            return None
        (length,) = struct.unpack_from(">I", data, offset)
        kind = data[offset + 4 : offset + 8]
        payload = data[offset + 8 : offset + 8 + length]
        checksum = data[offset + 8 + length : offset + 12 + length]
        if checksum != struct.pack(">I", zlib.crc32(kind + payload)):
            return None
        chunks.append((kind, payload))
        offset += 12 + length
    header = struct.pack(">IIBBBBB", _SIZE, _SIZE, 8, 2, 0, 0, 0)
    if not chunks or chunks[0] != (b"IHDR", header) or chunks[-1] != (b"IEND", b""):
        return None
    try:
        rows = zlib.decompress(b"".join(payload for kind, payload in chunks if kind == b"IDAT"))
    except zlib.error:
        return None
    for rgb, name in COLORS.items():
        if rows == (b"\x00" + rgb * _SIZE) * _SIZE:
            return name
    return None


def _image(text: str) -> tuple[str, bytes] | None:
    """Return the form and bytes of a string that carries a PNG, or None for any other string."""
    if text.startswith(_DATA_URL):
        form, encoded = "data URL", text[len(_DATA_URL) :]
    elif text.startswith("iVBORw0KGgo"):
        form, encoded = "base64", text
    elif text.startswith("/") and text.endswith(".png"):
        form, encoded = "file", ""
    else:
        return None
    try:
        data = (
            Path(text).read_bytes() if form == "file" else base64.b64decode(encoded, validate=True)
        )
    except (OSError, ValueError):
        data = b""
    return form, data


def _shown(value: Any, colors: list[str]) -> Any:
    """Return ``value`` with its images named, adding each valid image's colour to ``colors``."""
    if isinstance(value, dict):
        return {key: _shown(item, colors) for key, item in value.items()}
    if isinstance(value, list):
        return [_shown(item, colors) for item in value]
    image = _image(value) if isinstance(value, str) else None
    if image is None:
        return value
    form, data = image
    color = _png_color(data)
    if color is None:
        return f"<invalid image as {form}>"
    colors.append(color)
    return f"<probe image as {form}>"


def _filled(value: Any, color: str) -> Any:
    if isinstance(value, dict):
        return {key: _filled(item, color) for key, item in value.items()}
    if isinstance(value, list):
        return [_filled(item, color) for item in value]
    if isinstance(value, str):
        other = OTHER_COLOR.get(color, "none")
        return value.replace("{color}", color).replace("{other_color}", other)
    return value


def _seen_color(case: Path, colors: list[str]) -> str:
    for color in colors:
        _append(case / "colors", color)
    return colors[-1] if colors else "none"


def _codex_home(case: Path) -> str | None:
    value = os.environ.get("CODEX_HOME")
    if value is None:
        return None
    if not os.path.isdir(value):
        return "<missing directory>"
    return os.path.relpath(os.path.realpath(value), os.path.realpath(case / "home"))


def _stop_late(delay: float) -> None:
    """Exit ``delay`` seconds after ``SIGTERM``, as a process busy with its shutdown does."""

    def stop(_signal: int, _frame: Any) -> None:
        time.sleep(delay)
        os._exit(0)

    signal.signal(signal.SIGTERM, stop)


def _codex(case: Path, argv: list[str]) -> int:
    _append(case / "pids", str(os.getpid()))
    _append(case / "codex-pids", str(os.getpid()))
    entry = _claim(case, "codex")
    if entry is not None and "term_delay" in entry:
        _stop_late(entry["term_delay"])
    mode = "app-server" if "app-server" in argv else "exec"
    started: dict[str, Any] = {
        "codex": list(argv),
        "env": {
            "CODEX_HOME": _codex_home(case),
            "GOBBY_AGENT_API_TOKEN set": "GOBBY_AGENT_API_TOKEN" in os.environ,
            "GOBBY_CODEX_ENDPOINT_API_KEY": os.environ.get("GOBBY_CODEX_ENDPOINT_API_KEY"),
            "GOBBY_HOOKS_DISABLED": os.environ.get("GOBBY_HOOKS_DISABLED"),
            # From the case's base environment, which a child inherits.
            "GOBBY_PROBE_INHERITED": os.environ.get("GOBBY_PROBE_INHERITED"),
            # Set by cargo in the native test's own process and absent from the case's
            # base environment, so a child that inherits the process environment shows it.
            "CARGO_MANIFEST_DIR set": "CARGO_MANIFEST_DIR" in os.environ,
        },
    }
    if entry is None or entry["mode"] != mode:
        _log(case, {**started, "unscripted": mode})
        return 97
    if mode == "app-server":
        _log(case, started)
        return _app_server(case, entry["steps"])
    return _exec(case, started, entry)


def _exec(case: Path, started: dict[str, Any], entry: dict[str, Any]) -> int:
    argv = started["codex"]
    output: Path | None = None
    if "--output-last-message" in argv[:-1]:
        index = argv.index("--output-last-message") + 1
        output = Path(argv[index])
        argv[index] = output.name
    started["stdin"] = sys.stdin.buffer.read().decode()
    started["leads its process group"] = os.getpgrp() == os.getpid()
    started["last message in empty working directory"] = (
        output is not None
        and os.path.realpath(output.parent) == os.path.realpath(os.getcwd())
        and not os.listdir()
    )
    _log(case, started)
    if entry.get("descendant") and os.fork() == 0:
        signal.signal(signal.SIGTERM, signal.SIG_DFL)
        _append(case / "pids", str(os.getpid()))
        time.sleep(entry["delay"])
        os._exit(0)
    time.sleep(entry.get("delay", 0))
    if "last_message" in entry and output is not None:
        output.write_text(entry["last_message"], encoding="utf-8")
    sys.stdout.write(entry.get("stdout", ""))
    sys.stderr.write(entry.get("stderr", ""))
    return int(entry.get("exit", 0))


def _write_lines(lines: list[Any], color: str) -> None:
    for line in lines:
        filled = _filled(line, color)
        text = filled if isinstance(filled, str) else json.dumps(filled)
        sys.stdout.write(f"{text}\n")
    sys.stdout.flush()


def _app_server(case: Path, steps: list[dict[str, Any]]) -> int:
    remaining = list(steps)
    while line := sys.stdin.readline():
        colors: list[str] = []
        message = _shown(json.loads(line), colors)
        step = remaining.pop(0) if remaining else None
        if step is None or message.get("method") != step["method"]:
            _log(case, {"rpc": message, "unscripted": step["method"] if step else "nothing"})
            return 96
        _log(case, {"rpc": message})
        color = _seen_color(case, colors)
        sys.stderr.write(step.get("stderr", ""))
        sys.stderr.flush()
        time.sleep(step.get("delay", 0))
        _write_lines(step.get("before", []), color)
        for request in step.get("requests", []):
            _write_lines([{"jsonrpc": "2.0", **request}], color)
            # The client has no other message to send before this reply.
            _log(case, {"rpc": json.loads(sys.stdin.readline())})
        if "exit" in step:
            return int(step["exit"])
        for member in ("result", "error"):
            if member in step:
                answer = {"jsonrpc": "2.0", "id": message["id"], member: step[member]}
                _write_lines([answer], color)
        _write_lines(step.get("after", []), color)
        if "exit_after" in step:
            return int(step["exit_after"])
    return 0


class _Server(HTTPServer):
    case: Path

    def handle_error(self, request: Any, client_address: Any) -> None:
        """Ignore a client that went away, as it does when the chain times out."""


class _Handler(BaseHTTPRequestHandler):
    server: _Server

    def _answer(self) -> None:
        case = self.server.case
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        colors: list[str] = []
        entry = _claim(case, "http")
        logged: dict[str, Any] = {
            "http": {
                "method": self.command,
                "path": self.path,
                "authorization": self.headers.get("Authorization"),
                "body": _shown(json.loads(body), colors) if body else None,
            }
        }
        if entry is None:
            _log(case, {**logged, "unscripted": "http"})
            self.send_error(500)
            return
        _log(case, logged)
        color = _seen_color(case, colors)
        time.sleep(entry.get("delay", 0))
        if entry.get("drop"):
            return
        if "json" in entry:
            payload = json.dumps(_filled(entry["json"], color)).encode()
            content_type = "application/json"
        else:
            payload = _filled(entry.get("text", ""), color).encode()
            content_type = "text/plain; charset=utf-8"
        self.send_response(entry.get("status", 200))
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(payload)))
        for name, value in entry.get("headers", {}).items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(payload)

    do_GET = _answer
    do_POST = _answer

    def log_message(self, format: str, *args: Any) -> None:
        """Keep request lines out of the test output."""


def _openssl(*arguments: str | Path) -> str:
    done = subprocess.run(
        [_OPENSSL, *map(str, arguments)], check=True, capture_output=True, text=True
    )
    return done.stdout


def _tls_context(case: Path) -> ssl.SSLContext:
    """Make the CA and the server's certificate, and return a context that serves with it."""
    ca, ca_key = case / "ca.pem", case / "ca.key"
    leaf, leaf_key, request = case / "leaf.pem", case / "leaf.key", case / "leaf.csr"
    extensions = case / "leaf.ext"
    ca_extensions = (
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign",
        "-addext",
        "subjectKeyIdentifier=hash",
    )
    # LibreSSL signs with SHA-1 unless told otherwise, which TLS libraries refuse.
    self_signed = ("-x509", "-sha256", "-days", "1", "-subj", "/CN=gobby-probe-ca", *ca_extensions)
    _openssl("req", *self_signed, *_EC_KEY, "-keyout", ca_key, "-out", ca)
    _openssl("req", *_EC_KEY, "-keyout", leaf_key, "-out", request, "-subj", "/CN=127.0.0.1")
    extensions.write_text(
        # Python's default context is strict and wants both key identifiers.
        "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n"
        "subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\n",
        encoding="utf-8",
    )
    signing = ("-CA", ca, "-CAkey", ca_key, "-set_serial", "2", "-days", "1", "-sha256")
    _openssl("x509", "-req", "-in", request, *signing, "-extfile", extensions, "-out", leaf)
    # The CA's subject and key under extensions strict OpenSSL refuses in an issuer;
    # `-extfile` sets them all.
    ca_request = case / "ca.csr"
    _openssl("req", "-new", "-key", ca_key, "-subj", "/CN=gobby-probe-ca", "-out", ca_request)
    critical_ca = "basicConstraints=critical,CA:TRUE\n"
    cert_sign = "keyUsage=critical,keyCertSign\n"
    not_issuers = (
        ("not_ca", "basicConstraints=critical,CA:FALSE\n" + cert_sign),
        ("no_constraints", cert_sign),
        ("constraints_not_critical", "basicConstraints=CA:TRUE\n" + cert_sign),
        ("no_key_usage", critical_ca),
        ("no_cert_sign", critical_ca + "keyUsage=critical,digitalSignature\n"),
    )
    for name, issuer_extensions in not_issuers:
        (case / f"{name}.ext").write_text(
            issuer_extensions + "subjectKeyIdentifier=hash\n", encoding="utf-8"
        )
        self_signing = ("-signkey", ca_key, "-days", "1", "-sha256")
        _openssl(
            "x509",
            "-req",
            "-in",
            ca_request,
            *self_signing,
            "-extfile",
            case / f"{name}.ext",
            "-out",
            case / f"{name}.pem",
        )
    subject_hash = _openssl("x509", "-hash", "-noout", "-in", ca).strip()
    other = f"{int(subject_hash, 16) ^ 0xFFFFFFFF:08x}"
    placed = (
        ("certs", f"{subject_hash}.0", ca),
        ("unhashed", "ca.pem", ca),
        ("misnamed", f"{other}.0", ca),
        ("mixed", f"{subject_hash}.0", ca),
        ("mixed", f"{other}.0", None),
        ("second_index", f"{subject_hash}.1", ca),
        ("bad_first", f"{subject_hash}.0", None),
        ("bad_first", f"{subject_hash}.1", ca),
        *((name, f"{subject_hash}.0", case / f"{name}.pem") for name, _ in not_issuers),
    )
    (case / "empty").mkdir()
    for directory, name, source in placed:
        (case / directory).mkdir(exist_ok=True)
        if source is None:
            (case / directory / name).write_text(_BAD_PEM, encoding="ascii")
        else:
            shutil.copyfile(source, case / directory / name)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(leaf, leaf_key)
    return context


def _serve(case: Path) -> None:
    _append(case / "pids", str(os.getpid()))
    server = _Server(("127.0.0.1", 0), _Handler)
    server.case = case
    if json.loads((case / "scenario.json").read_text(encoding="utf-8")).get("tls"):
        context = _tls_context(case)
        server.socket = context.wrap_socket(server.socket, server_side=True)
    written = case / "port.part"
    written.write_text(str(server.server_address[1]), encoding="utf-8")
    written.rename(case / "port")
    server.serve_forever()


def main(argv: list[str]) -> int:
    command, case = argv[0], Path(argv[1])
    if command == "codex":
        return _codex(case, argv[2:])
    _serve(case)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
