use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body as AxumBody;
use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use pin_project_lite::pin_project;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, Sleep};

use super::counter::{ActiveGuard, TrafficHandle};

pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;
pub type ProxyBody = UnsyncBoxBody<Bytes, BoxError>;

pub fn empty_body() -> ProxyBody {
    http_body_util::Empty::<Bytes>::new()
        .map_err(|never| -> BoxError { match never {} })
        .boxed_unsync()
}

fn box_error(error: impl std::error::Error + Send + Sync + 'static) -> BoxError {
    Box::new(error)
}

fn timeout_error(message: &'static str) -> BoxError {
    Box::new(io::Error::new(io::ErrorKind::TimedOut, message))
}

/// A streaming body wrapper that counts application-level bytes and, for
/// responses, enforces an idle timeout and keeps the active-connection gauge
/// alive until the body is fully consumed or dropped.
pub struct CountingBody {
    inner: ProxyBody,
    handle: TrafficHandle,
    _guard: Option<ActiveGuard>,
    count_upload: bool,
    idle: Option<Pin<Box<Sleep>>>,
    idle_duration: Option<Duration>,
}

impl CountingBody {
    fn new(
        inner: ProxyBody,
        handle: TrafficHandle,
        guard: Option<ActiveGuard>,
        count_upload: bool,
        idle_duration: Option<Duration>,
    ) -> Self {
        let idle = idle_duration.map(|duration| Box::pin(tokio::time::sleep(duration)));
        Self {
            inner,
            handle,
            _guard: guard,
            count_upload,
            idle,
            idle_duration,
        }
    }

    pub fn request(inner: AxumBody, handle: TrafficHandle) -> ProxyBody {
        let inner: ProxyBody = inner
            .map_err(|error| -> BoxError { box_error(error) })
            .boxed_unsync();
        Self::new(inner, handle, None, true, None).boxed_unsync()
    }

    pub fn response(
        inner: Incoming,
        handle: TrafficHandle,
        guard: ActiveGuard,
        idle_duration: Option<Duration>,
    ) -> ProxyBody {
        let inner: ProxyBody = inner
            .map_err(|error| -> BoxError { box_error(error) })
            .boxed_unsync();
        Self::new(inner, handle, Some(guard), false, idle_duration).boxed_unsync()
    }

    fn touch(&mut self) {
        if let (Some(sleep), Some(duration)) = (self.idle.as_mut(), self.idle_duration) {
            sleep.as_mut().reset(Instant::now() + duration);
        }
    }
}

impl Body for CountingBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();

        if let Some(sleep) = this.idle.as_mut() {
            if sleep.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Some(Err(timeout_error("upstream body idle timeout"))));
            }
        }

        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    if this.count_upload {
                        this.handle.add_upload(data.len());
                    } else {
                        this.handle.add_download(data.len());
                        this.touch();
                    }
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

pin_project! {
    /// Wraps an upgraded upstream stream for raw WebSocket byte tunneling.
    /// Reads count download bytes, writes count upload bytes.
    pub struct CountingIo<S> {
        #[pin]
        inner: S,
        handle: TrafficHandle,
    }
}

impl<S> CountingIo<S> {
    pub fn new(inner: S, handle: TrafficHandle) -> Self {
        Self { inner, handle }
    }
}

impl<S: AsyncRead> AsyncRead for CountingIo<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.project();
        let before = buf.filled().len();
        match this.inner.poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let read = buf.filled().len().saturating_sub(before);
                this.handle.add_download(read);
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

impl<S: AsyncWrite> AsyncWrite for CountingIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.project();
        match this.inner.poll_write(cx, buf) {
            Poll::Ready(Ok(written)) => {
                this.handle.add_upload(written);
                Poll::Ready(Ok(written))
            }
            other => other,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().inner.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().inner.poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.project();
        match this.inner.poll_write_vectored(cx, bufs) {
            Poll::Ready(Ok(written)) => {
                this.handle.add_upload(written);
                Poll::Ready(Ok(written))
            }
            other => other,
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

pin_project! {
    /// Closes a tunnel when neither side has moved bytes for `duration`.
    pub struct IdleTimeoutIo<S> {
        #[pin]
        inner: S,
        timer: Pin<Box<Sleep>>,
        duration: Duration,
    }
}

impl<S> IdleTimeoutIo<S> {
    pub fn new(inner: S, duration: Duration) -> Self {
        Self {
            inner,
            timer: Box::pin(tokio::time::sleep(duration)),
            duration,
        }
    }
}

impl<S: AsyncRead> AsyncRead for IdleTimeoutIo<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.project();
        if this.timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "websocket idle timeout",
            )));
        }
        let before = buf.filled().len();
        match this.inner.poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                if buf.filled().len() > before {
                    this.timer.as_mut().reset(Instant::now() + *this.duration);
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

impl<S: AsyncWrite> AsyncWrite for IdleTimeoutIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.project();
        if this.timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "websocket idle timeout",
            )));
        }
        match this.inner.poll_write(cx, buf) {
            Poll::Ready(Ok(written)) => {
                if written > 0 {
                    this.timer.as_mut().reset(Instant::now() + *this.duration);
                }
                Poll::Ready(Ok(written))
            }
            other => other,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().inner.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().inner.poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traffic::counter::{Protocol, TrafficCollector};
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn counts_request_body() {
        let collector = TrafficCollector::new();
        let (handle, guard) = collector.record_request("x", Protocol::Http);
        let body = AxumBody::from("hello world");
        let counted = CountingBody::request(body, handle);
        let bytes = counted.collect().await.unwrap().to_bytes();
        assert_eq!(bytes, "hello world");
        drop(guard);
        assert_eq!(collector.totals().0, 11);
    }

    #[tokio::test]
    async fn io_counter_counts_both_directions() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (a, b) = tokio::io::duplex(64);
        let collector = TrafficCollector::new();
        let (handle, _guard) = collector.record_request("x", Protocol::WebSocket);
        let mut a = CountingIo::new(a, handle);
        let mut b = b;
        a.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        b.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
        // No bytes have been read through the counting wrapper yet.
        assert_eq!(collector.totals().0, 5);
        b.write_all(b"world").await.unwrap();
        a.read_exact(&mut buf).await.unwrap();
        assert_eq!(collector.totals().1, 5);
    }
}
