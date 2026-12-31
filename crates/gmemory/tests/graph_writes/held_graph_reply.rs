use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
};

use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Notify,
};

const MEMORY_MERGE: &[u8] = b"MERGE (m:Memory {memory_id: $memory})";
const EXISTING_RELATIONS: &[u8] = b"a.entity_key IN $keys OR b.entity_key IN $keys";

pub(super) enum ReplyFault<'a> {
    HoldMemoryMerge {
        entered: &'a Notify,
        release: &'a Notify,
    },
    RejectRelationRead(&'a AtomicBool),
}

// Same RESP2 framing as the promotion-fault relay in rebuild_seam.rs. The
// graph writer opens its connections serially, including the initial handshake.
pub(super) async fn relay(
    listener: TcpListener,
    upstream: u16,
    fault: ReplyFault<'_>,
) -> io::Result<()> {
    let mut held = false;
    loop {
        let (client, _) = listener.accept().await?;
        let (requests, mut deliver) = client.into_split();
        let (replies, mut forward) = TcpStream::connect(("127.0.0.1", upstream))
            .await?
            .into_split();
        let mut requests = BufReader::new(requests);
        let mut replies = BufReader::new(replies);
        while !requests.fill_buf().await?.is_empty() {
            let request = frame(&mut requests).await?;
            if let ReplyFault::RejectRelationRead(rejected) = fault
                && request
                    .windows(EXISTING_RELATIONS.len())
                    .any(|bytes| bytes == EXISTING_RELATIONS)
            {
                rejected.store(true, Ordering::Relaxed);
                deliver
                    .write_all(b"-ERR synthetic relation read failure\r\n")
                    .await?;
                continue;
            }
            forward.write_all(&request).await?;
            let response = frame(&mut replies).await?;
            let memory_merge = request
                .windows(MEMORY_MERGE.len())
                .any(|bytes| bytes == MEMORY_MERGE);
            if let ReplyFault::HoldMemoryMerge { entered, release } = fault
                && !held
                && response[0] != b'-'
                && memory_merge
            {
                held = true;
                entered.notify_one();
                release.notified().await;
            }
            deliver.write_all(&response).await?;
        }
    }
}

async fn frame(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut frame = Vec::new();
    let mut remaining = 1;
    while remaining > 0 {
        let start = frame.len();
        if reader.read_until(b'\n', &mut frame).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        remaining -= 1;
        if matches!(frame[start], b'*' | b'$') {
            let size = std::str::from_utf8(&frame[start + 1..])
                .ok()
                .and_then(|line| line.trim_end().parse::<i32>().ok())
                .ok_or(io::ErrorKind::InvalidData)?;
            if size > 0 && frame[start] == b'*' {
                remaining += size;
            } else if size >= 0 && frame[start] == b'$' {
                let body = frame.len();
                frame.resize(body + size as usize + 2, 0);
                reader.read_exact(&mut frame[body..]).await?;
            }
        }
    }
    Ok(frame)
}
