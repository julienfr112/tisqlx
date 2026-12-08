//! Packet framing over a TCP or Unix socket, optionally upgraded to TLS.

use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufStream, ReadBuf};
use tokio::net::TcpStream;

use crate::error::{Error, Result};

const MAX_PAYLOAD: usize = 0xFF_FFFF;

/// The largest logical packet accepted from the server: 1 GiB, the highest `max_allowed_packet`
/// TiDB allows. Without a limit, a hostile server could make the client allocate without bound
/// by sending continuation frames.
const MAX_PACKET: usize = 1 << 30;

pub(crate) enum Socket {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    Tls(Box<tokio_rustls::client::TlsStream<Socket>>),
}

impl AsyncRead for Socket {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Socket::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(unix)]
            Socket::Unix(s) => Pin::new(s).poll_read(cx, buf),
            Socket::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Socket {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Socket::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(unix)]
            Socket::Unix(s) => Pin::new(s).poll_write(cx, buf),
            Socket::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Socket::Tcp(s) => Pin::new(s).poll_flush(cx),
            #[cfg(unix)]
            Socket::Unix(s) => Pin::new(s).poll_flush(cx),
            Socket::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Socket::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(unix)]
            Socket::Unix(s) => Pin::new(s).poll_shutdown(cx),
            Socket::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

pub(crate) struct PacketStream {
    // `Option` so the socket can be taken out for the TLS upgrade.
    inner: Option<BufStream<Socket>>,
    seq: u8,
    pub(crate) is_tls: bool,
    max_packet: usize,
}

impl PacketStream {
    pub(crate) fn new(socket: Socket) -> Self {
        Self { inner: Some(BufStream::new(socket)), seq: 0, is_tls: false, max_packet: MAX_PACKET }
    }

    fn io(&mut self) -> &mut BufStream<Socket> {
        self.inner.as_mut().expect("stream used after failed TLS upgrade")
    }

    pub(crate) fn take_socket(&mut self) -> Socket {
        self.inner.take().expect("socket already taken").into_inner()
    }

    pub(crate) fn replace_socket(&mut self, socket: Socket) {
        self.inner = Some(BufStream::new(socket));
    }

    /// Start a new command: sequence ids restart at zero.
    pub(crate) fn reset_seq(&mut self) {
        self.seq = 0;
    }

    /// Buffer one logical packet (splitting at 16MB) without flushing.
    pub(crate) async fn write_packet(&mut self, payload: &[u8]) -> Result<()> {
        if payload.is_empty() {
            return self.write_frame(&[]).await;
        }
        let mut last_len = 0;
        for chunk in payload.chunks(MAX_PAYLOAD) {
            self.write_frame(chunk).await?;
            last_len = chunk.len();
        }
        // An exact multiple of 16MB is terminated by an empty frame.
        if last_len == MAX_PAYLOAD {
            self.write_frame(&[]).await?;
        }
        Ok(())
    }

    async fn write_frame(&mut self, chunk: &[u8]) -> Result<()> {
        let len = chunk.len() as u32;
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let header = [len as u8, (len >> 8) as u8, (len >> 16) as u8, seq];
        let io = self.io();
        io.write_all(&header).await?;
        io.write_all(chunk).await?;
        Ok(())
    }

    pub(crate) async fn flush(&mut self) -> Result<()> {
        self.io().flush().await?;
        Ok(())
    }

    pub(crate) async fn send_packet(&mut self, payload: &[u8]) -> Result<()> {
        self.write_packet(payload).await?;
        self.flush().await
    }

    /// Read one logical packet, joining 16MB continuation frames.
    pub(crate) async fn recv_packet(&mut self) -> Result<Vec<u8>> {
        let mut payload = Vec::new();
        loop {
            let mut header = [0u8; 4];
            self.io().read_exact(&mut header).await?;
            let len = u32::from_le_bytes([header[0], header[1], header[2], 0]) as usize;
            if header[3] != self.seq {
                return Err(Error::protocol(format!(
                    "packet out of order: expected sequence id {}, got {}",
                    self.seq, header[3]
                )));
            }
            self.seq = self.seq.wrapping_add(1);
            let start = payload.len();
            if start + len > self.max_packet {
                return Err(Error::protocol(format!("server packet larger than {} bytes", self.max_packet)));
            }
            payload.resize(start + len, 0);
            self.io().read_exact(&mut payload[start..]).await?;
            if len < MAX_PAYLOAD {
                return Ok(payload);
            }
        }
    }

    pub(crate) async fn shutdown(&mut self) -> Result<()> {
        if let Some(io) = self.inner.as_mut() {
            io.shutdown().await?;
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn packets_are_split_and_joined_at_16mb() {
        let (a, b) = tokio::net::UnixStream::pair().unwrap();
        let (mut tx, mut rx) = (PacketStream::new(Socket::Unix(a)), PacketStream::new(Socket::Unix(b)));
        for (len, frames) in
            [(0, 1), (1, 1), (MAX_PAYLOAD - 1, 1), (MAX_PAYLOAD, 2), (MAX_PAYLOAD + 1, 2), (2 * MAX_PAYLOAD, 3)]
        {
            let payload: Vec<u8> = (0..len).map(|i| i as u8).collect();
            tx.reset_seq();
            rx.reset_seq();
            let (sent, received) = tokio::join!(tx.send_packet(&payload), rx.recv_packet());
            sent.unwrap();
            assert!(received.unwrap() == payload, "{len} bytes");
            assert_eq!((tx.seq, rx.seq), (frames, frames), "{len} bytes");
        }
    }

    #[tokio::test]
    async fn packets_over_the_limit_are_refused() {
        let (a, b) = tokio::net::UnixStream::pair().unwrap();
        let (mut tx, mut rx) = (PacketStream::new(Socket::Unix(a)), PacketStream::new(Socket::Unix(b)));
        rx.max_packet = MAX_PAYLOAD + 10;
        // Not awaited: the receiver stops reading at the second frame.
        tokio::spawn(async move { tx.send_packet(&vec![0; 2 * MAX_PAYLOAD]).await });
        let err = rx.recv_packet().await.unwrap_err();
        assert!(err.to_string().contains("larger than"), "{err}");
    }
}
