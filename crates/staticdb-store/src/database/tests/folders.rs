//! Which folders belong to a database, how they share the data, and what happens if some are missing,
//! new or wrong.

use super::collections::Quiet;
use super::random::{pull_the_plug, store_no};
use super::*;
use crate::members::StoreFile;
use crate::placement::Placement;
use crate::placement::tests::{Rendezvous, RoundRobin};
use staticdb_types::testing::{Random, odd_key};

const STORE: &str = "STORE";

fn without_missing() -> Options {
    Options {
        without_missing: true,
        ..Options::default()
    }
}

/// A database with two collections, and one key in each store. Gives the disks and the keys.
async fn filled(count: u32) -> (Vec<FakeDisk>, Vec<String>) {
    fill(new_disks(count.into())).await
}

async fn fill(disks: Vec<FakeDisk>) -> (Vec<FakeDisk>, Vec<String>) {
    let database = open(&disks, Options::default()).await.unwrap();
    let keys: Vec<_> = (1..)
        .take(disks.len())
        .map(|store_no| key_in(&database, store_no, 0))
        .collect();
    let plain = plain(&database).await;
    let orders = database.create_collection("orders", &GROUPED);
    let orders = orders.await.unwrap();
    for key in &keys {
        let mut changes = set(&plain, key, key.as_bytes());
        let value = key.to_uppercase().into_bytes();
        let result = changes.set(&orders, (key, "order"), value);
        result.unwrap();
        database.commit(changes).await.unwrap();
    }
    database.close().await;
    (disks, keys)
}

async fn plain_bytes(database: &Database) -> Collection {
    let kind = kind(None, KeyType::Bytes);
    database.create_collection("plain", &kind).await.unwrap()
}

/// These keys are there, and both collections have the numbers that they have always had.
async fn check(database: &Database, keys: &[String]) {
    let numbers = database.collections().into_iter();
    let numbers: Vec<_> = numbers.map(|one| one.entry().number.0).collect();
    assert_eq!(numbers, [2, 1]);
    let [orders, plain] = ["orders", "plain"].map(|name| database.collection(name).unwrap());
    for key in keys {
        assert_eq!(value(&plain, key).await.unwrap(), key.as_bytes());
        let order = value(&orders, (key, "order")).await.unwrap();
        assert_eq!(order, key.to_uppercase().as_bytes());
        assert_eq!(value(&orders, (key, key)).await, None);
    }
}

fn file_of(disk: &FakeDisk) -> StoreFile {
    StoreFile::read(&disk.read(STORE)).unwrap().1
}

fn error(result: Result<Database, Error>) -> Error {
    result.err().expect("it should have failed")
}

#[tokio::test]
async fn the_order_of_the_folders_does_not_matter() {
    let (mut disks, keys) = filled(3).await;
    for _ in 0..3 {
        disks.rotate_left(1);
        let database = open(&disks, Options::default()).await.unwrap();
        check(&database, &keys).await;
        assert!(database.missing().is_empty());
        database.close().await;
    }
}

#[tokio::test]
async fn a_missing_folder_is_never_overlooked() {
    let (disks, keys) = filled(3).await;
    let error = error(open(&disks[..2], Options::default()).await);
    assert!(matches!(error, Error::Missing(3)), "{error}");

    let database = open(&disks[..2], without_missing()).await.unwrap();
    assert_eq!(database.missing(), [3]);
    check(&database, &keys[..2]).await;
    let plain = database.collection("plain").unwrap();
    let orders = database.collection("orders").unwrap();
    let missing = &keys[2];
    let unavailable = [
        plain.get(missing).await.map(drop),
        // Never "not found", because nobody can know that.
        orders.get((missing, "no such order")).await.map(drop),
        plain.get_stream(missing).await.map(drop),
        plain.upload(missing, &b"new"[..], None).await.map(drop),
        database.commit(set(&plain, missing, *b"new")).await,
    ];
    for result in unavailable {
        assert!(matches!(result, Err(Error::Unavailable)));
    }
    // The others can still be used.
    let changes = set(&plain, &keys[0], *b"new");
    database.commit(changes).await.unwrap();
    database.close().await;

    let database = open(&disks, Options::default()).await.unwrap();
    let plain = database.collection("plain").unwrap();
    assert_eq!(value(&plain, &keys[0]).await.unwrap(), b"new");
    check(&database, &keys[1..]).await;
    database.close().await;

    // The only one that is left does not have everything either.
    let database = open(&disks[..1], without_missing()).await.unwrap();
    assert_eq!(database.missing(), [2, 3]);
    let plain = database.collection("plain").unwrap();
    assert_eq!(value(&plain, &keys[0]).await.unwrap(), b"new");
    for missing in &keys[1..] {
        let result = plain.get(missing).await;
        assert!(matches!(result, Err(Error::Unavailable)));
    }
    database.close().await;
}

#[tokio::test]
async fn folders_that_do_not_belong_together_are_refused() {
    let (disks, _) = filled(2).await;
    let (others, _) = fill([20, 21].map(FakeDisk::new).into()).await;
    let is_invalid = |error: Error| matches!(error, Error::Invalid(_));
    assert!(is_invalid(error(open(&[], Options::default()).await)));
    // The other database has a list of the same version, and then a newer one.
    for _ in 0..2 {
        for [here, there] in [[&disks, &others], [&others, &disks]] {
            let mixed = [here[0].clone(), there[1].clone()];
            let error = error(open(&mixed, Options::default()).await);
            assert_eq!(error.to_string(), "a folder belongs to another database");
        }
        let database = open(&others, Options::default()).await.unwrap();
        let created = database.create_collection("new", &PLAIN).await;
        created.unwrap();
        database.close().await;
    }

    // Two copies of the same store.
    let copy = disks[0].after_kill();
    let all = [disks[0].clone(), disks[1].clone(), copy];
    assert!(is_invalid(error(open(&all, Options::default()).await)));

    // A copy that went its own way for a while. Both now have a list with the same version.
    let copies = [disks[0].after_kill(), disks[1].after_kill()];
    for (disks, name) in [(&disks[..], "here"), (&copies, "there")] {
        let database = open(disks, Options::default()).await.unwrap();
        let created = database.create_collection(name, &PLAIN).await;
        created.unwrap();
        database.close().await;
    }
    let mixed = [disks[0].clone(), copies[1].clone()];
    assert!(is_invalid(error(open(&mixed, without_missing()).await)));
}

/// An empty folder is never used, whether all others are there or not. If one is missing, it may be
/// the one that should have been given.
#[tokio::test]
async fn no_folder_can_be_added() {
    let (disks, keys) = filled(2).await;
    let new = FakeDisk::new(9);
    let mut more = disks.clone();
    more.push(new.clone());
    for options in [Options::default(), without_missing()] {
        let error = error(open(&more, options.clone()).await);
        assert!(matches!(error, Error::Invalid(_)), "{error}");
        assert!(error.to_string().starts_with("a folder is empty"));
        for (kept, missing) in [(0, 2), (1, 1)] {
            let some = [disks[kept].clone(), new.clone()];
            let error = self::error(open(&some, options.clone()).await);
            assert!(matches!(error, Error::Missing(number) if number == missing));
        }
    }
    assert!(new.list("").unwrap().is_empty());
    let database = open(&disks, Options::default()).await.unwrap();
    check(&database, &keys).await;
    database.close().await;
}

/// One disk was not reached when a collection was created. It gets the newest list, whichever of them
/// has it.
#[tokio::test]
async fn the_newest_list_of_collections_is_right() {
    for behind in 0..3 {
        let (disks, _) = filled(3).await;
        let old = disks[behind].read(STORE);
        let database = open(&disks, Options::default()).await.unwrap();
        let created = database.create_collection("new", &PLAIN).await;
        created.unwrap();
        database.close().await;
        disks[behind].overwrite(STORE, &old);
        let database = open(&disks, Options::default()).await.unwrap();
        assert!(database.collection("new").is_some());
        assert_eq!(database.collections().len(), 3);
        database.close().await;
        assert!(disks.iter().all(|disk| file_of(disk) == file_of(&disks[0])));
        assert_eq!(file_of(&disks[behind]).collections.len(), 3);
    }
}

/// Something goes wrong at every step while a database is made. It can always be opened after that. If
/// it was complete already, it is still the same one.
#[test]
fn making_can_be_interrupted_anywhere() {
    let faults = [Fault::PowerCut, Fault::Fail, Fault::Forget, Fault::Broken];
    let run = |count: u64, bad: u64, fault: fn(u64) -> Fault| {
        let mut builder = tokio::runtime::Builder::new_current_thread();
        let runtime = builder.enable_time().build().unwrap();
        let mut seen = [0; 2];
        for step in 1.. {
            let disks: Vec<_> = (0..count).map(|at| FakeDisk::new(step * 10 + at)).collect();
            let bad = bad as usize;
            disks[bad].plan(fault(step));
            let (was_hit, is_same) = runtime.block_on(make_once(&disks, bad, step));
            seen[usize::from(is_same)] += 1;
            if !was_hit {
                assert!(step > 10, "it has more steps than that");
                break;
            }
        }
        seen
    };
    let seen = thread::scope(|scope| {
        let disks = (1..=3).flat_map(|count| (0..count).map(move |bad| (count, bad)));
        let cases = disks.flat_map(|(count, bad)| faults.map(|fault| (count, bad, fault)));
        let threads: Vec<_> = cases
            .map(|(count, bad, fault)| scope.spawn(move || run(count, bad, fault)))
            .collect();
        let seen = threads.into_iter().map(|thread| thread.join().unwrap());
        seen.fold([0; 2], |a, b| std::array::from_fn(|at| a[at] + b[at]))
    });
    println!("made again, finished: {seen:?}");
    assert!(seen[0] > 50 && seen[1] > 20);
}

/// Makes a database on these disks, of which one fails at this step, and opens it again after a power
/// cut. Gives whether there was such a step, and whether it is still the same database.
async fn make_once(disks: &[FakeDisk], bad: usize, step: u64) -> (bool, bool) {
    FakeDisk::share_power(disks);
    let was_made = Quiet::open(disks, false).is_ok();
    let was_hit = disks[bad].steps() >= step;
    let files = disks.iter().filter(|disk| store_no(disk).is_some());
    let files: Vec<_> = files.map(file_of).collect();
    let mut random = Random(step);
    let mut disks = pull_the_plug(disks, &mut random);
    if step % 2 == 0 && !was_made {
        // It is interrupted again.
        FakeDisk::share_power(&disks);
        disks[bad].plan(Fault::PowerCut(step / 2 + 3));
        let _ = Quiet::open(&disks, false);
        disks = pull_the_plug(&disks, &mut random);
    }
    use_new(&disks).await;
    let layout = file_of(&disks[0]).layout;
    let is_same = !files.is_empty() && files.iter().all(|file| file.layout == layout);
    assert!(is_same || !was_made, "it was made again");
    (was_hit, is_same)
}

/// Opens a database that has nothing in it, and uses all of its disks.
async fn use_new(disks: &[FakeDisk]) {
    let database = open(disks, Options::default()).await.unwrap();
    assert_eq!(database.stores().len(), disks.len());
    assert!(database.collections().is_empty());
    let plain = plain(&database).await;
    let keys: Vec<_> = (1..)
        .take(disks.len())
        .map(|store_no| key_in(&database, store_no, 0))
        .collect();
    for key in &keys {
        database.commit(set(&plain, key, *b"value")).await.unwrap();
    }
    for key in &keys {
        assert_eq!(value(&plain, key).await.unwrap(), b"value");
    }
    database.close().await;
    assert!(disks.iter().all(|disk| file_of(disk) == file_of(&disks[0])));
}

/// Making a database was interrupted before any store was complete, but there are commits. They
/// must not be thrown away.
#[tokio::test]
async fn commits_without_a_store_file_are_damage() {
    let (disks, _) = filled(2).await;
    disks[1].delete(STORE);
    // The first one still knows that there is a second one.
    let error = error(open(&disks, Options::default()).await);
    assert!(matches!(error, Error::Missing(2)), "{error}");
    disks[0].delete(STORE);
    let error = self::error(open(&disks, Options::default()).await);
    assert!(matches!(error, Error::Damaged { .. }), "{error}");
}

/// Every folder is used as much as its limit says. Which one has a key stays the same for ever, also
/// if the folders are given in another order and with other limits.
#[tokio::test]
async fn folders_share_the_data_by_their_limits() {
    let mut disks = new_disks(4);
    let mut limits = [1, 2, 5, 8].map(|part| Some(part << 30));
    let options = Options::default;
    let database = open_with(&disks, &limits, SMALL_SIZES, options()).await;
    let database = database.unwrap();
    let plain = plain_bytes(&database).await;
    let mut stores = Vec::with_capacity(4000);
    for number in 0..4000 {
        let key = odd_key(number);
        let changes = set(&plain, &key, number.to_le_bytes());
        database.commit(changes).await.unwrap();
        stores.push(store_of(&database, &key).unwrap());
    }
    for (store_no, expected) in [(1, 250), (2, 500), (3, 1250), (4, 2000)] {
        let count = stores.iter().filter(|store| **store == store_no).count();
        assert!(count.abs_diff(expected) < 150, "{store_no}: {count}");
    }
    database.close().await;
    for _ in 0..4 {
        disks.rotate_left(1);
        limits.rotate_left(2);
        let database = open_with(&disks, &limits, SMALL_SIZES, options()).await;
        let database = database.unwrap();
        let plain = database.collection("plain").unwrap();
        for (number, store) in stores.iter().enumerate() {
            let key = odd_key(number);
            assert_eq!(store_of(&database, &key).unwrap(), *store);
            assert_eq!(value(&plain, &key).await.unwrap(), number.to_le_bytes());
        }
        database.close().await;
    }
}

/// The limits decide for ever, so nothing is made with one that cannot be used.
#[tokio::test]
async fn a_limit_that_is_too_small_is_noticed_in_time() {
    let mut settings = SMALL_SIZES;
    settings.disk.reserve.smallest_limit = 1000;
    let disks = new_disks(2);
    let result = open_with(&disks, &[NO_LIMIT, Some(999)], settings, Options::default());
    let error = error(result.await);
    assert!(matches!(error, Error::Invalid(_)), "{error}");
    assert!(disks.iter().all(|disk| store_no(disk).is_none()));
    let limits = [Some(1000), Some(1000)];
    let database = open_with(&disks, &limits, settings, Options::default()).await;
    database.unwrap().close().await;
    let error = open_with(&disks, &[NO_LIMIT, Some(999)], settings, Options::default());
    assert!(matches!(self::error(error.await), Error::Invalid(_)));
}

/// Whoever has given out the partitions, everything is found again, also by a program that would do
/// it in another way.
#[tokio::test]
async fn any_placement_works() {
    let all: [&'static dyn Placement; 3] = [&RoundRobin, &Rendezvous, &ByRoom];
    let limits = [NO_LIMIT; 3];
    for (at, placement) in all.into_iter().enumerate() {
        let disks = new_disks(3);
        let mut settings = SMALL_SIZES;
        let mut stores = Vec::new();
        for (round, placement) in [placement, all[(at + 1) % 3]].into_iter().enumerate() {
            settings.placement = placement;
            let database = open_with(&disks, &limits, settings, Options::default()).await;
            let database = database.unwrap();
            let plain = plain_bytes(&database).await;
            for number in 0..300 {
                let key = odd_key(number);
                if round == 0 {
                    let changes = set(&plain, &key, number.to_le_bytes());
                    database.commit(changes).await.unwrap();
                    stores.push(store_of(&database, &key).unwrap());
                }
                assert_eq!(value(&plain, &key).await.unwrap(), number.to_le_bytes());
                assert_eq!(store_of(&database, &key).unwrap(), stores[number]);
            }
            database.close().await;
        }
        let count = |store_no: u32| stores.iter().filter(|store| **store == store_no).count();
        assert!(
            (1..=3).all(|store_no| count(store_no) > 70),
            "{placement:?}"
        );
    }
}

/// A newer version can find keys in another way. Nobody else may guess where they are.
#[tokio::test]
async fn an_unknown_partitioner_is_refused() {
    let (disks, _) = filled(2).await;
    let rename = |disk: &FakeDisk, name: &str| {
        let (store_no, mut file) = StoreFile::read(&disk.read(STORE)).unwrap();
        assert_eq!(file.layout.partitioner, "hash");
        file.layout.partitioner = name.to_owned();
        disk.overwrite(STORE, &file.encode(store_no));
    };
    let all: Vec<_> = disks.iter().map(FakeDisk::after_kill).collect();
    all.iter().for_each(|disk| rename(disk, "ranges of text"));
    // An empty folder makes no difference.
    for disks in [all.clone(), [&all[..], &new_disks(1)].concat()] {
        let steps = disks.iter().map(FakeDisk::steps).sum::<u64>();
        let error = error(open(&disks, Options::default()).await);
        let expected = "the database divides its keys in a way";
        assert!(error.to_string().starts_with(expected), "{error}");
        assert!(matches!(error, Error::Invalid(_)));
        // Only the STORE files and their names were made safe.
        let now = disks.iter().map(FakeDisk::steps).sum::<u64>();
        assert_eq!(now - steps, 2 * all.len() as u64);
    }
    // They have to agree, whichever of them is asked first.
    for other in 0..2 {
        let disks: Vec<_> = disks.iter().map(FakeDisk::after_kill).collect();
        rename(&disks[other], "ranges of text");
        let error = error(open(&disks, Options::default()).await);
        assert!(matches!(error, Error::Invalid(_)), "{error}");
    }
}

#[tokio::test]
async fn a_damaged_store_file_is_noticed() {
    let (disks, _) = filled(2).await;
    let bytes = disks[1].read(STORE);
    for at in 0..bytes.len() {
        let mut bad = bytes.clone();
        bad[at] ^= 1;
        disks[1].overwrite(STORE, &bad);
        let error = error(open(&disks, Options::default()).await);
        assert!(matches!(error, Error::Damaged { .. }), "byte {at}: {error}");
    }
}
