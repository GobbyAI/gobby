use gobby_core::child::Captured;

use super::{Cleanup, RunOutcome, SttError, decode_output};

fn exited(code: i32, stdout: &[u8], stdout_total: u64, cleanup: Cleanup) -> RunOutcome {
    RunOutcome::Exited {
        code,
        capture: Captured {
            stdout: stdout.to_vec(),
            stdout_total,
            ..Captured::default()
        },
        cleanup,
    }
}

#[test]
fn keeps_complete_aligned_pcm_at_the_limit() {
    let pcm = [0, 0, 0xff, 0x7f];
    let result = decode_output(exited(0, &pcm, 4, Cleanup::Confirmed), 4);
    assert_eq!(result.expect("complete PCM retained"), pcm);
}

#[test]
fn refuses_empty_odd_and_truncated_pcm() {
    for (stdout, total) in [(&[][..], 0), (&[1][..], 1), (&[0, 0, 0, 0][..], 6)] {
        assert!(matches!(
            decode_output(exited(0, stdout, total, Cleanup::Confirmed), 4),
            Err(SttError::InvalidAudio)
        ));
    }
}

#[test]
fn child_failure_timeout_and_incomplete_cleanup_release_no_pcm() {
    let pcm = [0, 0];
    assert!(matches!(
        decode_output(exited(1, &pcm, 2, Cleanup::Confirmed), 4),
        Err(SttError::InvalidAudio)
    ));
    assert!(matches!(
        decode_output(exited(0, &pcm, 2, Cleanup::Unconfirmed), 4),
        Err(SttError::Unavailable)
    ));
    assert!(matches!(
        decode_output(
            RunOutcome::TimedOut {
                capture: Captured {
                    stdout: pcm.to_vec(),
                    stdout_total: 2,
                    ..Captured::default()
                },
                cleanup: Cleanup::Confirmed,
            },
            4,
        ),
        Err(SttError::Timeout)
    ));
}
