//! Tests with structs on a real disk, using only what programs can use.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::folder;
use serde::{Deserialize, Serialize, Serializer};
use staticdb::{Collection, Database, Error, Files, KeyType, Record, Version};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Record)]
struct Order {
    #[partition_key]
    user: String,
    #[id]
    order_id: u64,
    price: u32,
}

fn order(user: &str, order_id: u64, price: u32) -> Order {
    let user = user.to_owned();
    Order {
        user,
        order_id,
        price,
    }
}

/// Has no partition key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Record)]
struct Counter {
    #[id]
    name: String,
    count: u64,
}

fn counter(name: &str, count: u64) -> Counter {
    let name = name.to_owned();
    Counter { name, count }
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
struct Thing {
    #[id]
    id: Vec<u8>,
    value: u32,
}

fn is_invalid<T>(result: &Result<T, Error>) -> bool {
    matches!(result, Err(Error::Invalid(_)))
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
    #[id]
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
    let all = database.collection("all").await.unwrap();
    // The last one is over 256 KiB, so it is a large value.
    let saved = [(1, 0), (2, 1), (3, 1000), (4, 100_000)].map(|(id, size)| everything(id, size));
    for one in &saved {
        all.insert(one).await.unwrap();
    }
    assert_eq!(database.stores()[0].large_values, 1);
    let orders = database.collection::<Order>("orders").await.unwrap();
    // The same ID with two partition keys.
    let first = order("user1", 17, 1);
    let second = order("user2", 17, 2);
    orders.put(&order("user1", 17, 0)).await.unwrap();
    orders.put(&second).await.unwrap();
    orders.put(&first).await.unwrap();
    orders.put(&order("user1", 16, 3)).await.unwrap();
    assert!(orders.delete(("user1", 16)).await.unwrap());
    assert!(!orders.delete(("user1", 16)).await.unwrap());
    assert!(!orders.delete(("user2", 16)).await.unwrap());
    database.close().await;

    let database = Database::open(&folder).await.unwrap();
    assert_eq!(database.names(), ["all", "orders"]);
    let all = database.collection::<Everything>("all").await.unwrap();
    for one in &saved {
        assert!(all.get(&one.id).await.unwrap().as_ref() == Some(one));
        let (again, _) = all.get_with_version(&one.id).await.unwrap().unwrap();
        assert!(again == *one);
    }
    assert_eq!(all.get(b"none").await.unwrap(), None);
    // The large one is read when it is its turn.
    let mut list = all.list_all().unwrap();
    let mut listed = Vec::with_capacity(saved.len());
    while let Some(one) = list.next().await.unwrap() {
        listed.push(one);
    }
    listed.sort_by_key(|one| one.id);
    assert!(listed == saved);
    let orders = database.collection::<Order>("orders").await.unwrap();
    assert_eq!(orders.name(), "orders");
    // An address can be written in all of these ways.
    let user = String::from("user1");
    assert_eq!(orders.get((&user, 17)).await.unwrap(), Some(first));
    let found = orders.get((&second.user, second.order_id)).await;
    assert_eq!(found.unwrap().as_ref(), Some(&second));
    let found = orders.get(second.address()).await.unwrap();
    assert_eq!(found, Some(second));
    assert_eq!(orders.get(("user1", 16)).await.unwrap(), None);
    let missing = orders.get_with_version(("user2", 16)).await;
    assert_eq!(missing.unwrap(), None);
    database.close().await;
}

/// Every program that knows `MessagePack` can read the structs, and save others. This never changes.
#[tokio::test]
async fn the_bytes_are_message_pack() {
    let folder = folder("bytes of structs");
    let database = Database::open(&folder).await.unwrap();
    let orders = database.collection::<Order>("orders").await.unwrap();
    orders.insert(&order("user1", 17, 1000)).await.unwrap();
    database.collection::<Counter>("counters").await.unwrap();
    let things = database.collection("things").await.unwrap();
    let thing = |id: &[u8]| Thing {
        id: id.to_vec(),
        value: 1,
    };
    things.insert(&thing(b"abc")).await.unwrap();
    database.close().await;

    // Only the store shows the bytes.
    let database = staticdb_store::Database::open(&folder).await.unwrap();
    let orders = database.collection("orders").unwrap();
    // The same bytes are in a test of the Python package and in one of the command line.
    let bytes = orders.get(("user1", 17)).await.unwrap().unwrap();
    let expected = b"\x83\xA4user\xA5user1\xA8order_id\x11\xA5price\xCD\x03\xE8";
    assert_eq!(bytes[..], expected[..]);
    // Another program can use another order and longer forms.
    let counters = database.collection("counters").unwrap();
    let bytes = b"\xDE\0\x02\xD9\x05count\xCE\0\0\0\x05\xA4name\xD9\x01a";
    write(&counters, "a", bytes).await;
    // Bytes are a list of numbers, and Python knows that. It saves real bytes itself.
    let things = database.collection("things").unwrap();
    let bytes = things.get(b"abc").await.unwrap().unwrap();
    assert_eq!(bytes[..], b"\x82\xA2id\x93abc\xA5value\x01"[..]);
    write(&things, b"def", b"\x82\xA2id\xC4\x03def\xA5value\x01").await;
    database.close().await;

    let database = Database::open(&folder).await.unwrap();
    let counters = database.collection::<Counter>("counters").await.unwrap();
    assert_eq!(counters.get("a").await.unwrap(), Some(counter("a", 5)));
    let things = database.collection::<Thing>("things").await.unwrap();
    assert_eq!(things.get(b"def").await.unwrap(), Some(thing(b"def")));
    database.close().await;
}

async fn write(
    collection: &staticdb_store::Collection,
    id: impl Into<staticdb_store::Address<'_>>,
    bytes: &[u8],
) {
    let mut changes = staticdb_store::Changes::new();
    changes.set(collection, id, bytes).unwrap();
    collection.commit(changes).await.unwrap();
}

#[tokio::test]
async fn a_struct_can_change_later() {
    #[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
    struct More {
        #[id]
        name: String,
        count: i128,
        #[serde(default)]
        unit: String,
        note: Option<u8>,
    }
    #[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
    struct Less {
        #[id]
        name: String,
    }
    #[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
    struct Smaller {
        #[id]
        name: String,
        count: u8,
    }
    #[derive(Debug, Serialize, Deserialize, Record)]
    struct OtherType {
        #[id]
        name: String,
        count: String,
    }
    #[derive(Debug, Serialize, Deserialize, Record)]
    struct OtherName {
        #[id]
        name: String,
        number: u64,
    }
    fn is_misfit<T>(result: Result<T, Error>, problem: &str) -> bool {
        // It is not damage, so nobody looks for a broken disk.
        matches!(result, Err(Error::Struct(text)) if text.contains(problem))
    }

    let folder = folder("changing");
    let database = Database::open(&folder).await.unwrap();
    let first = database.collection::<Counter>("all").await.unwrap();
    for (name, count) in [("a", 200), ("b", 300), ("c", 1), ("d", 1), ("e", 1)] {
        first.insert(&counter(name, count)).await.unwrap();
    }
    let name = "a".to_owned();
    let more = database.collection::<More>("all").await.unwrap();
    let expected = More {
        name: name.clone(),
        count: 200,
        unit: String::new(),
        note: None,
    };
    assert_eq!(more.get("a").await.unwrap(), Some(expected));
    let less = database.collection::<Less>("all").await.unwrap();
    let expected = Less { name: name.clone() };
    assert_eq!(less.get("a").await.unwrap(), Some(expected));
    let smaller = database.collection::<Smaller>("all").await.unwrap();
    let expected = Smaller { name, count: 200 };
    assert_eq!(smaller.get("a").await.unwrap(), Some(expected));
    assert!(is_misfit(smaller.get("b").await, "300"));

    let other = database.collection::<OtherType>("all").await.unwrap();
    assert!(is_misfit(other.get("a").await, "expected a string"));
    assert!(is_misfit(other.get_with_version("a").await, "a string"));
    let changed = other.update("a", |_| panic!("there is nothing to change"));
    assert!(is_misfit(changed.await, "a string"));
    let other = database.collection::<OtherName>("all").await.unwrap();
    assert!(is_misfit(other.get("a").await, "missing field `number`"));

    // An update keeps what this struct has. The rest is gone.
    smaller.update("a", |one| one.count -= 1).await.unwrap();
    assert_eq!(first.get("a").await.unwrap(), Some(counter("a", 199)));
    less.update("a", |_| {}).await.unwrap();
    assert!(is_misfit(first.get("a").await, "missing field `count`"));
    database.close().await;

    // What was saved by others can be no struct at all, cut off or empty.
    let database = staticdb_store::Database::open(&folder).await.unwrap();
    let all = database.collection("all").unwrap();
    let broken = [
        ("c", &b"\x89PNG"[..]),
        ("d", b"\x82\xA4name\xA1d\xA5cou"),
        ("e", b""),
    ];
    for (name, bytes) in broken {
        write(&all, name, bytes).await;
    }
    database.close().await;
    let database = Database::open(&folder).await.unwrap();
    let first = database.collection::<Counter>("all").await.unwrap();
    for (name, _) in broken {
        assert!(is_misfit(first.get(name).await, ""), "{name}");
    }
    // The others are not harmed, also in a list.
    let mut list = first.list_all().unwrap();
    let (mut good, mut bad) = (Vec::with_capacity(1), 0);
    loop {
        match list.next().await {
            Ok(Some(one)) => good.push(one),
            Ok(None) => break,
            Err(error) => {
                assert!(is_misfit::<()>(Err(error), ""));
                bad += 1;
            }
        }
    }
    assert_eq!((good, bad), (vec![counter("b", 300)], 4));
    database.close().await;
}

#[tokio::test]
async fn what_does_not_fit_is_not_saved() {
    fn refuse<S: Serializer>(_: &u8, _: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("not today"))
    }
    #[derive(Serialize, Deserialize, Record)]
    struct Stubborn {
        #[partition_key]
        user: String,
        #[id]
        name: String,
        #[serde(serialize_with = "refuse")]
        value: u8,
    }

    let database = Database::open(folder("misfits")).await.unwrap();
    let orders = database.collection::<Order>("orders").await.unwrap();
    let stubborn = database.collection::<Stubborn>("stubborn").await.unwrap();

    orders.put(&order("user1", 17, 1)).await.unwrap();
    let version = version(&orders, ("user1", 17)).await;
    let saves = database.stores()[0].saves;
    let long = "u".repeat(65_530 - 8);
    for (user, order_id) in [
        ("", 17),
        ("user1", u64::MAX),
        ("user1", 1 << 63),
        (&long, 1),
    ] {
        let wrong = order(user, order_id, 1);
        let address = (user, order_id);
        let mut transaction = database.transaction();
        for result in [
            orders.insert(&wrong).await,
            orders.put(&wrong).await,
            orders.replace(&wrong, version).await,
            orders.get(address).await.map(drop),
            orders.get_with_version(address).await.map(drop),
            orders.update(address, |_| {}).await,
            orders.delete(address).await.map(drop),
            transaction.insert(&orders, &wrong),
            transaction.put(&orders, &wrong),
            transaction.replace(&orders, &wrong, version),
            transaction.update(&orders, address, |_| {}).await,
            transaction.delete(&orders, address),
        ] {
            match result {
                Err(Error::TooLarge(_)) => assert_eq!(user, long),
                result => assert!(is_invalid(&result) && user != long, "{result:?}"),
            }
        }
        // Nothing of all that is in it.
        transaction.commit().await.unwrap();
    }
    assert!(is_invalid(&orders.list("").map(drop)));
    let refused = Stubborn {
        user: "user1".to_owned(),
        name: "a".to_owned(),
        value: 1,
    };
    let mut transaction = database.transaction();
    for result in [
        stubborn.insert(&refused).await,
        stubborn.put(&refused).await,
        stubborn.replace(&refused, version).await,
        transaction.insert(&stubborn, &refused),
        transaction.put(&stubborn, &refused),
        transaction.replace(&stubborn, &refused, version),
    ] {
        assert!(matches!(result, Err(Error::Struct(text)) if text.contains("not today")));
    }
    assert_eq!(database.stores()[0].saves, saves);

    // Those that failed leave no check behind.
    let next = order("user1", 17, 2);
    transaction.put(&orders, &next).unwrap();
    transaction.commit().await.unwrap();
    assert_eq!(orders.get(("user1", 17)).await.unwrap(), Some(next));
    database.close().await;
}

/// Nobody can open a collection with other keys than it has.
#[tokio::test]
async fn the_struct_says_which_keys_there_are() {
    #[derive(Serialize, Deserialize, Record)]
    struct OtherName {
        #[partition_key]
        customer: String,
        #[id]
        order_id: u64,
    }
    #[derive(Serialize, Deserialize, Record)]
    struct OtherType {
        #[partition_key]
        user: String,
        #[id]
        order_id: String,
    }
    #[derive(Serialize, Deserialize, Record)]
    struct Turned {
        #[id]
        user: String,
        #[partition_key]
        order_id: u64,
    }
    #[derive(Serialize, Deserialize, Record)]
    struct NoPartitionKey {
        user: String,
        #[id]
        order_id: u64,
    }
    /// Has the same keys: how large a number can be makes no difference.
    #[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
    #[serde(rename_all = "UPPERCASE")]
    struct Same {
        #[serde(rename = "order_id")]
        #[id]
        order_id: i16,
        #[serde(default)]
        price: u8,
        #[serde(rename = "user")]
        #[partition_key]
        user: String,
    }

    let database = Database::open(folder("kinds")).await.unwrap();
    let orders = database.collection::<Order>("orders").await.unwrap();
    let photos = database.files("photos", ("user", "name")).await.unwrap();
    assert_eq!(database.names(), ["orders", "photos"]);
    let number = ("order_id", KeyType::Number);
    for result in [
        database.collection::<OtherName>("orders").await.map(drop),
        database.collection::<OtherType>("orders").await.map(drop),
        database.collection::<Turned>("orders").await.map(drop),
        database
            .collection::<NoPartitionKey>("orders")
            .await
            .map(drop),
        database.collection::<Order>("photos").await.map(drop),
        // The keys are the same, but these are no files.
        database.files("orders", ("user", number)).await.map(drop),
        database.files("photos", ("name", "user")).await.map(drop),
        database.files("photos", "name").await.map(drop),
        database.files("photos", number).await.map(drop),
        database.files("photos", ("user", number)).await.map(drop),
        // Names that nothing can have.
        database.files("new", ("name", "name")).await.map(drop),
        database.files("new", "").await.map(drop),
        database.files("", "name").await.map(drop),
        database.collection::<Order>("a\nb").await.map(drop),
    ] {
        assert!(is_invalid(&result), "{result:?}");
    }
    assert_eq!(database.names(), ["orders", "photos"]);

    // The same keys give the same collection.
    let one = order("user1", 17, 1);
    orders.insert(&one).await.unwrap();
    let again = database.collection::<Order>("orders").await.unwrap();
    assert_eq!(again.get(("user1", 17)).await.unwrap().as_ref(), Some(&one));
    let same = database.collection::<Same>("orders").await.unwrap();
    let expected = Same {
        order_id: 17,
        price: 0,
        user: "user1".to_owned(),
    };
    assert_eq!(same.get(("user1", 17)).await.unwrap(), Some(expected));

    // Both kinds are dropped in the same way.
    photos
        .put(("user1", "a"), &b"photo"[..], None)
        .await
        .unwrap();
    let version = version(&orders, ("user1", 17)).await;
    let mut all = orders.list("user1").unwrap();
    let mut all_photos = photos.list_all().unwrap();
    for name in ["orders", "photos"] {
        assert!(database.drop_collection(name).await.unwrap());
        assert!(!database.drop_collection(name).await.unwrap());
    }
    assert!(database.names().is_empty());
    assert!(is_invalid(&all.next().await));
    assert!(is_invalid(&all_photos.next().await));
    everything_fails(&database, &orders, &photos, version, |error| {
        matches!(error, Error::Invalid(_))
    })
    .await;

    // A new one with the same name can have other keys, and is empty.
    let counters = database.collection::<Counter>("orders").await.unwrap();
    assert_eq!(counters.get("user1").await.unwrap(), None);
    assert_eq!(counters.list_all().unwrap().next().await.unwrap(), None);
    assert!(is_invalid(&orders.get(("user1", 17)).await));
    database.drop_collection("orders").await.unwrap();
    let orders = database.collection::<Order>("orders").await.unwrap();
    let photos = database.files("photos", ("user", "name")).await.unwrap();
    orders.insert(&one).await.unwrap();

    let mut all = orders.list("user1").unwrap();
    database.close().await;
    let is_closed = |error: &Error| matches!(error, Error::Unavailable);
    assert!(all.next().await.is_err_and(|error| is_closed(&error)));
    everything_fails(&database, &orders, &photos, version, is_closed).await;
    for result in [
        database.collection::<Order>("orders").await.map(drop),
        database.files("photos", ("user", "name")).await.map(drop),
        database.drop_collection("orders").await.map(drop),
    ] {
        assert!(result.is_err_and(|error| is_closed(&error)));
    }
}

/// Every function that needs these collections gives such an error.
async fn everything_fails(
    database: &Database,
    orders: &Collection<Order>,
    photos: &Files,
    version: Version,
    is_right: impl Fn(&Error) -> bool,
) {
    let (one, address) = (&order("user1", 17, 1), ("user1", 17));
    let (photo, bytes) = (("user1", "a"), &b"photo"[..]);
    let mut results = vec![
        orders.insert(one).await,
        orders.put(one).await,
        orders.replace(one, version).await,
        orders.get(address).await.map(drop),
        orders.get_with_version(address).await.map(drop),
        orders.update(address, |_| {}).await,
        orders.delete(address).await.map(drop),
        orders.list("user1").map(drop),
        orders.list_all().map(drop),
        photos.insert(photo, bytes, None).await,
        photos.put(photo, bytes, None).await,
        photos.get(photo).await.map(drop),
        photos.get_stream(photo).await.map(drop),
        photos.delete(photo).await.map(drop),
        photos.list("user1").map(drop),
        photos.list_all().map(drop),
    ];
    // Some of these only fail in the end.
    for number in 0..8 {
        let mut transaction = database.transaction();
        let added = match number {
            0 => transaction.insert(orders, one),
            1 => transaction.put(orders, one),
            2 => transaction.replace(orders, one, version),
            3 => transaction.delete(orders, address),
            4 => transaction.update(orders, address, |_| {}).await,
            5 => transaction.insert_file(photos, photo, bytes, None).await,
            6 => transaction.put_file(photos, photo, bytes, None).await,
            _ => transaction.delete_file(photos, photo),
        };
        results.push(match added {
            Ok(()) => transaction.commit().await,
            error => error,
        });
    }
    for (at, result) in results.into_iter().enumerate() {
        let error = result.expect_err("it cannot work");
        assert!(is_right(&error), "{at}: {error}");
    }
}

async fn version(orders: &Collection<Order>, address: (&str, u64)) -> Version {
    let found = orders.get_with_version(address).await.unwrap();
    found.unwrap().1
}

#[tokio::test]
async fn a_struct_is_only_added_once() {
    let database = Database::open(folder("added")).await.unwrap();
    let orders = database.collection("orders").await.unwrap();
    let is_there = |result| matches!(result, Err(Error::Exists));
    orders.insert(&order("user1", 17, 1)).await.unwrap();
    assert!(is_there(orders.insert(&order("user1", 17, 2)).await));
    orders.insert(&order("user1", 18, 2)).await.unwrap();
    orders.insert(&order("user2", 17, 2)).await.unwrap();
    let first = orders.get(("user1", 17)).await.unwrap();
    assert_eq!(first, Some(order("user1", 17, 1)));
    orders.put(&order("user1", 17, 3)).await.unwrap();
    assert!(is_there(orders.insert(&order("user1", 17, 4)).await));
    assert!(orders.delete(("user1", 17)).await.unwrap());
    orders.insert(&order("user1", 17, 5)).await.unwrap();
    let last = orders.get(("user1", 17)).await.unwrap();
    assert_eq!(last, Some(order("user1", 17, 5)));
    database.close().await;
}

#[tokio::test]
async fn an_update_changes_what_is_there() {
    let database = Database::open(folder("updates")).await.unwrap();
    let orders = database.collection("orders").await.unwrap();
    let address = ("user1", 17);
    let nothing = |_: &mut Order| panic!("there is nothing to change");
    let result = orders.update(address, nothing).await;
    assert!(matches!(result, Err(Error::NotFound)), "{result:?}");
    let mut transaction = database.transaction();
    let result = transaction.update(&orders, address, nothing).await;
    assert!(matches!(result, Err(Error::NotFound)), "{result:?}");
    transaction.commit().await.unwrap();
    assert_eq!(orders.get(address).await.unwrap(), None);

    orders.insert(&order("user1", 17, 1)).await.unwrap();
    orders
        .update(address, |order| order.price += 5)
        .await
        .unwrap();
    let found = orders.get(address).await.unwrap();
    assert_eq!(found, Some(order("user1", 17, 6)));

    // It would be another order, or none that there can be.
    let saves = database.stores()[0].saves;
    let wrong: [fn(&mut Order); 4] = [
        |order| order.order_id = 18,
        |order| order.user = "user2".to_owned(),
        |order| order.user.clear(),
        |order| order.order_id = u64::MAX,
    ];
    let mut transaction = database.transaction();
    for change in wrong {
        assert!(is_invalid(&orders.update(address, change).await));
        let result = transaction.update(&orders, address, change).await;
        assert!(is_invalid(&result));
    }
    transaction.commit().await.unwrap();
    assert_eq!(database.stores()[0].saves, saves);
    assert_eq!(orders.get(address).await.unwrap(), found);
    for other in [("user1", 18), ("user2", 17)] {
        assert_eq!(orders.get(other).await.unwrap(), None);
    }

    // Somebody else is faster, so it is done again with the newer one.
    let mut runs = 0;
    let (sender, receiver) = std::sync::mpsc::channel();
    let others = orders.clone();
    let faster = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        let () = receiver.recv().unwrap();
        let saved = runtime
            .unwrap()
            .block_on(others.put(&order("user1", 17, 100)));
        saved.unwrap();
    });
    let mut faster = Some(faster);
    let change = |order: &mut Order| {
        runs += 1;
        if let Some(faster) = faster.take() {
            sender.send(()).unwrap();
            faster.join().unwrap();
        }
        order.price += 1;
    };
    orders.update(address, change).await.unwrap();
    assert_eq!(runs, 2);
    let found = orders.get(address).await.unwrap();
    assert_eq!(found, Some(order("user1", 17, 101)));
    database.close().await;
}

#[tokio::test]
async fn only_the_current_version_is_replaced() {
    let folder = folder("versions");
    let database = Database::open(&folder).await.unwrap();
    let orders = database.collection("orders").await.unwrap();
    let address = ("user1", 17);
    let price = |price| order("user1", 17, price);
    let is_changed = |result| matches!(result, Err(Error::Changed));
    orders.put(&price(1)).await.unwrap();
    let first = version(&orders, address).await;
    orders.replace(&price(2), first).await.unwrap();
    assert!(is_changed(orders.replace(&price(3), first).await));
    let second = version(&orders, address).await;
    assert_ne!(first, second);

    // One that was deleted is not there again, and a new one is another one, even if it is the same.
    assert!(orders.delete(address).await.unwrap());
    assert!(is_changed(orders.replace(&price(3), second).await));
    assert_eq!(orders.get(address).await.unwrap(), None);
    orders.put(&price(2)).await.unwrap();
    assert!(is_changed(orders.replace(&price(3), second).await));
    assert_eq!(orders.get(address).await.unwrap(), Some(price(2)));

    // A version also fits after opening again.
    let third = version(&orders, address).await;
    database.close().await;
    let database = Database::open(&folder).await.unwrap();
    let orders = database.collection::<Order>("orders").await.unwrap();
    assert!(is_changed(orders.replace(&price(3), second).await));
    orders.replace(&price(3), third).await.unwrap();
    assert_eq!(orders.get(address).await.unwrap(), Some(price(3)));
    database.close().await;
}

/// A collection saves on its own, so it can still do that while the database is being closed.
#[tokio::test(flavor = "multi_thread")]
async fn closing_loses_nothing_that_was_confirmed() {
    let folder = folder("closing");
    let database = Database::open(&folder).await.unwrap();
    let counters = database.collection("counters").await.unwrap();
    let has_begun = Arc::new(tokio::sync::Semaphore::new(0));
    let tasks = (0..8).map(|task| {
        let (counters, has_begun) = (counters.clone(), Arc::clone(&has_begun));
        tokio::spawn(async move {
            let (mut last, name) = (0, format!("task{task}"));
            while counters.put(&counter(&name, last + 1)).await.is_ok() {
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
    let counters = database.collection::<Counter>("counters").await.unwrap();
    for (task, last) in tasks.into_iter().enumerate() {
        let last = last.await.unwrap();
        let found = counters.get(&format!("task{task}")).await.unwrap();
        let count = found.map_or(0, |counter| counter.count);
        // Nobody knows about one that failed.
        assert!((last..=last + 1).contains(&count), "{count} {last}");
    }
    database.close().await;
}
