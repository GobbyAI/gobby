use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::ensure;
use gobby_core::write_fence::WriteFence;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::super::TOKEN;
use super::*;

fn contains(bytes: &[u8], marker: &[u8]) -> bool {
    bytes.windows(marker.len()).any(|window| window == marker)
}

async fn relay(
    mut client: TcpStream,
    mut server: TcpStream,
    lost: Arc<AtomicBool>,
) -> io::Result<()> {
    let (mut requests, mut replies) = (vec![0; 65536], vec![0; 65536]);
    let mut cancelling = false;
    loop {
        tokio::select! {
            read = client.read(&mut requests) => {
                let request = &requests[..read?];
                if request.is_empty() {
                    return Ok(());
                }
                server.write_all(request).await?;
                cancelling |= contains(request, b"UPDATE expansion_runs SET status = 'cancelled'");
                if cancelling && contains(request, b"COMMIT") && !lost.load(Ordering::Acquire) {
                    // Fail after PostgreSQL confirms the commit and before forwarding its reply.
                    let kind = server.read_u8().await?;
                    let length = server.read_u32().await?;
                    if kind != b'C' || length != 11 {
                        return Err(io::Error::other("expected a COMMIT command completion"));
                    }
                    let mut tag = [0; 7];
                    server.read_exact(&mut tag).await?;
                    if &tag != b"COMMIT\0" {
                        return Err(io::Error::other("expected a committed transaction"));
                    }
                    lost.store(true, Ordering::Release);
                    return Ok(());
                }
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

#[test]
fn cancel_with_a_lost_commit_reply_delivers_to_both_lanes_once() -> Result<()> {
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
    fixture.run(async {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let via_relay = url.replacen(
            &format!(":{port}/"),
            &format!(":{}/", listener.local_addr()?.port()),
            1,
        );
        ensure!(via_relay != url, "fixture URI must point through the relay");
        let lost_reply = Arc::clone(&lost);
        let relay_task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let server = TcpStream::connect(("127.0.0.1", port))
                    .await
                    .expect("isolated relay upstream");
                let lost_reply = Arc::clone(&lost_reply);
                tokio::spawn(async move {
                    relay(client, server, lost_reply)
                        .await
                        .expect("isolated commit relay");
                });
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
        let waiter = Arc::new(CompletionWaiter::default());
        let (runtime, _) = runtime(&pool, &waiter);
        let pending = Reads(Ok(DurableCompletion::Pending));
        let mut waiting = std::pin::pin!(waiter.wait(id, Some(Duration::from_secs(5)), &pending));
        assert_pending(waiting.as_mut());
        assert_eq!(runtime.cancel(id).await?.status, ExpansionStatus::Cancelled);
        assert!(
            lost.load(Ordering::Acquire),
            "fixture must suppress a successful COMMIT reply"
        );
        let live = waiting
            .await
            .expect("committed cancellation must notify the live waiter");
        assert_eq!(live["status"], "cancelled");
        let reads = CompletionReads::native(pool);
        assert_eq!(reads.read(id).await, Ok(DurableCompletion::Settled(live)));
        assert_eq!(notices_for(&fixture, FIRST, id), 1);

        let mut retry_wait = std::pin::pin!(waiter.wait(id, Some(Duration::from_secs(5)), &pending));
        assert_pending(retry_wait.as_mut());
        assert_eq!(runtime.cancel(id).await?.status, ExpansionStatus::Cancelled);
        assert_pending(retry_wait.as_mut());
        assert_eq!(notices_for(&fixture, FIRST, id), 1);
        relay_task.abort();
        Ok::<_, anyhow::Error>(())
    })
}
