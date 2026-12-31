//! A daemon that accepts late: until then no process owns its end of the connection.

use super::Owners::{Nobody, Other, Own, Two, Unread};
use super::*;

/// The fixture listener first runs when the attempt waits, so the first proof always reads the
/// real process table before the connection is accepted.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn a_daemon_that_accepts_late_is_signalled() -> anyhow::Result<()> {
    for force in [false, true] {
        let seen = attempt(Scenario {
            force,
            system_table: true,
            ..REFUSING_DAEMON
        })
        .await?;
        assert_eq!(seen.outcome, Outcome::Signalled, "force={force}");
        assert!(seen.request.starts_with("POST "), "force={force}");
        assert_eq!(seen.connections, 1, "force={force}");
    }
    Ok(())
}

#[tokio::test]
async fn an_owner_that_appears_gets_one_request() -> anyhow::Result<()> {
    for force in [false, true] {
        let seen = attempt(Scenario {
            force,
            owners: &[Nobody, Nobody],
            ..REFUSING_DAEMON
        })
        .await?;
        assert_eq!(seen.outcome, Outcome::Signalled, "force={force}");
        assert_eq!(seen.request.matches("POST ").count(), 1, "force={force}");
        assert_eq!(seen.connections, 1, "force={force}");
    }
    Ok(())
}

/// Only a missing owner is waited for. After these scripts the table would name the daemon.
#[tokio::test]
async fn any_other_doubt_ends_the_wait_at_once() -> anyhow::Result<()> {
    let cases: [(&'static [Owners], Successor, Outcome); 5] = [
        (&[Nobody, Other], Successor::No, refused("owner_mismatch")),
        (
            &[Nobody, Own, Other],
            Successor::No,
            refused("owner_mismatch"),
        ),
        (&[Nobody, Two], Successor::No, refused("several_owners")),
        (
            &[Nobody, Unread, Unread, Unread],
            Successor::No,
            refused("incomplete_scan"),
        ),
        // The singleton record is read again once the owner is there.
        (
            &[Nobody],
            Successor::BeforeTheConnection,
            Outcome::IdentityChanged,
        ),
    ];
    for (index, (owners, successor, expected)) in cases.into_iter().enumerate() {
        for force in [false, true] {
            let seen = attempt(Scenario {
                force,
                owners,
                successor,
                ..REFUSING_DAEMON
            })
            .await?;
            assert_eq!(seen.outcome, expected, "case {index}, force={force}");
            assert_eq!(seen.request, "", "case {index}, force={force}");
            assert_eq!(seen.events, [""; 0], "case {index}, force={force}");
            assert_eq!(seen.connections, 1, "case {index}, force={force}");
        }
    }
    Ok(())
}

/// The clock is paused, so the wait costs no real time. Nothing is sent that it could outrun.
#[tokio::test(start_paused = true)]
async fn a_daemon_that_never_accepts_is_refused_at_the_connection_limit() -> anyhow::Result<()> {
    for force in [false, true] {
        let started = Instant::now();
        let seen = attempt(Scenario {
            force,
            owners: &[Nobody; 200],
            ..REFUSING_DAEMON
        })
        .await?;
        let waited = started.elapsed();
        assert_eq!(seen.outcome, refused("no_owner"), "force={force}");
        assert_eq!(seen.request, "", "force={force}");
        assert_eq!(seen.events, [""; 0], "force={force}");
        assert!(
            (CONNECT_LIMIT..CONNECT_LIMIT + Duration::from_secs(1)).contains(&waited),
            "force={force}: {waited:?}"
        );
    }
    Ok(())
}
