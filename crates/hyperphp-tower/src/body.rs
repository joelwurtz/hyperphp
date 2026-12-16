use std::{
    convert::Infallible,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use futures_core::Stream;
use http_body::{Body, Frame, SizeHint};

/// The body of a response of PHP: whole when PHP finished it before it wrote 64 KiB or flushed,
/// streamed as PHP writes it otherwise.
pub struct PhpBody(Inner);

enum Inner {
    Full(Option<Bytes>),
    Stream {
        first: Option<Bytes>,
        rest: flume::r#async::RecvStream<'static, Bytes>,
    },
}

impl PhpBody {
    pub(crate) fn empty() -> Self {
        Self(Inner::Full(None))
    }

    pub(crate) fn full(bytes: Bytes) -> Self {
        Self(Inner::Full((!bytes.is_empty()).then_some(bytes)))
    }

    pub(crate) fn stream(first: Bytes, rest: flume::Receiver<Bytes>) -> Self {
        Self(Inner::Stream {
            first: (!first.is_empty()).then_some(first),
            rest: rest.into_stream(),
        })
    }
}

impl Body for PhpBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        match &mut self.get_mut().0 {
            Inner::Full(bytes) => Poll::Ready(bytes.take().map(|b| Ok(Frame::data(b)))),
            Inner::Stream { first, rest } => {
                if let Some(first) = first.take() {
                    return Poll::Ready(Some(Ok(Frame::data(first))));
                }
                Pin::new(rest)
                    .poll_next(cx)
                    .map(|chunk| chunk.map(|c| Ok(Frame::data(c))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        matches!(self.0, Inner::Full(None))
    }

    fn size_hint(&self) -> SizeHint {
        match &self.0 {
            Inner::Full(bytes) => SizeHint::with_exact(bytes.as_ref().map_or(0, |b| b.len() as u64)),
            Inner::Stream { .. } => SizeHint::default(),
        }
    }
}
