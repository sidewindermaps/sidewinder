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

/// Maximum write/flush inactivity time while sending an HTTP response.
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum idle time between keep-alive requests on an open connection.
pub(crate) const KEEPALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) struct TimedListener {
    inner: TcpListener,
    header_timeout: Duration,
    write_timeout: Duration,
    keepalive_timeout: Duration,
}

impl TimedListener {
    pub(crate) fn new(inner: TcpListener) -> Self {
        Self::with_all_timeouts(inner, HEADER_READ_TIMEOUT, WRITE_TIMEOUT, KEEPALIVE_IDLE_TIMEOUT)
    }

    #[cfg(test)]
    pub(crate) fn with_timeouts(inner: TcpListener, header_timeout: Duration, keepalive_timeout: Duration) -> Self {
        Self::with_all_timeouts(inner, header_timeout, WRITE_TIMEOUT, keepalive_timeout)
    }

    pub(crate) fn with_all_timeouts(inner: TcpListener, header_timeout: Duration, write_timeout: Duration, keepalive_timeout: Duration) -> Self {
        Self {
            inner,
            header_timeout,
            write_timeout,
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
        (TimedStream::new(stream, self.header_timeout, self.write_timeout, self.keepalive_timeout), addr)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

enum Phase {
    /// New TCP connection waiting for the first byte of its first request.
    Initial,
    /// Receiving request headers; deadline does not reset on drip-fed bytes.
    ReadingHeaders { started: bool, tail: [u8; 3], tail_len: usize },
    /// Complete headers received; body uploads are bounded by `admission::UPLOAD_WAIT`.
    RequestActive,
    /// Writing/flushing response bytes; inactivity on write/flush arms `write_timeout`.
    WritingResponse { write_armed: bool },
    /// Response flushed; waiting for the next keep-alive request (timer armed lazily on read).
    KeepAliveIdle { armed: bool },
}

pub(crate) struct TimedStream {
    inner: TcpStream,
    header_timeout: Duration,
    write_timeout: Duration,
    keepalive_timeout: Duration,
    phase: Phase,
    sleep: Pin<Box<Sleep>>,
}

impl TimedStream {
    fn new(inner: TcpStream, header_timeout: Duration, write_timeout: Duration, keepalive_timeout: Duration) -> Self {
        Self {
            inner,
            header_timeout,
            write_timeout,
            keepalive_timeout,
            phase: Phase::Initial,
            sleep: Box::pin(tokio::time::sleep(header_timeout)),
        }
    }

    fn note_response_write(&mut self, first_chunk: &[u8]) {
        if !first_chunk.is_empty() && !first_chunk.starts_with(b"HTTP/1.1 100 ") && !matches!(self.phase, Phase::WritingResponse { .. }) {
            self.phase = Phase::WritingResponse { write_armed: false };
        }
    }

    fn reset_write_inactivity(&mut self) {
        if let Phase::WritingResponse { write_armed } = &mut self.phase {
            *write_armed = false;
        }
    }

    fn poll_write_timeout(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Phase::WritingResponse { write_armed } = &mut self.phase {
            if !*write_armed {
                *write_armed = true;
                self.sleep.as_mut().reset(Instant::now() + self.write_timeout);
            }
            if self.sleep.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "HTTP response write timeout")));
            }
        }
        Poll::Pending
    }
}

/// Scans `tail[..tail_len]` followed by `chunk` for an HTTP header terminator
/// (`\r\n\r\n` or `\n\n`) only after a non-`\r`/non-`\n` request byte has been
/// observed (`*started == true`), ignoring leading empty lines per RFC 9112 §2.2.
fn scan_header_end(started: &mut bool, tail: &mut [u8; 3], tail_len: &mut usize, chunk: &[u8]) -> bool {
    let mut window = [0u8; 4];
    let mut wlen = *tail_len;
    window[..wlen].copy_from_slice(&tail[..wlen]);
    for &b in chunk {
        if !*started {
            if b == b'\r' || b == b'\n' {
                continue;
            }
            *started = true;
        }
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
                            let (mut started, mut tail, mut tail_len) = (false, [0u8; 3], 0usize);
                            if scan_header_end(&mut started, &mut tail, &mut tail_len, got) {
                                this.phase = Phase::RequestActive;
                            } else {
                                this.phase = Phase::ReadingHeaders { started, tail, tail_len };
                            }
                        }
                        Phase::KeepAliveIdle { .. } => {
                            this.sleep.as_mut().reset(Instant::now() + this.header_timeout);
                            let (mut started, mut tail, mut tail_len) = (false, [0u8; 3], 0usize);
                            if scan_header_end(&mut started, &mut tail, &mut tail_len, got) {
                                this.phase = Phase::RequestActive;
                            } else {
                                this.phase = Phase::ReadingHeaders { started, tail, tail_len };
                            }
                        }
                        Phase::ReadingHeaders { started, tail, tail_len } => {
                            if scan_header_end(started, tail, tail_len, got) {
                                this.phase = Phase::RequestActive;
                            }
                        }
                        Phase::RequestActive | Phase::WritingResponse { .. } => {}
                    }
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => match &mut this.phase {
                Phase::RequestActive | Phase::WritingResponse { .. } => Poll::Pending,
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
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => {
                if n > 0 {
                    self.reset_write_inactivity();
                }
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => match self.poll_write_timeout(cx) {
                Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
                _ => Poll::Pending,
            },
        }
    }

    fn poll_write_vectored(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        if let Some(first) = bufs.iter().find(|b| !b.is_empty()) {
            self.note_response_write(first);
        }
        match Pin::new(&mut self.inner).poll_write_vectored(cx, bufs) {
            Poll::Ready(Ok(n)) => {
                if n > 0 {
                    self.reset_write_inactivity();
                }
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => match self.poll_write_timeout(cx) {
                Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
                _ => Poll::Pending,
            },
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.inner).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                if matches!(self.phase, Phase::WritingResponse { .. }) {
                    self.phase = Phase::KeepAliveIdle { armed: false };
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => match self.poll_write_timeout(cx) {
                Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
                _ => Poll::Pending,
            },
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.inner).poll_shutdown(cx) {
            Poll::Ready(res) => Poll::Ready(res),
            Poll::Pending => match self.poll_write_timeout(cx) {
                Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
                _ => Poll::Pending,
            },
        }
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
    fn header_end_scanner_handles_split_terminators_and_ignores_leading_crlf() {
        let (mut started, mut tail, mut len) = (false, [0u8; 3], 0);
        assert!(!scan_header_end(&mut started, &mut tail, &mut len, b"\r\n\r\n"));
        assert!(!started);
        assert!(!scan_header_end(&mut started, &mut tail, &mut len, b"\n\n"));
        assert!(!started);
        assert!(!scan_header_end(&mut started, &mut tail, &mut len, b"GET / HTTP/1.1\r"));
        assert!(started);
        assert!(!scan_header_end(&mut started, &mut tail, &mut len, b"\nHost: a\r\n"));
        assert!(!scan_header_end(&mut started, &mut tail, &mut len, b"\r"));
        assert!(scan_header_end(&mut started, &mut tail, &mut len, b"\n"));

        let (mut started, mut tail, mut len) = (false, [0u8; 3], 0);
        assert!(!scan_header_end(&mut started, &mut tail, &mut len, b"\r\nGET / HTTP/1.1\n"));
        assert!(started);
        assert!(scan_header_end(&mut started, &mut tail, &mut len, b"\n"));
    }

    async fn read_http_ok(stream: &TcpStream) {
        let mut received = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            let n = tokio::time::timeout(Duration::from_secs(2), read_some(stream, &mut buf))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0, "connection closed before full 200 OK response");
            received.extend_from_slice(&buf[..n]);
            if received.ends_with(b"\r\n\r\nok") {
                let text = std::str::from_utf8(&received).unwrap();
                assert!(text.contains("200 OK"), "{text:?}");
                return;
            }
        }
    }

    #[tokio::test]
    async fn leading_crlf_silence_hits_header_timeout_on_fresh_and_keepalive_while_idle_uses_keepalive_timeout() {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let listener = TimedListener::with_timeouts(tcp, Duration::from_millis(80), Duration::from_millis(350));
        let app = Router::new().route("/ok", get(|| async { "ok" }));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Fresh socket sending only leading CRLFs + silence times out at header_timeout (~80ms), not keepalive_timeout (350ms).
        let fresh = TcpStream::connect(addr).await.unwrap();
        write_all(&fresh, b"\r\n\r\n").await.unwrap();
        let started = std::time::Instant::now();
        let mut buf = [0u8; 256];
        let n = tokio::time::timeout(Duration::from_millis(250), read_some(&fresh, &mut buf))
            .await
            .expect("fresh leading-CRLF connection did not hit header_timeout")
            .unwrap();
        assert_eq!(n, 0);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(50) && elapsed < Duration::from_millis(250),
            "unexpected fresh timeout duration: {elapsed:?}"
        );

        // 2. Keep-alive socket after a completed request: sending leading CRLFs + silence hits header_timeout (~80ms).
        let keep = TcpStream::connect(addr).await.unwrap();
        write_all(&keep, b"GET /ok HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
        read_http_ok(&keep).await;
        write_all(&keep, b"\r\n\r\n").await.unwrap();
        let ka_started = std::time::Instant::now();
        let n = tokio::time::timeout(Duration::from_millis(250), read_some(&keep, &mut buf))
            .await
            .expect("keep-alive leading-CRLF connection did not hit header_timeout")
            .unwrap();
        assert_eq!(n, 0);
        let ka_elapsed = ka_started.elapsed();
        assert!(
            ka_elapsed >= Duration::from_millis(50) && ka_elapsed < Duration::from_millis(250),
            "unexpected keep-alive leading-CRLF timeout duration: {ka_elapsed:?}"
        );

        // 3. Normal idle keep-alive socket stays open past header_timeout (80ms) and closes at keepalive_timeout (~350ms).
        let idle = TcpStream::connect(addr).await.unwrap();
        write_all(&idle, b"GET /ok HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
        read_http_ok(&idle).await;
        let idle_started = std::time::Instant::now();
        let n = tokio::time::timeout(Duration::from_secs(2), read_some(&idle, &mut buf)).await.unwrap().unwrap();
        assert_eq!(n, 0);
        assert!(
            idle_started.elapsed() >= Duration::from_millis(250),
            "idle keep-alive closed too early at {:?}",
            idle_started.elapsed()
        );

        server.abort();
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

    #[tokio::test]
    async fn stalled_write_times_out_while_slow_active_response_outlives_keepalive_timeout() {
        use tokio::net::TcpSocket;

        // Large payload (> typical TCP send+recv buffers) so the server stays in
        // `WritingResponse` across multiple `poll_write` cycles before `poll_flush`.
        let payload = axum::body::Bytes::from(vec![b'x'; 8 * 1024 * 1024]);
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let listener = TimedListener::with_all_timeouts(tcp, Duration::from_millis(200), Duration::from_millis(180), Duration::from_millis(70));
        let body = payload.clone();
        let app = Router::new().route(
            "/big",
            get(move || {
                let body = body.clone();
                async move { body }
            }),
        );
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            let _ = axum::serve(TimedNotifyListener { inner: listener, done_tx }, app).await;
        });

        struct TimedNotifyListener {
            inner: TimedListener,
            done_tx: tokio::sync::mpsc::UnboundedSender<()>,
        }
        impl Listener for TimedNotifyListener {
            type Io = NotifyDropStream;
            type Addr = SocketAddr;
            async fn accept(&mut self) -> (Self::Io, Self::Addr) {
                let (s, a) = self.inner.accept().await;
                (
                    NotifyDropStream {
                        inner: s,
                        done_tx: self.done_tx.clone(),
                    },
                    a,
                )
            }
            fn local_addr(&self) -> io::Result<Self::Addr> {
                self.inner.local_addr()
            }
        }
        struct NotifyDropStream {
            inner: TimedStream,
            done_tx: tokio::sync::mpsc::UnboundedSender<()>,
        }
        impl Drop for NotifyDropStream {
            fn drop(&mut self) {
                let _ = self.done_tx.send(());
            }
        }
        impl AsyncRead for NotifyDropStream {
            fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_read(cx, buf)
            }
        }
        impl AsyncWrite for NotifyDropStream {
            fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
                Pin::new(&mut self.inner).poll_write(cx, buf)
            }
            fn poll_write_vectored(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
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

        // 1. Slow-ish active reader: reads in small chunks over > keepalive_timeout (70ms),
        //    but each pause (< 180ms write_timeout) stays well under write_timeout.
        //    Response must complete intact without keepalive timeout firing mid-write.
        let sock = TcpSocket::new_v4().unwrap();
        let _ = sock.set_recv_buffer_size(16 * 1024);
        let slow_reader = sock.connect(addr).await.unwrap();
        write_all(&slow_reader, b"GET /big HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
        let mut received = Vec::new();
        let mut buf = [0u8; 32 * 1024];
        let header_end;
        loop {
            let n = tokio::time::timeout(Duration::from_secs(2), read_some(&slow_reader, &mut buf))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0, "connection closed mid-response at {} bytes", received.len());
            received.extend_from_slice(&buf[..n]);
            if let Some(pos) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        // Sleep longer than keepalive_timeout (70ms) while server is still mid-write.
        tokio::time::sleep(Duration::from_millis(110)).await;
        while received.len() < header_end + payload.len() {
            let n = tokio::time::timeout(Duration::from_secs(2), read_some(&slow_reader, &mut buf))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0, "keepalive idle timeout fired mid-write at {} bytes", received.len());
            received.extend_from_slice(&buf[..n]);
        }
        assert_eq!(&received[header_end..], payload.as_ref());

        // Now that the response has finished flushing, an idle keep-alive socket closes cleanly.
        let eof = tokio::time::timeout(Duration::from_secs(1), read_some(&slow_reader, &mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(eof, 0, "idle keep-alive connection must close after response finishes");
        let _ = tokio::time::timeout(Duration::from_secs(1), done_rx.recv()).await.unwrap();

        // 2. Stalled reader that never reads past initial buffer hits write_timeout (~180ms).
        let stalled_sock = TcpSocket::new_v4().unwrap();
        let _ = stalled_sock.set_recv_buffer_size(16 * 1024);
        let stalled = stalled_sock.connect(addr).await.unwrap();
        write_all(&stalled, b"GET /big HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
            .await
            .expect("stalled response write did not time out");

        server.abort();
    }
}
