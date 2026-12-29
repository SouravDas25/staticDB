//! The cache together with the rest of a store. A read can be held at any step while commits and
//! saved tables go on, so nothing here depends on luck, except in the last test.

use super::*;
use staticdb_files::PageFile;
use std::time::{Duration, Instant};

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;

fn delete(key: impl AsRef<[u8]>) -> Changes {
    let mut changes = Changes::new();
    changes.delete(key).unwrap();
    changes
}

/// A change that sets this value, or deletes the key.
fn change(key: &str, value: Option<&[u8]>) -> Changes {
    value.map_or_else(|| delete(key), |value| set(key, value))
}

/// The same store with nothing in memory. All of its commits have to be in sorted tables.
fn opened_again(disk: &FakeDisk, settings: Settings) -> (FakeDisk, Store) {
    let disk = disk.after_kill();
    let (store, recovery) = open(&disk, settings).unwrap();
    assert_eq!(
        (recovery.commits, store.shared().cache.objects().len()),
        (0, 0)
    );
    (disk, store)
}

/// What a program gets for this key.
fn finish(shared: &Shared, answer: Answer, file: &mut PageFile) -> Option<Vec<u8>> {
    let found = match answer {
        Answer::Known(found) => found,
        Answer::OnDisk(search) => shared.search(&search, file).unwrap(),
    };
    found.map(|(value, _)| read(value, file).bytes.to_vec())
}

fn is_cached(store: &Store, key: &str) -> bool {
    let objects = store.shared().cache.objects();
    objects.iter().any(|(other, ..)| **other == *key.as_bytes())
}

/// A read begins and ends at every possible moment while its key is changed, saved and merged. It
/// gives what was there when it began or something newer. Those after it find the newest value.
#[test]
fn a_slow_read_never_brings_an_old_object_back() {
    const STEPS: usize = 5;
    let (big, bigger) = (vec![2; BIG], vec![3; 2 * BIG]);
    let [mut kept, mut too_slow] = [0; 2];
    for (old, new) in [
        (&b"old"[..], Some(&b"new"[..])),
        (b"old", None),
        (b"old", Some(&big[..])),
        // This one does not fit in the smaller cache.
        (b"old", Some(&[4; 7000])),
        (&big, Some(b"new")),
        (&big, None),
        (&big, Some(&bigger)),
    ] {
        for (settings, start) in [1, 2]
            .into_iter()
            .flat_map(|seed| (0..=STEPS).map(move |start| (with_cache(SMALL, seed), start)))
        {
            let disk = FakeDisk::new(1);
            let (mut store, _) = open(&disk, settings).unwrap();
            commit(&mut store, &[set("key", old), set("other", b"1")]).unwrap();
            save_all(&mut store).unwrap();
            for end in start..=STEPS {
                let (_, mut store) = opened_again(&disk, settings);
                let shared = Arc::clone(store.shared());
                let mut file = shared.open_file().unwrap();
                let mut slow = None;
                for step in 0..=STEPS {
                    if step == start {
                        slow = Some(shared.get(b"key").unwrap());
                    }
                    if step == end {
                        let slow = slow.take().unwrap();
                        let was_on_disk = matches!(slow, Answer::OnDisk(_));
                        let found = finish(&shared, slow, &mut file);
                        let is_new = found.as_deref() == new;
                        let is_old = found.as_deref() == Some(old);
                        assert!(is_new || (is_old && start == 0), "{start} to {end}");
                        if was_on_disk && start == 0 {
                            let count = if end < 3 { &mut kept } else { &mut too_slow };
                            *count += 1;
                            // Before the table is saved, the memory table hides it.
                            let objects = shared.cache.objects();
                            let has_old = objects.iter().any(|(_, commit, _)| commit.0 == 1);
                            assert_eq!(has_old, end < 3, "{start} to {end}");
                        }
                        check_readers(&store, [b"key", &b"other"[..]].map(Key::from));
                    }
                    match step {
                        0 => drop(commit(&mut store, &[change("key", new)]).unwrap()),
                        1 => store.save_early().unwrap(),
                        2 => shared.save_full_table().unwrap(),
                        3 => merge_all(&store, true),
                        _ => {}
                    }
                }
                check_readers(&store, [b"key", &b"other"[..]].map(Key::from));
            }
        }
    }
    assert!(kept > 20 && too_slow > 20, "{kept} {too_slow}");
}

/// Fails at every step of saving a memory table. The cache has the new objects before the memory
/// table is gone, or a read could find neither of them.
#[test]
fn the_cache_changes_before_a_memory_table_goes() {
    let keys = ["a", "b", "c"].map(|key| Key::from(key.as_bytes()));
    let [mut cached_first, mut stopped] = [0; 2];
    for step in 1.. {
        let disk = FakeDisk::new(1);
        let (mut store, _) = open(&disk, SMALL).unwrap();
        let old = ["a", "b", "c"].map(|key| set(key, b"old"));
        commit(&mut store, &old).unwrap();
        save_all(&mut store).unwrap();
        check_readers(&store, keys.clone());
        let news = [set("a", b"new"), delete("b"), set("c", &[1; BIG])];
        commit(&mut store, &news).unwrap();
        store.save_early().unwrap();
        let shared = Arc::clone(store.shared());
        let slow = shared.cache.now();

        disk.plan(Fault::Fail(step));
        let result = shared.save_full_table();
        if disk.steps() < step {
            result.unwrap();
            break;
        }
        let is_waiting = !shared.now().0.full.is_empty();
        let is_changed = !is_cached(&store, "b");
        assert!(is_waiting || is_changed);
        if is_waiting && is_changed {
            assert_ne!(shared.cache.now(), slow);
            cached_first += 1;
        }
        stopped += usize::from(store.is_stopped());
        check_readers(&store, keys.clone());
        if !store.is_stopped() {
            // Everything goes on as if nothing had happened.
            commit(&mut store, &[set("a", b"last")]).unwrap();
            check_readers(&store, keys.clone());
            save_all(&mut store).unwrap();
            check_readers(&store, keys.clone());
        }
    }
    assert!(
        cached_first >= 2 && stopped >= 2,
        "{cached_first} {stopped}"
    );
}

/// A read gets the place of a large value from the cache, and then the value is replaced. It has to
/// look again, and must neither take that for damage nor do it for ever.
#[test]
fn the_place_of_a_large_value_can_be_out_of_date() {
    let (old, big) = (vec![1; BIG], vec![2; BIG]);
    for new in [Some(&big[..]), Some(b"new"), None] {
        for steps in 0..=3 {
            let disk = FakeDisk::new(1);
            let (mut store, _) = open(&disk, SMALL).unwrap();
            let shared = Arc::clone(store.shared());
            let mut file = shared.open_file().unwrap();
            commit(&mut store, &[set("key", &old)]).unwrap();
            save_all(&mut store).unwrap();
            let view = shared.view();
            let Ok(Answer::Known(place)) = shared.look(b"key", view.clone()) else {
                panic!("it is in the cache");
            };
            assert!(shared.resolve(b"key", place.clone()).is_some());

            commit(&mut store, &[change("key", new)]).unwrap();
            for step in 0..steps {
                match step {
                    0 => store.save_early().unwrap(),
                    1 => shared.save_full_table().unwrap(),
                    _ => merge_all(&store, true),
                }
            }
            assert!(shared.resolve(b"key", place).is_none());
            let again = shared.get_after(b"key", Some(view.limit)).unwrap();
            assert_eq!(finish(&shared, again, &mut file).as_deref(), new);

            // It can also look only now. What is newer than its view is not for it.
            let answer = match shared.look(b"key", view.clone()).unwrap() {
                Answer::OnDisk(search) => Answer::OnDisk(search),
                Answer::Known(place) => {
                    assert!(steps < 2, "the cache has something newer or nothing");
                    assert!(shared.resolve(b"key", place).is_none());
                    continue;
                }
            };
            assert_eq!(finish(&shared, answer, &mut file).as_deref(), new);
            check_readers(&store, [Key::from(&b"key"[..])]);
        }
    }
}

/// Merging does not change what a key has. So a read that began before can still keep what it
/// finds, and what is in the cache stays right.
#[test]
fn merging_does_not_matter_to_the_cache() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL).unwrap();
    for round in 0..4 {
        let group = [set("a", &[round; 100]), set("b", &[round; 100])];
        commit(&mut store, &group).unwrap();
        save_all(&mut store).unwrap();
    }
    commit(&mut store, &[delete("c")]).unwrap();
    save_all(&mut store).unwrap();
    let (_disk, store) = opened_again(&disk, SMALL);
    let shared = store.shared();
    let mut file = shared.open_file().unwrap();
    let slow = shared.get(b"a").unwrap();
    let first = shared.get(b"b").unwrap();
    assert_eq!(finish(shared, first, &mut file), Some(vec![3; 100]));
    let before = (tables(&store), shared.cache.now());
    merge_all(&store, true);
    assert_eq!((tables(&store), shared.cache.now()), (1, before.1));
    assert!(before.0 > 1);
    assert_eq!(finish(shared, slow, &mut file), Some(vec![3; 100]));
    assert!(is_cached(&store, "a") && is_cached(&store, "b"));
    check_readers(&store, ["a", "b", "c"].map(|key| Key::from(key.as_bytes())));
}

/// If a table is saved right between the two, the read has to count as one from before.
#[test]
fn a_read_takes_the_moment_before_the_layers() {
    let disk = FakeDisk::new(1);
    let (store, _) = open(&disk, SMALL).unwrap();
    let shared = store.shared();
    for _ in 0..200 {
        let before = shared.cache.now();
        let view = std::thread::scope(|scope| {
            let layers = shared.layers.write().unwrap();
            let read = scope.spawn(|| shared.view());
            // It gets as far as the layers.
            std::thread::sleep(Duration::from_millis(5));
            let _changing = shared.cache.change();
            drop(layers);
            read.join().unwrap()
        });
        if view.moment == before {
            return;
        }
        // On a busy machine, the thread can have started too late.
    }
    panic!("it takes the layers first");
}

/// A store that stopped after a failed flush can still be read.
#[test]
fn a_stopped_store_reads_as_before() {
    for step in 1..=2 {
        let disk = FakeDisk::new(1);
        let (mut store, _) = open(&disk, SMALL).unwrap();
        commit(&mut store, &[set("a", b"old"), set("b", b"old")]).unwrap();
        save_all(&mut store).unwrap();
        let (disk, mut store) = opened_again(&disk, SMALL);
        let shared = Arc::clone(store.shared());
        let mut file = shared.open_file().unwrap();
        let slow = shared.get(b"a").unwrap();
        // Nothing works any more from the write or from the flush on.
        disk.plan(Fault::Broken(step));
        store.commit(&[set("a", b"new")]).unwrap_err();
        disk.plan(Fault::None);
        assert!(store.is_stopped());
        assert_eq!(finish(&shared, slow, &mut file), Some(b"old".to_vec()));
        assert!(is_cached(&store, "a"));
        check_readers(&store, ["a", "b"].map(|key| Key::from(key.as_bytes())));
    }
}

/// Without a cache, every read of a saved object needs the disk, as many times as it is read.
#[test]
fn without_a_cache_nothing_is_kept() {
    let disk = FakeDisk::new(1);
    let settings = Settings { cache: 0, ..SMALL };
    let (mut store, _) = open(&disk, settings).unwrap();
    commit(&mut store, &[set("a", b"1")]).unwrap();
    save_all(&mut store).unwrap();
    let shared = store.shared();
    let mut file = shared.open_file().unwrap();
    for _ in 0..3 {
        let answer = shared.get(b"a").unwrap();
        assert!(matches!(answer, Answer::OnDisk(_)));
        assert_eq!(finish(shared, answer, &mut file), Some(b"1".to_vec()));
    }
    assert_eq!(shared.cache.objects(), []);
}

/// A few keys have a number that only goes up, while tables are saved and merged. No reader ever finds
/// a lower number than one that was confirmed before it began, or that it has seen itself.
#[test]
fn readers_never_go_back_in_time() {
    const KEYS: usize = 12;
    for cache in [0, 1500, 1 << 20] {
        let settings = Settings {
            memory_table: 4000,
            cache,
            merging: Limits {
                new_tables: 1,
                ..SMALL.merging
            },
            ..SMALL
        };
        let disk = FakeDisk::new(1);
        let (mut store, _) = open(&disk, settings).unwrap();
        let shared = Arc::clone(store.shared());
        let keys: Vec<_> = (0..KEYS).map(|number| format!("key{number}")).collect();
        // The last change to each key that was confirmed. Those with an odd number deleted it.
        let confirmed = [(); KEYS].map(|()| AtomicU64::new(0));
        // The last delete of each key, from right before it can be seen.
        let deleted = [(); KEYS].map(|()| AtomicU64::new(0));
        let done = AtomicBool::new(false);
        let checked = [(); 4].map(|()| AtomicU64::new(0));
        let value = |number: u64, at: usize| {
            // The last ones have a place of their own.
            let mut bytes = vec![7; if at + 3 > KEYS { BIG } else { 60 + at * 40 }];
            bytes[..8].copy_from_slice(&number.to_le_bytes());
            bytes
        };
        std::thread::scope(|scope| {
            let _end = SetOnDrop(&done);
            scope.spawn(|| save_tables_until(&done, &shared));
            scope.spawn(|| merge_tables_until(&done, &shared));
            let readers: Vec<_> = (0..)
                .zip(&checked)
                .map(|(seed, checked)| {
                    let (shared, keys, done) = (&shared, &keys, &done);
                    let (confirmed, deleted) = (&confirmed, &deleted);
                    scope.spawn(move || {
                        let mut random = Random(seed);
                        let mut file = shared.open_file().unwrap();
                        let mut last = [0; KEYS];
                        while !done.load(Ordering::Relaxed) {
                            let at = random.below(KEYS);
                            let least = last[at].max(confirmed[at].load(Ordering::SeqCst));
                            let answer = shared.get(keys[at].as_bytes()).unwrap();
                            if matches!(answer, Answer::OnDisk(_)) && random.chance(10) {
                                // Much can happen until it goes on.
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            match finish(shared, answer, &mut file) {
                                Some(bytes) => {
                                    let number = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                                    assert!(number >= least, "{number} after {least}, key {at}");
                                    last[at] = number;
                                }
                                None => {
                                    let deleted = deleted[at].load(Ordering::SeqCst);
                                    assert!(deleted >= least, "key {at} is gone after {least}");
                                }
                            }
                            checked.fetch_add(1, Ordering::Relaxed);
                        }
                    })
                })
                .collect();

            let start = Instant::now();
            let mut random = Random(1);
            let mut number = 0;
            while !readers.iter().any(|reader| reader.is_finished()) {
                // Each change has the next even number, or the odd one after it if it deletes.
                number += 2;
                assert!(start.elapsed() < Duration::from_secs(60));
                if !shared.has_full_table() && random.chance(20) {
                    store.save_early().unwrap();
                }
                let at = random.below(KEYS);
                let is_deleted = random.chance(20);
                let this = number + u64::from(is_deleted);
                let changes = if is_deleted {
                    deleted[at].store(this, Ordering::SeqCst);
                    delete(&keys[at])
                } else {
                    set(&keys[at], &value(this, at))
                };
                commit(&mut store, &[changes]).unwrap();
                confirmed[at].store(this, Ordering::SeqCst);
                let mut counts = checked.iter().map(|count| count.load(Ordering::Relaxed));
                let is_enough = number > 2000 && counts.all(|count| count > 1000);
                if is_enough && start.elapsed() > Duration::from_millis(700) {
                    break;
                }
            }
        });
        save_all(&mut store).unwrap();
        merge_all(&store, false);
        check_readers(&store, keys.iter().map(|key| Key::from(key.as_bytes())));
        check_slots(&store);
    }
}
