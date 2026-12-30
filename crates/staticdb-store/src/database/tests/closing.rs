//! A database is closed or dropped while others still commit, which they can do with a collection. Each
//! commit is saved and confirmed, or it gives [`Error::Unavailable`] and has changed nothing.

use std::sync::Weak;
use std::task::{Context, Poll, Waker};
use std::time::Instant;

use tokio::time::{sleep, timeout};

use super::deleting::{LIMIT, go_on_until_held};
use super::*;
use staticdb_disk::testing::Shared;
use staticdb_files::fake::Work;

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;
const SHORT: Duration = Duration::from_millis(50);

fn assert_unavailable<T: std::fmt::Debug>(result: Result<T, Error>) {
    assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
}

async fn end(database: Database, is_dropped: bool) {
    match is_dropped {
        true => drop(database),
        false => timeout(LIMIT, database.close()).await.unwrap(),
    }
}

/// Waits until nothing of a dropped database uses its disks any more.
async fn is_gone(shared: Weak<Shared>) {
    let start = Instant::now();
    while shared.upgrade().is_some() {
        assert!(start.elapsed() < LIMIT);
        sleep(Duration::from_millis(1)).await;
    }
}

/// Many tasks commit until they cannot any more. Each one says how many of its commits were
/// confirmed, and that is exactly what is on the disks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_commit_is_saved_or_refused() {
    let mut all = 0;
    for round in 0..80 {
        let is_dropped = round % 2 == 1;
        let disks: Vec<_> = [0, 1].map(|at| FakeDisk::new(round * 2 + at)).into();
        let database = open(&disks, some_cache(round)).await.unwrap();
        let plain = plain(&database).await;
        let keys: Vec<_> = (0..12)
            .map(|task| key_in(&database, task % 2 + 1, task))
            .collect();
        let tasks = keys.iter().cloned().zip(0..).map(|(key, task)| {
            let plain = plain.clone();
            tokio::spawn(async move {
                for number in 0_u64.. {
                    let mut bytes = number.to_le_bytes().to_vec();
                    if (number + task) % 5 == 0 {
                        bytes.resize(BIG, 7);
                    }
                    let mut changes = Changes::new();
                    if number % 3 == 1 {
                        match plain.get_with_version(&key).await {
                            Ok(found) => {
                                let (_, version) = found.expect("it was saved");
                                changes.check(&plain, &key, version).unwrap();
                            }
                            result => {
                                assert_unavailable(result);
                                return number;
                            }
                        }
                    }
                    changes.set(&plain, &key, bytes).unwrap();
                    let result = plain.commit(changes).await;
                    if result.is_err() {
                        assert_unavailable(result);
                        return number;
                    }
                }
                unreachable!("it ends some time");
            })
        });
        let tasks: Vec<_> = tasks.collect();
        sleep(Duration::from_micros(round * 40)).await;
        end(database, is_dropped).await;
        // After closing, everything is decided, whoever has noticed it already.
        let cut = || disks.iter().map(|disk| disk.after_power_cut(round));
        let mut after: Vec<_> = cut().collect();
        let mut saved = Vec::new();
        for task in tasks {
            saved.push(timeout(LIMIT, task).await.unwrap().unwrap());
        }
        if is_dropped {
            after = cut().collect();
        }
        let database = open(&after, some_cache(0)).await.unwrap();
        let plain = super::plain(&database).await;
        for (key, saved) in keys.iter().zip(saved) {
            let found = value(&plain, key).await;
            let found = found.map(|bytes| u64::from_le_bytes(bytes[..8].try_into().unwrap()));
            assert_eq!(found, saved.checked_sub(1), "round {round}");
            all += saved;
        }
        database.close().await;
    }
    assert!(all > 1000, "{all}");
}

/// Others still use the database while two close it. When one of them is done, the folders are free, all
/// that was confirmed is there, and the closed database does nothing any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn it_can_be_closed_while_others_have_it() {
    for round in 0..60 {
        let disks = new_disks(2);
        let database = Arc::new(open(&disks, some_cache(round)).await.unwrap());
        let plain = plain(&database).await;
        let creator = Arc::clone(&database);
        let created = tokio::spawn(async move {
            for number in 0.. {
                let name = number.to_string();
                let result = creator.create_collection(&name, &PLAIN).await;
                if result.is_err() {
                    assert_unavailable(result);
                    return number;
                }
            }
            unreachable!("it ends some time");
        });
        let compacting = Arc::clone(&database);
        let compacted = tokio::spawn(async move {
            let mut result = Ok(());
            while result.is_ok() {
                result = compacting.compact().await;
            }
            assert_unavailable(result);
            assert_unavailable(compacting.compact().await);
        });
        while database.collections().len() < round as usize % 8 {
            sleep(Duration::from_micros(100)).await;
        }
        let other = Arc::clone(&database);
        let other = tokio::spawn(async move { other.close().await });
        timeout(LIMIT, database.close()).await.unwrap();

        let next = open(&disks, some_cache(0)).await.unwrap();
        let created: usize = timeout(LIMIT, created).await.unwrap().unwrap();
        assert_eq!(next.collections().len(), created + 1, "round {round}");
        for task in [other, compacted] {
            timeout(LIMIT, task).await.unwrap().unwrap();
        }
        let changes = set(&plain, "key", *b"value");
        assert_unavailable(database.commit(changes).await);
        assert_unavailable(database.create_collection("plain", &PLAIN).await);
        assert_unavailable(database.delete_collection("0").await);
        database.close().await;
        let plain = super::plain(&next).await;
        next.commit(set(&plain, "key", *b"value")).await.unwrap();
        next.close().await;
    }
}

/// Somebody is just about to send a commit. Ending waits for that, so the commit is still in time.
#[tokio::test]
async fn ending_waits_for_whoever_sends_right_now() {
    let database = open(&new_disks(1), Options::default()).await.unwrap();
    thread::scope(|scope| {
        let sending = database.router.sending();
        let end = scope.spawn(|| database.router.end());
        thread::sleep(SHORT);
        assert!(!end.is_finished());
        drop(sending);
    });
    database.close().await;
}

/// What is in the queue is saved and confirmed before closing is done. What comes later is refused at
/// once, although the disk is slow.
#[tokio::test]
async fn the_queue_is_saved_and_nothing_after_it() {
    for is_dropped in [false, true] {
        let disks = new_disks(1);
        let database = open(&disks, Options::default()).await.unwrap();
        let plain = plain(&database).await;
        let gate = disks[0].hold_only(&[Work::Flush]);
        let commit = |key: &str| {
            let changes = set(&plain, key, *b"value");
            let plain = plain.clone();
            Box::pin(async move { plain.commit(changes).await })
        };
        let mut early = [commit("first"), commit("second")];
        go_on_until_held(early[0].as_mut(), &disks[0]).await;
        assert!(timeout(SHORT, early[1].as_mut()).await.is_err());

        let mut end = pin!(end(database, is_dropped));
        let has_ended = timeout(SHORT, end.as_mut()).await.is_ok();
        assert_eq!(has_ended, is_dropped);
        assert_unavailable(timeout(LIMIT, commit("late")).await.unwrap());
        drop(gate);
        if !is_dropped {
            end.await;
            for commit in &mut early {
                let mut context = Context::from_waker(Waker::noop());
                let answer = commit.as_mut().poll(&mut context);
                assert!(matches!(answer, Poll::Ready(Ok(()))), "{answer:?}");
            }
        } else {
            for commit in early {
                timeout(LIMIT, commit).await.unwrap().unwrap();
            }
        }
        let after = [disks[0].after_power_cut(1)];
        let database = open(&after, Options::default()).await.unwrap();
        let plain = super::plain(&database).await;
        for (key, is_there) in [("first", true), ("second", true), ("late", false)] {
            assert_eq!(value(&plain, key).await.is_some(), is_there, "{key}");
        }
        database.close().await;
    }
}

/// Programs begin with commits and do not go on with them: one has written a large value, one waits for
/// a buffer that a client has, and one for a place in the queue. Closing waits for none of them, and
/// they find out later. By then, another one can have the folders.
#[tokio::test]
async fn nobody_waits_for_commits_that_stand_still() {
    for is_dropped in [false, true] {
        let disks = new_disks(2);
        let options = Options {
            stream_memory: 0,
            ..some_cache(0)
        };
        let database = open(&disks, options).await.unwrap();
        let plain = plain(&database).await;
        let [here, there] = [1, 2].map(|store_no| key_in(&database, store_no, 0));
        let bytes = vec![1; 3 * BIG];

        let upload = plain.upload(&here, &bytes[..], None).await.unwrap();
        let mut changes = Changes::new();
        changes.set_uploaded(&plain, &there, upload).unwrap();
        let buffers = Arc::clone(database.router.buffers());
        let taken = buffers.take_pair().await;
        let mut copied = pin!(plain.commit(changes));
        assert!(timeout(SHORT, copied.as_mut()).await.is_err());

        let gate = disks[0].hold_only(&[Work::Write]);
        let mut large = pin!(plain.commit(set(&plain, &here, &bytes[..])));
        go_on_until_held(large.as_mut(), &disks[0]).await;
        drop(gate);

        let mut places = Vec::new();
        let store = database.router.numbered(1).unwrap();
        while let Ok(place) = timeout(SHORT, store.place()).await {
            places.push(place.unwrap());
        }
        let mut waiting = pin!(plain.commit(set(&plain, &here, *b"new")));
        assert!(timeout(SHORT, waiting.as_mut()).await.is_err());

        let shared = Arc::downgrade(&database.shared(1));
        end(database, is_dropped).await;
        let next = match is_dropped {
            true => None,
            false => Some(open(&disks, some_cache(0)).await.unwrap()),
        };
        // If the database was dropped, they keep the folders until they end. Then the writer still runs,
        // and would give the places back.
        let _places = (!is_dropped).then_some(places);
        assert_unavailable(timeout(LIMIT, waiting).await.unwrap());
        assert_unavailable(timeout(LIMIT, large).await.unwrap());
        drop(taken);
        assert_unavailable(timeout(LIMIT, copied).await.unwrap());
        assert_eq!(buffers.in_use(), 0);

        let next = match next {
            Some(next) => next,
            None => {
                is_gone(shared).await;
                open(&disks, some_cache(0)).await.unwrap()
            }
        };
        let plain = super::plain(&next).await;
        for (key, store_no) in [(&here, 1), (&there, 2)] {
            assert_eq!(value(&plain, key).await, None);
            assert_eq!(next.shared(store_no).unknown_slots(), 0);
            next.commit(set(&plain, key, &bytes[..])).await.unwrap();
            assert!(value(&plain, key).await.unwrap() == bytes);
        }
        next.close().await;
    }
}

/// The database is dropped while a collection is being deleted. Commits to it do not wait for that any
/// longer, and it is deleted all the same.
#[tokio::test]
async fn nobody_waits_for_deleting_in_a_dropped_database() {
    let disks = new_disks(1);
    let database = open(&disks, Options::default()).await.unwrap();
    let [orders, ..] = collections(&database).await;
    let gate = disks[0].hold_only(&[Work::Write]);
    {
        let mut delete = pin!(database.delete_collection("orders"));
        go_on_until_held(delete.as_mut(), &disks[0]).await;
    }
    let mut commit = pin!(orders.commit(set(&orders, ("user", "one"), *b"new")));
    assert!(timeout(SHORT, commit.as_mut()).await.is_err());
    let shared = Arc::downgrade(&database.shared(1));
    drop(database);
    assert_unavailable(timeout(LIMIT, commit).await.unwrap());
    drop(gate);
    is_gone(shared).await;
    let database = open(&disks, Options::default()).await.unwrap();
    assert!(database.collection("orders").is_none());
    database.close().await;
}
