use std::{
    fs::File,
    io,
    os::unix::fs::FileExt,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use http_body::{Body, Frame, SizeHint};
use tokio::sync::mpsc;

/// A static file is read in chunks of this size.
const FILE_CHUNK: usize = 256 * 1024;

pub enum ResponseBody {
    Full(Option<Bytes>),
    /// The output of a PHP worker, as it writes it.
    Stream {
        first: Option<Bytes>,
        rest: mpsc::Receiver<Bytes>,
    },
    /// A static file, read in the HTTP thread: it is most often in the page cache, where a read is
    /// shorter than a trip to a thread pool.
    File {
        file: File,
        offset: u64,
        remaining: u64,
    },
}

impl ResponseBody {
    pub fn empty() -> Self {
        Self::Full(None)
    }

    pub fn full(bytes: impl Into<Bytes>) -> Self {
        let bytes = bytes.into();
        Self::Full((!bytes.is_empty()).then_some(bytes))
    }

    pub fn file(file: File, len: u64) -> Self {
        Self::File {
            file,
            offset: 0,
            remaining: len,
        }
    }
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        match self.get_mut() {
            Self::Full(bytes) => Poll::Ready(bytes.take().map(|b| Ok(Frame::data(b)))),
            Self::Stream { first, rest } => {
                if let Some(first) = first.take().filter(|b| !b.is_empty()) {
                    return Poll::Ready(Some(Ok(Frame::data(first))));
                }

                rest.poll_recv(cx).map(|chunk| chunk.map(|c| Ok(Frame::data(c))))
            }
            Self::File {
                file,
                offset,
                remaining,
            } => {
                if *remaining == 0 {
                    return Poll::Ready(None);
                }

                let mut buf = BytesMut::zeroed(FILE_CHUNK.min(*remaining as usize));
                match file.read_at(&mut buf, *offset) {
                    Err(err) => Poll::Ready(Some(Err(err))),
                    Ok(0) => Poll::Ready(Some(Err(io::ErrorKind::UnexpectedEof.into()))),
                    Ok(read) => {
                        buf.truncate(read);
                        *offset += read as u64;
                        *remaining -= read as u64;
                        Poll::Ready(Some(Ok(Frame::data(buf.freeze()))))
                    }
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Full(bytes) => bytes.is_none(),
            Self::Stream { .. } => false,
            Self::File { remaining, .. } => *remaining == 0,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Full(bytes) => SizeHint::with_exact(bytes.as_ref().map_or(0, |b| b.len() as u64)),
            Self::Stream { .. } => SizeHint::default(),
            Self::File { remaining, .. } => SizeHint::with_exact(*remaining),
        }
    }
}
