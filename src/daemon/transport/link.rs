//! One peer link: the handshake, then framed messages.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadHalf, WriteHalf, split};

use crate::daemon::{
    node::{Node, valid_id},
    proto::{PROTOCOL_VERSION, Wire},
    transport::frame,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub node: String,
    pub name: Option<String>,
}

#[derive(Debug)]
pub struct Link<S> {
    stream: S,
    peer: Hello,
}

impl<S> Link<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// Exchange Hellos with the daemon on the other end.
    pub async fn connect(mut stream: S, node: &Node) -> io::Result<Self> {
        frame::write(
            &mut stream,
            &Wire::Hello {
                proto: PROTOCOL_VERSION,
                node: node.id.clone(),
                name: node.name.clone(),
            },
        )
        .await?;
        let peer = match frame::read(&mut stream).await? {
            Some(Wire::Hello {
                proto,
                node: peer,
                name,
            }) => {
                if proto != PROTOCOL_VERSION {
                    let reason = format!("unsupported protocol {proto}");
                    let _ = frame::write(
                        &mut stream,
                        &Wire::Bye {
                            reason: reason.clone(),
                        },
                    )
                    .await;
                    return Err(protocol(&reason));
                }
                if peer == node.id {
                    let reason = "a node cannot link to itself";
                    let _ = frame::write(
                        &mut stream,
                        &Wire::Bye {
                            reason: reason.to_owned(),
                        },
                    )
                    .await;
                    return Err(protocol(reason));
                }
                let Some(peer) = valid_id(&peer) else {
                    let reason = "invalid node id";
                    let _ = frame::write(
                        &mut stream,
                        &Wire::Bye {
                            reason: reason.to_owned(),
                        },
                    )
                    .await;
                    return Err(protocol(reason));
                };
                Hello { node: peer, name }
            }
            Some(Wire::Bye { reason }) => {
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, reason));
            }
            Some(_) => return Err(protocol("expected a hello")),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "closed before a hello",
                ));
            }
        };
        Ok(Self { stream, peer })
    }

    pub fn peer(&self) -> &Hello {
        &self.peer
    }

    pub async fn send(&mut self, wire: &Wire) -> io::Result<()> {
        frame::write(&mut self.stream, wire).await
    }

    pub async fn recv(&mut self) -> io::Result<Option<Wire>> {
        frame::read(&mut self.stream).await
    }

    /// Split the link so reading keeps going while a large frame is being
    /// written, which is what keeps two full peers from deadlocking.
    pub fn into_split(self) -> (LinkReader<S>, LinkWriter<S>) {
        let (reader, writer) = split(self.stream);
        (
            LinkReader {
                reader,
                buffer: Vec::new(),
            },
            LinkWriter { writer },
        )
    }
}

pub struct LinkReader<S> {
    reader: ReadHalf<S>,
    buffer: Vec<u8>,
}

impl<S> LinkReader<S>
where
    S: AsyncRead + Unpin,
{
    /// Read one frame. Bytes already read are kept in the buffer, so this
    /// future can be cancelled by `select!` and resumed without losing them.
    pub async fn recv(&mut self) -> io::Result<Option<Wire>> {
        loop {
            if let Some((wire, used)) = frame::parse(&self.buffer)? {
                self.buffer.drain(..used);
                return Ok(Some(wire));
            }
            let mut chunk = [0u8; 8192];
            let read = self.reader.read(&mut chunk).await?;
            if read == 0 {
                return if self.buffer.is_empty() {
                    Ok(None)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "closed in the middle of a frame",
                    ))
                };
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }
}

pub struct LinkWriter<S> {
    writer: WriteHalf<S>,
}

impl<S> LinkWriter<S>
where
    S: AsyncWrite + Unpin,
{
    pub async fn send(&mut self, wire: &Wire) -> io::Result<()> {
        frame::write(&mut self.writer, wire).await
    }
}

fn protocol(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

#[cfg(test)]
mod tests {
    use tokio::io::duplex;

    use super::*;

    fn node(id: &str) -> Node {
        Node {
            id: id.to_owned(),
            name: None,
        }
    }

    #[tokio::test]
    async fn two_links_learn_each_other_and_then_talk() {
        let (a, b) = duplex(4096);
        let (node_a, node_b) = (node("node-a"), node("node-b"));
        let (a, b) = tokio::join!(Link::connect(a, &node_a), Link::connect(b, &node_b));
        let (mut a, mut b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.peer().node, "node-b");
        assert_eq!(b.peer().node, "node-a");

        a.send(&Wire::Ping { t: 7 }).await.unwrap();
        assert_eq!(b.recv().await.unwrap(), Some(Wire::Ping { t: 7 }));
    }

    #[tokio::test]
    async fn a_version_mismatch_is_refused() {
        let (mut remote, local) = duplex(4096);
        frame::write(
            &mut remote,
            &Wire::Hello {
                proto: PROTOCOL_VERSION + 1,
                node: "node-b".to_owned(),
                name: None,
            },
        )
        .await
        .unwrap();

        let err = Link::connect(local, &node("node-a")).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(matches!(
            frame::read(&mut remote).await.unwrap(),
            Some(Wire::Hello { .. })
        ));
        assert!(matches!(
            frame::read(&mut remote).await.unwrap(),
            Some(Wire::Bye { .. })
        ));
    }

    #[tokio::test]
    async fn a_node_cannot_link_to_itself() {
        let (a, b) = duplex(4096);
        let node_a = node("node-a");
        let (a, b) = tokio::join!(Link::connect(a, &node_a), Link::connect(b, &node_a));
        assert!(a.is_err());
        assert!(b.is_err());
    }

    #[tokio::test]
    async fn a_partial_frame_survives_a_cancelled_read() {
        use tokio::io::AsyncWriteExt;
        let (ours, mut theirs) = duplex(64);
        let link = Link {
            stream: ours,
            peer: Hello {
                node: "node-b".to_owned(),
                name: None,
            },
        };
        let (mut reader, _writer) = link.into_split();
        let body = serde_json::to_vec(&Wire::Ping { t: 7 }).unwrap();
        let mut bytes = (body.len() as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(&body);
        theirs.write_all(&bytes[..6]).await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), reader.recv())
                .await
                .is_err()
        );
        theirs.write_all(&bytes[6..]).await.unwrap();
        assert_eq!(reader.recv().await.unwrap(), Some(Wire::Ping { t: 7 }));
    }

    #[tokio::test]
    async fn a_bad_node_id_is_refused() {
        let (mut remote, local) = duplex(4096);
        frame::write(
            &mut remote,
            &Wire::Hello {
                proto: PROTOCOL_VERSION,
                node: "../node-b".to_owned(),
                name: None,
            },
        )
        .await
        .unwrap();
        let err = Link::connect(local, &node("node-a")).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(matches!(
            frame::read(&mut remote).await.unwrap(),
            Some(Wire::Hello { .. })
        ));
        assert!(matches!(
            frame::read(&mut remote).await.unwrap(),
            Some(Wire::Bye { .. })
        ));
    }
}
