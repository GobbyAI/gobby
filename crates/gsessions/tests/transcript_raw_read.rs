use std::fs::{self, File, FileTimes};
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use chrono::DateTime;
use gobby_sessions::model::SessionRow;
use gobby_sessions::transcripts::parser::{CliFormat, RawLine, TranscriptParser};
use gobby_sessions::transcripts::raw_read::{
    EvidenceSnapshot, REVERSE_BLOCK_BYTES, RawReadError, TAIL_CHECK_BYTES, TranscriptRead,
    TranscriptReference, TranscriptReferenceError, TranscriptRoots, archive_lines, read_transcript,
    read_transcript_suffix, reverse_lines,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[path = "support/session_row.rs"]
mod session_row;
use session_row::row;

// Python background_notices.py:36,173–189, transcript_evidence_snapshots.py:94,133–134,174–228,
// and transcript_io.py:22–33. Raw receipt SHA-256:
// 6f3e197374333fe297853e444490176934b49f72192bb93bf7447ea212d8d4b2.
const RAW_RECEIPT: &str = include_str!("support/transcript_raw_read_receipt.json");
// Python machine_scope.py:19–39 and transcript_evidence_sources.py:28–63,66–118.
// Reference receipt SHA-256: 5776b801475484538a7f9bc45d392b8f7e013ce505c5bd274e2f49581be9b404.
// Oracle script SHA-256: 157ba63adb0307c9252125aaf42e855acdf80669c08604a3feab7496726446cd.
const REFERENCE_RECEIPT: &str = include_str!("support/transcript_reference_receipt.json");

#[derive(Deserialize)]
struct RawCases {
    reverse_block_bytes: usize,
    tail_check_bytes: usize,
    reverse: Vec<ReverseCase>,
    read: Vec<ReadCase>,
    suffix: Vec<SuffixCase>,
    archive: Vec<ArchiveCase>,
    #[cfg_attr(
        not(unix),
        expect(dead_code, reason = "shared receipt field asserted only on Unix")
    )]
    unreadable: String,
}

#[derive(Deserialize)]
struct ReverseCase {
    name: String,
    chunks: Vec<(String, usize)>,
    expected: Vec<LineSummary>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct LineSummary {
    len: usize,
    sha256: String,
}

#[derive(Deserialize)]
struct ReadCase {
    name: String,
    data_hex: String,
    expected: Option<ReadValue>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct SuffixCase {
    #[serde(flatten)]
    output: ReadCase,
    watermark: i64,
    tail_len: i64,
    tail_sha256: String,
    short_read: bool,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct ReadValue {
    lines: Vec<String>,
    watermark: u64,
    has_partial_tail: bool,
    tail_hex: String,
}

impl From<TranscriptRead> for ReadValue {
    fn from(value: TranscriptRead) -> Self {
        Self {
            lines: value.lines,
            watermark: value.watermark,
            has_partial_tail: value.has_partial_tail,
            tail_hex: hex(&value.tail),
        }
    }
}

#[derive(Deserialize)]
struct ArchiveCase {
    name: String,
    data_hex: String,
    head: Vec<String>,
    line_count: usize,
    sha256: String,
    error: Option<String>,
}

fn raw_cases() -> Result<RawCases> {
    Ok(serde_json::from_str(RAW_RECEIPT)?)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

fn bytes(hex: &str) -> Result<Vec<u8>> {
    anyhow::ensure!(hex.len().is_multiple_of(2), "receipt hex has odd length");
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|byte| Ok(u8::from_str_radix(std::str::from_utf8(byte)?, 16)?))
        .collect()
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Debug, PartialEq, Eq)]
enum ReadFailure {
    Unsupported,
    Unreadable,
    Decode,
    Decompression,
}

fn read_failure(error: RawReadError) -> ReadFailure {
    match error {
        RawReadError::Unreadable(error) if error.kind() == io::ErrorKind::Unsupported => {
            ReadFailure::Unsupported
        }
        RawReadError::Unreadable(_) => ReadFailure::Unreadable,
        RawReadError::Decode(_) => ReadFailure::Decode,
        RawReadError::Decompression(_) => ReadFailure::Decompression,
    }
}

fn expected_read_failure(error: &str) -> Result<ReadFailure> {
    Ok(match error {
        "IsADirectoryError" => ReadFailure::Unreadable,
        "UnicodeDecodeError" => ReadFailure::Decode,
        "DecompressionError" => ReadFailure::Decompression,
        _ => anyhow::bail!("unexpected reader error in Python receipt: {error}"),
    })
}

#[test]
fn raw_reader_block_sizes_match_python() -> Result<()> {
    let receipt = raw_cases()?;
    assert_eq!(REVERSE_BLOCK_BYTES, receipt.reverse_block_bytes);
    assert_eq!(TAIL_CHECK_BYTES, receipt.tail_check_bytes);
    Ok(())
}

#[test]
fn reverse_lines_match_python() -> Result<()> {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for case in raw_cases()?.reverse {
        let input = case
            .chunks
            .iter()
            .map(|(text, count)| text.repeat(*count))
            .collect::<String>();
        let lines = reverse_lines(Cursor::new(input.into_bytes()))
            .and_then(|lines| {
                lines
                    .map(|line| {
                        line.map(|line| LineSummary {
                            len: line.len(),
                            sha256: hash(&line),
                        })
                    })
                    .collect::<io::Result<Vec<_>>>()
            })
            .map_err(|error| error.kind());
        actual.push((case.name.clone(), lines));
        expected.push((case.name, Ok(case.expected)));
    }
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn full_transcript_reads_match_python() -> Result<()> {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for case in raw_cases()?.read {
        let result = read_transcript(bytes(&case.data_hex)?.as_slice())
            .map(ReadValue::from)
            .map_err(read_failure);
        let outcome = match case.error.as_deref() {
            Some(error) => Err(expected_read_failure(error)?),
            None => Ok(case.expected.context("full read receipt value")?),
        };
        actual.push((case.name.clone(), result));
        expected.push((case.name, outcome));
    }
    assert_eq!(actual, expected);
    Ok(())
}

#[cfg(unix)]
#[test]
fn directory_read_is_unreadable() -> Result<()> {
    let directory = TestDirectory::new()?;
    let failure = read_transcript(File::open(directory.path())?).map_err(read_failure);
    assert_eq!(
        failure.err(),
        Some(expected_read_failure(&raw_cases()?.unreadable)?)
    );
    Ok(())
}

struct SnapshotInput {
    cursor: Cursor<Vec<u8>>,
    reported_len: u64,
}

impl SnapshotInput {
    fn new(mut data: Vec<u8>, short_read: bool) -> Self {
        let reported_len = data.len() as u64;
        if short_read {
            data.pop();
        }
        Self {
            cursor: Cursor::new(data),
            reported_len,
        }
    }
}

impl Read for SnapshotInput {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.cursor.read(buffer)
    }
}

impl Seek for SnapshotInput {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        if position == SeekFrom::End(0) {
            self.cursor.set_position(self.reported_len);
            return Ok(self.reported_len);
        }
        self.cursor.seek(position)
    }
}

#[test]
fn suffix_reads_match_python() -> Result<()> {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for case in raw_cases()?.suffix {
        let snapshot = EvidenceSnapshot {
            watermark: case.watermark,
            tail_len: case.tail_len,
            tail_sha256: case.tail_sha256,
        };
        let input = SnapshotInput::new(bytes(&case.output.data_hex)?, case.short_read);
        let result = read_transcript_suffix(input, &snapshot)
            .map(|read| read.map(ReadValue::from))
            .map_err(read_failure);
        let outcome = match case.output.error.as_deref() {
            Some(error) => Err(expected_read_failure(error)?),
            None => Ok(case.output.expected),
        };
        actual.push((case.output.name.clone(), result));
        expected.push((case.output.name, outcome));
    }
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn archive_lines_and_iteration_errors_match_python() -> Result<()> {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for case in raw_cases()?.archive {
        let mut lines = Vec::new();
        let mut failure = None;
        let data = bytes(&case.data_hex)?;
        for result in archive_lines(data.as_slice()) {
            match result {
                Ok(line) => lines.push(line),
                Err(error) => {
                    failure = Some(read_failure(error));
                    break;
                }
            }
        }
        actual.push((
            case.name.clone(),
            lines.iter().take(4).cloned().collect::<Vec<_>>(),
            lines.len(),
            hash(lines.concat().as_bytes()),
            failure,
        ));
        expected.push((
            case.name,
            case.head,
            case.line_count,
            case.sha256,
            case.error
                .as_deref()
                .map(expected_read_failure)
                .transpose()?,
        ));
    }
    assert_eq!(actual, expected);
    Ok(())
}

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "gobby-transcript-raw-read-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        Ok(Self(path.canonicalize()?))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.path());
    }
}

#[derive(Deserialize)]
struct ReferenceCases {
    local: Uuid,
    remote: Uuid,
    primary: PathBuf,
    supplementals: Vec<PathBuf>,
    archive_candidate: PathBuf,
    archive_mtime_secs: u64,
    primary_contents: String,
    archive_hex: String,
    missing_attempted: [PathBuf; 2],
    missing_open_error: String,
    missing_archive_open_error: String,
    unreadable_open_error: String,
    unreadable_archive_open_error: String,
    #[cfg_attr(
        not(unix),
        expect(dead_code, reason = "shared receipt field asserted only on Unix")
    )]
    unreadable_archive_stat_error: String,
    foreign_no_path_error: String,
    foreign_outside_error: String,
    no_transcript_resolves_to: Option<PathBuf>,
    direct_path_within_roots: bool,
    #[cfg_attr(
        not(unix),
        expect(dead_code, reason = "shared receipt field asserted only on Unix")
    )]
    linked_primary_within_roots: bool,
    #[cfg_attr(
        not(unix),
        expect(dead_code, reason = "shared receipt field asserted only on Unix")
    )]
    linked_supplemental_within_roots: bool,
    archive_id_admitted: Vec<(String, bool)>,
    window_guard: WindowGuard,
}

#[derive(Deserialize)]
struct WindowGuard {
    start_index: usize,
    text: String,
    selected_raw_lines: Vec<usize>,
    event_positions: Vec<(usize, usize)>,
}

fn reference_cases() -> Result<ReferenceCases> {
    Ok(serde_json::from_str(REFERENCE_RECEIPT)?)
}

struct ReferenceFixture {
    directory: TestDirectory,
    primary: PathBuf,
    transcript_roots: [PathBuf; 1],
    archive_dir: PathBuf,
}

impl ReferenceFixture {
    fn new(receipt: &ReferenceCases) -> Result<Self> {
        let directory = TestDirectory::new()?;
        let root = directory.path();
        let primary = root.join(&receipt.primary);
        let archive = root.join(&receipt.archive_candidate);
        let archive_dir = archive.parent().context("archive parent")?.to_path_buf();
        let transcript_root = primary.parent().context("transcript parent")?.to_path_buf();
        fs::create_dir(&archive_dir)?;
        fs::create_dir(&transcript_root)?;
        fs::write(&primary, &receipt.primary_contents)?;
        for relative in &receipt.supplementals {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().context("supplemental parent")?)?;
            fs::write(path, b"supplemental\n")?;
        }
        fs::write(&archive, bytes(&receipt.archive_hex)?)?;
        let modified = UNIX_EPOCH + Duration::from_secs(receipt.archive_mtime_secs);
        File::options()
            .write(true)
            .open(&archive)?
            .set_times(FileTimes::new().set_modified(modified))?;
        Ok(Self {
            directory,
            primary,
            transcript_roots: [transcript_root],
            archive_dir,
        })
    }

    fn roots(&self) -> TranscriptRoots<'_> {
        TranscriptRoots {
            transcript_roots: &self.transcript_roots,
            archive_dir: &self.archive_dir,
        }
    }

    fn path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.directory.path().join(relative)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReferenceFailure {
    Unsupported,
    NoTranscript,
    OutsideRoots,
    ForeignMachine,
    Missing,
    Unreadable,
}

fn reference_failure(error: TranscriptReferenceError) -> ReferenceFailure {
    match error {
        TranscriptReferenceError::NoTranscript => ReferenceFailure::NoTranscript,
        TranscriptReferenceError::OutsideRoots => ReferenceFailure::OutsideRoots,
        TranscriptReferenceError::ForeignMachine => ReferenceFailure::ForeignMachine,
        TranscriptReferenceError::Missing => ReferenceFailure::Missing,
        TranscriptReferenceError::Unreadable(error)
            if error.kind() == io::ErrorKind::Unsupported =>
        {
            ReferenceFailure::Unsupported
        }
        TranscriptReferenceError::Unreadable(_) => ReferenceFailure::Unreadable,
    }
}

fn expected_reference_failure(error: &str) -> Result<ReferenceFailure> {
    Ok(match error {
        "RemoteSessionOwnershipError" => ReferenceFailure::ForeignMachine,
        "FileNotFoundError" => ReferenceFailure::Missing,
        "IsADirectoryError" | "OSError" => ReferenceFailure::Unreadable,
        _ => anyhow::bail!("unexpected reference error in Python receipt: {error}"),
    })
}

fn from_row(
    fixture: &ReferenceFixture,
    receipt: &ReferenceCases,
    row: &SessionRow,
) -> Result<TranscriptReference, ReferenceFailure> {
    TranscriptReference::from_session_row(row, receipt.local, &fixture.roots())
        .map_err(reference_failure)
}

fn read_opened(
    opened: Result<File, TranscriptReferenceError>,
) -> Result<Vec<u8>, ReferenceFailure> {
    let mut file = opened.map_err(reference_failure)?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .map_err(|_| ReferenceFailure::Unreadable)?;
    Ok(data)
}

#[test]
fn session_transcript_reference_matches_python() -> Result<()> {
    let receipt = reference_cases()?;
    let fixture = ReferenceFixture::new(&receipt)?;
    let session = row(receipt.local, Some(&fixture.primary), "sample");
    let actual = from_row(&fixture, &receipt, &session).map(|reference| {
        (
            read_opened(reference.open_primary()),
            read_opened(reference.open_archive()),
            reference.primary,
            reference.supplementals,
            reference.archive_candidate,
            reference.archive_mtime,
            reference.local_machine_id,
        )
    });
    assert_eq!(
        actual,
        Ok((
            Ok(receipt.primary_contents.into_bytes()),
            Ok(bytes(&receipt.archive_hex)?),
            fixture.primary.clone(),
            receipt
                .supplementals
                .iter()
                .map(|path| fixture.path(path))
                .collect(),
            Some(fixture.path(&receipt.archive_candidate)),
            Some(UNIX_EPOCH + Duration::from_secs(receipt.archive_mtime_secs)),
            receipt.local,
        ))
    );
    Ok(())
}

#[test]
fn ownership_and_path_refusals_are_ordered() -> Result<()> {
    let receipt = reference_cases()?;
    let fixture = ReferenceFixture::new(&receipt)?;
    let outside = fixture.path("outside.jsonl");
    fs::write(&outside, b"outside\n")?;
    let mut foreign_no_path = row(receipt.remote, None, "sample");
    foreign_no_path.is_local = true;
    let mut foreign_outside = row(receipt.remote, Some(&outside), "sample");
    foreign_outside.is_local = true;
    let local_no_path = row(receipt.local, None, "absent");
    let local_outside = row(receipt.local, Some(&outside), "sample");
    let actual = [
        foreign_no_path,
        foreign_outside,
        local_no_path,
        local_outside,
    ]
    .iter()
    .map(|row| from_row(&fixture, &receipt, row).err())
    .collect::<Vec<_>>();
    assert_eq!(
        actual,
        [
            Some(expected_reference_failure(&receipt.foreign_no_path_error)?),
            Some(expected_reference_failure(&receipt.foreign_outside_error)?),
            receipt
                .no_transcript_resolves_to
                .is_none()
                .then_some(ReferenceFailure::NoTranscript),
            (!receipt.direct_path_within_roots).then_some(ReferenceFailure::OutsideRoots),
        ]
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn resolved_primary_and_supplementals_must_stay_in_roots() -> Result<()> {
    use std::os::unix::fs::symlink;

    let receipt = reference_cases()?;
    let fixture = ReferenceFixture::new(&receipt)?;
    let outside = fixture.path("outside.jsonl");
    fs::write(&outside, b"outside\n")?;
    let linked_primary = fixture.transcript_roots[0].join("linked.jsonl");
    symlink(&outside, &linked_primary)?;
    let supplemental_dir = fixture.primary.with_extension("").join("subagents");
    symlink(&outside, supplemental_dir.join("agent-foreign.jsonl"))?;
    let actual = [&linked_primary, &fixture.primary]
        .iter()
        .map(|primary| {
            from_row(
                &fixture,
                &receipt,
                &row(receipt.local, Some(primary), "sample"),
            )
            .err()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        [
            (!receipt.linked_primary_within_roots).then_some(ReferenceFailure::OutsideRoots),
            (!receipt.linked_supplemental_within_roots).then_some(ReferenceFailure::OutsideRoots),
        ]
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn primary_open_refuses_a_link_to_a_regular_file_in_roots() -> Result<()> {
    let receipt = reference_cases()?;
    let fixture = ReferenceFixture::new(&receipt)?;
    let linked = fixture.transcript_roots[0].join("linked.jsonl");
    std::os::unix::fs::symlink(&fixture.primary, &linked)?;
    let refusal = from_row(
        &fixture,
        &receipt,
        &row(receipt.local, Some(&linked), "sample"),
    )
    .map(|reference| match reference.open_primary() {
        Err(TranscriptReferenceError::Unreadable(error)) => Some(error.kind()),
        _ => None,
    });
    assert_eq!(refusal, Ok(Some(io::ErrorKind::InvalidInput)));
    Ok(())
}

#[cfg(any(unix, windows))]
#[test]
fn primary_open_reads_a_regular_file_in_roots() -> Result<()> {
    let receipt = reference_cases()?;
    let fixture = ReferenceFixture::new(&receipt)?;
    let primary = fixture.transcript_roots[0].join("regular.jsonl");
    let data = b"{}\n";
    fs::write(&primary, data)?;

    let opened = from_row(
        &fixture,
        &receipt,
        &row(receipt.local, Some(&primary), "regular"),
    )
    .and_then(|reference| read_opened(reference.open_primary()));
    assert_eq!(opened, Ok(data.to_vec()));
    Ok(())
}

#[cfg(unix)]
#[test]
fn each_primary_open_reads_what_the_reference_resolved() -> Result<()> {
    let receipt = reference_cases()?;
    let fixture = ReferenceFixture::new(&receipt)?;
    let folder = fixture.transcript_roots[0].join("day");
    let other = fixture.path("other");
    for (directory, text) in [(&folder, "first\n"), (&other, "second\n")] {
        fs::create_dir(directory)?;
        fs::write(directory.join("session.jsonl"), text)?;
    }
    let primary = folder.join("session.jsonl");
    let session = row(receipt.local, Some(&primary), "session");
    let reference = from_row(&fixture, &receipt, &session)
        .map_err(|error| anyhow::anyhow!("resolve the reference: {error:?}"))?;
    fs::rename(&folder, fixture.path("moved"))?;
    std::os::unix::fs::symlink(&other, &folder)?;

    let opened = [(); 2].map(|()| read_opened(reference.open_primary()));
    assert_eq!(opened, [(); 2].map(|()| Ok(b"first\n".to_vec())));
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_primary_with_a_second_name_is_unreadable() -> Result<()> {
    let receipt = reference_cases()?;
    let fixture = ReferenceFixture::new(&receipt)?;
    let primary = fixture.transcript_roots[0].join("paired.jsonl");
    fs::write(&primary, b"{}\n")?;
    fs::hard_link(&primary, fixture.path("second.jsonl"))?;

    let session = row(receipt.local, Some(&primary), "paired");
    let opened = from_row(&fixture, &receipt, &session)
        .and_then(|reference| read_opened(reference.open_primary()));
    assert_eq!(opened, Err(ReferenceFailure::Unreadable));
    Ok(())
}

/// A root that is itself a link holds no transcript, however it or the transcript is named. A
/// link above a root is still resolved.
#[cfg(unix)]
#[test]
fn a_linked_root_is_refused() -> Result<()> {
    use std::os::unix::fs::symlink;

    let receipt = reference_cases()?;
    let mut fixture = ReferenceFixture::new(&receipt)?;
    let name = fixture.primary.file_name().context("primary name")?;
    let folder = fixture.transcript_roots[0].clone();
    let folder_name = folder.file_name().context("root name")?;
    let linked = fixture.path("linked");
    symlink(&folder, &linked)?;
    let above = fixture.path("above");
    symlink(fixture.directory.path(), &above)?;

    let cases = [
        (linked.clone(), linked.join(name)),
        (linked.clone(), folder.join(name)),
        (linked.join(""), linked.join(name)),
        (above.join(folder_name), folder.join(name)),
    ];
    let mut actual = Vec::new();
    for (root, primary) in cases {
        fixture.transcript_roots = [root];
        let session = row(receipt.local, Some(&primary), "sample");
        actual.push(from_row(&fixture, &receipt, &session).map(|_| ()));
    }
    let refused = || Err(ReferenceFailure::OutsideRoots);
    assert_eq!(actual, [refused(), refused(), refused(), Ok(())]);
    Ok(())
}

#[test]
fn primary_and_archive_open_report_missing_and_unreadable() -> Result<()> {
    let receipt = reference_cases()?;
    let fixture = ReferenceFixture::new(&receipt)?;
    let missing_primary = fixture.path(&receipt.missing_attempted[0]);
    let missing_archive = fixture.path(&receipt.missing_attempted[1]);
    let unreadable_primary = fixture.transcript_roots[0].join("directory.jsonl");
    fs::create_dir(&unreadable_primary)?;
    fs::create_dir(fixture.archive_dir.join("directory.jsonl.gz"))?;
    let missing = from_row(
        &fixture,
        &receipt,
        &row(receipt.local, Some(&missing_primary), "missing"),
    )
    .map(|reference| {
        let primary_error = reference.open_primary().err().map(reference_failure);
        let archive_error = reference.open_archive().err().map(reference_failure);
        (
            reference.archive_candidate,
            reference.archive_mtime,
            primary_error,
            archive_error,
        )
    });
    let unreadable = from_row(
        &fixture,
        &receipt,
        &row(receipt.local, Some(&unreadable_primary), "directory"),
    )
    .map(|reference| {
        (
            reference.open_primary().err().map(reference_failure),
            reference.open_archive().err().map(reference_failure),
        )
    });
    assert_eq!(
        (missing, unreadable),
        (
            Ok((
                Some(missing_archive),
                None,
                Some(expected_reference_failure(&receipt.missing_open_error)?),
                Some(expected_reference_failure(
                    &receipt.missing_archive_open_error
                )?),
            )),
            Ok((
                Some(expected_reference_failure(&receipt.unreadable_open_error)?),
                Some(expected_reference_failure(
                    &receipt.unreadable_archive_open_error
                )?),
            )),
        )
    );
    Ok(())
}

/// A linked archive has no modification time. Other stat failures still make the reference unreadable.
#[cfg(unix)]
#[test]
fn archive_stat_failure_is_unreadable() -> Result<()> {
    use std::os::unix::fs::symlink;

    let receipt = reference_cases()?;
    let fixture = ReferenceFixture::new(&receipt)?;
    symlink("loop.jsonl.gz", fixture.archive_dir.join("loop.jsonl.gz"))?;
    let linked = row(receipt.local, Some(&fixture.primary), "loop");
    assert_eq!(
        from_row(&fixture, &receipt, &linked).map(|reference| reference.archive_mtime),
        Ok(None),
    );
    let too_long = "a".repeat(300);
    let session = row(receipt.local, Some(&fixture.primary), &too_long);
    assert_eq!(
        from_row(&fixture, &receipt, &session).err(),
        Some(expected_reference_failure(
            &receipt.unreadable_archive_stat_error
        )?),
    );
    Ok(())
}

#[test]
fn unsafe_external_id_has_no_archive() -> Result<()> {
    let receipt = reference_cases()?;
    let fixture = ReferenceFixture::new(&receipt)?;
    for (external_id, admitted) in &receipt.archive_id_admitted {
        let session = row(receipt.local, Some(&fixture.primary), external_id);
        let actual = from_row(&fixture, &receipt, &session).map(|reference| {
            (
                reference.archive_candidate.is_some(),
                reference.archive_mtime,
            )
        });
        assert_eq!(actual, Ok((*admitted, None)));
    }
    Ok(())
}

// Red guard for RULE-1H (transcript_evidence.py:324): text plus a parsed index
// cannot preserve the independently filtered raw line numbers.
#[test]
fn windowed_parser_tail_keeps_python_event_positions() -> Result<()> {
    let receipt = reference_cases()?.window_guard;
    let mut parser = TranscriptParser::new(CliFormat::Codex, Some("synthetic"), None, || {
        DateTime::UNIX_EPOCH
    });
    let lines = receipt.text.split_inclusive('\n');
    ensure!(
        lines.clone().count() == receipt.selected_raw_lines.len(),
        "position count must match the selected transcript line count"
    );
    let lines = lines
        .zip(receipt.selected_raw_lines)
        .map(|(text, raw_line_no)| RawLine { text, raw_line_no });
    let actual = parser
        .parse_positioned_events(lines, receipt.start_index)
        .into_iter()
        .map(|event| (event.parsed_index, event.raw_line_no))
        .collect::<Vec<_>>();
    assert_eq!(actual, receipt.event_positions);
    Ok(())
}
