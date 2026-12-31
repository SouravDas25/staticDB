//! Lists of partition keys and of whole collections, over all disks.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use super::deleting::{LIMIT, assert_deleted, go_on_until_held};
use super::*;
use crate::collections::Holds;
use crate::collections::testing::{TYPES, all_kinds};
use crate::placement::tests::RoundRobin;
use staticdb_disk::{ListLimits, Looked};
use staticdb_files::fake::Work;
use staticdb_types::testing::Random;
use staticdb_types::{Key, key_with_field};

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;

/// Opens a database whose lists are read in parts of this many objects. Partitions next to each other
/// are on different disks, so the hashes on each disk are from the first to the last one.
async fn open_parts(disks: &[FakeDisk], objects: usize, options: Options) -> Database {
    let list = ListLimits {
        objects,
        ..SMALL.list
    };
    let settings = Settings {
        disk: staticdb_disk::Settings { list, ..SMALL },
        placement: &RoundRobin,
    };
    let limits = vec![NO_LIMIT; disks.len()];
    let database = open_with(disks, &limits, settings, options).await;
    database.unwrap()
}

/// What is left of a list. Once it has ended, it stays like that.
async fn rest(list: &mut List) -> Result<Vec<Listed>, Error> {
    let mut all = Vec::new();
    while let Some(listed) = list.next().await? {
        all.push(listed);
    }
    assert_eq!(list.next().await.unwrap(), None);
    Ok(all)
}

async fn all(collection: &Collection, partition_key: Option<Part<'_>>) -> Vec<Listed> {
    rest(&mut collection.list(partition_key).unwrap())
        .await
        .unwrap()
}

/// The order of a list of everything means nothing.
fn sorted(mut all: Vec<Listed>) -> Vec<Listed> {
    all.sort_by_key(|listed| format!("{:?} {:?}", listed.partition_key, listed.id));
    all
}

fn is_unavailable<T>(result: &Result<T, Error>) -> bool {
    matches!(result, Err(Error::Unavailable))
}

/// Some keys of this type, in the order of a list.
fn parts(ty: KeyType) -> Vec<Part<'static>> {
    match ty {
        KeyType::Text => ["\0", "10", "9", "order", "order-10", "order-9", "é"]
            .map(Part::from)
            .into(),
        KeyType::Number => [i64::MIN, -300, -1, 0, 9, 10, i64::MAX]
            .map(Part::from)
            .into(),
        KeyType::Bytes => [
            &b"\0"[..],
            b"\0\0",
            b"\x05\0\0\0",
            b"12345678",
            b"\x80",
            b"\xFF",
            b"\xFF\xFF",
        ]
        .map(Part::from)
        .into(),
    }
}

/// Collections of all kinds with the same partition keys, with small and large values, in memory and in
/// sorted tables. Each list has exactly what belongs to it, in the right order.
#[tokio::test(flavor = "multi_thread")]
async fn every_kind_of_collection_can_be_listed() {
    let cases = (1..=3).flat_map(|count| [1, 4, 1000].map(|objects| (count, objects)));
    let cases = cases.map(|(count, objects)| tokio::spawn(list_every_kind(count, objects)));
    for case in cases.collect::<Vec<_>>() {
        case.await.unwrap();
    }
}

async fn list_every_kind(count: u64, objects: usize) {
    let mut random = Random(count);
    let database = open_parts(&new_disks(count), objects, some_cache(count)).await;
    let mut saves = Vec::new();
    let mut expected = Vec::new();
    for (at, kind) in all_kinds().into_iter().enumerate() {
        let name = format!("collection {at}");
        let collection = database.create_collection(&name, &kind).await.unwrap();
        let first_type = kind.partition_key.as_ref().map(|field| field.ty);
        // The last one has nothing.
        let mut firsts: Vec<_> = first_type.map_or(vec![None], |ty| {
            parts(ty).into_iter().take(4).map(Some).collect()
        });
        if first_type.is_some() {
            firsts.pop();
        }
        for (number, first) in firsts.into_iter().enumerate() {
            for (id_number, id) in parts(kind.id.ty).into_iter().enumerate() {
                let address = Address {
                    partition_key: first,
                    id,
                };
                let size = [0, 1, 300, BIG, 5000][random.below(5)];
                let mut value = format!("{at} {number} {id_number}").into_bytes();
                value.resize(size, 7);
                let is_deleted = random.chance(15);
                // Many have an older value, and some are deleted.
                let mut own = vec![Some(value.clone())];
                if random.chance(40) || is_deleted {
                    own.insert(0, Some(vec![1; [10, BIG][random.below(2)]]));
                }
                if is_deleted {
                    own.pop();
                    own.push(None);
                } else {
                    expected.push((
                        at,
                        Listed {
                            partition_key: first.map(OwnedPart::from),
                            id: id.into(),
                            size: size as u64,
                            value: (kind.holds == Holds::Objects).then(|| value.into()),
                        },
                    ));
                }
                saves.push((collection.clone(), address, own));
            }
        }
    }
    while !saves.is_empty() {
        if saves.len() == 300 {
            database.compact().await.unwrap();
        }
        let at = random.below(saves.len());
        let (collection, address, own) = &mut saves[at];
        let mut changes = Changes::new();
        match own.remove(0) {
            Some(value) => changes.set(collection, *address, value).unwrap(),
            None => changes.delete(collection, *address).unwrap(),
        }
        database.commit(changes).await.unwrap();
        if own.is_empty() {
            saves.swap_remove(at);
        }
    }

    for (at, kind) in all_kinds().into_iter().enumerate() {
        let collection = database.collection(&format!("collection {at}")).unwrap();
        let own = expected.iter().filter(|(of, _)| *of == at);
        let own: Vec<_> = own.map(|(_, listed)| listed.clone()).collect();
        assert!(own.len() > 3);
        assert_eq!(sorted(all(&collection, None).await), sorted(own.clone()));
        for ty in TYPES {
            for first in parts(ty) {
                if kind.partition_key.as_ref().map(|field| field.ty) == Some(ty) {
                    let partition_key = Some(OwnedPart::from(first));
                    let mut own = own.clone();
                    own.retain(|listed| listed.partition_key == partition_key);
                    assert_eq!(all(&collection, Some(first)).await, own);
                } else {
                    let result = collection.list(Some(first)).map(drop);
                    assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
                }
            }
        }
    }
    database.close().await;
}

#[tokio::test]
async fn partition_keys_of_lists_are_checked() {
    let database = open(&new_disks(2), Options::default()).await.unwrap();
    let orders = database.create_collection("orders", &GROUPED);
    let orders = orders.await.unwrap();
    assert_eq!(all(&orders, None).await, []);
    assert_eq!(all(&orders, Some("user1".into())).await, []);
    let result = orders.list(Some("".into())).map(drop);
    assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
    let result = orders.list(Some((&"x".repeat(65_530)).into())).map(drop);
    assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
    // This one is just short enough.
    let long = "x".repeat(65_528);
    let changes = set(&orders, (&long, "a"), *b"value");
    database.commit(changes).await.unwrap();
    assert_eq!(all(&orders, Some((&long).into())).await.len(), 1);
    assert_eq!(all(&orders, None).await.len(), 1);
    database.close().await;
}

/// How many objects of each user change all the time, and how many never do.
const CHANGING: usize = 5;
const STILL: usize = 20;
const USERS: usize = 4;

/// An object goes through one state after the other. In every second one, it is deleted, unless it is
/// the first of its user.
#[derive(Default)]
struct Changing {
    begun: AtomicU64,
    saved: AtomicU64,
}

fn is_gone(number: usize, state: u64) -> bool {
    number != 0 && state % 2 == 1
}

/// The size and the first bytes say which state it is.
fn in_state(number: usize, state: u64) -> Vec<u8> {
    let least = if (number as u64 + state) % 5 == 0 {
        BIG
    } else {
        8
    };
    let mut value = vec![7; least + state as usize];
    value[..8].copy_from_slice(&state.to_le_bytes());
    value
}

/// Others save, replace and delete all the time. What stays comes exactly once and in order, and
/// everything else has a value that it had during the list.
#[tokio::test(flavor = "multi_thread")]
async fn lists_are_complete_while_others_save() {
    let mut seen = [0; 3];
    for seed in 0..3 {
        let disks = new_disks(seed + 1);
        let database = open_parts(&disks, 7, some_cache(seed)).await;
        let database = Arc::new(database);
        let number = kind(Some(KeyType::Text), KeyType::Number);
        let files = Kind {
            holds: Holds::Files,
            ..number.clone()
        };
        let orders = database.create_collection("orders", &number).await.unwrap();
        let photos = database.create_collection("photos", &files).await.unwrap();
        let both = [orders, photos];
        let changing: Arc<[[Changing; CHANGING]; USERS]> = Arc::default();
        let save = |database: &Arc<Database>, user: usize, number: usize, state: u64| {
            let mut changes = Changes::new();
            for collection in &both {
                let (user, id) = (format!("user{user}"), number as i64 - 10);
                match is_gone(number, state) {
                    true => changes.delete(collection, (&user, id)),
                    false => changes.set(collection, (&user, id), in_state(number, state)),
                }
                .unwrap();
            }
            let database = Arc::clone(database);
            async move { database.commit(changes).await.unwrap() }
        };
        for user in 0..USERS {
            for number in 0..CHANGING + STILL {
                save(&database, user, number, 0).await;
            }
        }
        let is_over = Arc::new(AtomicBool::new(false));
        let lists: Vec<_> = (0..8)
            .map(|task| {
                let (changing, is_over) = (Arc::clone(&changing), Arc::clone(&is_over));
                let collection = both[task % 2].clone();
                tokio::spawn(async move {
                    let mut seen = [0; 3];
                    while !is_over.load(Ordering::Relaxed) {
                        let user = (task < 6).then_some(task % USERS);
                        list_while_others_save(&collection, user, &changing, &mut seen).await;
                    }
                    seen
                })
            })
            .collect();
        let writers = (0..USERS).map(|user| {
            let mut random = Random(seed * 10 + user as u64);
            let (database, changing, save) = (&database, &changing, &save);
            async move {
                for _ in 0..400 {
                    let number = random.below(CHANGING);
                    let now = &changing[user][number];
                    let state = now.begun.fetch_add(1, Ordering::SeqCst) + 1;
                    save(database, user, number, state).await;
                    now.saved.store(state, Ordering::SeqCst);
                }
            }
        });
        let [a, b, c, d] = writers.collect::<Vec<_>>().try_into().ok().unwrap();
        tokio::join!(a, b, c, d);
        is_over.store(true, Ordering::Relaxed);
        for list in lists {
            let new = list.await.unwrap();
            seen = std::array::from_fn(|at| seen[at] + new[at]);
        }
        database.close().await;
    }
    println!("lists, changed during one, gone: {seen:?}");
    assert!(seen.iter().all(|&count| count > 50), "{seen:?}");
}

async fn list_while_others_save(
    collection: &Collection,
    user: Option<usize>,
    changing: &[[Changing; CHANGING]; USERS],
    seen: &mut [usize; 3],
) {
    let states = |of: fn(&Changing) -> &AtomicU64| {
        let states = |user: &[Changing; CHANGING]| {
            let states = user.each_ref();
            states.map(|now| of(now).load(Ordering::SeqCst))
        };
        changing.each_ref().map(states)
    };
    let before = states(|now| &now.saved);
    let name = user.map(|user| format!("user{user}"));
    let found = all(collection, name.as_ref().map(Part::from)).await;
    let after = states(|now| &now.begun);
    let is_file = collection.kind().holds == Holds::Files;
    let mut found = found.into_iter().peekable();
    // A list of everything has the users in any order.
    let mut left: Vec<_> = user.map_or_else(|| (0..USERS).collect(), |user| vec![user]);
    while !left.is_empty() {
        let first = found
            .peek()
            .expect("a user is missing")
            .partition_key
            .clone();
        let is_first = |user: &usize| first == Some(OwnedPart::Text(format!("user{user}")));
        let at = left.iter().position(is_first).expect("a user comes twice");
        let user = left.swap_remove(at);
        for number in 0..CHANGING + STILL {
            let id = OwnedPart::Number(number as i64 - 10);
            let next = found.next_if(|listed| listed.partition_key == first && listed.id == id);
            let states = match number {
                0..CHANGING => before[user][number]..=after[user][number],
                _ => 0..=0,
            };
            seen[1] += usize::from(states.start() < states.end());
            let Some(listed) = next else {
                let was_gone = states.clone().any(|state| is_gone(number, state));
                assert!(was_gone, "{user} {number} is missing");
                seen[2] += 1;
                continue;
            };
            let is_right = |state: u64| {
                let value = in_state(number, state);
                let expected = (!is_file).then_some(&value[..]);
                !is_gone(number, state)
                    && listed.size == value.len() as u64
                    && listed.value.as_deref() == expected
            };
            assert!(states.clone().any(is_right), "{number}: {}", listed.size);
        }
    }
    assert_eq!(found.next(), None);
    seen[0] += 1;
}

/// One user with orders that have these sizes, and IDs from 0 on.
async fn orders(database: &Database, user: &str, sizes: &[usize]) -> Collection {
    let kind = kind(Some(KeyType::Text), KeyType::Number);
    let orders = database.create_collection("orders", &kind).await.unwrap();
    for (number, size) in (0..).zip(sizes) {
        let changes = set(&orders, (user, number), vec![number as u8; *size]);
        database.commit(changes).await.unwrap();
    }
    orders
}

fn ids(listed: &[Listed]) -> Vec<i64> {
    let id = |listed: &Listed| match listed.id {
        OwnedPart::Number(number) => number,
        _ => panic!("{listed:?}"),
    };
    listed.iter().map(id).collect()
}

/// Both lists of orders: those of the user, and everything.
fn both_lists(orders: &Collection) -> [List; 2] {
    [Some("user".into()), None].map(|of| orders.list(of).unwrap())
}

/// The objects of a deleted collection can be gone at any moment, so its lists do not go on, whatever
/// they were doing.
#[tokio::test]
async fn a_deleted_collection_ends_its_lists() {
    for is_held in [false, true] {
        let disks = new_disks(1);
        let database = open_parts(&disks, 3, some_cache(0)).await;
        let orders = orders(&database, "user", &[10; 8]).await;
        database.compact().await.unwrap();
        for mut list in both_lists(&orders) {
            assert_eq!(ids(&[list.next().await.unwrap().unwrap()]), [0]);
            // It was not deleted after all, so the list can go on.
            disks[0].plan(Fault::Fail(1));
            let result = database.delete_collection("orders").await;
            assert!(matches!(result, Err(Error::NotSaved { .. })), "{result:?}");
            assert_eq!(ids(&rest(&mut list).await.unwrap()), [1, 2, 3, 4, 5, 6, 7]);
        }
        let mut lists = both_lists(&orders);
        for list in &mut lists {
            for expected in 0..3 {
                assert_eq!(ids(&[list.next().await.unwrap().unwrap()]), [expected]);
            }
        }
        if is_held {
            // The next part is just being read.
            let gate = disks[0].hold_only(&[Work::Read]);
            let [one, _] = &mut lists;
            let mut next = pin!(one.next());
            go_on_until_held(next.as_mut(), &disks[0]).await;
            assert!(database.delete_collection("orders").await.unwrap());
            drop(gate);
            assert_deleted(next.await);
        } else {
            assert!(database.delete_collection("orders").await.unwrap());
        }
        let new = super::listing::orders(&database, "user", &[10]).await;
        for list in &mut lists {
            for _ in 0..2 {
                assert_deleted(list.next().await);
            }
        }
        for of in [Some("user".into()), None] {
            assert_deleted(orders.list(of).map(drop));
            assert_eq!(ids(&all(&new, of).await), [0]);
        }
        database.close().await;
    }
}

/// A list does not end as if there was nothing more. It does not keep the database open either.
#[tokio::test]
async fn closing_ends_lists_with_an_error() {
    for is_dropped in [false, true] {
        let disks = new_disks(2);
        let database = open_parts(&disks, 3, Options::default()).await;
        let orders = orders(&database, &key_in(&database, 1, 0), &[10; 6]).await;
        // Both have read some, and one of them was read to its end before that.
        let mut going = orders.list(None).unwrap();
        let mut complete = orders.list(None).unwrap();
        assert!(going.next().await.unwrap().is_some());
        assert_eq!(rest(&mut complete).await.unwrap().len(), 6);
        let shared = Arc::downgrade(&database.shared(1));
        if !is_dropped {
            database.close().await;
        }
        drop(database);
        let start = Instant::now();
        while shared.upgrade().is_some() {
            assert!(is_dropped && start.elapsed() < LIMIT);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // The rest of its part is in memory.
        for expected in [1, 2] {
            assert_eq!(ids(&[going.next().await.unwrap().unwrap()]), [expected]);
        }
        for _ in 0..2 {
            assert!(is_unavailable(&going.next().await));
        }
        assert_eq!(complete.next().await.unwrap(), None);
        assert!(is_unavailable(&orders.list(None)));
        assert!(is_unavailable(&orders.list(Some("user".into()))));
        // Another database is not the same one.
        let database = open(&disks, Options::default()).await.unwrap();
        assert!(is_unavailable(&going.next().await));
        database.close().await;
    }
}

/// Somebody still uploads something when the database is dropped, so its store is not closed yet. A list
/// ends all the same.
#[tokio::test]
async fn a_dropped_database_ends_lists_at_once() {
    let database = open_parts(&new_disks(1), 1, Options::default()).await;
    let orders = orders(&database, "user", &[10; 3]).await;
    let mut lists = both_lists(&orders);
    for list in &mut lists {
        assert!(list.next().await.unwrap().is_some());
    }
    let router = Arc::clone(&database.router);
    drop(database);
    for list in &mut lists {
        assert!(is_unavailable(&list.next().await));
    }
    assert!(is_unavailable(&orders.list(None)));
    assert!(is_unavailable(&orders.list(Some("user".into()))));
    drop(router);
}

/// Without a folder, nobody knows what is in it. Partition keys in the other ones can be listed.
#[tokio::test]
async fn a_list_of_everything_needs_all_folders() {
    let disks = new_disks(3);
    let database = open(&disks, Options::default()).await.unwrap();
    let users = [1, 2, 3].map(|store_no| key_in(&database, store_no, 0));
    for user in &users {
        orders(&database, user, &[10, BIG]).await;
    }
    database.close().await;
    for left_out in 0..3 {
        let mut some = disks.clone();
        some.remove(left_out);
        let options = Options {
            without_missing: true,
            ..Options::default()
        };
        let database = open(&some, options).await.unwrap();
        let orders = database.collection("orders").unwrap();
        assert!(is_unavailable(&orders.list(None)));
        for (at, user) in users.iter().enumerate() {
            match at == left_out {
                true => assert!(is_unavailable(&orders.list(Some(user.into())))),
                false => assert_eq!(ids(&all(&orders, Some(user.into())).await), [0, 1]),
            }
        }
        database.close().await;
    }
    let database = open(&disks, Options::default()).await.unwrap();
    let orders = database.collection("orders").unwrap();
    assert_eq!(all(&orders, None).await.len(), 6);
    database.close().await;
}

/// Each single read fails once, or the caller stops waiting in the middle of it. The list goes on at the
/// same place, and nothing is missing or comes twice.
#[tokio::test]
async fn a_list_goes_on_after_a_failed_read() {
    let disks = new_disks(2);
    let database = open_parts(&disks, 3, some_cache(0)).await;
    let users = [1, 2].map(|store_no| key_in(&database, store_no, 0));
    let mut last = None;
    for user in &users {
        last = Some(orders(&database, user, &[10, BIG, 20, 30, BIG, BIG, 40, 50]).await);
    }
    let orders = last.unwrap();
    database.compact().await.unwrap();
    let mut seen = [0; 2];
    for of in [Some(Part::from(&users[1])), None] {
        let expected = all(&orders, of).await;
        for count in 0.. {
            let mut list = orders.list(of).unwrap();
            let mut found = Vec::new();
            for disk in &disks {
                disk.fail_reads_after(Some(count));
            }
            let mut has_failed = false;
            loop {
                match list.next().await {
                    Ok(Some(listed)) => found.push(listed),
                    Ok(None) => break,
                    Err(error) => {
                        assert!(matches!(error, Error::Io { .. }), "{error}");
                        // It fails again as long as the disk does.
                        assert!(list.next().await.is_err());
                        has_failed = true;
                        for disk in &disks {
                            disk.fail_reads_after(None);
                        }
                    }
                }
            }
            for disk in &disks {
                disk.fail_reads_after(None);
            }
            assert_eq!(found, expected);
            if !has_failed {
                break;
            }
            seen[0] += 1;
        }
        let mut list = orders.list(of).unwrap();
        let mut found = Vec::new();
        let hold = |disk: &FakeDisk| disk.hold_only(&[Work::Read]);
        loop {
            let gate: Vec<_> = disks.iter().map(hold).collect();
            let result = tokio::time::timeout(Duration::from_millis(20), list.next()).await;
            drop(gate);
            seen[1] += usize::from(result.is_err());
            match result {
                Ok(listed) => match listed.unwrap() {
                    Some(listed) => found.push(listed),
                    None => break,
                },
                Err(_) => found.extend(list.next().await.unwrap()),
            }
        }
        assert_eq!(found, expected);
    }
    println!("failed, cancelled: {seen:?}");
    assert!(seen[0] > 10 && seen[1] > 10, "{seen:?}");
    database.close().await;
}

/// A large object is only read when it is its turn. Until then, it can be gone or have another value.
/// Of files, the list only has the size.
#[tokio::test]
async fn large_objects_can_change_before_their_turn() {
    for holds in [Holds::Objects, Holds::Files] {
        let database = open(&new_disks(1), Options::default()).await.unwrap();
        let kind = Kind {
            holds,
            ..kind(Some(KeyType::Text), KeyType::Number)
        };
        let orders = database.create_collection("orders", &kind).await.unwrap();
        for number in 0..5 {
            let changes = set(&orders, ("user", number), vec![1; BIG]);
            database.commit(changes).await.unwrap();
        }
        let mut list = orders.list(Some("user".into())).unwrap();
        assert_eq!(list.next().await.unwrap().unwrap().size, BIG as u64);
        let mut changes = set(&orders, ("user", 2), *b"small");
        changes.delete(&orders, ("user", 1)).unwrap();
        changes.set(&orders, ("user", 3), vec![2; BIG + 1]).unwrap();
        database.commit(changes).await.unwrap();
        let found = rest(&mut list).await.unwrap();
        let sizes: Vec<_> = found.iter().map(|listed| listed.size as usize).collect();
        if holds == Holds::Files {
            assert_eq!(ids(&found), [1, 2, 3, 4]);
            assert_eq!(sizes, [BIG; 4]);
            assert!(found.iter().all(|listed| listed.value.is_none()));
        } else {
            assert_eq!(ids(&found), [2, 3, 4]);
            assert_eq!(sizes, [5, BIG + 1, BIG]);
            let values = found.iter().map(|listed| listed.value.as_deref().unwrap());
            let expected = [&b"small"[..], &[2; BIG + 1], &[1; BIG]];
            assert!(values.eq(expected));
        }
        database.close().await;
    }
}

/// Nobody can have saved such a key. A list never leaves it out, because it could have been something
/// else before.
#[tokio::test]
async fn a_key_that_makes_no_sense_is_damage() {
    use KeyType::{Bytes, Number, Text};
    let number = |number: u32| number.to_le_bytes();
    // The first two collections have the numbers 1 and 2.
    for (partition_type, id_type, first, rest_of_key, is_below_user) in [
        (Some(Text), Text, &b"user"[..], &b"\xFF"[..], true),
        (Some(Text), Number, b"user", b"1234567", true),
        (Some(Text), Number, b"user", b"123456789", true),
        // The ID is missing.
        (Some(Text), Bytes, b"user", b"", true),
        (Some(Text), Text, b"\xFF", b"a", false),
        (None, Text, b"user", b"a", false),
        (None, Text, b"\xFF", b"", false),
        (None, Number, b"user", b"", false),
    ] {
        let database = open(&new_disks(1), Options::default()).await.unwrap();
        let kind = kind(partition_type, id_type);
        let bad = database.create_collection("bad", &kind).await.unwrap();
        let good = orders(&database, "user", &[10; 3]).await;
        let id = parts(id_type)[1];
        let address = Address {
            partition_key: partition_type.map(|_| "user".into()),
            id,
        };
        database.commit(set(&bad, address, *b"1")).await.unwrap();
        save_raw(&database, key_with_field(first, &[&number(1), rest_of_key])).await;
        let is_damaged = |result: Result<Vec<Listed>, Error>| {
            assert!(matches!(result, Err(Error::Damaged { .. })), "{result:?}");
        };
        let mut list = bad.list(None).unwrap();
        for _ in 0..2 {
            is_damaged(rest(&mut list).await);
        }
        if partition_type.is_some() {
            let result = rest(&mut bad.list(Some("user".into())).unwrap()).await;
            match is_below_user {
                true => is_damaged(result),
                false => assert_eq!(result.unwrap().len(), 1),
            }
        }
        // All others are as before.
        assert_eq!(all(&good, None).await.len(), 3);
        // Nobody knows which collection this one is from.
        save_raw(&database, (*b"\x01\0a\x02\0\0").into()).await;
        is_damaged(rest(&mut good.list(None).unwrap()).await);
        assert_eq!(all(&good, Some("user".into())).await.len(), 3);
        database.close().await;
    }
}

/// A wrong byte on one of the disks ends every list that needs it, and the error says where it is.
#[tokio::test]
async fn damage_ends_a_list() {
    const PAGES: &str = "pages.dat";
    let disks = new_disks(2);
    let database = open_parts(&disks, 1000, some_cache(0)).await;
    let users = [1, 2].map(|store_no| key_in(&database, store_no, 0));
    orders(&database, &users[0], &[100; 3]).await;
    orders(&database, &users[1], &[100; 3]).await;
    database.compact().await.unwrap();
    database.close().await;
    let mut bytes = disks[1].read(PAGES);
    // The table before merging may still be there too.
    let is_order = |at: &usize| bytes[*at..].starts_with(&[2; 100]);
    let orders: Vec<_> = (0..bytes.len()).filter(is_order).collect();
    assert!(!orders.is_empty());
    for at in orders {
        bytes[at] ^= 1;
    }
    disks[1].overwrite(PAGES, &bytes);

    // Without the cache, every read has to go to the disk.
    let database = open_parts(&disks, 1000, Options::default()).await;
    let orders = database.collection("orders").unwrap();
    assert_eq!(all(&orders, Some((&users[0]).into())).await.len(), 3);
    for of in [Some(Part::from(&users[1])), None] {
        let mut list = orders.list(of).unwrap();
        for _ in 0..2 {
            match rest(&mut list).await {
                Err(Error::Damaged { file, .. }) => assert_eq!(file, "store 2/pages.dat"),
                result => panic!("{result:?}"),
            }
        }
    }
    database.close().await;
}

/// If the disk of one store fails, the error of a read says which store it is, like the errors of damage
/// do. The other store can still be read.
#[tokio::test]
async fn a_failing_disk_says_which_store_it_is() {
    let disks = new_disks(2);
    let database = open_parts(&disks, 1000, some_cache(0)).await;
    let users = [1, 2].map(|store_no| key_in(&database, store_no, 0));
    orders(&database, &users[0], &[10]).await;
    orders(&database, &users[1], &[20]).await;
    // So that the objects are only on the disks.
    database.compact().await.unwrap();
    database.close().await;

    let database = open_parts(&disks, 1000, some_cache(0)).await;
    let orders = database.collection("orders").unwrap();
    fn address(user: &str) -> Address<'_> {
        Address {
            partition_key: Some(user.into()),
            id: 0.into(),
        }
    }
    disks[1].fail_reads_after(Some(0));
    let error = orders.get(address(&users[1])).await.unwrap_err();
    assert!(matches!(error, Error::Io { store: Some(2), .. }), "{error}");
    assert!(
        error
            .to_string()
            .starts_with("the disk could not be used: store 2: "),
        "{error}"
    );
    disks[1].fail_reads_after(None);
    assert_eq!(
        orders.get(address(&users[0])).await.unwrap().unwrap().len(),
        10
    );
    database.close().await;
}

/// Saves something under a key that no address has.
async fn save_raw(database: &Database, key: Key) {
    let mut changes = staticdb_disk::Changes::new();
    changes.set(&key, *b"value").unwrap();
    let store = &database.router.stores()[0];
    let place = store.place().await.unwrap();
    let saved = store.send(changes, Looked::default(), place).await;
    saved.unwrap().unwrap();
}
