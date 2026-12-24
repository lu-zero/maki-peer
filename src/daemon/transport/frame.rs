//! Length-prefixed JSON frames, the only thing that crosses a link.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::daemon::proto::Wire;

/// A record is capped near 266 KiB, so a megabyte leaves room.
pub const MAX_FRAME: usize = 1024 * 1024;

pub async fn write<W>(writer: &mut W, wire: &Wire) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let body =
        serde_json::to_vec(wire).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame is too large",
        ));
    }
    writer.write_all(&(body.len() as u32).to_be_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await
}

/// Parse one frame already buffered. Returns the message and how many bytes
/// it used, or `None` when more bytes are needed.
pub fn parse(buffer: &[u8]) -> io::Result<Option<(Wire, usize)>> {
    if buffer.len() < 4 {
        return Ok(None);
    }
    let length = u32::from_be_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
    if length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame is too large",
        ));
    }
    let end = 4 + length;
    if buffer.len() < end {
        return Ok(None);
    }
    let wire = serde_json::from_slice(&buffer[4..end])
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(Some((wire, end)))
}

/// Read one frame. `None` means the other side closed cleanly.
pub async fn read<R>(reader: &mut R) -> io::Result<Option<Wire>>
where
    R: AsyncRead + Unpin,
{
    let mut length = [0u8; 4];
    match reader.read_exact(&mut length).await {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame is too large",
        ));
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::io::duplex;

    use super::*;

    fn samples() -> Vec<Wire> {
        vec![
            Wire::Hello {
                proto: 1,
                node: "node-a".to_owned(),
                name: Some("desk".to_owned()),
            },
            Wire::Presence {
                upsert: vec![json!({ "id": "mk-1" })],
                remove: vec!["mk-2".to_owned()],
            },
            Wire::Message {
                id: "m1".to_owned(),
                to: "mk-1".to_owned(),
                remaining_ms: 1000,
                record: json!({ "id": "m1" }),
            },
            Wire::Ack {
                to: "mk-1".to_owned(),
                id: "m1".to_owned(),
            },
            Wire::Ping { t: 1 },
            Wire::Pong { t: 1 },
            Wire::Bye {
                reason: "done".to_owned(),
            },
        ]
    }

    #[tokio::test]
    async fn every_message_round_trips() {
        let (mut a, mut b) = duplex(4096);
        for wire in samples() {
            write(&mut a, &wire).await.unwrap();
            assert_eq!(read(&mut b).await.unwrap(), Some(wire));
        }
    }

    #[tokio::test]
    async fn a_closed_stream_reads_as_none() {
        let (a, mut b) = duplex(64);
        drop(a);
        assert_eq!(read(&mut b).await.unwrap(), None);
    }

    #[tokio::test]
    async fn an_oversized_length_is_rejected() {
        let (mut a, mut b) = duplex(64);
        let length = (MAX_FRAME as u32 + 1).to_be_bytes();
        tokio::io::AsyncWriteExt::write_all(&mut a, &length)
            .await
            .unwrap();
        let err = read(&mut b).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
