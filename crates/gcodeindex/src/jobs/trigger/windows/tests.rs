use windows_sys::Win32::Storage::FileSystem::FILE_ID_128;

use super::*;

#[test]
fn a_stamp_retains_the_full_volume_and_file_id() {
    let identity = FILE_ID_INFO {
        VolumeSerialNumber: 0x0123_4567_89ab_cdef,
        FileId: FILE_ID_128 {
            Identifier: *b"0123456789abcdef",
        },
    };
    let basic = FILE_BASIC_INFO {
        CreationTime: 1,
        LastWriteTime: 2,
        ChangeTime: 3,
        ..Default::default()
    };
    let version = |identity| FileVersion::Present(FileStamp::new(identity, basic, 4));
    let original = version(identity);
    let FileVersion::Present(stamp) = &original else {
        panic!("expected a present stamp");
    };
    assert_eq!(stamp.volume, identity.VolumeSerialNumber);
    assert_eq!(stamp.id, identity.FileId.Identifier);
    assert!(same_file_version(&original, &version(identity)));

    let mut different_file = identity;
    different_file.FileId.Identifier[15] ^= 1;
    assert!(!same_file_version(&original, &version(different_file)));
    let mut different_volume = identity;
    different_volume.VolumeSerialNumber ^= 1 << 63;
    assert!(!same_file_version(&original, &version(different_volume)));
}

#[test]
fn only_missing_observations_match_missing() {
    use FileVersion::{Missing, Present, Unavailable};

    let observed = Present(FileStamp::new(Default::default(), Default::default(), 0));
    assert!(same_file_version(&Missing, &Missing));
    assert!(!same_file_version(&Missing, &observed));
    assert!(!same_file_version(&Missing, &Unavailable));
    assert!(!same_file_version(&Unavailable, &Missing));
    assert!(!same_file_version(&Unavailable, &Unavailable));
    assert!(!same_file_version(&observed, &Unavailable));
    assert!(!same_file_version(&Unavailable, &observed));
}
