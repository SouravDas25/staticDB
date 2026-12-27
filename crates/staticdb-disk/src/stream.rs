//! Values as streams, so that they never have to fit in memory.
//!
//! A value is read and written in parts that fill one buffer each. Each part is a job of its own
//! for the disk threads, so a slow client never holds up a thread. A stream has two buffers from
//! the [pool](crate::buffers). While one part is used, the next one is already on its way.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::{mpsc, oneshot};

use crate::buffers::Buffer;
use crate::store::Shared;
use staticdb_files::{PageFile, Place};
use staticdb_types::{DataType, Error, Object};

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
/// `Database::get_stream`.
///
/// It gives the value as it was when it was opened, even if it is replaced or deleted
/// meanwhile. Until it is dropped, the value keeps its place on the disk, and a large one also
/// keeps memory that other streams may wait for.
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
    Loaded(Buffer),
}

/// The part of a large value that is not in memory yet.
#[derive(Debug)]
struct Rest {
    value: Arc<Place>,
    /// It does not keep the disk threads running, so the store can be closed.
    jobs: mpsc::WeakUnboundedSender<DiskJob>,
    /// Where the part after the coming one starts.
    next: u64,
    coming: Option<oneshot::Receiver<Result<Buffer, Error>>>,
    /// Why reading failed. It cannot go on after that.
    error: Option<Error>,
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
        value: Arc<Place>,
        jobs: mpsc::WeakUnboundedSender<DiskJob>,
        [first, second]: [Buffer; 2],
    ) -> Self {
        let mut rest = Rest {
            value,
            jobs,
            next: 0,
            coming: None,
            error: None,
        };
        rest.request(first);
        Self {
            size: rest.value.size(),
            data_type,
            part: Part::Loaded(second),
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
    /// Asks for the next part, and uses this buffer for it. If there is none, the buffer goes back
    /// to the pool.
    fn request(&mut self, mut buffer: Buffer) {
        if self.next >= self.value.size() {
            self.coming = None;
            return;
        }
        let (value, from) = (Arc::clone(&self.value), self.next);
        self.next += buffer.size() as u64;
        let read = move |_: &Shared, file: &mut PageFile| {
            buffer.load(file, &value, from)?;
            Ok(buffer)
        };
        self.coming = Some(match self.jobs.upgrade() {
            Some(jobs) => start_job(&jobs, read),
            // Nobody will answer.
            None => oneshot::channel().1,
        });
    }

    /// Puts the next part in the place of the last one. Gives `false` at the end.
    fn poll_next(
        &mut self,
        context: &mut Context<'_>,
        part: &mut Buffer,
    ) -> Poll<Result<bool, Error>> {
        if let Some(error) = &self.error {
            return Poll::Ready(Err(error.clone()));
        }
        let Some(coming) = &mut self.coming else {
            return Poll::Ready(Ok(false));
        };
        let result = ready!(Pin::new(coming).poll(context));
        match result.unwrap_or_else(|error| Err(no_answer(error))) {
            Ok(next) => {
                self.request(std::mem::replace(part, next));
                Poll::Ready(Ok(true))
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
                Part::Loaded(buffer) => buffer.bytes(),
            };
            let left = &part[stream.at..];
            if !left.is_empty() {
                let count = left.len().min(out.remaining());
                out.put_slice(&left[..count]);
                stream.at += count;
                return Poll::Ready(Ok(()));
            }
            let (Some(rest), Part::Loaded(buffer)) = (&mut stream.rest, &mut stream.part) else {
                return Poll::Ready(Ok(()));
            };
            match ready!(rest.poll_next(context, buffer)) {
                Ok(true) => stream.at = 0,
                Ok(false) => return Poll::Ready(Ok(())),
                Err(error) => return Poll::Ready(Err(io::Error::other(error))),
            }
        }
    }
}
