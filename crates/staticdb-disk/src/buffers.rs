//! The memory for uploads and downloads of large values: a pool with a limited number of buffers.
//!
//! A buffer is made when it is needed for the first time, always with its full size, and then used
//! again and again. It goes back by itself when it is dropped. That can also be on a disk thread,
//! after whoever wanted the data has stopped waiting.

#[cfg(test)]
mod tests;

use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use staticdb_files::{PIECE, PageFile, Place};
use staticdb_types::Error;

/// The memory of one buffer. It always has its full length.
type Memory = Box<[u8]>;

/// All buffers of a database.
#[derive(Debug)]
pub struct BufferPool {
    /// How many bytes each buffer has.
    size: usize,
    /// The buffers that nobody uses now. The one that was used last is taken first.
    free: Mutex<Vec<Memory>>,
    /// One for each buffer that can still be taken, whether it was made already or not. Whoever
    /// waits gets them in order.
    places: Arc<Semaphore>,
    #[cfg(any(test, feature = "testing"))]
    most: usize,
}

impl BufferPool {
    /// All buffers together take at most `memory` bytes, and each one has about `size` bytes. That is
    /// changed where it has to be:
    ///
    /// - A buffer holds whole pieces of the page file, and at least a value of `most_small` bytes.
    ///   Only a value that ends before its first buffer is full is known to be small.
    /// - There are at least two buffers, because that is what a stream needs. For that, the buffers
    ///   get smaller. If that is not enough, they take more than `memory`.
    pub fn new(memory: usize, size: usize, most_small: usize) -> Arc<Self> {
        let smallest = most_small.next_multiple_of(PIECE);
        let largest = (memory / 2).max(smallest);
        let size = size.clamp(smallest, largest);
        let size = size - size % PIECE;
        let most = (memory / size).clamp(2, Semaphore::MAX_PERMITS);
        Arc::new(Self {
            size,
            // There can be room for many more buffers than are ever needed.
            free: Mutex::default(),
            places: Arc::new(Semaphore::new(most)),
            #[cfg(any(test, feature = "testing"))]
            most,
        })
    }

    fn free(&self) -> MutexGuard<'_, Vec<Memory>> {
        // Nothing panics while it is locked.
        self.free.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The two buffers of a stream. Waits until both are free. If each stream took one and then
    /// waited for its second, all of them could wait for each other for ever.
    pub async fn take_pair(self: &Arc<Self>) -> [Buffer; 2] {
        let mut places = self.places(2).await;
        let first = places.split(1).expect("there are two");
        [first, places].map(|place| self.buffer(place))
    }

    /// A single buffer, for whoever never needs a second one before giving it back.
    pub async fn take_one(self: &Arc<Self>) -> Buffer {
        self.buffer(self.places(1).await)
    }

    async fn places(&self, count: u32) -> OwnedSemaphorePermit {
        let places = Arc::clone(&self.places).acquire_many_owned(count);
        places.await.expect("it is never closed")
    }

    fn buffer(self: &Arc<Self>, place: OwnedSemaphorePermit) -> Buffer {
        let free = self.free().pop();
        Buffer {
            // If none is free, there are fewer than the places allow.
            memory: free.unwrap_or_else(|| vec![0; self.size].into_boxed_slice()),
            filled: 0,
            pool: Arc::clone(self),
            _place: place,
        }
    }

    /// How many buffers are in use, or kept for somebody who still waits for a second one.
    #[cfg(any(test, feature = "testing"))]
    pub fn in_use(&self) -> usize {
        self.most - self.places.available_permits()
    }

    /// How many buffers have ever been made. None may be in use.
    #[cfg(any(test, feature = "testing"))]
    pub fn made(&self) -> usize {
        assert_eq!(self.in_use(), 0);
        self.free().len()
    }

    /// How large each buffer is, and how many there can be.
    #[cfg(any(test, feature = "testing"))]
    pub const fn sizes(&self) -> (usize, usize) {
        (self.size, self.most)
    }
}

/// A buffer of a [`BufferPool`]. It never grows. Behind its bytes, there can be old ones from
/// other values, so nobody else gets to see its memory.
pub struct Buffer {
    memory: Memory,
    /// How many bytes at the start of the memory belong to the value.
    filled: usize,
    pool: Arc<BufferPool>,
    /// It is free only after the memory is back in the pool.
    _place: OwnedSemaphorePermit,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.pool.free().push(std::mem::take(&mut self.memory));
    }
}

impl fmt::Debug for Buffer {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = out.debug_struct("Buffer");
        out.field("filled", &self.filled).finish_non_exhaustive()
    }
}

impl Buffer {
    pub fn bytes(&self) -> &[u8] {
        &self.memory[..self.filled]
    }

    /// How many bytes it can hold.
    pub const fn size(&self) -> usize {
        self.memory.len()
    }

    /// Whether it has as many bytes as it can hold.
    pub const fn is_full(&self) -> bool {
        self.filled == self.size()
    }

    /// Replaces its bytes with the next ones from a stream. It is full afterwards, unless the stream
    /// has ended.
    pub async fn fill(&mut self, input: Pin<&mut impl AsyncRead>) -> io::Result<()> {
        self.filled = 0;
        self.filled = read_full(input, &mut self.memory).await?;
        Ok(())
    }

    /// Replaces its bytes with those of a place from this one on. It is full afterwards, unless the
    /// place has ended. If something is damaged, it is empty.
    pub fn load(&mut self, file: &mut PageFile, place: &Place, from: u64) -> Result<(), Error> {
        self.filled = 0;
        let count = (place.size() - from).min(self.size() as u64);
        let mut filled = 0;
        file.read(place, from, count, |piece| {
            let end = filled + piece.len();
            self.memory[filled..end].copy_from_slice(piece);
            filled = end;
        })?;
        self.filled = filled;
        Ok(())
    }
}

/// Fills this memory from a stream, and gives how many bytes there were. They are fewer only at the
/// end of the stream.
pub async fn read_full(
    mut input: Pin<&mut impl AsyncRead>,
    memory: &mut [u8],
) -> io::Result<usize> {
    let mut filled = 0;
    while filled < memory.len() {
        let mut free = ReadBuf::new(&mut memory[filled..]);
        std::future::poll_fn(|context| input.as_mut().poll_read(context, &mut free)).await?;
        if free.filled().is_empty() {
            break;
        }
        filled += free.filled().len();
    }
    Ok(filled)
}
