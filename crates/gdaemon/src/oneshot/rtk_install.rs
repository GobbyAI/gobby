use std::path::Path;

use gobby_ingress::integrations::rtk::{ProbeRunner, RtkProbe};

#[derive(Clone, Copy)]
enum ArchiveKind {
    TarGzip,
    Zip,
}

fn release_executable(
    _kind: ArchiveKind,
    _archive: &[u8],
    _name: &str,
    _max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    anyhow::bail!("RTK release extraction is unavailable")
}

fn publish_rtk_release(
    _home: &Path,
    _executable: &[u8],
    _runner: &impl ProbeRunner,
) -> anyhow::Result<RtkProbe> {
    anyhow::bail!("RTK release publication is unavailable")
}

#[cfg(test)]
#[path = "rtk_install/tests.rs"]
mod tests;
