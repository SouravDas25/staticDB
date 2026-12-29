//! Large values that are written and read as streams.

use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadBuf};

use super::*;

/// How much is read or written at once.
pub(super) const PART: usize = SMALL.most_small;

/// Gives its bytes in pieces of random sizes, and often has to be asked again.
pub(super) struct Input {
    bytes: Vec<u8>,
    at: usize,
    random: Random,
    /// It fails after this many bytes.
    pub(super) fail_at: Option<usize>,
}

impl Input {
    pub(super) fn new(bytes: &[u8], seed: u64) -> Self {
        Self {
            bytes: bytes.to_vec(),
            at: 0,
            random: Random(seed),
            fail_at: None,
        }
    }
}

impl AsyncRead for Input {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.random.chance(30) {
            context.waker().wake_by_ref();
            return Poll::Pending;
        }
        let end = self.fail_at.unwrap_or(self.bytes.len());
        if self.at == end && self.fail_at.is_some() {
            return Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()));
        }
        let most = [100, 5000, 100_000][self.random.below(3)];
        let count = (1 + self.random.below(most))
            .min(end - self.at)
            .min(out.remaining());
        out.put_slice(&self.bytes[self.at..self.at + count]);
        self.at += count;
        Poll::Ready(Ok(()))
    }
}

pub(super) async fn read_all(mut stream: ValueStream) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await?;
    Ok(bytes)
}

pub(super) fn uploaded(key: &str, value: Upload) -> Changes {
    let mut changes = Changes::new();
    let video = DataType::label("video/mp4").unwrap();
    changes.set_uploaded(key, value, video).unwrap();
    changes
}

/// Uploads this value and commits it.
pub(super) async fn put(store: &Store, key: &str, bytes: &[u8]) {
    let value = store.upload(bytes, None).await.unwrap();
    store.commit(uploaded(key, value)).await.unwrap();
}

#[tokio::test]
async fn values_of_every_size_come_back() {
    let disk = FakeDisk::new(1);
    let mut random = Random(1);
    let mut expected = Vec::new();
    let store = start(&disk, SMALL).await.unwrap();
    for size in [
        0,
        1,
        4080,
        PART - 1,
        PART,
        PART + 1,
        2 * PART,
        2 * PART + 4081,
        1_000_000,
    ] {
        for is_known in [false, true] {
            let bytes = random.bytes(size);
            let input = Input::new(&bytes, size as u64);
            let value = store.upload(input, is_known.then_some(size as u64)).await;
            let value = value.unwrap();
            assert_eq!(value.size(), size as u64);
            let key = format!("{size} {is_known}");
            store.commit(uploaded(&key, value)).await.unwrap();
            // The same value without a stream.
            let changes = set(&format!("{key} set"), bytes.clone());
            store.commit(changes).await.unwrap();
            expected.push((key, bytes));
        }
    }
    let large = expected.iter().filter(|(_, bytes)| bytes.len() > PART);
    // A value that fills the first part exactly is only known to be large if it is set.
    let exact = expected.iter().filter(|(_, bytes)| bytes.len() == PART);
    let count = 2 * large.count() + exact.count();
    assert_eq!(store.status().large_values, count);
    // A table may just be saved in the background.
    wait_for("free slots", || store.shared.unknown_slots() == 0).await;
    store.close().await;

    let store = start(&disk.after_power_cut(1), SMALL).await.unwrap();
    assert_eq!(store.status().large_values, count);
    for (key, bytes) in &expected {
        let object = store.get(key).await.unwrap().unwrap();
        assert_eq!(
            (&object.bytes[..], object.data_type.as_str()),
            (&bytes[..], "video/mp4")
        );
        let stream = store.get_stream(key).await.unwrap().unwrap();
        assert_eq!(
            (stream.size(), stream.data_type()),
            (bytes.len() as u64, &object.data_type)
        );
        assert_eq!(read_all(stream).await.unwrap(), *bytes);
        let object = store.get(&format!("{key} set")).await.unwrap().unwrap();
        assert_eq!(
            (&object.bytes[..], object.data_type),
            (&bytes[..], DataType::Block)
        );
    }
    assert!(store.get_stream("missing").await.unwrap().is_none());
    store.close().await;
}

/// Uploads that go wrong leave nothing behind, and the key keeps its value.
#[tokio::test]
async fn a_broken_upload_leaves_nothing_behind() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    let old = Random(1).bytes(3 * PART);
    put(&store, "key", &old).await;
    let bytes = Random(2).bytes(5 * PART + 100);
    for size in [100, PART, PART + 1, 3 * PART, bytes.len()] {
        for known in [None, Some(size as u64)] {
            for fail_at in [0, 1, size / 2, size - 1] {
                let mut input = Input::new(&bytes[..size], fail_at as u64);
                input.fail_at = Some(fail_at);
                let error = store.upload(input, known).await.unwrap_err();
                assert!(matches!(error, Error::Input(_)), "{error}");
            }
        }
        for wrong in [size - 1, size + 1, 2 * size, 1] {
            let input = Input::new(&bytes[..size], wrong as u64);
            let error = store.upload(input, Some(wrong as u64)).await.unwrap_err();
            assert!(matches!(error, Error::Invalid(_)), "{error}");
        }
    }
    // It was complete, but nobody committed it.
    drop(store.upload(&bytes[..], None).await.unwrap());
    wait_for("free slots", || store.shared.unknown_slots() == 0).await;
    assert_eq!(store.get("key").await.unwrap().unwrap().bytes[..], old);
    store.close().await;
}

#[tokio::test]
async fn too_large_values_are_refused() {
    let disk = FakeDisk::new(1);
    let options = Options {
        largest_value: 3 * PART as u64,
        ..Options::default()
    };
    let copy = disk.clone();
    let store = Store::start(move || Ok(copy), SMALL, options);
    let store = store.await.unwrap();
    let bytes = vec![1; 3 * PART + 1];
    for size in [None, Some(bytes.len() as u64)] {
        let error = store.upload(&bytes[..], size).await.unwrap_err();
        assert!(matches!(error, Error::TooLarge(_)), "{error}");
    }
    assert!(store.upload(&bytes[1..], None).await.is_ok());
    // The same if it does not come from a stream.
    let error = store.commit(set("key", bytes)).await.unwrap_err();
    assert!(matches!(error, Error::TooLarge(_)), "{error}");
    wait_for("free slots", || store.shared.unknown_slots() == 0).await;
    store.close().await;
}

/// Something fails, or the power goes off, at every step of an upload and its commit.
#[tokio::test]
async fn faults_during_an_upload_lose_nothing() {
    let old = Random(1).bytes(3 * PART);
    let new = Random(2).bytes(4 * PART + 5000);
    let start_disk = FakeDisk::new(1);
    let store = start(&start_disk, SMALL).await.unwrap();
    put(&store, "key", &old).await;
    store.close().await;

    let mut outcomes = [0; 3];
    for step in 1.. {
        let mut has_ended = false;
        for fault in [Fault::Fail, Fault::Forget, Fault::Broken, Fault::PowerCut] {
            let disk = start_disk.after_kill();
            let store = start(&disk, SMALL).await.unwrap();
            disk.plan(fault(step));
            let result = async {
                let value = store.upload(&new[..], None).await?;
                store.commit(uploaded("key", value)).await
            };
            let result = result.await;
            has_ended |= disk.steps() < step;
            let now = store.get("key").await.unwrap().unwrap();
            assert_eq!(now.bytes[..], if result.is_ok() { &new } else { &old }[..]);
            outcomes[usize::from(result.is_err())] += 1;
            store.close().await;
            for seed in 0..5 {
                let store = start(&disk.after_power_cut(seed), SMALL).await.unwrap();
                let found = store.get("key").await.unwrap().unwrap();
                match &result {
                    Ok(_) => assert_eq!(found.bytes[..], new),
                    Err(Error::ResultUnknown(_)) => {
                        assert!(found.bytes[..] == old || found.bytes[..] == new);
                        outcomes[2] += 1;
                    }
                    Err(_) => assert_eq!(found.bytes[..], old),
                }
                assert_eq!(store.shared.unknown_slots(), 0);
                store.close().await;
            }
        }
        if has_ended {
            break;
        }
    }
    assert!(outcomes.iter().all(|&count| count > 3), "{outcomes:?}");
}

/// Polls a future this many times and then drops it. Gives its result if it was finished.
pub(super) async fn cancel_after<F: Future>(future: F, polls: usize) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    for _ in 0..polls {
        let mut context = Context::from_waker(Waker::noop());
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return Some(output);
        }
        // The disk threads get some time, but not always enough. Timers are too coarse here.
        let start = Instant::now();
        while start.elapsed() < Duration::from_micros(100) {
            tokio::task::yield_now().await;
        }
    }
    None
}

/// Callers can stop waiting at any moment, also while a disk thread works for them.
#[tokio::test]
async fn cancelled_requests_leave_nothing_behind() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    let bytes = Random(1).bytes(5 * PART + 1000);
    put(&store, "key", &bytes).await;
    let mut finished = [0; 3];
    for round in 0..70 {
        // How far each one gets depends on the other threads. The last ones are finished.
        let polls = if round < 60 { round } else { usize::MAX };
        let upload = store.upload(Input::new(&bytes, round as u64), None);
        let value = cancel_after(upload, polls).await;
        finished[0] += u32::from(value.is_some());
        if let Some(value) = value {
            let commit = store.commit(uploaded("key", value.unwrap()));
            finished[1] += u32::from(
                cancel_after(commit, if round < 60 { round % 5 } else { polls })
                    .await
                    .is_some(),
            );
        }
        let read = async {
            let stream = store.get_stream("key").await.unwrap().unwrap();
            read_all(stream).await.unwrap()
        };
        if let Some(found) = cancel_after(read, polls).await {
            assert!(found == bytes);
            finished[2] += 1;
        }
    }
    assert!(
        finished.iter().all(|&count| (10..=69).contains(&count)),
        "{finished:?}"
    );
    // Commits that were queued are still saved, so wait for them too.
    store.commit(set("last", vec![1])).await.unwrap();
    wait_for("free slots", || store.shared.unknown_slots() == 0).await;
    assert!(store.get("key").await.unwrap().unwrap().bytes[..] == bytes);
    store.close().await;
}

#[tokio::test]
async fn a_stopped_store_takes_no_uploads() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    let bytes = Random(1).bytes(3 * PART);
    put(&store, "key", &bytes).await;
    let value = store.upload(&bytes[..], None).await.unwrap();
    // The flush of the WAL fails.
    disk.plan(Fault::Fail(2));
    let error = store.commit(uploaded("key", value)).await.unwrap_err();
    assert!(matches!(error, Error::ResultUnknown(_)), "{error}");
    disk.plan(Fault::None);
    assert!(store.status().is_stopped);
    let error = store.upload(&bytes[..], None).await.unwrap_err();
    assert!(matches!(error, Error::Unavailable), "{error}");
    let error = store.commit(set("other", bytes.clone())).await.unwrap_err();
    assert!(matches!(error, Error::Unavailable), "{error}");
    assert!(store.get("key").await.unwrap().unwrap().bytes[..] == bytes);
    store.close().await;
}

#[tokio::test]
async fn a_replaced_value_can_still_be_read_to_its_end() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    let old = Random(1).bytes(20 * PART);
    put(&store, "key", &old).await;
    let mut stream = store.get_stream("key").await.unwrap().unwrap();
    let mut start = vec![0; 1000];
    stream.read_exact(&mut start).await.unwrap();

    // New data goes to all slots that are free. The old value has to keep its own.
    let slots = store.shared.unknown_slots();
    assert_eq!(slots, 0);
    let new = Random(2).bytes(20 * PART);
    for _ in 0..5 {
        put(&store, "key", &new).await;
    }
    store.commit(set("small", vec![1; 30_000])).await.unwrap();
    assert!(store.shared.unknown_slots() > 0);
    let rest = read_all(stream).await.unwrap();
    assert!([start, rest].concat() == old);
    wait_for("free slots", || store.shared.unknown_slots() == 0).await;
    assert!(store.get("key").await.unwrap().unwrap().bytes[..] == new);

    // The same for a deleted value.
    let stream = store.get_stream("key").await.unwrap().unwrap();
    let mut delete = Changes::new();
    delete.delete("key").unwrap();
    store.commit(delete).await.unwrap();
    assert_eq!(store.get("key").await.unwrap(), None);
    assert_eq!(store.status().large_values, 0);
    put(&store, "other", &old).await;
    assert!(read_all(stream).await.unwrap() == new);
    store.close().await;
}

/// Everything before the damage is right, and nothing damaged is ever given out.
#[tokio::test]
async fn a_damaged_value_is_cut_off() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    let bytes = Random(1).bytes(6 * PART + 77);
    put(&store, "key", &bytes).await;
    put(&store, "other", &bytes).await;
    let good = disk.read("pages.dat");
    // The first value has the first slots after the header.
    let start = 16 * 4096;
    for at in (0..bytes.len()).step_by(PART / 2 + 13) {
        let mut bad = good.clone();
        // Every block has 16 bytes in front.
        bad[start + at + 16 * (at / 4080 + 1)] ^= 1;
        disk.overwrite("pages.dat", &bad);
        let mut stream = store.get_stream("key").await.unwrap().unwrap();
        let mut found = Vec::new();
        let error = stream.read_to_end(&mut found).await.unwrap_err();
        assert_eq!(found.len(), at / PART * PART);
        assert!(found[..] == bytes[..found.len()]);
        let error = error.into_inner().unwrap().downcast::<Error>().unwrap();
        assert!(matches!(*error, Error::Damaged { .. }), "{error}");
        // It stays an error.
        assert!(stream.read_u8().await.is_err());
        let whole = store.get("key").await;
        assert!(matches!(whole, Err(Error::Damaged { .. })));
        assert!(store.get("other").await.unwrap().unwrap().bytes[..] == bytes);
    }
    disk.overwrite("pages.dat", &good);
    store.close().await;
}

/// Slow clients hold on to memory, but not to disk threads.
#[tokio::test]
async fn slow_streams_do_not_hold_up_others() {
    let disk = FakeDisk::new(1);
    let copy = disk.clone();
    let options = Options {
        stream_memory: 40 * 2 * PART,
        ..Options::default()
    };
    let store = Store::start(move || Ok(copy), SMALL, options);
    let store = Arc::new(store.await.unwrap());
    let bytes = Random(1).bytes(10 * PART);
    put(&store, "large", &bytes).await;
    let mut stalled = Vec::new();
    for _ in 0..30 {
        let mut stream = store.get_stream("large").await.unwrap().unwrap();
        stream.read_u8().await.unwrap();
        stalled.push(stream);
    }
    // These wait for more bytes in the middle of an upload.
    let mut uploads = Vec::new();
    for _ in 0..10 {
        let (mut sender, receiver) = tokio::io::duplex(1000);
        let copy = Arc::clone(&store);
        uploads.push((
            tokio::spawn(async move {
                let value = copy.upload(receiver, None).await?;
                copy.commit(uploaded("uploaded", value)).await
            }),
            {
                use tokio::io::AsyncWriteExt;
                sender.write_all(&bytes[..3 * PART / 2]).await.unwrap();
                sender
            },
        ));
    }
    // Everybody else goes on.
    for number in 0..100 {
        let key = format!("key{number}");
        store.commit(set(&key, vec![1; 3000])).await.unwrap();
        assert!(store.get(&key).await.unwrap().is_some());
    }
    assert!(store.get("large").await.unwrap().unwrap().bytes[..] == bytes);

    // All memory for streams is taken now, so the next one has to wait.
    let next = store.get_stream("large");
    let mut next = Box::pin(next);
    let is_waiting = tokio::time::timeout(Duration::from_millis(50), &mut next).await;
    assert!(is_waiting.is_err());
    stalled.pop();
    let stream = next.await.unwrap().unwrap();
    assert!(read_all(stream).await.unwrap() == bytes);

    for (task, mut sender) in uploads {
        use tokio::io::AsyncWriteExt;
        sender.write_all(&bytes[3 * PART / 2..]).await.unwrap();
        drop(sender);
        task.await.unwrap().unwrap();
    }
    assert!(store.get("uploaded").await.unwrap().unwrap().bytes[..] == bytes);
    for mut stream in stalled {
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).await.unwrap();
        assert!(rest == bytes[1..]);
    }
    wait_for("free slots", || store.shared.unknown_slots() == 0).await;
    Arc::into_inner(store).unwrap().close().await;
}

/// Large values are written, replaced, deleted and read by many tasks at once.
#[tokio::test(flavor = "multi_thread")]
async fn many_tasks_use_large_values() {
    let folder = temporary_folder("large-values");
    let store = Arc::new(open_folder(&folder).await.unwrap());
    /// Every value repeats one number, and its data type has the same one. So a mix of two
    /// values is noticed.
    fn is_whole(bytes: &[u8], data_type: &DataType) -> bool {
        assert_eq!(data_type.as_str(), format!("type{}", bytes[0]));
        bytes.len() % 1000 == usize::from(bytes[0]) && bytes.iter().all(|&byte| byte == bytes[0])
    }
    let tasks: Vec<_> = (0..24)
        .map(|task| {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                let mut random = Random(task);
                for _ in 0..60 {
                    let key = format!("key{}", random.below(6));
                    match random.below(6) {
                        0 | 1 => {
                            let number = 1 + random.below(250);
                            let size = random.below(400) * 1000 + number;
                            let bytes = vec![u8::try_from(number).unwrap(); size];
                            let value = store.upload(&bytes[..], None).await.unwrap();
                            let data_type = DataType::label(&format!("type{number}")).unwrap();
                            let mut changes = Changes::new();
                            changes.set_uploaded(&key, value, data_type).unwrap();
                            store.commit(changes).await.unwrap();
                        }
                        2 => {
                            let mut delete = Changes::new();
                            delete.delete(&key).unwrap();
                            store.commit(delete).await.unwrap();
                        }
                        3 => {
                            if let Some(object) = store.get(&key).await.unwrap() {
                                assert!(is_whole(&object.bytes, &object.data_type));
                            }
                        }
                        _ => {
                            if let Some(stream) = store.get_stream(&key).await.unwrap() {
                                let (size, data_type) = (stream.size(), stream.data_type().clone());
                                let bytes = read_all(stream).await.unwrap();
                                assert!(bytes.len() as u64 == size && is_whole(&bytes, &data_type));
                            }
                        }
                    }
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    wait_for("free slots", || store.shared.unknown_slots() == 0).await;
    let count = store.status().large_values;
    Arc::into_inner(store).unwrap().close().await;
    let store = open_folder(&folder).await.unwrap();
    assert_eq!(store.status().large_values, count);
    assert_eq!(store.shared.unknown_slots(), 0);
    for number in 0..6 {
        if let Some(object) = store.get(&format!("key{number}")).await.unwrap() {
            assert!(is_whole(&object.bytes, &object.data_type));
        }
    }
    store.close().await;
    std::fs::remove_dir_all(folder).unwrap();
}

#[tokio::test]
async fn a_store_can_be_closed_while_streams_are_open() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    let bytes = Random(1).bytes(10 * PART);
    put(&store, "key", &bytes).await;
    let mut stream = store.get_stream("key").await.unwrap().unwrap();
    let value = store.upload(&bytes[..], None).await.unwrap();
    let buffers = store.close_with_streams().await;
    // At most two parts were read ahead.
    let mut found = Vec::new();
    assert!(stream.read_to_end(&mut found).await.is_err());
    drop(stream);
    assert_eq!(buffers.in_use(), 0);
    assert!(found.len() <= 2 * PART && found[..] == bytes[..found.len()]);

    // The slots of this value say nothing about any other store.
    let store = start(&disk, SMALL).await.unwrap();
    let error = store.commit(uploaded("key", value)).await.unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
    assert!(store.get("key").await.unwrap().unwrap().bytes[..] == bytes);
    store.close().await;
}

/// A value was uploaded to one store, and its key belongs to another one. It is copied there.
#[tokio::test]
async fn a_value_can_be_uploaded_to_another_store() {
    let disks = [1, 2].map(FakeDisk::new);
    let stores = disks.each_ref().map(|disk| {
        let (store, recovery) = open(disk, SMALL);
        Arc::new(super::super::Store::start(store, recovery).unwrap())
    });
    let buffers = BufferPool::new(1 << 20, PART, PART);
    let bytes = Random(1).bytes(5 * PART + 7);
    let value = stores[0].upload(&bytes[..], None, 1 << 30, &buffers);
    let mut changes = uploaded("key", value.await.unwrap());
    let [first, second] = &stores;
    second
        .prepare(&mut changes, &stores, &buffers)
        .await
        .unwrap();
    let place = second.place().await.unwrap();
    second.send(changes, place).await.unwrap().unwrap();
    assert!(second.get(b"key").await.unwrap().unwrap().bytes[..] == bytes);
    assert!(first.get(b"key").await.unwrap().is_none());
    for store in stores {
        assert_eq!(store.shared().unknown_slots(), 0);
        let closed = store.close().unwrap();
        drop(store);
        let _ = closed.await;
    }
    let store = start(&disks[1].after_power_cut(1), SMALL).await.unwrap();
    assert!(store.get("key").await.unwrap().unwrap().bytes[..] == bytes);
    store.close().await;
}

/// Somebody still has the store, and an upload waits for a client that sends nothing. The folder is
/// unlocked all the same, and nothing is written after that.
#[tokio::test]
async fn closing_waits_for_nobody() {
    let disk = FakeDisk::new(1);
    let (store, recovery) = open(&disk, SMALL);
    let store = Arc::new(super::super::Store::start(store, recovery).unwrap());
    let buffers = BufferPool::new(1 << 20, PART, PART);
    let bytes = Random(1).bytes(3 * PART);
    let (mut client, input) = tokio::io::duplex(PART);
    let upload = {
        let (store, buffers) = (Arc::clone(&store), Arc::clone(&buffers));
        let size = Some(bytes.len() as u64);
        tokio::spawn(async move { store.upload(input, size, 1 << 30, &buffers).await })
    };
    client.write_all(&bytes[..2 * PART]).await.unwrap();
    // A commit that is in the queue is still saved.
    let place = store.place().await.unwrap();
    let result = store.send(set("key", vec![7; 100]), place);
    let closed = store.close().expect("nobody has closed it before");
    let limit = Duration::from_secs(10);
    tokio::time::timeout(limit, closed).await.unwrap().unwrap();
    result.await.unwrap().unwrap();
    assert!(store.close().is_none());

    let steps = disk.steps();
    // The upload may have noticed it already.
    let _ = client.write_all(&bytes[2 * PART..]).await;
    drop(client);
    let error = upload.await.unwrap().unwrap_err();
    assert!(matches!(error, Error::Unavailable), "{error}");
    assert_eq!((buffers.in_use(), disk.steps()), (0, steps));
    assert!(matches!(store.place().await, Err(Error::Unavailable)));
    drop(store);
    let store = start(&disk.after_power_cut(1), SMALL).await.unwrap();
    assert_eq!(store.get("key").await.unwrap().unwrap().bytes[..], [7; 100]);
    store.close().await;
}

#[tokio::test]
async fn a_commit_can_be_tried_again_with_uploaded_values() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    let bytes = Random(1).bytes(3 * PART);
    let value = store.upload(&bytes[..], None).await.unwrap();
    let changes = uploaded("key", value);
    disk.plan(Fault::Fail(1));
    let error = store.commit(changes.clone()).await.unwrap_err();
    assert!(matches!(error, Error::NotSaved(_)), "{error}");
    // Something else could take the slots of the value here, if they were free.
    put(&store, "other", &Random(2).bytes(3 * PART)).await;
    store.commit(changes.clone()).await.unwrap();
    // Even if it is replaced and then set again.
    put(&store, "key", &Random(3).bytes(3 * PART)).await;
    store.commit(changes).await.unwrap();
    assert!(store.get("key").await.unwrap().unwrap().bytes[..] == bytes);
    assert_eq!(store.shared.unknown_slots(), 0);
    store.close().await;
    let store = start(&disk.after_power_cut(3), SMALL).await.unwrap();
    assert!(store.get("key").await.unwrap().unwrap().bytes[..] == bytes);
    store.close().await;
}
