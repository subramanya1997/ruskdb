//! How many connections clients have open.

use std::io::{IoSlice, Result};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::task::{Context, Poll};

use axum::serve::Listener;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[derive(Debug, Default)]
pub struct Connections {
    open: AtomicU64,
    opened: AtomicU64,
}

impl Connections {
    /// How many there are, and how many there have been with these.
    pub fn read(&self) -> (u64, u64) {
        (self.open.load(Relaxed), self.opened.load(Relaxed))
    }

    /// Counts what `listener` accepts from now on.
    pub fn of<L>(self: &Arc<Self>, listener: L) -> Counting<L> {
        Counting { listener, connections: self.clone() }
    }
}

pub struct Counting<L> {
    listener: L,
    connections: Arc<Connections>,
}

impl<L: Listener> Listener for Counting<L> {
    type Io = Counted<L::Io>;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, address) = self.listener.accept().await;
        self.connections.open.fetch_add(1, Relaxed);
        self.connections.opened.fetch_add(1, Relaxed);
        (Counted { io, _open: Open(self.connections.clone()) }, address)
    }

    fn local_addr(&self) -> Result<Self::Addr> {
        self.listener.local_addr()
    }
}

struct Open(Arc<Connections>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Relaxed);
    }
}

/// A connection that counts as open until it is dropped.
pub struct Counted<I> {
    io: I,
    _open: Open,
}

impl<I: AsyncRead + Unpin> AsyncRead for Counted<I> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, to: &mut ReadBuf<'_>) -> Poll<Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, to)
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for Counted<I> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, from: &[u8]) -> Poll<Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, from)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        from: &[IoSlice<'_>],
    ) -> Poll<Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, from)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    #[tokio::test]
    async fn connections_count_until_they_are_closed() {
        let connections: Arc<Connections> = Arc::default();
        let mut listener = connections.of(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let address = listener.local_addr().unwrap();
        let mut clients = Vec::new();
        for n in 1..=2 {
            let mut client = TcpStream::connect(address).await.unwrap();
            let (mut server, _) = listener.accept().await;
            assert_eq!(connections.read(), (n, n));
            client.write_all(b"ping").await.unwrap();
            let mut said = [0; 4];
            server.read_exact(&mut said).await.unwrap();
            server.write_all(&said).await.unwrap();
            client.read_exact(&mut said).await.unwrap();
            assert_eq!(&said, b"ping");
            clients.push((client, server));
        }
        clients.pop();
        assert_eq!(connections.read(), (1, 2));
        clients.clear();
        assert_eq!(connections.read(), (0, 2));
    }
}
