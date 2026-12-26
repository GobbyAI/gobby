use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::Output;

pub(super) async fn gated_stop_output(
    _program: &Path,
    _args: &[&OsStr],
    _publish: impl FnOnce(u32, u64) -> io::Result<()>,
) -> io::Result<Output> {
    Err(io::ErrorKind::Unsupported.into())
}
