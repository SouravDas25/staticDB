//! What two reviews found about full stores, failed flushes and lowered limits. Each of these
//! tests failed once.

use super::*;
use staticdb_files::testing::{SLOT, SLOT_DATA};

/// Kept free for the WAL and the manifest, and for merging.
const LOGS: u64 = 700 << 10;
const MERGING: u64 = 3 << 20;
const WITH_RESERVE: Settings = Settings {
    reserve: Reserve {
        logs: LOGS,
        merging: MERGING,
        smallest_limit: 0,
    },
    ..SMALL
};

/// Compared to a step of merging, this reserve is about as large as in `Settings::NORMAL`. With less,
/// it can be used up while nothing can be freed yet, and then not even deletes are saved any more.
const SMALL_RESERVE: Settings = Settings {
    reserve: Reserve {
        merging: 5 << 19,
        ..WITH_RESERVE.reserve
    },
    ..SMALL
};

/// A full store can always save one more memory table and then merge it. Everything that makes room in
/// a full store relies on this.
#[test]
fn the_reserve_is_enough_for_a_table_and_a_step_of_merging() {
    for settings in [Settings::NORMAL, SMALL_RESERVE] {
        let table = staticdb_files::room_for(settings.memory_table as u64);
        let needed = table + settings.merging.most_room();
        let reserve = settings.reserve.merging;
        assert!(needed <= reserve, "{needed} of {reserve}");
        // Otherwise, the tests would be easier than what programs use.
        assert!(needed > reserve / 5 * 4, "{needed} of {reserve}");
    }
}

fn delete(key: &str) -> Changes {
    let mut changes = Changes::new();
    changes.delete(key).unwrap();
    changes
}

fn uploaded(key: &str, value: Upload) -> Changes {
    let mut changes = Changes::new();
    changes.set_uploaded(key, value).unwrap();
    changes
}

/// Lowers the limit so that exactly this many bytes can still be written.
fn leave_free(store: &Store, free: u64) {
    let full = store.status().used + free;
    // A thousandth of the limit is kept free as well.
    let limit = (full + LOGS + MERGING) * 1000 / 999;
    store.set_limit(limit).unwrap();
    let left = store.status().free;
    assert!(left.abs_diff(free) < 100, "{left} instead of {free}");
}

/// Whether this works after some tries. Making room takes the background threads a moment.
async fn works_soon<T>(mut attempt: impl AsyncFnMut() -> Result<T, Error>) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) {
        match attempt().await {
            Ok(_) => return true,
            Err(Error::StoreFull(_)) => tokio::time::sleep(Duration::from_millis(1)).await,
            Err(error) => panic!("{error}"),
        }
    }
    false
}

/// The WAL can say that a large value is in use although its commit has failed. The end of the
/// file must not be cut off then, or the store could not be opened again.
#[test]
fn the_file_stays_as_long_after_a_failed_commit() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL);
    let shared = Arc::clone(store.shared());
    let mut file = shared.open_file().unwrap();
    let bytes = vec![7; 5_000_000];
    let mut changes = set("large", bytes.clone());
    let written = shared.write_large(&changes, &mut file).unwrap();
    let flushed = shared.flush().unwrap();
    for (key, value) in written {
        changes.set_large(&key, value.after(&flushed)).unwrap();
    }
    // The commit is written, but the flush of the WAL fails.
    disk.plan(Fault::Fail(2));
    let error = store.commit(&[changes]).unwrap_err();
    assert!(matches!(error, Error::ResultUnknown { .. }), "{error}");
    // The merger does this whenever it is woken. Nothing in memory uses the slots any more.
    let size = disk.read("pages.dat").len();
    shared.shrink();
    assert_eq!(disk.read("pages.dat").len(), size);

    let (store, _) = open(&disk.after_kill(), SMALL);
    let found = store.shared().get(b"large");
    let Ok(Answer::Known(Some((Value::Large(value), _)))) = found else {
        panic!("this disk has the whole commit");
    };
    let mut found = Vec::new();
    file.read_into(&value, 0, usize::MAX, &mut found).unwrap();
    assert!(found == bytes);
}

/// The same for the manifest and the tables of a merge. One step after the other fails.
#[test]
fn the_file_stays_as_long_after_a_failed_merge() {
    let settings = Settings {
        growth: SLOT,
        ..SMALL
    };
    let start = FakeDisk::new(1);
    let (mut store, _) = open(&start, settings);
    let mut changes = Changes::new();
    for number in 0..40 {
        let key = format!("key{number}");
        changes.set(&key, vec![1; 9000]).unwrap();
    }
    store.commit(&[changes]).unwrap();
    store.save_early().unwrap();
    store.shared().save_full_table().unwrap();
    drop(store);

    let mut stopped = 0;
    for step in 1.. {
        let disk = start.after_kill();
        let (store, _) = open(&disk, settings);
        let shared = store.shared();
        let mut files = [shared.open_file().unwrap()];
        disk.plan(Fault::Fail(step));
        // Some steps are tried again in another way, so it can work all the same.
        let result = shared.merge_tables(&mut files, Some(CommitNo(1)));
        let has_ended = disk.steps() < step;
        shared.shrink();
        stopped += u32::from(store.is_stopped());
        let (again, _) = open(&disk.after_kill(), settings);
        assert_eq!(again.shared().saved_objects(), 40);
        if has_ended {
            assert_eq!(result.unwrap(), Done::Step);
            break;
        }
    }
    // The flush of the page file, and the one of the manifest.
    assert_eq!(stopped, 2);
}

/// With only a few new tables there is no level yet. A full store has to merge them too.
#[tokio::test]
async fn a_full_store_merges_its_first_tables() {
    for is_deleted in [false, true] {
        let disk = FakeDisk::new(1);
        let store = start(&disk, WITH_RESERVE).await.unwrap();
        // Two or three tables, and all of them have the same keys.
        for number in 0..34 {
            let key = format!("key{}", number % 11);
            store.commit(set(&key, vec![1; 9000])).await.unwrap();
        }
        wait_for("saved tables", || store.shared.is_idle()).await;
        assert!((2..4).contains(&store.status().unmerged_tables));
        if is_deleted {
            for number in 0..11 {
                store.commit(delete(&format!("key{number}"))).await.unwrap();
            }
        }
        leave_free(&store, 0);
        let is_saved = works_soon(async || store.commit(set("new", vec![1; 100])).await).await;
        assert!(is_saved, "deleted: {is_deleted}, {:?}", store.status());
        store.close().await;
    }
}

/// A store with a level, and with replaced data in new tables. It is not enough to be merged
/// normally.
async fn with_replaced_data(disk: &FakeDisk) -> Store {
    let store = start(disk, WITH_RESERVE).await.unwrap();
    for number in 0..60 {
        let key = format!("key{number}");
        store.commit(set(&key, vec![1; 9000])).await.unwrap();
    }
    store.compact().await.unwrap();
    for number in 0..34 {
        let key = format!("key{number}");
        store.commit(set(&key, vec![2; 9000])).await.unwrap();
    }
    wait_for("saved tables", || store.shared.is_idle()).await;
    assert!((2..4).contains(&store.status().unmerged_tables));
    store
}

/// Someone who only uploads must not be refused for good. No small commit is refused here,
/// because that would lead to looking for space as well.
#[tokio::test]
async fn a_refused_upload_makes_a_full_store_look_for_space() {
    let disk = FakeDisk::new(1);
    let store = with_replaced_data(&disk).await;
    leave_free(&store, 0);
    assert_eq!(store.status().fill, Fill::Full);
    let bytes = vec![3; 60_000];
    assert!(works_soon(async || store.upload(&bytes[..], Some(60_000)).await).await);
    store.close().await;

    // The same for values that are too large for sorted tables, but do not come from a stream.
    let disk = FakeDisk::new(1);
    let store = with_replaced_data(&disk).await;
    leave_free(&store, 0);
    assert!(works_soon(async || store.commit(set("large", bytes.clone())).await).await);
    store.close().await;
}

/// There is some room, so the store does not count as full, but this upload needs more.
#[tokio::test]
async fn a_refused_upload_finds_space_in_a_nearly_full_store() {
    let disk = FakeDisk::new(1);
    let store = with_replaced_data(&disk).await;
    leave_free(&store, 3 * SLOT / 2);
    assert_eq!(store.status().fill, Fill::Warning);
    let bytes = vec![3; 120_000];
    assert!(works_soon(async || store.upload(&bytes[..], Some(120_000)).await).await);
    // What was refused does not keep anybody busy after that.
    wait_for("nothing wanted", || store.shared.space().wanted() == 0).await;
    store.close().await;
}

/// Some still try to save new values in a full store, while others delete. What is refused must not
/// come between the deletes that wait, or each of them gets a flush of its own.
#[tokio::test]
async fn waiting_deletes_share_one_flush_in_a_full_store() {
    const DELETES: usize = 30;
    let disk = FakeDisk::new(1);
    let store = start(&disk, WITH_RESERVE).await.unwrap();
    let key = |number: usize| format!("key{number}");
    // With so many objects, these few deletes are not worth merging. So only commits flush.
    let mut changes = Changes::new();
    for number in 0..5000 {
        changes.set(key(number), vec![1; 10]).unwrap();
    }
    store.commit(changes).await.unwrap();
    store.compact().await.unwrap();
    leave_free(&store, 0);

    // The second round shows that the store looks for room again.
    for round in 0..2 {
        let before = disk.flushes();
        let held = disk.hold();
        let mut results = Vec::with_capacity(DELETES);
        for number in 0..DELETES {
            let place = store.store.place().await.unwrap();
            let changes = delete(&key(round * DELETES + number));
            results.push(store.store.send(changes, Looked::default(), place));
            // The writer has taken only the first one by then.
            wait_for("a held disk", || disk.waiting() == 1).await;
            let refused = store.upload(tokio::io::empty(), Some(60_000)).await;
            assert!(matches!(refused, Err(Error::StoreFull(_))));
        }
        drop(held);
        for result in results {
            result.await.unwrap().unwrap();
        }
        // One for the first delete, which the disk held up, and one for all others.
        assert_eq!(disk.flushes() - before, 2);
        // Only looking for room ends this.
        wait_for("nothing wanted", || store.shared.space().wanted() == 0).await;
    }
    store.close().await;
}

/// Several uploads start at the same time, and there is room for one. The others must not take
/// what is kept free for merging.
#[test]
fn uploads_at_the_same_time_do_not_share_their_room() {
    // Two would fit in the file, but only without what is kept free.
    const LIMIT: u64 = 3 << 30;
    const SIZE: u64 = 1400 << 20;
    for _ in 0..5 {
        let disk = FakeDisk::new(1);
        let (store, _) = open(&disk, WITH_RESERVE);
        let shared = store.shared();
        shared.set_limit(LIMIT).unwrap();
        let everybody = std::sync::Barrier::new(4);
        let started: Vec<_> = thread::scope(|scope| {
            // Making the file so much longer takes a moment, also on this disk.
            let start = || {
                everybody.wait();
                shared.start_upload(Some(SIZE))
            };
            let threads: Vec<_> = (0..4).map(|_| scope.spawn(start)).collect();
            let results = threads.into_iter().map(|thread| thread.join().unwrap());
            results.collect()
        });
        let used = shared.used();
        for result in &started {
            assert!(matches!(result, Ok(_) | Err(Error::StoreFull(_))));
        }
        assert_eq!(started.iter().filter(|result| result.is_ok()).count(), 1);
        assert!(used < LIMIT / 2, "{used}");
    }
}

/// The limit is lowered while not a single slot is free. Deleting still has to work, and it
/// has to make room.
#[tokio::test]
async fn deleting_works_after_the_limit_was_lowered() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, WITH_RESERVE).await.unwrap();
    let key = |number: u32| format!("key{}", number % 200);
    for number in 0..200 {
        store
            .commit(set(&key(number), vec![1; 9000]))
            .await
            .unwrap();
    }
    store.compact().await.unwrap();
    // One large value takes all slots that are left.
    let used = store.status().used - store.shared.space().logs();
    let free = (disk.read("pages.dat").len() as u64 - used) / SLOT;
    let large = vec![2; usize::try_from(free * SLOT_DATA).unwrap()];
    let value = store
        .upload(&large[..], Some(free * SLOT_DATA))
        .await
        .unwrap();
    store.commit(uploaded("large", value)).await.unwrap();

    store.set_limit(5 << 20).unwrap();
    assert_eq!(store.status().fill, Fill::Full);
    // These do not fit in two memory tables, so some have to be saved.
    for number in 0..3000 {
        store.commit(delete(&key(number))).await.unwrap();
    }
    store.compact().await.unwrap();
    assert_eq!(store.shared.saved_objects(), 1);
    store.commit(delete("large")).await.unwrap();
    wait_for("room", || store.status().fill != Fill::Full).await;
    store.commit(set("new", vec![1; 100])).await.unwrap();
    store.close().await;
}

/// Once the store is empty enough, the lower limit is a limit like any other.
#[tokio::test]
async fn a_lowered_limit_is_not_passed_later() {
    const LIMIT: u64 = 16 << 20;
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL_RESERVE).await.unwrap();
    let key = |number: u32| format!("key{number}");
    for number in 0..3000 {
        store
            .commit(set(&key(number), vec![1; 9000]))
            .await
            .unwrap();
    }
    store.set_limit(LIMIT).unwrap();
    for number in 0..3000 {
        store.commit(delete(&key(number))).await.unwrap();
    }
    store.compact().await.unwrap();
    wait_for("a short file", || disk.used() as u64 <= LIMIT / 2).await;
    let mut most = 0;
    for number in 0..3000 {
        match store.commit(set(&key(number), vec![1; 9000])).await {
            Ok(_) | Err(Error::StoreFull(_)) => most = most.max(disk.used() as u64),
            Err(error) => panic!("{error}"),
        }
    }
    store.close().await;
    assert!(most <= LIMIT, "{most} of {LIMIT} bytes");
}

/// Setting the limit that the store has already changes nothing, also while it merges.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setting_the_same_limit_again_changes_nothing() {
    const LIMIT: u64 = 16 << 20;
    let disk = FakeDisk::new(1);
    let store = Arc::new(start(&disk, SMALL_RESERVE).await.unwrap());
    store.set_limit(LIMIT).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let setter = tokio::spawn({
        let (store, stop) = (Arc::clone(&store), Arc::clone(&stop));
        async move {
            while !stop.load(Ordering::Relaxed) {
                store.set_limit(LIMIT).unwrap();
                tokio::time::sleep(Duration::from_micros(100)).await;
            }
        }
    });
    let mut random = Random(1);
    let mut most = 0;
    for _ in 0..6000 {
        let key = format!("key{}", random.below(2500));
        match store.commit(set(&key, vec![1; 9000])).await {
            // So small a reserve can be used up for a moment. Only the limit matters here.
            Ok(_) | Err(Error::NotSaved { .. }) => {}
            Err(Error::StoreFull(_)) => {
                let _ = store.commit(delete(&key)).await;
            }
            Err(error) => panic!("{error}"),
        }
        most = most.max(disk.used() as u64);
    }
    stop.store(true, Ordering::Relaxed);
    setter.await.unwrap();
    Arc::into_inner(store).unwrap().close().await;
    assert!(most <= LIMIT, "{most} of {LIMIT} bytes");
}

/// The lower limit leaves a little more than a quarter of the reserve. That is too little for a
/// step of merging, but the file may not grow by the whole reserve either.
#[tokio::test]
async fn deleting_works_with_a_limit_just_above_what_is_used() {
    let disk = FakeDisk::new(1);
    let settings = Settings {
        merging: Limits {
            step: 200,
            ..SMALL.merging
        },
        ..SMALL_RESERVE
    };
    let store = start(&disk, settings).await.unwrap();
    let key = |number: u32| format!("key{}", number % 700);
    for number in 0..700 {
        store
            .commit(set(&key(number), vec![1; 9000]))
            .await
            .unwrap();
    }
    store.compact().await.unwrap();
    // One large value takes all slots that are left.
    let used = || store.status().used - store.shared.space().logs();
    let free = (disk.read("pages.dat").len() as u64 - used()) / SLOT;
    let bytes = vec![2; usize::try_from(free).unwrap() * 16 * 4080];
    store.commit(set("large", bytes)).await.unwrap();

    let limit = (used() + SMALL_RESERVE.reserve.merging / 4 + LOGS) * 1000 / 999 + 1;
    store.set_limit(limit).unwrap();
    for number in 0..3000 {
        store.commit(delete(&key(number))).await.unwrap();
    }
    store.compact().await.unwrap();
    store.commit(delete("large")).await.unwrap();
    store.close().await;
}

/// Someone else calls `compact` again and again without waiting for the end. That must not
/// keep this call from ending, and it takes about 0.1 seconds alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compacting_ends_although_others_start_it_again() {
    let disk = FakeDisk::new(1);
    let store = Arc::new(start(&disk, SMALL).await.unwrap());
    for number in 0..1500 {
        let key = format!("key{number}");
        store.commit(set(&key, vec![1; 5000])).await.unwrap();
    }
    store.compact().await.unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = tokio::spawn({
        let (store, stop) = (Arc::clone(&store), Arc::clone(&stop));
        async move {
            let mut random = Random(1);
            while !stop.load(Ordering::Relaxed) {
                let key = format!("key{}", random.below(1500));
                store.commit(set(&key, vec![2; 5000])).await.unwrap();
            }
        }
    });
    let impatient = tokio::spawn({
        let (store, stop) = (Arc::clone(&store), Arc::clone(&stop));
        async move {
            while !stop.load(Ordering::Relaxed) {
                let time = Duration::from_millis(10);
                let _ = tokio::time::timeout(time, store.compact()).await;
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let result = tokio::time::timeout(Duration::from_secs(20), store.compact()).await;
    stop.store(true, Ordering::Relaxed);
    writer.await.unwrap();
    impatient.await.unwrap();
    Arc::into_inner(store).unwrap().close().await;
    result.expect("it ends").unwrap();
}

/// The store gets nearly full right after the merger has found nothing to do, while the saver waits for
/// it. If the saver does not ask again, nobody wakes either of them. Then commits wait forever, and
/// closing does too.
#[tokio::test]
async fn saving_goes_on_if_a_store_gets_nearly_full_at_a_bad_moment() {
    const WANTED: u64 = 2 << 20;
    const TIME: Duration = Duration::from_secs(10);
    for is_closing in [false, true] {
        let disk = FakeDisk::new(1);
        let (mut store, _) = open(&disk, WITH_RESERVE);
        let shared = Arc::clone(store.shared());
        // This table is merged only if the store is nearly full.
        store.commit(&[set("old", vec![1; 100])]).unwrap();
        store.save_early().unwrap();
        shared.save_full_table().unwrap();
        // The saver waits for as much room as a table takes in memory. For so many small changes, that is
        // more than what is kept free.
        let mut deletes = Changes::new();
        for number in 0..30_000 {
            deletes.delete(format!("key{number}")).unwrap();
        }
        store.commit(&[deletes]).unwrap();
        let full = shared.used() + WANTED / 2;
        shared
            .set_limit((full + LOGS + MERGING) * 1000 / 999)
            .unwrap();

        // There is enough room while the merger looks, and an upload is refused right after that. In the
        // second case, this never stops, so only closing can end the waiting.
        shared.space().want(WANTED);
        let mut bad_moments = if is_closing { u32::MAX } else { 3 };
        let mut files = [shared.open_file().unwrap()];
        let merge = {
            let shared = Arc::clone(&shared);
            move || {
                let is_bad = bad_moments > 0;
                if is_bad {
                    bad_moments -= 1;
                    shared.space().give_up(WANTED);
                }
                let done = shared.merge_tables(&mut files, None).map_err(Arc::new)?;
                if is_bad {
                    assert_eq!(done, Done::Nothing);
                    shared.space().want(WANTED);
                }
                Ok(match done {
                    Done::Nothing => Next::Wait,
                    _ => Next::GoOn,
                })
            }
        };
        let merger = Worker::start("merger", merge).unwrap();
        let compactions = Compactions::default();
        let saver = start_saver(&shared, merger.signal.clone(), &compactions).unwrap();
        let background = Background {
            saver,
            merger,
            compactions,
        };
        let queue = Arc::new(Queue::new(QUEUE));
        let (ended, end) = oneshot::channel();
        thread::spawn({
            let queue = Arc::clone(&queue);
            move || {
                run(&mut store, &background, &Counters::default(), &queue);
                store.shared().close();
                drop(background);
                let _ = ended.send(());
            }
        });

        // The first one starts a new memory table, the second one fills it, and the third one has to
        // wait for the saver.
        let mut more = set("new", vec![1; 100_000]);
        more.delete("old").unwrap();
        let commits = [set("first", vec![1]), more, delete("new")];
        for changes in commits.into_iter().take(if is_closing { 1 } else { 3 }) {
            let (job, result) = commit_job(changes);
            assert!(queue.send(job).is_ok());
            let result = tokio::time::timeout(TIME, result).await;
            result.expect("it does not hang").unwrap().unwrap();
        }
        // By then, the saver waits.
        tokio::time::sleep(Duration::from_millis(20)).await;
        queue.close();
        let end = tokio::time::timeout(TIME, end).await;
        end.expect("closing does not hang").unwrap();
    }
}
