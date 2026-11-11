use std::pin::Pin;
use std::task::{Context, Poll};

use http_body::{Body, Frame, SizeHint};
use tokio::sync::oneshot;

/// A request body that reports when it has been sent: it forwards the inner body's frames and
/// fires `ended` when the inner body ends, or when it is dropped first (a request that stops
/// sending its body fails on its own, so its answer clock may start as well). An upload of
/// unknown length has no total deadline, so its answer deadline starts from this signal.
pub(crate) struct BodyEnd<B> {
    inner: B,
    ended: Option<oneshot::Sender<()>>,
}

impl BodyEnd<reqwest::Body> {
    /// `inner`, and the receiver that hears when it has ended.
    pub(crate) fn new(inner: reqwest::Body) -> (Self, oneshot::Receiver<()>) {
        let (sender, receiver) = oneshot::channel();
        let body = Self {
            inner,
            ended: Some(sender),
        };
        (body, receiver)
    }
}

impl<B> BodyEnd<B> {
    fn fire(&mut self) {
        if let Some(ended) = self.ended.take() {
            // The receiver is gone once the call has finished: nothing is waiting any more.
            let _ = ended.send(());
        }
    }
}

impl<B: Body + Unpin> Body for BodyEnd<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let frame = Pin::new(&mut this.inner).poll_frame(cx);
        if let Poll::Ready(None) = frame {
            this.fire();
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl<B> Drop for BodyEnd<B> {
    fn drop(&mut self) {
        self.fire();
    }
}
