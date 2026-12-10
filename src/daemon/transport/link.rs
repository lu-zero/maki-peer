//! One peer link: the handshake, then framed messages.

use std::io;

use tokio::io::{AsyncRead, AsyncWrite};

use crate::daemon::{
    node::Node,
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
}
