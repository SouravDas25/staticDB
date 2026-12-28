use std::collections::BTreeSet;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use super::*;
use staticdb_files::fake::FakeDisk;
use staticdb_files::testing::SLOT;
use staticdb_files::{PAGES, Pages, Room};
use staticdb_types::testing::Random;

const SMALL: usize = 2 * PIECE;

/// A pool with this many small buffers.
fn pool(count: usize) -> Arc<BufferPool> {
    let pool = BufferPool::new(count * SMALL, SMALL, SMALL);
    assert_eq!(pool.sizes(), (SMALL, count));
    pool
}

/// Where the memory of a buffer is, to recognize it.
fn address(buffer: &Buffer) -> usize {
    buffer.memory.as_ptr() as usize
}

fn poll<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn settings_are_rounded_and_limited() {
    const MIB: usize = 1 << 20;
    const LEAST: usize = 64 * PIECE;
    for (memory, size, expected) in [
        (256 * MIB, LEAST, (LEAST, 1028)),
        // Too small, or not whole pieces.
        (256 * MIB, 0, (LEAST, 1028)),
        (256 * MIB, LEAST - 1, (LEAST, 1028)),
        (256 * MIB, LEAST + PIECE - 1, (LEAST, 1028)),
        (256 * MIB, MIB, (257 * PIECE, 256)),
        // Too large for the memory.
        (256 * MIB, 128 * MIB, (32896 * PIECE, 2)),
        (256 * MIB, usize::MAX, (32896 * PIECE, 2)),
        // Too little memory, just enough, and too much.
        (0, 0, (LEAST, 2)),
        (0, usize::MAX, (LEAST, 2)),
        (LEAST, LEAST, (LEAST, 2)),
        (2 * LEAST, MIB, (LEAST, 2)),
        (3 * LEAST - 1, LEAST, (LEAST, 2)),
        (3 * LEAST, LEAST, (LEAST, 3)),
        (usize::MAX, LEAST, (LEAST, usize::MAX / LEAST)),
    ] {
        let pool = BufferPool::new(memory, size, LEAST);
        assert_eq!(pool.sizes(), expected, "{memory} {size}");
        assert_eq!(pool.made(), 0);
    }
    let mut random = Random(1);
    for _ in 0..10_000 {
        let [memory, size, most_small] = [1 << 20, 1 << 19, 50_000].map(|most| random.below(most));
        let pool = BufferPool::new(memory, size, most_small + 1);
        let (size, count) = pool.sizes();
        assert!(size.is_multiple_of(PIECE) && size > most_small && count >= 2);
        // The memory is used as far as whole buffers fit, but never exceeded without need.
        assert!((count + 1) * size > memory);
        let is_forced = count == 2 && size < most_small + 1 + PIECE;
        assert!(count * size <= memory || is_forced);
    }
}

#[tokio::test]
async fn the_same_memory_is_used_again() {
    let pool = pool(5);
    let mut known = BTreeSet::new();
    for round in 0..3 {
        let pairs = [pool.take_pair().await, pool.take_pair().await];
        let last = pool.take_one().await;
        let all: BTreeSet<_> = pairs.iter().flatten().chain([&last]).map(address).collect();
        assert_eq!((all.len(), pool.in_use()), (5, 5));
        assert!(round == 0 || all == known);
        known = all;
        drop((pairs, last));
        assert_eq!(pool.made(), 5);
    }
    // One stream after the other needs only two.
    let pool = BufferPool::new(1 << 30, SMALL, SMALL);
    for _ in 0..10 {
        let [first, second] = pool.take_pair().await;
        assert_eq!((first.size(), second.size()), (SMALL, SMALL));
        assert!(first.bytes().is_empty() && second.bytes().is_empty());
    }
    assert_eq!(pool.made(), 2);
}

#[tokio::test]
async fn those_who_wait_get_their_buffers_in_order() {
    let pool = pool(5);
    let [first, second] = pool.take_pair().await;
    let others = pool.take_pair().await;
    let mut pair = pin!(pool.take_pair());
    let mut one = pin!(pool.take_one());
    let mut last = pin!(pool.take_pair());
    // There is a buffer left, but not two. Whoever comes later has to wait behind the others.
    assert!(poll(pair.as_mut()).is_pending());
    assert!(poll(one.as_mut()).is_pending());
    assert!(poll(last.as_mut()).is_pending());
    drop(first);
    assert!(poll(one.as_mut()).is_pending());
    let Poll::Ready(pair) = poll(pair.as_mut()) else {
        panic!("there are two now");
    };
    drop(second);
    assert!(poll(last.as_mut()).is_pending());
    let Poll::Ready(one) = poll(one.as_mut()) else {
        panic!("there is one now");
    };
    drop(others);
    let Poll::Ready(last) = poll(last.as_mut()) else {
        panic!("there are two now");
    };
    assert_eq!(pool.in_use(), 5);
    drop((pair, one, last));
    assert_eq!(pool.made(), 5);
}

#[tokio::test]
async fn whoever_stops_waiting_leaves_nothing_behind() {
    let pool = pool(3);
    let taken = pool.take_pair().await;
    {
        let mut waiting = pin!(pool.take_pair());
        assert!(poll(waiting.as_mut()).is_pending());
        // It keeps the third one, so that it is not overtaken again and again.
        assert_eq!(pool.in_use(), 3);
    }
    assert_eq!(pool.in_use(), 2);
    let third = pool.take_one().await;
    {
        let mut waiting = pin!(pool.take_pair());
        assert!(poll(waiting.as_mut()).is_pending());
        drop(taken);
        // It has both by now, but does not come to get them.
    }
    let pair = pool.take_pair().await;
    drop((third, pair));
    assert_eq!(pool.made(), 3);
}

/// Otherwise, whoever gets the place in between would make a new buffer, and there would be too many.
#[tokio::test]
async fn the_memory_is_back_before_its_place_is_free() {
    /// Notes how many buffers are free at the moment when it is woken.
    struct Look(Arc<BufferPool>, AtomicUsize);
    impl std::task::Wake for Look {
        fn wake(self: Arc<Self>) {
            self.1.store(self.0.free().len(), Ordering::Relaxed);
        }
    }

    let pool = pool(2);
    let pair = pool.take_pair().await;
    let look = Arc::new(Look(Arc::clone(&pool), AtomicUsize::new(0)));
    let mut waiting = pin!(pool.take_pair());
    let waker = Arc::clone(&look).into();
    let result = waiting.as_mut().poll(&mut Context::from_waker(&waker));
    assert!(result.is_pending());
    drop(pair);
    assert_eq!(look.1.load(Ordering::Relaxed), 2);
}

/// Many tasks share a few buffers, and nobody else touches one that is in use.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn there_are_never_too_many_buffers() {
    let pool = pool(7);
    let in_use = Arc::new(AtomicUsize::new(0));
    let tasks = (0..100_u8).map(|task| {
        let (pool, in_use) = (Arc::clone(&pool), Arc::clone(&in_use));
        tokio::spawn(async move {
            let mut random = Random(task.into());
            for _ in 0..100 {
                let mut buffers = Vec::with_capacity(2);
                if random.chance(80) {
                    let pair = tokio::time::timeout(Duration::from_micros(300), pool.take_pair());
                    match pair.await {
                        Ok(pair) => buffers.extend(pair),
                        // It has stopped waiting.
                        Err(_) => continue,
                    }
                } else {
                    buffers.push(pool.take_one().await);
                }
                let count = buffers.len();
                let before = in_use.fetch_add(count, Ordering::SeqCst);
                assert!(before + count <= 7);
                for buffer in &mut buffers {
                    let mut input = tokio::io::repeat(task);
                    buffer.fill(Pin::new(&mut input)).await.unwrap();
                }
                tokio::task::yield_now().await;
                let is_own = |buffer: &Buffer| buffer.bytes() == [task; SMALL];
                assert!(buffers.iter().all(is_own));
                in_use.fetch_sub(count, Ordering::SeqCst);
            }
        })
    });
    for task in tasks.collect::<Vec<_>>() {
        task.await.unwrap();
    }
    assert!((2..=7).contains(&pool.made()));
}

/// Whatever was in a buffer before, only the new bytes count.
#[tokio::test]
async fn only_what_came_last_is_in_a_buffer() {
    let pool = pool(2);
    let mut random = Random(1);
    let mut buffer = pool.take_one().await;
    for size in [SMALL, 1, 0, SMALL - 1, SMALL + 1, 5, SMALL, 100] {
        let bytes = random.bytes(size);
        let mut input = &bytes[..];
        buffer.fill(Pin::new(&mut input)).await.unwrap();
        assert_eq!(buffer.bytes(), &bytes[..size.min(SMALL)]);
        assert_eq!(buffer.is_full(), size >= SMALL);
        assert_eq!(input.len(), size.saturating_sub(SMALL));
    }
    // The input fails or hangs in the middle.
    let (mut sender, mut receiver) = tokio::io::duplex(SMALL);
    tokio::io::AsyncWriteExt::write_all(&mut sender, &[7; 60])
        .await
        .unwrap();
    {
        let mut filling = pin!(buffer.fill(Pin::new(&mut receiver)));
        assert!(poll(filling.as_mut()).is_pending());
    }
    assert!(buffer.bytes().is_empty());
    let text = format!("{buffer:?}");
    assert_eq!(text, "Buffer { filled: 0, .. }");
}

#[tokio::test]
async fn a_buffer_has_a_part_of_a_place_or_nothing() {
    let disk = FakeDisk::new(1);
    Pages::create(&disk, 1).unwrap();
    let pages = Pages::open(Arc::new(disk.clone()), 1, SLOT).unwrap();
    let mut file = pages.open_file().unwrap();
    let bytes = Random(1).bytes(2 * SMALL + 1000);
    let mut writing = pages.start();
    let room = Room::For(bytes.len() as u64);
    pages.reserve(&mut writing, room).unwrap();
    file.write(&mut writing, &bytes).unwrap();
    let place = writing.finish().after(&pages.flush().unwrap());

    let pool = pool(2);
    let mut buffer = pool.take_one().await;
    for from in [0, 2 * SMALL, SMALL, 17, SMALL + 1000, bytes.len()] {
        buffer.load(&mut file, &place, from as u64).unwrap();
        let end = bytes.len().min(from + SMALL);
        assert!(buffer.bytes() == &bytes[from..end], "{from}");
    }
    // The second of its two blocks is damaged.
    let mut bad = disk.read(PAGES);
    bad[usize::try_from(SLOT).unwrap() + 4096 + 50] ^= 1;
    disk.overwrite(PAGES, &bad);
    buffer.load(&mut file, &place, SMALL as u64).unwrap();
    assert!(buffer.load(&mut file, &place, 0).is_err());
    assert!(buffer.bytes().is_empty());
}
