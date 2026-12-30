use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

static WARNED: AtomicBool = AtomicBool::new(false);

pub(super) async fn record(home: &Path, body: Value) {
    if home.as_os_str().is_empty() {
        return;
    }
    let home = home.to_owned();
    let result = tokio::task::spawn_blocking(move || append(&home, body)).await;
    if !matches!(result, Ok(Ok(()))) && !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!("tool rerank shadow write failed");
    }
}

#[cfg(unix)]
use unix::append;

#[cfg(not(unix))]
fn append(_home: &Path, _body: Value) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(unix)]
mod unix {
    use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
    use std::io::{self, BufRead, BufReader, Seek, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    use gobby_core::json::{CANONICAL, Json, dumps};
    use nix::unistd::geteuid;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use tempfile::NamedTempFile;
    use uuid::Uuid;

    const MAX_LINES: usize = 10_000;
    const KEEP_LINES: usize = 5_000;
    static APPENDS: Mutex<Option<LineCount>> = Mutex::new(None);

    struct LineCount {
        path: PathBuf,
        device: u64,
        inode: u64,
        len: u64,
        count: usize,
    }

    impl LineCount {
        fn matches(&self, path: &Path, metadata: &Metadata) -> bool {
            self.path == path
                && self.device == metadata.dev()
                && self.inode == metadata.ino()
                && self.len == metadata.len()
        }
    }

    pub(super) fn append(home: &Path, mut body: Value) -> io::Result<()> {
        let content = json!({
            "state": body["state"], "questions": body["questions"],
            "propositions": body["propositions"],
        });
        let canonical = dumps(&Json::from(&content), CANONICAL)
            .map_err(|_| io::Error::other("cannot serialize canonical shadow content"))?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        body["id"] = json!(Uuid::new_v4());
        body["ts"] = json!(timestamp.as_secs_f64());
        body["consumer"] = json!("tool_rerank");
        body["content_hash"] = json!(format!("{:x}", Sha256::digest(canonical.as_bytes())));
        let mut line = serde_json::to_vec(&body).map_err(io::Error::other)?;
        line.push(b'\n');

        let mut cached = APPENDS
            .lock()
            .map_err(|_| io::Error::other("shadow recorder lock failed"))?;
        let decisions = home.join("decisions");
        check_directory(&decisions, 0o022)?;
        let directory = decisions.join("shadow");
        check_directory(&directory, 0o077)?;
        let path = directory.join("tool_rerank.jsonl");
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != geteuid().as_raw()
            || metadata.nlink() != 1
            || metadata.mode() & 0o777 != 0o600
        {
            return Err(io::Error::other("shadow record file is not private"));
        }
        let count = match cached.as_ref() {
            Some(state) if state.matches(&path, &metadata) => state.count,
            _ => count_lines(&file)?,
        };
        file.write_all(&line)?;
        let count = count + 1;
        if count > MAX_LINES {
            *cached = None;
            rotate(&file, &path, &directory, count)?;
        } else {
            *cached = Some(LineCount {
                path,
                device: metadata.dev(),
                inode: metadata.ino(),
                len: metadata.len() + line.len() as u64,
                count,
            });
        }
        Ok(())
    }

    fn check_directory(path: &Path, forbidden_bits: u32) -> io::Result<()> {
        match DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_dir()
            || metadata.uid() != geteuid().as_raw()
            || metadata.mode() & forbidden_bits != 0
        {
            return Err(io::Error::other("shadow directory is not private"));
        }
        Ok(())
    }

    fn count_lines(mut file: &File) -> io::Result<usize> {
        file.rewind()?;
        let mut reader = BufReader::new(file);
        let mut count = 0;
        while reader.skip_until(b'\n')? > 0 {
            count += 1;
        }
        Ok(count)
    }

    fn rotate(mut file: &File, path: &Path, directory: &Path, count: usize) -> io::Result<()> {
        file.rewind()?;
        let mut input = BufReader::new(file);
        let mut output = NamedTempFile::new_in(directory)?;
        for _ in 0..count.saturating_sub(KEEP_LINES) {
            input.skip_until(b'\n')?;
        }
        io::copy(&mut input, output.as_file_mut())?;
        output.as_file_mut().sync_all()?;
        output.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    #[cfg(test)]
    #[test]
    fn shadow_rotation_keeps_newest_private_records() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let directory = home.path().join("decisions/shadow");
        let path = directory.join("tool_rerank.jsonl");
        let record = |index| json!({"state": {"request": index}, "propositions": {}});
        for index in 0..10_000 {
            append(home.path(), record(index))?;
        }
        assert_eq!(count_lines(&File::open(&path)?)?, 10_000);

        append(home.path(), record(10_000))?;

        let lines = BufReader::new(File::open(&path)?).lines();
        let retained: Vec<Value> = lines
            .map(|line| Ok(serde_json::from_str::<Value>(&line?)?))
            .collect::<anyhow::Result<_>>()?;
        assert_eq!(retained.len(), 5_000);
        for (index, entry) in (5_001..=10_000).zip(&retained) {
            assert_eq!(entry["state"]["request"], index);
            assert_eq!(entry["consumer"], "tool_rerank");
        }
        assert_eq!(fs::metadata(&directory)?.mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o600);
        Ok(())
    }
}
