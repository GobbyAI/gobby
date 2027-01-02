use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::ensure;
use gobby_core::write_fence::WriteFence;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use super::super::TOKEN;
use super::*;

/// The code of PostgreSQL's `SSLRequest` packet.
const SSL_REQUEST: u32 = 80_877_103;

fn contains(bytes: &[u8], marker: &[u8]) -> bool {
    bytes.windows(marker.len()).any(|window| window == marker)
}

async fn relay(
    mut client: TcpStream,
    mut server: TcpStream,
    lost: Arc<AtomicBool>,
    after_commit: Option<(Arc<Pool>, Uuid)>,
) -> io::Result<()> {
    // Packets before the startup have a length but no type byte. The pool asks for TLS first;
    // the relay declines it, because it must read the messages.
    loop {
        let size = client.read_u32().await?;
        if !(8..=65536).contains(&size) {
            return Err(io::Error::other("invalid fixture startup packet length"));
        }
        let mut startup = vec![0; size as usize - 4];
        client.read_exact(&mut startup).await?;
        if startup == SSL_REQUEST.to_be_bytes() {
            client.write_all(b"N").await?;
            continue;
        }
        server.write_u32(size).await?;
        server.write_all(&startup).await?;
        break;
    }

    let (mut requests, mut replies) = (vec![0; 65536], vec![0; 65536]);
    let mut pending = Vec::new();
    let mut cancelling = false;
    loop {
        tokio::select! {
            read = client.read(&mut requests) => {
                let request = &requests[..read?];
                if request.is_empty() {
                    return Ok(());
                }
                pending.extend_from_slice(request);
                let mut rest = pending.as_slice();
                while let Some(header) = rest.first_chunk::<5>() {
                    let length = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
                    if !(4..=1_048_576).contains(&length) {
                        return Err(io::Error::other("invalid fixture message length"));
                    }
                    let size = length as usize + 1;
                    let Some(frame) = rest.get(..size) else {
                        break;
                    };
                    let payload = &frame[5..];
                    server.write_all(frame).await?;
                    cancelling |= matches!(header[0], b'P' | b'Q')
                        && contains(payload, b"UPDATE expansion_runs SET status = 'cancelled'");
                    if cancelling && header[0] == b'Q' && payload == b"COMMIT\0"
                        && !lost.load(Ordering::Acquire)
                    {
                        confirm_commit(&mut server).await?;
                        if let Some((pool, id)) = after_commit {
                            write_checkpoint(&pool, id).await?;
                        }
                        lost.store(true, Ordering::Release);
                        return Ok(());
                    }
                    rest = &rest[size..];
                }
                let forwarded = pending.len() - rest.len();
                pending.drain(..forwarded);
            }
            read = server.read(&mut replies) => {
                let reply = &replies[..read?];
                if reply.is_empty() {
                    return Ok(());
                }
                client.write_all(reply).await?;
            }
        }
    }
}

async fn confirm_commit(server: &mut TcpStream) -> io::Result<()> {
    loop {
        let kind = server.read_u8().await?;
        let length = server.read_u32().await?;
        if !(4..=65536).contains(&length) {
            return Err(io::Error::other("invalid fixture reply length"));
        }
        let mut payload = vec![0; length as usize - 4];
        server.read_exact(&mut payload).await?;
        match kind {
            // Replies to the closed prepared statements, sent ahead of the COMMIT.
            b'3' | b'Z' => {}
            b'C' if payload == b"COMMIT\0" => return Ok(()),
            _ => return Err(io::Error::other("expected a committed transaction")),
        }
    }
}

/// Another writer's change to the cancelled row. It leaves the status and the end time alone.
async fn write_checkpoint(pool: &Pool, id: Uuid) -> io::Result<()> {
    let changed = pool
        .fenced_transaction(None, async |tx| {
            tx.execute(
                "UPDATE expansion_runs
                 SET checkpoints_json = COALESCE(checkpoints_json, '{}'::jsonb)
                         || jsonb_build_object('fixture', true),
                     updated_at = NOW()
                 WHERE id = $1 AND status = 'cancelled'",
                &[&id],
            )
            .await
        })
        .await
        .map_err(io::Error::other)?;
    if changed == 1 {
        Ok(())
    } else {
        Err(io::Error::other("expected a committed cancellation"))
    }
}

#[test]
fn cancel_with_a_lost_commit_reply_delivers_to_both_lanes_once() -> Result<()> {
    lose_the_commit_reply(false)
}

#[test]
fn cancel_with_a_lost_commit_reply_delivers_after_a_later_checkpoint_write() -> Result<()> {
    lose_the_commit_reply(true)
}

fn lose_the_commit_reply(checkpoint_write: bool) -> Result<()> {
    let fixture = fixture();
    let id = run(&fixture, "running", 0, false);
    fixture.query(
        "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
        &[&id, &FIRST],
    );
    let url = fixture._database.url();
    let config: tokio_postgres::Config = url.parse()?;
    let port = *config.get_ports().first().context("isolated hub port")?;
    let lost = Arc::new(AtomicBool::new(false));
    let after_commit = checkpoint_write.then(|| (pool(&fixture), id));
    let waiter = Arc::new(CompletionWaiter::default());
    let pending = Reads(Ok(DurableCompletion::Pending));
    let (runtime, relay_task) = fixture.run(async {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let via_relay = url.replacen(
            &format!(":{port}/"),
            &format!(":{}/", listener.local_addr()?.port()),
            1,
        );
        ensure!(via_relay != url, "fixture URI must point through the relay");
        let lost_reply = Arc::clone(&lost);
        let relay_task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    connection = listener.accept() => {
                        let (client, _) = connection.expect("fixture relay accept");
                        let lost_reply = Arc::clone(&lost_reply);
                        let after_commit = after_commit.clone();
                        connections.spawn(async move {
                            let server = TcpStream::connect(("127.0.0.1", port)).await?;
                            relay(client, server, lost_reply, after_commit).await
                        });
                    }
                    Some(result) = connections.join_next() => {
                        result.expect("fixture relay task").expect("isolated commit relay");
                    }
                }
            }
        });
        let pool = Arc::new(
            Pool::build(
                &via_relay,
                PoolSettings {
                    application_name: "gobby-gdaemon-expansion-lost-commit".into(),
                    max_size: 2,
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new(TOKEN, 1)),
        );
        let (runtime, _) = runtime(&pool, &waiter);
        let mut waiting = std::pin::pin!(waiter.wait(id, Some(Duration::from_secs(5)), &pending));
        assert_pending(waiting.as_mut());
        let cancelled = runtime.cancel(id).await;
        assert!(
            lost.load(Ordering::Acquire),
            "fixture must suppress a successful COMMIT reply"
        );
        assert_eq!(cancelled?.status, ExpansionStatus::Cancelled);
        let live = waiting
            .await
            .expect("committed cancellation must notify the live waiter");
        assert_eq!(live["status"], "cancelled");
        let reads = CompletionReads::native(pool);
        assert_eq!(reads.read(id).await, Ok(DurableCompletion::Settled(live)));
        Ok::<_, anyhow::Error>((runtime, relay_task))
    })?;
    assert_eq!(notices_for(&fixture, FIRST, id), 1);

    fixture.run(async {
        let mut retry_wait =
            std::pin::pin!(waiter.wait(id, Some(Duration::from_secs(5)), &pending));
        assert_pending(retry_wait.as_mut());
        assert_eq!(runtime.cancel(id).await?.status, ExpansionStatus::Cancelled);
        assert_pending(retry_wait.as_mut());
        relay_task.abort();
        assert!(
            relay_task
                .await
                .expect_err("fixture relay stopped")
                .is_cancelled()
        );
        Ok::<_, anyhow::Error>(())
    })?;
    assert_eq!(notices_for(&fixture, FIRST, id), 1);
    Ok(())
}
