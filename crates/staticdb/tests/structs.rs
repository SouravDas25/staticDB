//! Tests with structs on a real disk, using only what programs can use.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize, Serializer};
use staticdb::{Changes, Collection, Database, Error, Files, Keys, Record};

/// An empty folder for one test.
fn folder(name: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if folder.exists() {
        std::fs::remove_dir_all(&folder).unwrap();
    }
    folder
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Record)]
struct Order {
    #[partition_key]
    user: String,
    #[key]
    id: String,
    price: u32,
}

fn order(user: &str, id: &str, price: u32) -> Order {
    let (user, id) = (user.to_owned(), id.to_owned());
    Order { user, id, price }
}

/// Has no partition key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Record)]
struct Counter {
    #[key]
    name: Vec<u8>,
    count: u64,
}

fn counter(name: &[u8], count: u64) -> Counter {
    let name = name.to_vec();
    Counter { name, count }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum Payment {
    None,
    Card(String, u16),
    Transfer { iban: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Item {
    name: String,
    price: f64,
}

/// Has a bit of everything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Record)]
struct Everything {
    text: String,
    #[key]
    id: [u8; 4],
    numbers: (i8, u64, i64, f32, bool, char),
    items: Vec<Item>,
    note: Option<String>,
    nothing: Option<Item>,
    payments: Vec<Payment>,
    by_name: BTreeMap<String, Vec<u32>>,
    by_number: BTreeMap<i32, Item>,
    bytes: Vec<u8>,
}

fn everything(id: u8, size: usize) -> Everything {
    let (name, price) = ("Lampe für 5 €".to_owned(), -0.1);
    let item = Item { name, price };
    let payments = [
        Payment::None,
        Payment::Card("1234".to_owned(), 1227),
        Payment::Transfer {
            iban: String::new(),
        },
    ];
    let is_full = size > 0;
    Everything {
        text: "schön\0".repeat(size),
        id: [id, 0, 0xFF, 0x80],
        numbers: (i8::MIN, u64::MAX, i64::MIN, 1.5, true, 'ß'),
        items: vec![item.clone(); size.min(1000)],
        note: is_full.then(|| "note".to_owned()),
        nothing: None,
        payments: payments.into_iter().cycle().take(size.min(3)).collect(),
        by_name: (0..size.min(20))
            .map(|number| (number.to_string(), vec![7; number]))
            .collect(),
        by_number: (0..i32::from(is_full))
            .map(|at| (at - 5, item.clone()))
            .collect(),
        bytes: (0..=255).cycle().take(size).collect(),
    }
}

#[tokio::test]
async fn structs_come_back_as_they_were() {
    let folder = folder("everyday");
    let database = Database::open(&folder).await.unwrap();
    let all = database.create_collection("all").await.unwrap();
    // The last one is over 256 KiB, so it is a large value.
    let saved = [(1, 0), (2, 1), (3, 1000), (4, 100_000)].map(|(id, size)| everything(id, size));
    for one in &saved {
        all.put(one).await.unwrap();
    }
    assert_eq!(database.stores()[0].large_values, 1);
    let orders = database.create_collection::<Order>("orders");
    let orders = orders.await.unwrap();
    // The same key with two partition keys.
    let first = order("user1", "order", 1);
    let second = order("user2", "order", 2);
    orders.put(&order("user1", "order", 0)).await.unwrap();
    orders.put(&second).await.unwrap();
    orders.put(&first).await.unwrap();
    orders.put(&order("user1", "other", 3)).await.unwrap();
    orders.delete(("user1", "other")).await.unwrap();
    orders.delete(("user1", "missing")).await.unwrap();
    database.close().await;

    let database = Database::open(&folder).await.unwrap();
    assert_eq!(database.names(), ["all", "orders"]);
    let all = database.collection::<Everything>("all").unwrap();
    for one in &saved {
        assert!(all.get(&one.id).await.unwrap().as_ref() == Some(one));
        let (again, _) = all.get_with_version(&one.id).await.unwrap().unwrap();
        assert!(again == *one);
    }
    assert_eq!(all.get(b"none").await.unwrap(), None);
    let orders = database.collection::<Order>("orders").unwrap();
    assert_eq!(orders.name(), "orders");
    let get = |user, id| orders.get((user, id));
    assert_eq!(get("user1", "order").await.unwrap(), Some(first));
    assert_eq!(get("user2", "order").await.unwrap(), Some(second));
    assert_eq!(get("user1", "other").await.unwrap(), None);
    let missing = orders.get_with_version(("user2", "other")).await;
    assert_eq!(missing.unwrap(), None);
    database.close().await;
}

/// A collection of structs, and the same one as plain bytes.
async fn both<T: Record>(database: &Database) -> (Collection<T>, Files) {
    let structs = database.create_collection("both").await.unwrap();
    (structs, database.files("both").unwrap())
}

async fn write(database: &Database, files: &Files, key: &str, bytes: &[u8]) {
    let mut changes = Changes::new();
    changes.set(files, key, bytes).unwrap();
    database.commit(changes).await.unwrap();
}

/// Every program that knows MessagePack can read the structs. This never changes.
#[tokio::test]
async fn the_bytes_are_message_pack() {
    let database = Database::open(folder("bytes of structs")).await.unwrap();
    let orders = database.create_collection::<Order>("orders");
    let orders = orders.await.unwrap();
    orders.put(&order("user1", "é", 1000)).await.unwrap();
    let files = database.files("orders").unwrap();
    let bytes = files.get(("user1", "é")).await.unwrap().unwrap();
    let expected = b"\x83\xA4user\xA5user1\xA2id\xA2\xC3\xA9\xA5price\xCD\x03\xE8";
    assert_eq!(bytes[..], expected[..]);

    let (counters, files) = both::<Counter>(&database).await;
    // Another program can use another order and longer forms.
    let bytes = b"\xDE\0\x02\xD9\x05count\xCE\0\0\0\x05\xA4name\xDC\0\x01a";
    write(&database, &files, "a", bytes).await;
    assert_eq!(counters.get("a").await.unwrap(), Some(counter(b"a", 5)));
    database.close().await;
}

#[tokio::test]
async fn a_struct_can_change_later() {
    #[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
    struct More {
        #[key]
        name: String,
        count: i128,
        #[serde(default)]
        unit: String,
        note: Option<u8>,
    }
    #[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
    struct Less {
        #[key]
        name: String,
    }
    #[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
    struct Smaller {
        #[key]
        name: String,
        count: u8,
    }
    #[derive(Debug, Serialize, Deserialize, Record)]
    struct OtherType {
        #[key]
        name: String,
        count: String,
    }
    #[derive(Debug, Serialize, Deserialize, Record)]
    struct OtherName {
        #[key]
        name: String,
        number: u64,
    }
    #[derive(Debug, Serialize, Deserialize, Record)]
    struct First {
        #[key]
        name: String,
        count: u64,
    }
    fn is_misfit<T>(result: Result<T, Error>, problem: &str) -> bool {
        // It is not damage, so nobody looks for a broken disk.
        matches!(result, Err(Error::Struct(text)) if text.contains(problem))
    }

    let database = Database::open(folder("changing")).await.unwrap();
    let (first, files) = both::<First>(&database).await;
    for (name, count) in [("a", 200), ("b", 300)] {
        let name = name.to_owned();
        first.put(&First { name, count }).await.unwrap();
    }
    let name = "a".to_owned();
    let more = database.collection::<More>("both").unwrap();
    let expected = More {
        name: name.clone(),
        count: 200,
        unit: String::new(),
        note: None,
    };
    assert_eq!(more.get("a").await.unwrap(), Some(expected));
    let less = database.collection::<Less>("both").unwrap();
    let expected = Less { name: name.clone() };
    assert_eq!(less.get("a").await.unwrap(), Some(expected));
    let smaller = database.collection::<Smaller>("both").unwrap();
    let expected = Smaller { name, count: 200 };
    assert_eq!(smaller.get("a").await.unwrap(), Some(expected));
    assert!(is_misfit(smaller.get("b").await, "300"));

    let other = database.collection::<OtherType>("both").unwrap();
    assert!(is_misfit(other.get("a").await, "expected a string"));
    assert!(is_misfit(other.get_with_version("a").await, "a string"));
    let other = database.collection::<OtherName>("both").unwrap();
    assert!(is_misfit(other.get("a").await, "missing field `number`"));
    // A file is no struct, even if it is cut off or empty.
    for bytes in [&b"\x89PNG"[..], b"\x82\xA4name\xA1a\xA5cou", b""] {
        write(&database, &files, "a", bytes).await;
        assert!(is_misfit(first.get("a").await, ""), "{bytes:?}");
    }
    // The others are not harmed.
    assert_eq!(first.get("b").await.unwrap().unwrap().count, 300);
    database.close().await;
}

#[tokio::test]
async fn what_does_not_fit_is_not_saved() {
    fn refuse<S: Serializer>(_: &u8, _: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("not today"))
    }
    #[derive(Serialize, Deserialize, Record)]
    struct Stubborn {
        #[key]
        name: String,
        #[serde(serialize_with = "refuse")]
        value: u8,
    }

    let database = Database::open(folder("misfits")).await.unwrap();
    let orders = database.create_collection::<Order>("orders");
    let orders = orders.await.unwrap();
    let counters = database.create_collection::<Counter>("counters");
    let counters = counters.await.unwrap();
    let stubborn = database.create_collection::<Stubborn>("stubborn");
    let stubborn = stubborn.await.unwrap();

    let good = order("user1", "order", 1);
    orders.put(&good).await.unwrap();
    let version = orders.get_with_version(("user1", "order")).await;
    let (_, version) = version.unwrap().unwrap();
    let saves = database.stores()[0].saves;
    for (user, id) in [("", "order"), ("user1", "")] {
        let empty = order(user, id, 1);
        let result = orders.put(&empty).await;
        assert!(matches!(result, Err(Error::Invalid(_))));
        let result = orders.replace(&empty, version).await;
        assert!(matches!(result, Err(Error::Invalid(_))));
    }
    let long = order(&"u".repeat(60_000), &"o".repeat(6000), 1);
    assert!(matches!(orders.put(&long).await, Err(Error::TooLarge(_))));
    // The address has to have the parts that the struct has.
    for result in [
        orders.get("user1").await.map(drop),
        orders.delete("user1").await,
        counters.get(("user1", "order")).await.map(drop),
        counters.delete(("user1", "order")).await,
    ] {
        assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
    }
    let (name, value) = ("a".to_owned(), 1);
    let refused = Stubborn { name, value };
    for result in [
        stubborn.put(&refused).await,
        stubborn.replace(&refused, version).await,
    ] {
        assert!(matches!(result, Err(Error::Struct(text)) if text.contains("not today")));
    }
    assert_eq!(database.stores()[0].saves, saves);

    // Those that failed are not in the commit, and leave no check behind.
    let mut changes = Changes::new();
    changes.put(&stubborn, &refused).unwrap_err();
    changes.replace(&stubborn, &refused, version).unwrap_err();
    let next = order("user1", "order", 2);
    changes.put(&orders, &next).unwrap();
    let other = changes.put(&orders, &order("user2", "order", 2));
    assert!(matches!(other, Err(Error::Invalid(_))));
    database.commit(changes).await.unwrap();
    assert_eq!(orders.get(("user1", "order")).await.unwrap(), Some(next));
    assert_eq!(orders.get(("user2", "order")).await.unwrap(), None);
    database.close().await;
}

/// Nobody can open a collection with another kind of keys than it has.
#[tokio::test]
async fn the_struct_says_which_keys_there_are() {
    let database = Database::open(folder("kinds")).await.unwrap();
    let orders = database.create_collection::<Order>("orders");
    let orders = orders.await.unwrap();
    let photos = database.create_files("photos", Keys::Plain).await.unwrap();
    assert_eq!(database.names(), ["orders", "photos"]);
    assert_eq!(
        database.files("orders").unwrap().keys(),
        Keys::WithPartition
    );

    let result = database.create_collection::<Counter>("orders").await;
    assert!(matches!(result, Err(Error::Invalid(_))));
    let result = database.create_collection::<Order>("photos").await;
    assert!(matches!(result, Err(Error::Invalid(_))));
    let result = database.create_files("orders", Keys::Plain).await;
    assert!(matches!(result, Err(Error::Invalid(_))));
    assert!(database.collection::<Counter>("orders").is_none());
    assert!(database.collection::<Order>("photos").is_none());
    assert!(database.collection::<Order>("nothing").is_none());
    assert!(database.files("nothing").is_none());

    // The same kind gives the same collection.
    let one = order("user1", "order", 1);
    orders.put(&one).await.unwrap();
    let again = database.create_collection::<Order>("orders");
    let again = again.await.unwrap();
    let address = ("user1", "order");
    assert_eq!(again.get(address).await.unwrap().as_ref(), Some(&one));

    // Both kinds are deleted in the same way, and a new one can have other keys.
    for name in ["orders", "photos"] {
        assert!(database.delete_collection(name).await.unwrap());
        assert!(!database.delete_collection(name).await.unwrap());
    }
    assert!(database.names().is_empty());
    let version = orders.get_with_version(address).await;
    for result in [
        version.map(drop),
        orders.get(address).await.map(drop),
        orders.put(&one).await,
        orders.delete(address).await,
        photos.get("user1").await.map(drop),
    ] {
        assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
    }
    let counters = database.create_collection::<Counter>("orders");
    let counters = counters.await.unwrap();
    assert_eq!(counters.get("user1").await.unwrap(), None);
    database.close().await;
    let result = counters.put(&counter(b"a", 1)).await;
    assert!(matches!(result, Err(Error::Unavailable)), "{result:?}");
}

/// Everybody reads a number, adds one and saves it, and tries again if somebody else was faster.
#[tokio::test(flavor = "multi_thread")]
async fn no_change_gets_lost() {
    const TASKS: u64 = 16;
    const EACH: u64 = 20;
    let database = Database::open(folder("counting")).await.unwrap();
    let counters = database.create_collection("counters").await.unwrap();
    let names = [&b"first"[..], b"second"];
    for name in names {
        counters.put(&counter(name, 0)).await.unwrap();
    }
    let tasks = (0..TASKS).map(|_| {
        let counters = counters.clone();
        tokio::spawn(async move {
            let mut tries = 0;
            for name in names.into_iter().cycle().take(2 * EACH as usize) {
                loop {
                    let found = counters.get_with_version(name).await.unwrap();
                    let (mut counter, version): (Counter, _) = found.unwrap();
                    counter.count += 1;
                    tries += 1;
                    match counters.replace(&counter, version).await {
                        Err(Error::Changed) => {}
                        result => break result.unwrap(),
                    }
                }
            }
            tries
        })
    });
    let mut tries = 0;
    for task in tasks.collect::<Vec<_>>() {
        tries += task.await.unwrap();
    }
    for name in names {
        let counter = counters.get(name).await.unwrap().unwrap();
        assert_eq!(counter.count, TASKS * EACH);
    }
    // They really did get in each other's way.
    assert!(tries > 2 * TASKS * EACH, "{tries}");
    database.close().await;
}

#[tokio::test]
async fn only_the_current_version_is_replaced() {
    let folder = folder("versions");
    let database = Database::open(&folder).await.unwrap();
    let orders = database.create_collection("orders").await.unwrap();
    let address = ("user1", "order");
    let price = |price| order("user1", "order", price);
    let version = async |orders: &Collection<Order>| {
        let found = orders.get_with_version(address).await.unwrap();
        found.unwrap().1
    };
    let is_changed = |result| matches!(result, Err(Error::Changed));
    orders.put(&price(1)).await.unwrap();
    let first = version(&orders).await;
    orders.replace(&price(2), first).await.unwrap();
    assert!(is_changed(orders.replace(&price(3), first).await));
    let second = version(&orders).await;
    assert_ne!(first, second);

    // One that was deleted is not there again, and a new one is another one, even if it is the same.
    orders.delete(address).await.unwrap();
    assert!(is_changed(orders.replace(&price(3), second).await));
    assert_eq!(orders.get(address).await.unwrap(), None);
    orders.put(&price(2)).await.unwrap();
    assert!(is_changed(orders.replace(&price(3), second).await));
    assert_eq!(orders.get(address).await.unwrap(), Some(price(2)));

    // A version also fits after opening again.
    let third = version(&orders).await;
    database.close().await;
    let database = Database::open(&folder).await.unwrap();
    let orders = database.collection::<Order>("orders").unwrap();
    assert!(is_changed(orders.replace(&price(3), second).await));
    orders.replace(&price(3), third).await.unwrap();
    assert_eq!(orders.get(address).await.unwrap(), Some(price(3)));
    database.close().await;
}

#[tokio::test]
async fn changes_are_saved_together_or_not_at_all() {
    let database = Database::open(folder("together")).await.unwrap();
    let orders = database.create_collection::<Order>("orders");
    let orders = orders.await.unwrap();
    let invoices = database.create_collection::<Order>("invoices");
    let invoices = invoices.await.unwrap();
    let photos = database.create_files("photos", Keys::Plain).await.unwrap();
    orders.put(&order("user1", "old", 1)).await.unwrap();
    invoices.put(&order("user1", "a", 1)).await.unwrap();
    let invoice = invoices.get_with_version(("user1", "a")).await;
    let (invoice, version) = invoice.unwrap().unwrap();

    let photo = vec![7; 300_000];
    for (round, is_saved) in [(1, true), (2, false)] {
        let upload = photos.upload("user1", &photo[..], None).await.unwrap();
        let mut changes = Changes::new();
        changes.put(&orders, &order("user1", "new", round)).unwrap();
        let next = Order {
            price: round * 10,
            ..invoice.clone()
        };
        changes.replace(&invoices, &next, version).unwrap();
        match is_saved {
            true => changes.set_uploaded(&photos, "user1", upload).unwrap(),
            false => changes.delete(&photos, "user1").unwrap(),
        }
        changes.delete(&orders, ("user1", "old")).unwrap();
        let result = database.commit(changes).await;
        match is_saved {
            true => result.unwrap(),
            false => assert!(matches!(result, Err(Error::Changed))),
        }
        // After the second round, everything is still as after the first one.
        let new = orders.get(("user1", "new")).await.unwrap().unwrap();
        assert_eq!(new.price, 1);
        let invoice = invoices.get(("user1", "a")).await.unwrap().unwrap();
        assert_eq!(invoice.price, 10);
        assert_eq!(photos.get("user1").await.unwrap().unwrap()[..], photo);
        assert_eq!(
            orders.get(("user1", "old")).await.unwrap().is_some(),
            !is_saved
        );
        orders.put(&order("user1", "old", 1)).await.unwrap();
    }
    database.close().await;
}

/// A collection saves on its own, so it can still do that while the database is being closed.
#[tokio::test(flavor = "multi_thread")]
async fn closing_loses_nothing_that_was_confirmed() {
    let folder = folder("closing");
    let database = Database::open(&folder).await.unwrap();
    let counters = database.create_collection("counters").await.unwrap();
    let has_begun = Arc::new(tokio::sync::Semaphore::new(0));
    let tasks = (0..8_u8).map(|task| {
        let (counters, has_begun) = (counters.clone(), Arc::clone(&has_begun));
        tokio::spawn(async move {
            let mut last = 0;
            while counters.put(&counter(&[task], last + 1)).await.is_ok() {
                last += 1;
                has_begun.add_permits(1);
            }
            last
        })
    });
    let tasks: Vec<_> = tasks.collect();
    let _ = has_begun.acquire_many(50).await.unwrap();
    database.close().await;

    let database = Database::open(&folder).await.unwrap();
    let counters = database.collection::<Counter>("counters").unwrap();
    for (task, last) in (0..).zip(tasks) {
        let last = last.await.unwrap();
        let found = counters.get(&[task]).await.unwrap();
        let count = found.map_or(0, |counter| counter.count);
        // Nobody knows about one that failed.
        assert!((last..=last + 1).contains(&count), "{count} {last}");
    }
    database.close().await;
}
