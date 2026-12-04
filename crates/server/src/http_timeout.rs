//! HTTP header-read and idle-connection timeouts for direct self-hosting
//! (slowloris defense when serving without a reverse proxy).

use axum::serve::Listener;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, Sleep};

/// Maximum time to receive complete HTTP request headers (from connection open
/// on the first request, or from the first byte of a subsequent keep-alive request).
pub(crate) const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum idle time between keep-alive requests on an open connection.
pub(crate) const KEEPALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) struct TimedListener {
    inner: TcpListener,
    header_timeout: Duration,
    keepalive_timeout: Duration,
}

impl TimedListener {
    pub(crate) fn new(inner: TcpListener) -> Self {
        Self::with_timeouts(inner, HEADER_READ_TIMEOUT, KEEPALIVE_IDLE_TIMEOUT)
    }

    pub(crate) fn with_timeouts(inner: TcpListener, header_timeout: Duration, keepalive_timeout: Duration) -> Self {
        Self {
            inner,
            header_timeout,
            keepalive_timeout,
        }
    }
}

impl Listener for TimedListener {
    type Io = TimedStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, addr) = Listener::accept(&mut self.inner).await;
        let _ = stream.set_nodelay(true);
        (TimedStream::new(stream, self.header_timeout, self.keepalive_timeout), addr)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

enum Phase {
    /// New TCP connection waiting for the first byte of its first request.
    Initial,
    /// Receiving request headers; deadline does not reset on drip-fed bytes.
    ReadingHeaders { tail: [u8; 3], tail_len: usize },
    /// Complete headers received; body uploads are bounded by `admission::UPLOAD_WAIT`.
    RequestActive,
    /// Response written; waiting for the next keep-alive request (timer armed lazily on read).
    KeepAliveIdle { armed: bool },
}

pub(crate) struct TimedStream {
    inner: TcpStream,
    header_timeout: Duration,
    keepalive_timeout: Duration,
    phase: Phase,
    sleep: Pin<Box<Sleep>>,
}

impl TimedStream {
    fn new(inner: TcpStream, header_timeout: Duration, keepalive_timeout: Duration) -> Self {
        Self {
            inner,
            header_timeout,
            keepalive_timeout,
            phase: Phase::Initial,
            sleep: Box::pin(tokio::time::sleep(header_timeout)),
        }
    }

    fn note_response_write(&mut self, first_chunk: &[u8]) {
        if !first_chunk.is_empty() && !first_chunk.starts_with(b"HTTP/1.1 100 ") {
            self.phase = Phase::KeepAliveIdle { armed: false };
        }
    }
}

/// Scans `tail[..tail_len]` followed by `chunk` for an HTTP header terminator
/// (`\r\n\r\n` or `\n\n`), updating `tail` with the trailing up-to-3 bytes.
fn scan_header_end(tail: &mut [u8; 3], tail_len: &mut usize, chunk: &[u8]) -> bool {
    let mut window = [0u8; 4];
    let mut wlen = *tail_len;
    window[..wlen].copy_from_slice(&tail[..wlen]);
    for &b in chunk {
        if wlen < 4 {
            window[wlen] = b;
            wlen += 1;
        } else {
            window.copy_within(1..4, 0);
            window[3] = b;
        }
        if (wlen >= 2 && window[wlen - 2..wlen] == *b"\n\n") || (wlen == 4 && window == *b"\r\n\r\n") {
            return true;
        }
    }
    let keep = wlen.min(3);
    tail[..keep].copy_from_slice(&window[wlen - keep..wlen]);
    *tail_len = keep;
    false
}

impl AsyncRead for TimedStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if matches!(this.phase, Phase::Initial | Phase::ReadingHeaders { .. }) && this.sleep.is_elapsed() {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "HTTP header read timeout")));
        }
        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let got = &buf.filled()[before..];
                if !got.is_empty() {
                    match &mut this.phase {
                        Phase::Initial => {
                            let (mut tail, mut tail_len) = ([0u8; 3], 0usize);
                            if scan_header_end(&mut tail, &mut tail_len, got) {
                                this.phase = Phase::RequestActive;
                            } else {
                                this.phase = Phase::ReadingHeaders { tail, tail_len };
                            }
                        }
                        Phase::KeepAliveIdle { .. } => {
                            this.sleep.as_mut().reset(Instant::now() + this.header_timeout);
                            let (mut tail, mut tail_len) = ([0u8; 3], 0usize);
                            if scan_header_end(&mut tail, &mut tail_len, got) {
                                this.phase = Phase::RequestActive;
                            } else {
                                this.phase = Phase::ReadingHeaders { tail, tail_len };
                            }
                        }
                        Phase::ReadingHeaders { tail, tail_len } => {
                            if scan_header_end(tail, tail_len, got) {
                                this.phase = Phase::RequestActive;
                            }
                        }
                        Phase::RequestActive => {}
                    }
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => match &mut this.phase {
                Phase::RequestActive => Poll::Pending,
                Phase::KeepAliveIdle { armed } => {
                    if !*armed {
                        *armed = true;
                        this.sleep.as_mut().reset(Instant::now() + this.keepalive_timeout);
                    }
                    match this.sleep.as_mut().poll(cx) {
                        Poll::Ready(()) => Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "HTTP keep-alive idle timeout"))),
                        Poll::Pending => Poll::Pending,
                    }
                }
                Phase::Initial | Phase::ReadingHeaders { .. } => match this.sleep.as_mut().poll(cx) {
                    Poll::Ready(()) => Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "HTTP header read timeout"))),
                    Poll::Pending => Poll::Pending,
                },
            },
        }
    }
}

impl AsyncWrite for TimedStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.note_response_write(buf);
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        if let Some(first) = bufs.iter().find(|b| !b.is_empty()) {
            self.note_response_write(first);
        }
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};

    async fn write_all(stream: &TcpStream, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            stream.writable().await?;
            match stream.try_write(bytes) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "closed")),
                Ok(n) => bytes = &bytes[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    async fn read_some(stream: &TcpStream, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            stream.readable().await?;
            match stream.try_read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(e),
            }
        }
    }

    #[test]
    fn header_end_scanner_handles_split_terminators() {
        let (mut tail, mut len) = ([0u8; 3], 0);
        assert!(!scan_header_end(&mut tail, &mut len, b"GET / HTTP/1.1\r"));
        assert!(!scan_header_end(&mut tail, &mut len, b"\nHost: a\r\n"));
        assert!(!scan_header_end(&mut tail, &mut len, b"\r"));
        assert!(scan_header_end(&mut tail, &mut len, b"\n"));

        let (mut tail, mut len) = ([0u8; 3], 0);
        assert!(!scan_header_end(&mut tail, &mut len, b"GET / HTTP/1.1\n"));
        assert!(scan_header_end(&mut tail, &mut len, b"\n"));
    }

    #[tokio::test]
    async fn slowloris_drip_and_idle_connections_time_out_while_normal_requests_succeed() {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let listener = TimedListener::with_timeouts(tcp, Duration::from_millis(120), Duration::from_millis(200));
        let app = Router::new().route("/ok", get(|| async { "ok" }));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Normal HTTP/1.1 keep-alive request succeeds (twice on same socket).
        let client = TcpStream::connect(addr).await.unwrap();
        for _ in 0..2 {
            write_all(&client, b"GET /ok HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
            let mut buf = [0u8; 256];
            let n = tokio::time::timeout(Duration::from_secs(2), read_some(&client, &mut buf))
                .await
                .unwrap()
                .unwrap();
            let resp = std::str::from_utf8(&buf[..n]).unwrap();
            assert!(resp.contains("200 OK") && resp.ends_with("ok"), "{resp:?}");
        }

        // 2. Slowloris drip-fed header is closed after header_timeout (~120ms).
        let slow = TcpStream::connect(addr).await.unwrap();
        write_all(&slow, b"GET /ok HTTP/1.1\r\n").await.unwrap();
        let started = std::time::Instant::now();
        let mut closed = false;
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            if write_all(&slow, b"X-Drip: a\r\n").await.is_err() {
                closed = true;
                break;
            }
            let mut buf = [0u8; 16];
            if let Ok(Ok(0) | Err(_)) = tokio::time::timeout(Duration::from_millis(1), read_some(&slow, &mut buf)).await {
                closed = true;
                break;
            }
        }
        assert!(closed, "drip-fed slowloris header was not closed");
        assert!(started.elapsed() < Duration::from_secs(1));

        // 3. Silent connection is closed after header_timeout.
        let silent = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(2), read_some(&silent, &mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0, "silent connection must be closed by server");

        server.abort();
    }
}
