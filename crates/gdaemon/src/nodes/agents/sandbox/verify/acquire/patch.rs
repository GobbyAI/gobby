//! Byte-exact counterpart of the pinned Python SRT package patch.

use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

use super::super::{PROXY_PATCHES, sha256_hex};

enum Patch {
    Http,
    Mux,
    Macos,
    Which,
}

const PATCHES: [(Patch, &str); 4] = [
    (
        Patch::Http,
        "edd5ad21903b9a9b4d091618c55e7e9bee7f6f5135cc58be668c0a5e6deae582",
    ),
    (
        Patch::Mux,
        "07d6eb4bab65e9abcf6e52f45216903cc82cba890139a149a771733b6f50088a",
    ),
    (
        Patch::Macos,
        "0270e6c93a2be8261c85cdbbe3241434d88f19365201ca2eb1d52a0527c89885",
    ),
    (
        Patch::Which,
        "150f2f55dbb6e74a22a3638732a26bb017dc2559ba6462c630b62d6b0d509076",
    ),
];

pub(super) fn apply(root: &Path) -> Result<()> {
    let root = root.canonicalize()?;
    let mut patched = Vec::new();
    for ((kind, upstream), (relative, expected)) in PATCHES.into_iter().zip(PROXY_PATCHES) {
        let path = root.join(relative);
        ensure!(
            fs::symlink_metadata(&path).is_ok_and(|info| info.is_file())
                && path
                    .canonicalize()
                    .is_ok_and(|path| path.starts_with(&root)),
            "managed SRT patch target is not a staged regular file: {relative}"
        );
        let content = fs::read(&path)?;
        let digest = sha256_hex(&content);
        if digest == *expected {
            continue;
        }
        ensure!(
            digest == upstream,
            "managed SRT {relative} does not match the pinned upstream source"
        );
        let input = String::from_utf8(content).context("managed SRT patch input is not UTF-8")?;
        let result = kind
            .replace(&input)
            .with_context(|| format!("patch managed SRT {relative}"))?;
        ensure!(
            sha256_hex(result.as_bytes()) == *expected,
            "managed SRT {relative} patch checksum mismatch"
        );
        patched.push((path, result));
    }
    for (path, bytes) in patched {
        fs::write(path, bytes)?;
    }
    Ok(())
}

fn replace(src: &str, needle: &str, replacement: &str, count: usize) -> Result<String> {
    ensure!(
        src.matches(needle).count() == count,
        "patch context differs from pinned source"
    );
    Ok(src.replace(needle, replacement))
}

impl Patch {
    fn replace(&self, src: &str) -> Result<String> {
        match self {
            Self::Http => patch_http(src),
            Self::Mux => replace(
                src,
                "upstream.once('close', () => client.destroy());",
                "upstream.once('close', () => client.end());",
                1,
            ),
            Self::Macos => {
                let src = replace(
                    src,
                    r"return profile.join('\n');",
                    r#"return profile.join('\n') + '\n(allow sysctl-read (sysctl-name "kern.sysv.semmns"))\n(allow system-sched (target self))';"#,
                    1,
                )?;
                replace(&src, "const logProcess = spawn('log', [", MACOS_MONITOR, 1)
            }
            Self::Which => replace(src, SPAWNED_WHICH, IN_PROCESS_WHICH, 1),
        }
    }
}

fn patch_http(src: &str) -> Result<String> {
    let src = replace(
        src,
        "upstream.on('close', () => socket.destroy());",
        "upstream.on('close', () => socket.end());",
        1,
    )?;
    let entry = "export function createHttpProxyServer(options) {";
    let src = replace(
        &src,
        entry,
        &format!("{CONNECT_FAILURE_REPORTER}{entry}"),
        1,
    )?;
    let status = "        const endWithStatus = (payload) => {";
    let src = replace(
        &src,
        status,
        &format!(
            "{status}\n            reportConnectFailure(parseConnectTarget(req.url), 'response', null, Number(payload.split(' ')[1]));"
        ),
        1,
    )?;
    let src = replace(
        &src,
        "logForDebugging(`CONNECT tunnel failed: ${err.message}`, {\n                    level: 'error',\n                });",
        "reportConnectFailure({ hostname, port }, 'upstream', err);",
        2,
    )?;
    replace(
        &src,
        "logForDebugging(`Error handling CONNECT: ${err}`, { level: 'error' });",
        "reportConnectFailure(parseConnectTarget(req.url), 'handler', err, 500);",
        1,
    )
}

const SPAWNED_WHICH: &str = r"    const result = spawnSync('which', [bin], {
        encoding: 'utf8',
        stdio: ['ignore', 'pipe', 'ignore'],
        timeout: 1000,
    });
    if (result.status === 0 && result.stdout) {
        return result.stdout.trim();
    }
    return null;
";

const IN_PROCESS_WHICH: &str = r"    const { accessSync, constants, statSync } = process.getBuiltinModule('node:fs');
    const { delimiter, join } = process.getBuiltinModule('node:path');
    const candidates = bin.includes('/')
        ? [bin]
        : (process.env.PATH ?? '').split(delimiter).filter(Boolean).map(dir => join(dir, bin));
    for (const candidate of candidates) {
        try {
            if (statSync(candidate).isFile()) {
                accessSync(candidate, constants.X_OK);
                return candidate;
            }
        }
        catch {
            // Missing or not executable: keep searching, as which(1) does.
        }
    }
    return null;
";

const MACOS_MONITOR: &str = "const logProcess = globalThis.gobbySrtLogTransport ? globalThis.gobbySrtLogTransport(sessionSuffix) : spawn('log', [";

const CONNECT_FAILURE_REPORTER: &str = r"function reportConnectFailure(target, stage, error = null, status = null) {
    // Log only validated endpoint metadata and bounded error codes, never the
    // raw CONNECT authority, proxy credentials, headers, command, or error text.
    const hostname = target?.hostname;
    const host = typeof hostname === 'string' && /^[a-z0-9._:-]{1,253}$/i.test(hostname)
        ? hostname : 'unknown';
    const port = Number.isInteger(target?.port) ? target.port : null;
    const errorCode = typeof error?.code === 'string' && /^[A-Z][A-Z0-9_]{0,63}$/.test(error.code)
        ? error.code : typeof error?.message === 'string' && error.message.includes('timed out')
        ? 'ETIMEDOUT' : status ? `HTTP_${status}` : 'CONNECT_FAILURE';
    const record = { timestamp: new Date().toISOString(), source: 'srt-proxy',
        operation: 'CONNECT', stage, host, port, error_code: errorCode, status };
    // The proxy shares the sandboxed agent's terminal, where any console output
    // lands in its composer. The run's failure journal is the only channel.
    try {
        globalThis.gobbySrtProxyFailure?.(record);
    } catch {
        // An unavailable journal drops the record; never fall back to the terminal.
    }
}

";
