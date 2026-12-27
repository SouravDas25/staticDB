//! Values as streams, so that they never have to fit in memory.
//!
//! A value is read and written in parts of nearly 256 KiB. Each part is a job of its own for
//! the disk threads, so a slow client never holds up a thread. While one part is used, the
//! next one is already on its way.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, mpsc, oneshot};

use crate::large::Large;
use crate::store::Shared;
use staticdb_disk::PageFile;
use staticdb_types::{DataType, Error, Object};

/// How much memory a stream takes: a part on each side.
pub const STREAM_MEMORY: usize = 512 << 10;

/// Work for a disk thread.
pub type DiskJob = Box<dyn FnOnce(&Shared, &mut PageFile) + Send>;

/// Does this on a disk thread. The result goes to nobody if the caller stops waiting.
pub fn start_job<T: Send + 'static>(
    jobs: &mpsc::UnboundedSender<DiskJob>,
    work: impl FnOnce(&Shared, &mut PageFile) -> Result<T, Error> + Send + 'static,
) -> oneshot::Receiver<Result<T, Error>> {
    let (reply, result) = oneshot::channel();
    // If there are no threads any more, the job is dropped, and so is `reply`.
    let _ = jobs.send(Box::new(move |shared, file| {
        if !reply.is_closed() {
            let _ = reply.send(work(shared, file));
        }
    }));
    result
}

/// The error if a job was dropped without an answer.
pub fn no_answer(_: oneshot::error::RecvError) -> Error {
    io::Error::other("the store was closed").into()
}

/// A value that is read bit by bit. Made with
/// [`Database::get_stream`](crate::Database::get_stream).
///
/// It gives the value as it was when it was opened, even if it is replaced or deleted
/// meanwhile. Until it is dropped, the value keeps its place on the disk.
///
/// Reading fails if the disk no longer has what was written to it, or if the store is closed
/// meanwhile. Everything before that was right.
#[derive(Debug)]
pub struct ValueStream {
    data_type: DataType,
    size: u64,
    /// What is in memory, and how much of it has been passed on.
    part: Part,
    at: usize,
    rest: Option<Rest>,
}

#[derive(Debug)]
enum Part {
    Whole(Arc<[u8]>),
    Loaded(Vec<u8>),
}

/// The part of a large value that is not in memory yet.
#[derive(Debug)]
struct Rest {
    value: Arc<Large>,
    /// It does not keep the disk threads running, so the store can be closed.
    jobs: mpsc::WeakUnboundedSender<DiskJob>,
    part_size: usize,
    /// Where the part after the coming one starts.
    next: u64,
    coming: Option<oneshot::Receiver<Result<Vec<u8>, Error>>>,
    /// Why reading failed. It cannot go on after that.
    error: Option<Error>,
    /// Makes sure that all streams together do not take too much memory.
    _memory: OwnedSemaphorePermit,
}

impl ValueStream {
    pub fn small(object: Object) -> Self {
        Self {
            size: object.bytes.len() as u64,
            data_type: object.data_type,
            part: Part::Whole(object.bytes),
            at: 0,
            rest: None,
        }
    }

    pub fn large(
        data_type: DataType,
        value: Arc<Large>,
        jobs: mpsc::WeakUnboundedSender<DiskJob>,
        part_size: usize,
        memory: OwnedSemaphorePermit,
    ) -> Self {
        let mut rest = Rest {
            value,
            jobs,
            part_size,
            next: 0,
            coming: None,
            error: None,
            _memory: memory,
        };
        rest.request(Vec::new());
        Self {
            size: rest.value.size(),
            data_type,
            part: Part::Loaded(Vec::new()),
            at: 0,
            rest: Some(rest),
        }
    }

    /// What the bytes are.
    #[must_use]
    pub const fn data_type(&self) -> &DataType {
        &self.data_type
    }

    /// How many bytes the whole value has.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }
}

impl Rest {
    /// Asks for the next part, and reuses this memory for it.
    fn request(&mut self, mut buffer: Vec<u8>) {
        if self.next >= self.value.size() {
            self.coming = None;
            return;
        }
        let (value, from, most) = (Arc::clone(&self.value), self.next, self.part_size);
        self.next += most as u64;
        let read = move |_: &Shared, file: &mut PageFile| {
            buffer.clear();
            value.read(file, from, most, &mut buffer)?;
            Ok(buffer)
        };
        self.coming = Some(match self.jobs.upgrade() {
            Some(jobs) => start_job(&jobs, read),
            // Nobody will answer.
            None => oneshot::channel().1,
        });
    }

    /// Gives the next part in exchange for the last one, or `None` at the end.
    fn poll_next(
        &mut self,
        context: &mut Context<'_>,
        last: &mut Vec<u8>,
    ) -> Poll<Result<Option<Vec<u8>>, Error>> {
        if let Some(error) = &self.error {
            return Poll::Ready(Err(error.clone()));
        }
        let Some(coming) = &mut self.coming else {
            return Poll::Ready(Ok(None));
        };
        let result = ready!(Pin::new(coming).poll(context));
        match result.unwrap_or_else(|error| Err(no_answer(error))) {
            Ok(part) => {
                self.request(std::mem::take(last));
                Poll::Ready(Ok(Some(part)))
            }
            Err(error) => {
                self.error = Some(error.clone());
                Poll::Ready(Err(error))
            }
        }
    }
}

impl AsyncRead for ValueStream {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let stream = self.get_mut();
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            let part = match &stream.part {
                Part::Whole(bytes) => &bytes[..],
                Part::Loaded(bytes) => &bytes[..],
            };
            let left = &part[stream.at..];
            if !left.is_empty() {
                let count = left.len().min(out.remaining());
                out.put_slice(&left[..count]);
                stream.at += count;
                return Poll::Ready(Ok(()));
            }
            let (Some(rest), Part::Loaded(last)) = (&mut stream.rest, &mut stream.part) else {
                return Poll::Ready(Ok(()));
            };
            match ready!(rest.poll_next(context, last)) {
                Ok(Some(part)) => {
                    stream.part = Part::Loaded(part);
                    stream.at = 0;
                }
                Ok(None) => return Poll::Ready(Ok(())),
                Err(error) => return Poll::Ready(Err(io::Error::other(error))),
            }
        }
    }
}

/// Fills the buffer from a stream. It ends up shorter than `size` only at the end of the
/// stream.
pub async fn read_part(
    mut input: Pin<&mut impl AsyncRead>,
    buffer: &mut Vec<u8>,
    size: usize,
) -> io::Result<()> {
    /// How much memory is prepared at once. Most values are much smaller than a part.
    const STEP: usize = 16 << 10;
    buffer.clear();
    let mut filled = 0;
    while filled < size {
        if filled == buffer.len() {
            buffer.resize((filled + STEP.max(filled)).min(size), 0);
        }
        let mut free = ReadBuf::new(&mut buffer[filled..]);
        std::future::poll_fn(|context| input.as_mut().poll_read(context, &mut free)).await?;
        if free.filled().is_empty() {
            break;
        }
        filled += free.filled().len();
    }
    buffer.truncate(filled);
    Ok(())
}
