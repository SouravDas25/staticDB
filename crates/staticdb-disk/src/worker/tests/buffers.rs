//! Streams share a limited number of buffers, and always give them back.

use std::pin::Pin;
use std::sync::atomic::AtomicUsize;
use std::task::{Context, Poll};

use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::time::timeout;

use super::streams::{Input, PART, cancel_after, put, read_all, uploaded};
use super::*;
use staticdb_files::fake::Work;

/// Long enough for everything that does not have to wait for something.
const SOON: Duration = Duration::from_millis(50);

/// Opens a store with this many buffers of this size.
async fn start_with(disk: &FakeDisk, count: usize, size: usize) -> Store {
    let disk = disk.clone();
    let options = Options {
        stream_memory: count * size,
        stream_buffer: size,
        ..Options::default()
    };
    let store = Store::start(move || Ok(disk), SMALL, options)
        .await
        .unwrap();
    assert_eq!(store.buffers.sizes(), (size, count));
    store
}

/// Waits for something that would never end if it did not get its buffers.
async fn in_time<F: Future>(request: F) -> F::Output {
    let result = timeout(Duration::from_secs(60), request).await;
    result.expect("it waits for buffers for ever")
}

/// Lets a request run until this is true, and a bit longer. It must not end meanwhile.
async fn run_until(what: &str, request: &mut (impl Future + Unpin), is_true: impl Fn() -> bool) {
    let stop = async {
        wait_for(what, is_true).await;
        tokio::time::sleep(SOON).await;
    };
    tokio::select! {
        _ = request => panic!("it did not wait for: {what}"),
        () = stop => {}
    }
}

async fn wait_for_buffers(store: &Store) {
    wait_for("free buffers", || store.buffers.in_use() == 0).await;
}

/// Counts how many bytes were taken from it.
struct Counted<'a>(&'a [u8], &'a AtomicUsize);

impl AsyncRead for Counted<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = self.0.len();
        let result = Pin::new(&mut self.0).poll_read(context, out);
        self.1.fetch_add(before - self.0.len(), Ordering::Relaxed);
        result
    }
}

/// All of them end, and every byte is right, although only three can go on at a time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_more_streams_than_buffers() {
    let disk = FakeDisk::new(1);
    let store = Arc::new(start_with(&disk, 7, PART).await);
    let tasks = (0..60).map(|task| {
        let store = Arc::clone(&store);
        tokio::spawn(async move {
            let mut random = Random(task);
            let key = format!("key{task}");
            for _ in 0..4 {
                let count = random.below(6 * PART);
                let bytes = random.bytes(count);
                let size = random.chance(50).then_some(count as u64);
                let value = store.upload(Input::new(&bytes, task), size).await.unwrap();
                store.commit(uploaded(&key, value)).await.unwrap();
                let mut stream = store.get_stream(&key).await.unwrap().unwrap();
                let mut found = Vec::with_capacity(count);
                while stream.read_buf(&mut found).await.unwrap() > 0 {
                    tokio::task::yield_now().await;
                }
                assert!(found == bytes);
            }
        })
    });
    for task in tasks.collect::<Vec<_>>() {
        in_time(task).await.unwrap();
    }
    assert!((2..=7).contains(&store.buffers.made()));
    Arc::into_inner(store).unwrap().close().await;
}

/// Only those who need a buffer wait for one.
#[tokio::test]
async fn small_values_do_not_wait_for_buffers() {
    let disk = FakeDisk::new(1);
    let store = start_with(&disk, 3, PART).await;
    let (small, large) = (Random(1).bytes(PART - 1), Random(2).bytes(2 * PART));
    put(&store, "large", &large).await;
    let taken = store.buffers.take_pair().await;

    for (key, bytes) in [("small", &small[..]), ("empty", &[])] {
        let upload = store.upload(bytes, Some(bytes.len() as u64));
        let value = in_time(upload).await.unwrap();
        store.commit(uploaded(key, value)).await.unwrap();
        let stream = store.get_stream(key).await.unwrap().unwrap();
        assert!(read_all(stream).await.unwrap() == bytes);
    }
    assert!(store.get_stream("missing").await.unwrap().is_none());
    // These need none either, because the whole value is in memory.
    store.commit(set("set", large.clone())).await.unwrap();
    assert!(store.get("large").await.unwrap().unwrap().bytes[..] == large);
    assert_eq!(store.buffers.in_use(), 2);

    // The other ones wait. Nobody knows that this is a small one.
    let mut unknown = Box::pin(store.upload(&small[..], None));
    let mut known = Box::pin(store.upload(&large[..], Some(large.len() as u64)));
    let mut read = Box::pin(store.get_stream("large"));
    assert!(timeout(SOON, &mut unknown).await.is_err());
    assert!(timeout(SOON, &mut known).await.is_err());
    assert!(timeout(SOON, &mut read).await.is_err());
    // Something can change while one waits.
    store.commit(set("large", small.clone())).await.unwrap();
    drop(taken);
    // They go on in order.
    assert_eq!(unknown.await.unwrap().size(), small.len() as u64);
    assert_eq!(known.await.unwrap().size(), large.len() as u64);
    let stream = read.await.unwrap().unwrap();
    assert!(read_all(stream).await.unwrap() == small);
    store.close().await;
}

/// Every size after a larger one. With large buffers, a value can be large although it ends before
/// the first one is full.
#[tokio::test]
async fn nothing_old_gets_into_a_value() {
    for size in [PART, PART + 4080, 3 * PART] {
        let disk = FakeDisk::new(1);
        // There is only one pair, so all of them use the same two buffers.
        let store = start_with(&disk, 2, size).await;
        let old = vec![0xEE; 2 * size + 1];
        put(&store, "old", &old).await;
        let mut sizes = vec![0, 1, 100, 4079, 4080, 4081];
        for parts in [PART, size, 2 * size] {
            sizes.extend([parts - 1, parts, parts + 1, parts + 4080]);
        }
        for (number, count) in sizes.into_iter().enumerate() {
            let bytes = vec![u8::try_from(number + 1).unwrap(); count];
            for known in [None, Some(count as u64)] {
                // Both buffers are full of old bytes, and the last upload fails in the middle.
                let stream = store.get_stream("old").await.unwrap().unwrap();
                assert!(read_all(stream).await.unwrap() == old);
                let mut broken = Input::new(&old, count as u64);
                broken.fail_at = Some(size + size / 2);
                assert!(store.upload(broken, None).await.is_err());

                let value = store.upload(Input::new(&bytes, 1), known).await.unwrap();
                assert_eq!(value.size(), count as u64);
                store.commit(uploaded("new", value)).await.unwrap();
                // Whether it has a place of its own does not depend on the buffers.
                let is_large = store.status().large_values > 1;
                assert_eq!(is_large, count >= PART, "{count}");
                assert!(store.get("new").await.unwrap().unwrap().bytes[..] == bytes);
                let stream = store.get_stream("new").await.unwrap().unwrap();
                assert!(read_all(stream).await.unwrap() == bytes);
            }
        }
        wait_for_buffers(&store).await;
        assert_eq!(store.buffers.made(), 2);
        store.close().await;
    }
}

/// With a single pair, everything after a stream that kept a buffer would wait for ever.
#[tokio::test]
async fn cancelled_streams_give_their_buffers_back() {
    let disk = FakeDisk::new(1);
    let store = start_with(&disk, 2, PART).await;
    let bytes = Random(1).bytes(7 * PART + 1000);
    put(&store, "key", &bytes).await;
    let mut finished = [0; 2];
    for round in 0..100 {
        // How far each one gets depends on the other threads. The last ones are finished.
        let polls = if round < 80 { round } else { usize::MAX };
        let upload = store.upload(Input::new(&bytes, round as u64), None);
        finished[0] += u32::from(cancel_after(upload, polls).await.is_some());
        wait_for_buffers(&store).await;
        let read = async {
            let stream = store.get_stream("key").await.unwrap().unwrap();
            assert!(read_all(stream).await.unwrap() == bytes);
        };
        finished[1] += u32::from(cancel_after(read, polls).await.is_some());
        wait_for_buffers(&store).await;
        assert_eq!(store.buffers.made(), 2);
    }
    let is_mixed = |count: &u32| (20..100).contains(count);
    assert!(finished.iter().all(is_mixed), "{finished:?}");
    store.close().await;
}

/// The disk thread still reads into the buffer, or writes from it. Nobody may get it before that is
/// done.
#[tokio::test]
async fn a_buffer_stays_with_its_disk_job() {
    let disk = FakeDisk::new(1);
    let store = start_with(&disk, 2, PART).await;
    let other_disk = FakeDisk::new(2);
    let other = start_with(&other_disk, 2, PART).await;
    let bytes = Random(1).bytes(4 * PART);
    put(&store, "key", &bytes).await;

    for work in [Work::Write, Work::Read] {
        let held = disk.hold_only(&[work]);
        if work == Work::Write {
            let mut upload = Box::pin(store.upload(&bytes[..], None));
            run_until("a disk job", &mut upload, || disk.waiting() == 1).await;
            assert_eq!(store.buffers.in_use(), 2);
        } else {
            let stream = store.get_stream("key").await.unwrap().unwrap();
            wait_for("a disk job", || disk.waiting() == 1).await;
            assert_eq!(store.buffers.in_use(), 2);
            drop(stream);
        }
        // The other buffer is back already.
        let mut next = Box::pin(store.buffers.take_pair());
        assert!(timeout(SOON, &mut next).await.is_err());
        assert_eq!(disk.waiting(), 1);
        drop(held);
        drop(next.await);
        wait_for_buffers(&store).await;
    }

    // A commit copies a value from one store to the other, and stops in the middle.
    let value = store.upload(&bytes[..], None).await.unwrap();
    let mut changes = uploaded("copy", value);
    let from = [Arc::new(store.store)];
    let buffers = &other.buffers;
    for (disk, work) in [(&disk, Work::Read), (&other_disk, Work::Write)] {
        let held = disk.hold_only(&[work]);
        {
            let mut copy = Box::pin(other.store.prepare(&mut changes, &from, buffers));
            run_until("a disk job", &mut copy, || disk.waiting() == 1).await;
        }
        // It needs only one.
        assert_eq!(buffers.in_use(), 1);
        drop(held);
        wait_for("free buffers", || buffers.in_use() == 0).await;
    }
    let left = buffers.take_one().await;
    let copy = other.store.prepare(&mut changes, &from, buffers);
    in_time(copy).await.unwrap();
    drop(left);
    other.commit(changes).await.unwrap();
    assert!(other.get("copy").await.unwrap().unwrap().bytes[..] == bytes);
    wait_for("free slots", || other.shared.unknown_slots() == 0).await;
    other.close().await;
}

/// They are cut off, but nothing hangs, and all buffers come back.
#[tokio::test]
async fn a_store_is_closed_while_streams_run() {
    let disk = FakeDisk::new(1);
    let store = start_with(&disk, 9, PART).await;
    let bytes = Random(1).bytes(6 * PART);
    put(&store, "key", &bytes).await;
    let buffers = Arc::clone(&store.buffers);
    let mut streams = Vec::with_capacity(4);
    for read in [0, 1, 2 * PART] {
        let mut stream = store.get_stream("key").await.unwrap().unwrap();
        stream.read_exact(&mut vec![0; read]).await.unwrap();
        streams.push((read, stream));
    }
    // One is dropped while its job waits for the disk, and one job is still there when the
    // store is closed.
    let held = disk.hold_only(&[Work::Read]);
    drop(store.get_stream("key").await.unwrap());
    streams.push((0, store.get_stream("key").await.unwrap().unwrap()));
    let mut closing = Box::pin(store.close_with_streams());
    assert!(timeout(SOON, &mut closing).await.is_err());
    drop(held);
    closing.await;
    // Each of the four has two at most.
    assert!((4..=8).contains(&buffers.in_use()), "{}", buffers.in_use());
    for (read, mut stream) in streams {
        let mut rest = Vec::new();
        assert!(stream.read_to_end(&mut rest).await.is_err());
        assert!(rest.len() <= 2 * PART && bytes[read..].starts_with(&rest));
    }
    assert_eq!(buffers.in_use(), 0);
}

/// A value that is damaged or an input that breaks gives the buffers back at once, although the
/// caller goes on.
#[tokio::test]
async fn failed_streams_give_their_buffers_back() {
    let disk = FakeDisk::new(1);
    let store = start_with(&disk, 2, PART).await;
    let bytes = Random(1).bytes(6 * PART);
    put(&store, "key", &bytes).await;
    for fail_at in [0, 100, PART, PART + 1, 3 * PART + 7, 6 * PART] {
        for known in [None, Some(bytes.len() as u64)] {
            let mut input = Input::new(&bytes, fail_at as u64);
            input.fail_at = Some(fail_at);
            let error = store.upload(input, known).await.unwrap_err();
            assert!(matches!(error, Error::Input(_)), "{error}");
            wait_for_buffers(&store).await;
        }
    }
    let good = disk.read("pages.dat");
    for block in [0, 9, 10, 35, 59] {
        let mut bad = good.clone();
        // The value has the first slots after the header.
        bad[(16 + block) * 4096 + 100] ^= 1;
        disk.overwrite("pages.dat", &bad);
        let stream = store.get_stream("key").await.unwrap().unwrap();
        assert!(read_all(stream).await.is_err());
        wait_for_buffers(&store).await;
    }
    disk.overwrite("pages.dat", &good);
    let stream = store.get_stream("key").await.unwrap().unwrap();
    assert!(read_all(stream).await.unwrap() == bytes);
    assert_eq!(store.buffers.made(), 2);
    store.close().await;
}

/// Clients that stand still keep their buffers, and all others wait. Once they go on, so does
/// everybody.
#[tokio::test]
async fn slow_clients_share_the_buffers() {
    let disk = FakeDisk::new(1);
    let store = Arc::new(start_with(&disk, 5, PART).await);
    let bytes = Random(1).bytes(4 * PART);
    put(&store, "key", &bytes).await;
    let (mut sender, receiver): (DuplexStream, _) = tokio::io::duplex(1000);
    let copy = Arc::clone(&store);
    let upload = tokio::spawn(async move { copy.upload(receiver, None).await });
    sender.write_all(&bytes[..PART + 1000]).await.unwrap();
    let mut slow = store.get_stream("key").await.unwrap().unwrap();
    slow.read_u8().await.unwrap();

    let others = (0..20).map(|number| {
        let (store, bytes) = (Arc::clone(&store), bytes.clone());
        tokio::spawn(async move {
            if number % 2 == 0 {
                let stream = store.get_stream("key").await.unwrap().unwrap();
                assert!(read_all(stream).await.unwrap() == bytes);
            } else {
                store.upload(&bytes[..], None).await.unwrap();
            }
        })
    });
    let others: Vec<_> = others.collect();
    tokio::time::sleep(SOON).await;
    assert!(others.iter().all(|other| !other.is_finished()));
    // The upload ends, and the download goes on slowly.
    drop(sender);
    let value = upload.await.unwrap().unwrap();
    assert_eq!(value.size(), PART as u64 + 1000);
    let mut found = vec![bytes[0]];
    while slow.read_buf(&mut found).await.unwrap() > 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(found == bytes);
    drop((slow, value));
    for other in others {
        in_time(other).await.unwrap();
    }
    assert!((2..=5).contains(&store.buffers.made()));
    Arc::into_inner(store).unwrap().close().await;
}

/// `SMALL` starts a flush after three full parts, and there is always one at the end.
#[tokio::test]
async fn an_upload_is_flushed_again_and_again() {
    let disk = FakeDisk::new(1);
    let store = start_with(&disk, 2, PART).await;
    let step = usize::try_from(SMALL.most_unflushed).unwrap();
    for (size, expected) in [
        (PART - 1, 0),
        (2 * PART, 1),
        (step - 1, 1),
        (step, 2),
        (step + 1, 2),
        (2 * step - 1, 2),
        (2 * step + PART, 3),
        (5 * step + 1, 6),
    ] {
        let bytes = Random(1).bytes(size);
        for known in [None, Some(size as u64)] {
            let before = disk.flushes();
            let value = store.upload(&bytes[..], known).await.unwrap();
            assert_eq!(disk.flushes() - before, expected, "{size}");
            drop(value);
        }
    }
    store.close().await;
}

/// The next parts are written while a flush runs, but no second one is started meanwhile.
#[tokio::test]
async fn an_upload_waits_only_for_the_flush_before() {
    let disk = FakeDisk::new(1);
    let store = start_with(&disk, 2, PART).await;
    let bytes = Random(1).bytes(10 * PART + 5);
    let read = AtomicUsize::new(0);
    let before = disk.flushes();
    let held = disk.hold_only(&[Work::Flush]);
    let mut upload = Box::pin(store.upload(Counted(&bytes, &read), None));
    // Six parts are written, and the seventh was read meanwhile.
    let is_there = || disk.waiting() == 1 && read.load(Ordering::Relaxed) >= 7 * PART;
    run_until("the seventh part", &mut upload, is_there).await;
    assert_eq!(read.load(Ordering::Relaxed), 7 * PART);
    assert_eq!(disk.waiting(), 1);
    drop(held);
    let value = upload.await.unwrap();
    assert_eq!(disk.flushes() - before, 4);
    store.commit(uploaded("key", value)).await.unwrap();
    assert!(store.get("key").await.unwrap().unwrap().bytes[..] == bytes);
    store.close().await;
}

/// Once everything is written, others can have the buffers.
#[tokio::test]
async fn no_buffers_are_kept_during_the_last_flush() {
    let disk = FakeDisk::new(1);
    let store = start_with(&disk, 2, PART).await;
    // The second one ends exactly with its last full part.
    for size in [2 * PART + 5, 2 * PART] {
        let bytes = Random(1).bytes(size);
        let held = disk.hold_only(&[Work::Flush]);
        let mut upload = Box::pin(store.upload(&bytes[..], None));
        run_until("the last flush", &mut upload, || disk.waiting() == 1).await;
        assert_eq!(store.buffers.in_use(), 0);
        drop(held);
        assert_eq!(upload.await.unwrap().size(), size as u64);
    }
    store.close().await;
}

/// The upload fails with it, wherever it is by then, and so does everything after it.
#[tokio::test]
async fn a_flush_fails_during_an_upload() {
    let old = Random(1).bytes(2 * PART);
    // The upload is still going on, or has written everything and waits for the flush.
    for (parts, read_by_then) in [(10, 7), (4, 4)] {
        let disk = FakeDisk::new(1);
        let store = start_with(&disk, 2, PART).await;
        put(&store, "key", &old).await;
        let bytes = Random(2).bytes(parts * PART);
        let read = AtomicUsize::new(0);
        let held = disk.hold_only(&[Work::Flush]);
        let mut upload = Box::pin(store.upload(Counted(&bytes, &read), None));
        let is_read = || read.load(Ordering::Relaxed) >= read_by_then * PART;
        let is_there = || disk.waiting() == 1 && is_read();
        run_until("the last part", &mut upload, is_there).await;
        // Everything else is done, so this is the next step.
        disk.plan(Fault::Fail(1));
        let before = disk.flushes();
        drop(held);
        let error = upload.await.unwrap_err();
        assert!(matches!(error, Error::NotSaved(_)), "{error}");
        assert_eq!(read.load(Ordering::Relaxed), read_by_then * PART);
        assert_eq!(disk.flushes() - before, 1);

        assert!(store.status().is_stopped);
        let error = store.upload(&bytes[..], None).await.unwrap_err();
        assert!(matches!(error, Error::Unavailable), "{error}");
        let error = store.commit(set("other", vec![1])).await.unwrap_err();
        assert!(matches!(error, Error::Unavailable), "{error}");
        assert!(store.get("key").await.unwrap().unwrap().bytes[..] == old);
        store.close().await;
        for seed in 0..5 {
            let store = start(&disk.after_power_cut(seed), SMALL).await.unwrap();
            assert!(store.get("key").await.unwrap().unwrap().bytes[..] == old);
            assert_eq!(store.shared.unknown_slots(), 0);
            put(&store, "key", &bytes).await;
            store.close().await;
        }
    }
}
