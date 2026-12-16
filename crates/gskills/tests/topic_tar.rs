use std::io::{self, Write};

use flate2::Compression;
use flate2::write::GzEncoder;
use gobby_core::domain_error::DomainErrorClass;
use gobby_skills::archive::read_topic_tar;

const SKILL_PATH: &str = "repo-snapshot/skills/fixture/SKILL.md";
const SKILL: &[u8] = b"---\nname: fixture\ndescription: Topic archive fixture\n---\nBody\n";

fn member(archive: &mut Vec<u8>, prefix: &str, name: &str, kind: u8, data: &[u8]) {
    let mut header = [0_u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    header[100..108].copy_from_slice(b"0000644\0");
    let size = format!("{:011o}\0", data.len());
    header[124..136].copy_from_slice(size.as_bytes());
    header[148..156].fill(b' ');
    header[156] = kind;
    header[257..265].copy_from_slice(b"ustar\x0000");
    header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    let checksum: u32 = header.iter().copied().map(u32::from).sum();
    header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
    archive.extend_from_slice(&header);
    archive.extend_from_slice(data);
    let padded_end = archive.len().next_multiple_of(512);
    archive.resize(padded_end, 0);
}

fn compress(mut archive: Vec<u8>) -> io::Result<Vec<u8>> {
    archive.extend_from_slice(&[0; 1024]);
    let mut compressed = GzEncoder::new(Vec::new(), Compression::default());
    compressed.write_all(&archive)?;
    compressed.finish()
}

fn assert_validation(archive: &[u8], expected: &str) {
    let error = read_topic_tar(archive, "skills/fixture").unwrap_err();
    assert_eq!(error.class(), DomainErrorClass::Validation);
    assert_eq!(error.message(), expected);
}

#[test]
fn topic_tar_selects_files_from_github_ustar_with_comment() -> anyhow::Result<()> {
    let mut tar = Vec::new();
    member(
        &mut tar,
        "",
        "pax_global_header",
        b'g',
        b"19 comment=fixture\n",
    );
    member(
        &mut tar,
        "repo-snapshot/skills/fixture",
        "SKILL.md",
        b'0',
        SKILL,
    );
    member(
        &mut tar,
        "repo-snapshot/skills/fixture/assets",
        "icon.bin",
        b'0',
        &[0, 128, 255],
    );
    member(&mut tar, "", "repo-snapshot/README.md", b'0', b"Unselected");
    let snapshot = read_topic_tar(&compress(tar)?, "skills/fixture")?;
    assert_eq!(snapshot.len(), 2);
    assert_eq!(snapshot["SKILL.md"].as_slice(), SKILL);
    assert_eq!(snapshot["assets/icon.bin"].as_slice(), &[0, 128, 255]);
    Ok(())
}

#[test]
fn topic_tar_rejects_multiple_roots_even_outside_selection() -> anyhow::Result<()> {
    let mut tar = Vec::new();
    member(&mut tar, "", SKILL_PATH, b'0', SKILL);
    member(
        &mut tar,
        "",
        "other-snapshot/README.md",
        b'0',
        b"Unselected",
    );
    assert_validation(&compress(tar)?, "archive root is ambiguous");
    Ok(())
}

#[test]
fn topic_tar_rejects_unsupported_member_type() -> anyhow::Result<()> {
    let mut tar = Vec::new();
    member(&mut tar, "", SKILL_PATH, b'0', SKILL);
    member(&mut tar, "", "repo-snapshot/unsupported", b'6', b"");
    assert_validation(&compress(tar)?, "archive contains unsupported member type");
    Ok(())
}

#[test]
fn topic_tar_requires_complete_gzip_trailer() -> anyhow::Result<()> {
    let mut tar = Vec::new();
    member(&mut tar, "", SKILL_PATH, b'0', SKILL);
    let mut compressed = compress(tar)?;
    compressed.pop();
    assert_validation(&compressed, "invalid GitHub Topic archive");
    Ok(())
}

#[test]
fn topic_tar_counts_all_logical_members() -> anyhow::Result<()> {
    let mut tar = Vec::new();
    member(&mut tar, "", SKILL_PATH, b'0', SKILL);
    for number in 0..512 {
        member(
            &mut tar,
            "",
            &format!("repo-snapshot/dir-{number}"),
            b'5',
            b"",
        );
    }
    assert_validation(&compress(tar)?, "archive member cap exceeded");
    Ok(())
}

#[test]
fn topic_tar_bounds_selected_skill_document() -> anyhow::Result<()> {
    let mut tar = Vec::new();
    member(&mut tar, "", SKILL_PATH, b'0', &vec![b'x'; 256 * 1024 + 1]);
    assert_validation(&compress(tar)?, "SKILL.md size cap exceeded");
    Ok(())
}

#[test]
fn topic_tar_counts_unselected_files_for_expansion_ratio() -> anyhow::Result<()> {
    let mut tar = Vec::new();
    member(&mut tar, "", SKILL_PATH, b'0', SKILL);
    member(
        &mut tar,
        "",
        "repo-snapshot/unselected.txt",
        b'0',
        &vec![b'x'; 1024 * 1024 + 1],
    );
    assert_validation(&compress(tar)?, "archive expansion ratio exceeded");
    Ok(())
}

#[test]
fn topic_tar_rejects_gnu_extended_names_past_path_caps() -> anyhow::Result<()> {
    let deep = format!("repo-snapshot/{}marker", "d/".repeat(32));
    let long = format!("repo-snapshot/{}", "x".repeat(1024));
    for name in [deep, long] {
        let mut tar = Vec::new();
        member(&mut tar, "", SKILL_PATH, b'0', SKILL);
        member(
            &mut tar,
            "",
            "././@LongLink",
            b'L',
            format!("{name}\0").as_bytes(),
        );
        member(&mut tar, "", "repo-snapshot/placeholder", b'0', b"");
        assert_validation(&compress(tar)?, "archive path cap exceeded");
    }
    Ok(())
}
