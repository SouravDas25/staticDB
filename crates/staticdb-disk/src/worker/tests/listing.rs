//! Lists while many tasks save, and while tables are saved, merged and cleared out.

use std::collections::BTreeMap;

use super::*;
use crate::store::{ListLimits, ListedValue};
use staticdb_files::fake::Work;
use staticdb_types::{ClearingNo, split_key};

/// Larger than what sorted tables have.
const BIG: usize = 100_000;

type Listed = Vec<(Key, ListedValue)>;

async fn list(store: &Store, listing: &Listing) -> Result<Listed, Error> {
    let (mut all, mut last) = (Vec::new(), None);
    loop {
        let part = store.store.list(listing, last).await?;
        all.extend(part.objects);
        match part.next {
            Some(next) => last = Some(next),
            None => return Ok(all),
        }
    }
}

fn everything() -> Listing {
    Listing::Only(Arc::new(|_| true))
}

/// The normal limits, or some that end a part after a few objects.
fn with_parts(settings: Settings, seed: u64) -> Settings {
    let list = match seed % 3 {
        0 => settings.list,
        1 => ListLimits {
            objects: 5,
            ..settings.list
        },
        _ => ListLimits {
            read: 10_000,
            ..settings.list
        },
    };
    Settings { list, ..settings }
}

/// Which users there are. All objects of one are together.
const USERS: usize = 6;
/// How many objects of each user change all the time, and how many never do.
const CHANGING: usize = 5;
const STILL: usize = 40;

fn key(user: usize, collection: u64, number: usize) -> Key {
    in_group(format!("user{user}"), format!("{collection}/{number:03}"))
}

/// The collection that stays. All others come and go.
const STAYS: u64 = 1_000_000;

fn collection_of(key: &[u8]) -> u64 {
    let rest = str::from_utf8(split_key(key).unwrap().1).unwrap();
    rest.split_once('/').unwrap().0.parse().unwrap()
}

/// An object that goes through one state after the other. In every second one, it is deleted, unless
/// it is the first of its user. The size or the first bytes say which state it is.
#[derive(Default)]
struct Changing {
    begun: AtomicU64,
    saved: AtomicU64,
}

fn is_deleted(number: usize, state: u64) -> bool {
    number != 0 && state % 2 == 1
}

fn change_to(key: &Key, number: usize, state: u64) -> Changes {
    let mut changes = Changes::new();
    if is_deleted(number, state) {
        changes.delete(key).unwrap();
    } else if state % 7 == 0 {
        let size = BIG + usize::try_from(state).unwrap();
        changes.set(key, vec![1; size]).unwrap();
    } else {
        let mut value = vec![1; 2000];
        value[..8].copy_from_slice(&state.to_le_bytes());
        changes.set(key, value).unwrap();
    }
    changes
}

fn state_of(value: &ListedValue) -> u64 {
    match value {
        ListedValue::Small(bytes) => u64::from_le_bytes(bytes[..8].try_into().unwrap()),
        ListedValue::Large(size) => size - BIG as u64,
    }
}

/// What never changes: small values, and some large ones.
fn still(number: usize) -> Vec<u8> {
    vec![2; if number % 10 == 0 { BIG } else { number }]
}

/// Whatever goes on meanwhile, what is there all the time comes exactly once. Everything else has a
/// value that it had while the list went on.
#[tokio::test(flavor = "multi_thread")]
async fn lists_are_complete_while_everything_changes() {
    let rounds = (0..6).map(|seed| tokio::spawn(list_while_everything_changes(seed)));
    for round in rounds.collect::<Vec<_>>() {
        round.await.unwrap();
    }
}

async fn list_while_everything_changes(seed: u64) {
    let disk = FakeDisk::new(seed);
    let settings = with_parts(with_cache(SMALL, seed), seed);
    let store = Arc::new(start(&disk, settings).await.unwrap());
    let changing: Arc<[[Changing; CHANGING]; USERS]> = Arc::default();
    for user in 0..USERS {
        for number in CHANGING..CHANGING + STILL {
            let changes = set(&key(user, STAYS, number), still(number));
            store.commit(changes).await.unwrap();
        }
        for number in 0..CHANGING {
            let changes = change_to(&key(user, STAYS, number), number, 0);
            store.commit(changes).await.unwrap();
        }
    }
    let mut writers: Vec<_> = (0..USERS)
        .map(|user| {
            let (store, changing) = (Arc::clone(&store), Arc::clone(&changing));
            tokio::spawn(async move {
                let mut random = Random(seed * 100 + user as u64);
                for _ in 0..600 {
                    let number = random.below(CHANGING);
                    let now = &changing[user][number];
                    let state = now.begun.fetch_add(1, Ordering::SeqCst) + 1;
                    let changes = change_to(&key(user, STAYS, number), number, state);
                    store.commit(changes).await.unwrap();
                    now.saved.store(state, Ordering::SeqCst);
                }
            })
        })
        .collect();
    // One collection after the other is filled, and is not needed any more soon after that.
    let filler = Arc::clone(&store);
    writers.push(tokio::spawn(async move {
        for collection in 1..20 {
            for number in 0..40 {
                let size = if number == 7 { BIG } else { 1500 };
                let key = key(number % USERS, collection, number);
                filler.commit(set(&key, vec![3; size])).await.unwrap();
            }
            let is_needed = move |key: &[u8]| collection_of(key) > collection;
            let number = ClearingNo(collection);
            filler.store.clear_out(number, Arc::new(is_needed));
        }
    }));
    let done = Arc::new(AtomicU64::new(0));
    let lists: Vec<_> = (0..8)
        .map(|task| {
            let (store, changing) = (Arc::clone(&store), Arc::clone(&changing));
            let done = Arc::clone(&done);
            tokio::spawn(async move {
                let (mut count, mut changed) = (0, 0);
                while done.load(Ordering::Relaxed) == 0 {
                    // Each of them lists one user or everything that stays.
                    let user = (task < USERS).then_some(task);
                    let listing = match user {
                        Some(user) if task % 2 == 0 => {
                            Listing::Prefix(in_group(format!("user{user}"), b""))
                        }
                        Some(user) => {
                            let prefix = in_group(format!("user{user}"), format!("{STAYS}/"));
                            Listing::Prefix(prefix)
                        }
                        None => Listing::Only(Arc::new(|key| collection_of(key) == STAYS)),
                    };
                    let saved = |now: &Changing| now.saved.load(Ordering::SeqCst);
                    let before = (*changing)
                        .each_ref()
                        .map(|user| user.each_ref().map(saved));
                    let found = list(&store, &listing).await.unwrap();
                    let begun = |now: &Changing| now.begun.load(Ordering::SeqCst);
                    let after = (*changing)
                        .each_ref()
                        .map(|user| user.each_ref().map(begun));
                    let count_of_all = found.len();
                    let mut found: BTreeMap<_, _> = found.into_iter().collect();
                    assert_eq!(found.len(), count_of_all, "something comes twice");
                    found.retain(|key, _| collection_of(key) == STAYS);
                    for user in user.map_or(0..USERS, |user| user..user + 1) {
                        for number in 0..CHANGING + STILL {
                            let key = key(user, STAYS, number);
                            let value = found.remove(&key);
                            if number >= CHANGING {
                                let expected = still(number);
                                let expected = match expected.len() {
                                    BIG => ListedValue::Large(BIG as u64),
                                    _ => ListedValue::Small(expected.into()),
                                };
                                assert_eq!(value, Some(expected), "{user} {number}");
                                continue;
                            }
                            let states = before[user][number]..=after[user][number];
                            changed += usize::from(states.start() < states.end());
                            match value {
                                Some(value) => {
                                    let state = state_of(&value);
                                    assert!(
                                        states.contains(&state),
                                        "{state} is not in {states:?}"
                                    );
                                }
                                None => {
                                    let mut states = states.clone();
                                    let was_gone = states.any(|state| is_deleted(number, state));
                                    assert!(was_gone, "{user} {number} is missing");
                                }
                            }
                        }
                    }
                    assert!(found.is_empty(), "something was never there");
                    count += 1;
                }
                (count, changed)
            })
        })
        .collect();
    for writer in writers {
        writer.await.unwrap();
    }
    done.store(1, Ordering::Relaxed);
    let mut total = (0, 0);
    for task in lists {
        let (count, changed) = task.await.unwrap();
        total = (total.0 + count, total.1 + changed);
    }
    println!("{} lists, {} objects changed during one", total.0, total.1);
    assert!(total.0 > 50 && total.1 > 50, "{total:?}");
    // Nothing is held any more.
    wait_for("free slots", || store.shared.unknown_slots() == 0).await;
    Arc::into_inner(store).unwrap().close().await;
}

#[tokio::test]
async fn an_empty_store_has_an_empty_list() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, Settings::NORMAL).await.unwrap();
    let nothing = Listed::new();
    assert_eq!(list(&store, &everything()).await.unwrap(), nothing);
    let user = Listing::Prefix(in_group("user", b""));
    assert_eq!(list(&store, &user).await.unwrap(), nothing);
    let short = Listing::Prefix((*b"\x05\0user").into());
    let result = list(&store, &short).await;
    assert!(matches!(result, Err(Error::Invalid(_))));
    store.close().await;
}

#[tokio::test]
async fn a_stopped_store_can_still_be_listed() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, Settings::NORMAL).await.unwrap();
    store.commit(set("a", vec![1])).await.unwrap();
    store.compact().await.unwrap();
    store.commit(set("b", vec![2])).await.unwrap();
    disk.plan(Fault::Fail(2));
    let unknown = store.commit(set("c", vec![3])).await;
    assert!(matches!(unknown, Err(Error::ResultUnknown(_))));
    assert!(store.status().is_stopped);
    let mut found = list(&store, &everything()).await.unwrap();
    found.sort_by(|(a, _), (b, _)| a.cmp(b));
    let expected = [("a", [1]), ("b", [2])];
    let expected = expected.map(|(key, value)| (key.into(), ListedValue::Small(value.into())));
    assert_eq!(found, expected);
    store.close().await;
}

/// The function of a list can fail more often than there are threads, and the others still work.
#[tokio::test]
async fn a_function_that_panics_ends_only_its_list() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    store.commit(set("a", vec![1])).await.unwrap();
    store.compact().await.unwrap();
    let bad = Listing::Only(Arc::new(|_| panic!("this is part of the test")));
    for _ in 0..3 * DISK_THREADS {
        let result = list(&store, &bad).await;
        assert!(matches!(result, Err(Error::Invalid(_))));
    }
    assert_eq!(list(&store, &everything()).await.unwrap().len(), 1);
    store.close().await;
}

/// The store is closed while a list reads. The list does not end as if there was nothing more.
#[tokio::test]
async fn closing_ends_a_list_with_an_error() {
    let disk = FakeDisk::new(1);
    let store = Arc::new(start(&disk, SMALL).await.unwrap());
    for number in 0..100 {
        let key = key(number % USERS, STAYS, number);
        store.commit(set(&key, vec![1; 1000])).await.unwrap();
    }
    store.compact().await.unwrap();
    let held = disk.hold_only(&[Work::Read]);
    let reader = Arc::clone(&store);
    let going_on = tokio::spawn(async move { list(&reader, &everything()).await });
    wait_for("it reads", || disk.waiting() > 0).await;
    store.store.close();
    wait_for("it is closing", || store.shared.is_closing()).await;
    drop(held);
    let result = going_on.await.unwrap();
    assert!(matches!(result, Err(Error::Unavailable)));
    store.store.closed().await;
    let result = list(&store, &everything()).await;
    assert!(matches!(result, Err(Error::Unavailable)));
}

/// The same at any moment. Each list has everything, or gives an error.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_is_never_short_because_of_closing() {
    let disk = FakeDisk::new(1);
    let store = start(&disk, SMALL).await.unwrap();
    for number in 0..200 {
        let key = key(number % USERS, STAYS, number);
        store.commit(set(&key, vec![1; 1000])).await.unwrap();
    }
    store.close().await;
    let [mut complete, mut ended] = [0; 2];
    for round in 0..60 {
        let settings = with_parts(SMALL, round);
        let store = Arc::new(start(&disk.after_kill(), settings).await.unwrap());
        let lists: Vec<_> = (0..8)
            .map(|_| {
                let store = Arc::clone(&store);
                tokio::spawn(async move {
                    let mut count = 0;
                    loop {
                        match list(&store, &everything()).await {
                            Ok(found) => assert_eq!(found.len(), 200),
                            Err(Error::Unavailable) => return count,
                            Err(error) => panic!("{error}"),
                        }
                        count += 1;
                    }
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_micros(round * 100)).await;
        store.store.close();
        for list in lists {
            complete += list.await.unwrap();
            ended += 1;
        }
        store.store.closed().await;
    }
    assert!(complete > 50 && ended == 60 * 8, "{complete} {ended}");
}
