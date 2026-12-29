//! Every type that a key can have, and lists, using only what programs can use.

mod common;

use std::collections::{BTreeMap, HashSet};
use std::fmt::Debug;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::folder;
use serde::{Deserialize, Serialize};
use staticdb::{AsKey, Collection, Database, Error, List, Record};

/// The rest of a list.
async fn all<T: Record>(list: Result<List<T>, Error>) -> Vec<T> {
    let (mut list, mut all) = (list.unwrap(), Vec::new());
    while let Some(one) = list.next().await.unwrap() {
        all.push(one);
    }
    all
}

fn is_invalid<T>(result: &Result<T, Error>) -> bool {
    matches!(result, Err(Error::Invalid(_)))
}

/// What is the same for all types of keys. These are sorted.
async fn check<K, Alone, Both>(
    name: &str,
    keys: &[K],
    alone: impl AsyncFn(&Database) -> Collection<Alone>,
    both: impl AsyncFn(&Database) -> Collection<Both>,
    new_alone: impl Fn(&K) -> Alone,
    new_both: impl Fn(&K, &K) -> Both,
    list: impl Fn(&Collection<Both>, &K) -> Result<List<Both>, Error>,
) where
    K: AsKey + Debug,
    Alone: Record + PartialEq + Debug,
    Both: Record + PartialEq + Debug,
{
    let folder = folder(name);
    let mut database = Database::open(&folder).await.unwrap();
    for round in 0..2 {
        let (alone, both) = (alone(&database).await, both(&database).await);
        for key in keys {
            let one = new_alone(key);
            if round == 0 {
                alone.insert(&one).await.unwrap();
            }
            let found = alone.get(one.address()).await.unwrap();
            assert_eq!(found, Some(one));
            // From the last to the first, so the order in the list is not the one of saving.
            for id in keys.iter().rev() {
                let one = new_both(key, id);
                if round == 0 {
                    both.insert(&one).await.unwrap();
                }
                let found = both.get(one.address()).await.unwrap();
                assert_eq!(found, Some(one));
            }
        }
        for key in keys {
            let expected: Vec<_> = keys.iter().map(|id| new_both(key, id)).collect();
            assert_eq!(all(list(&both, key)).await, expected);
        }
        assert_eq!(all(alone.list_all()).await.len(), keys.len());
        assert_eq!(all(both.list_all()).await.len(), keys.len() * keys.len());
        database.close().await;
        database = Database::open(&folder).await.unwrap();
    }
    let both = both(&database).await;
    for id in keys {
        let gone = new_both(&keys[0], id);
        assert!(both.delete(gone.address()).await.unwrap());
        assert_eq!(both.get(gone.address()).await.unwrap(), None);
    }
    assert_eq!(all(list(&both, &keys[0])).await, []);
    database.close().await;
}

macro_rules! every_type {
    ($($test:ident: $type:ty = $keys:expr;)*) => {$(
        #[tokio::test]
        async fn $test() {
            #[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
            struct Alone {
                #[id]
                r#type: $type,
            }
            #[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
            struct Both {
                #[id]
                id: $type,
                #[partition_key]
                r#type: $type,
            }
            let keys: Vec<$type> = $keys.into();
            check(
                stringify!($test),
                &keys,
                async |database| database.collection("alone").await.unwrap(),
                async |database| database.collection("both").await.unwrap(),
                |key| Alone { r#type: key.clone() },
                |key, id| Both { r#type: key.clone(), id: id.clone() },
                |both: &Collection<Both>, key| both.list(AsKey::as_key(key)),
            )
            .await;
        }
    )*};
}

every_type! {
    text: String = ["\0", "10", "9", "A", "a", "a\0", "aa", "ä", "😀"].map(String::from);
    bytes: Vec<u8> = [&b"\0"[..], b"\0\0", b"\x01", b"a", b"\x80", b"\xFF\0", b"\xFF\xFF"].map(Vec::from);
    arrays: [u8; 3] = [[0; 3], [0, 0, 1], [0, 1, 0], [1, 0, 0], [0x80, 0, 0], [0xFF; 3]];
    i8_numbers: i8 = [i8::MIN, -1, 0, 1, 9, 10, i8::MAX];
    i16_numbers: i16 = [i16::MIN, -256, -1, 0, 1, 256, i16::MAX];
    i32_numbers: i32 = [i32::MIN, -65_536, -1, 0, 1, 65_536, i32::MAX];
    i64_numbers: i64 = [i64::MIN, i64::MIN + 1, -(1 << 32), -1, 0, 1, 1 << 32, i64::MAX];
    u8_numbers: u8 = [0, 1, 9, 10, 127, 128, u8::MAX];
    u16_numbers: u16 = [0, 1, 255, 256, u16::MAX];
    u32_numbers: u32 = [0, 1, 255, 256, 1 << 31, u32::MAX];
    u64_numbers: u64 = [0, 1, 255, 256, 1 << 32, (1 << 63) - 1];
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Record)]
struct Reading {
    #[partition_key]
    sensor: u64,
    #[id]
    time: i64,
    value: String,
}

fn reading(sensor: u64, time: i64, value: &str) -> Reading {
    let value = value.to_owned();
    Reading {
        sensor,
        time,
        value,
    }
}

/// Numbers are saved in the same way, however large their type is. The largest ones do not fit.
#[tokio::test]
async fn numbers_can_be_too_large() {
    #[derive(Debug, PartialEq, Serialize, Deserialize, Record)]
    struct Small {
        #[partition_key]
        sensor: u8,
        #[id]
        time: i8,
    }

    let database = Database::open(folder("too large")).await.unwrap();
    let readings = database.collection::<Reading>("readings").await.unwrap();
    for sensor in [1 << 63, u64::MAX] {
        assert!(is_invalid(&readings.insert(&reading(sensor, 1, "")).await));
        assert!(is_invalid(&readings.get((sensor, 1)).await));
        assert!(is_invalid(&readings.list(sensor).map(drop)));
    }
    assert_eq!(all(readings.list_all()).await, []);

    // An object that does not fit the struct gives one error, and the list goes on after it.
    for time in [-300, -5, 4, 200, 201] {
        readings.insert(&reading(7, time, "")).await.unwrap();
    }
    readings.insert(&reading(1 << 40, 5, "")).await.unwrap();
    let small = database.collection::<Small>("readings").await.unwrap();
    let sensor = 7;
    let found = small.get((sensor, -5)).await.unwrap();
    assert_eq!(found, Some(Small { sensor, time: -5 }));
    let (mut list, mut found) = (small.list(sensor).unwrap(), Vec::with_capacity(5));
    loop {
        match list.next().await {
            Ok(Some(one)) => found.push(Some(one.time)),
            Ok(None) => break,
            Err(Error::Struct(_)) => found.push(None),
            Err(error) => panic!("{error}"),
        }
    }
    assert_eq!(found, [None, Some(-5), Some(4), None, None]);
    // The end stays the end.
    assert_eq!(list.next().await.unwrap(), None);
    database.close().await;
}

/// What is there all the time comes exactly once, whatever others do. There is more than fits in one part,
/// and some objects are large.
#[tokio::test(flavor = "multi_thread")]
async fn lists_go_on_while_others_save() {
    const COUNT: i64 = 3000;
    let database = Database::open(folder("busy lists")).await.unwrap();
    let readings = database.collection::<Reading>("readings").await.unwrap();
    let value = |time: i64| match time % 1000 {
        500 => "large".repeat(60_000),
        _ => format!("value {time}"),
    };
    // Every second one stays as it is.
    for sensor in [1, 2] {
        for from in (0..COUNT).step_by(500) {
            let mut transaction = database.transaction();
            for time in from..from + 500 {
                let one = reading(sensor, time, &value(time));
                transaction.insert(&readings, &one).unwrap();
            }
            transaction.commit().await.unwrap();
        }
    }
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let changes = Arc::new(AtomicUsize::new(0));
    let others = (0..4).map(|task| {
        let (readings, stopped) = (readings.clone(), stopped.clone());
        let changes = Arc::clone(&changes);
        tokio::spawn(async move {
            for round in 0.. {
                if *stopped.borrow() {
                    break;
                }
                let (sensor, time) = (1 + round % 2, (round as i64 * 74 + task * 20) % COUNT + 1);
                let time = time | 1;
                match round % 3 {
                    0 => drop(readings.delete((sensor, time)).await.unwrap()),
                    1 => readings.put(&reading(sensor, time, "new")).await.unwrap(),
                    _ => match readings
                        .update((sensor, time), |one| one.value.push('!'))
                        .await
                    {
                        Ok(()) | Err(Error::NotFound) => {}
                        Err(error) => panic!("{error}"),
                    },
                }
                changes.fetch_add(1, Ordering::Relaxed);
            }
        })
    });
    let others: Vec<_> = others.collect();
    let stay = |all: &[Reading], sensor| {
        let mut found = BTreeMap::new();
        for one in all
            .iter()
            .filter(|one| one.sensor == sensor && one.time % 2 == 0)
        {
            assert!(found.insert(one.time, &one.value).is_none(), "{}", one.time);
        }
        let expected: Vec<_> = (0..COUNT)
            .step_by(2)
            .map(|time| (time, value(time)))
            .collect();
        assert!(
            found
                .into_iter()
                .eq(expected.iter().map(|(time, value)| (*time, value)))
        );
    };
    let mut lists = 0;
    while lists < 10 || changes.load(Ordering::Relaxed) < 200 {
        lists += 1;
        for sensor in [1, 2] {
            let all = all(readings.list(sensor)).await;
            assert!(all.is_sorted_by(|a, b| a.time < b.time));
            stay(&all, sensor);
            assert!(all.iter().all(|one| one.sensor == sensor));
        }
        // A task can have a list too.
        let all = tokio::spawn(all(readings.list_all())).await.unwrap();
        stay(&all, 1);
        stay(&all, 2);
        let addresses: HashSet<_> = all.iter().map(Record::address).collect();
        assert_eq!(addresses.len(), all.len());
    }
    stop.send(true).unwrap();
    for task in others {
        task.await.unwrap();
    }
    database.close().await;
}
