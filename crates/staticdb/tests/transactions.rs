//! Changes that are saved together, and many tasks that change the same objects, using only what programs
//! can use.

mod common;

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use common::folder;
use serde::{Deserialize, Serialize};
use staticdb::{Collection, Database, Error, Folder, Options, Record};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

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

fn is_invalid<T>(result: &Result<T, Error>) -> bool {
    matches!(result, Err(Error::Invalid(_)))
}

#[tokio::test]
async fn changes_are_saved_together_or_not_at_all() {
    let folder = folder("together");
    let mut database = Database::open(&folder).await.unwrap();
    let photo = vec![7; 300_000];
    for (round, is_saved) in [(1, true), (2, false), (3, true)] {
        let orders = database.collection::<Order>("orders").await.unwrap();
        let invoices = database.collection::<Order>("invoices").await.unwrap();
        let photos = database.files("photos", ("user", "name")).await.unwrap();
        // Without a partition key, the ID is on the same SSD as the same partition key.
        let notes = database.files("notes", "user").await.unwrap();
        invoices.put(&order("user1", 1, 10)).await.unwrap();
        invoices.put(&order("user1", 2, 10)).await.unwrap();
        orders.put(&order("user1", 1, 10)).await.unwrap();
        orders.delete(("user1", 2)).await.unwrap();
        photos
            .put(("user1", "old"), &photo[..], None)
            .await
            .unwrap();
        photos.delete(("user1", "new")).await.unwrap();
        notes.put("user1", &b"old"[..], None).await.unwrap();
        let invoice = invoices.get_with_version(("user1", 1)).await;
        let (_, version) = invoice.unwrap().unwrap();

        let mut transaction = database.transaction();
        let changes = &mut transaction;
        changes.insert(&orders, &order("user1", 2, round)).unwrap();
        changes.put(&orders, &order("user1", 3, round)).unwrap();
        changes.delete(&orders, ("user1", 1)).unwrap();
        // None there is no error.
        changes.delete(&orders, ("user1", 4)).unwrap();
        let next = order("user1", 1, round);
        changes.replace(&invoices, &next, version).unwrap();
        let update = changes.update(&invoices, ("user1", 2), |invoice| invoice.price += round);
        update.await.unwrap();
        let new = changes.insert_file(&photos, ("user1", "new"), &photo[..], None);
        new.await.unwrap();
        changes.delete_file(&photos, ("user1", "old")).unwrap();
        let note = changes.put_file(&notes, "user1", &b"new"[..], Some(3));
        note.await.unwrap();
        // Nobody can see any of it yet.
        assert_eq!(orders.get(("user1", 2)).await.unwrap(), None);
        assert!(photos.get(("user1", "new")).await.unwrap().is_none());
        assert_eq!(notes.get("user1").await.unwrap().unwrap()[..], *b"old");
        if !is_saved {
            // One of these was read already, so nothing is saved.
            invoices.put(&order("user1", 2, 10)).await.unwrap();
        }
        let result = transaction.commit().await;
        match is_saved {
            true => result.unwrap(),
            false => assert!(matches!(result, Err(Error::Changed)), "{result:?}"),
        }
        if round == 3 {
            database.close().await;
            database = Database::open(&folder).await.unwrap();
        }
        let orders = database.collection::<Order>("orders").await.unwrap();
        let invoices = database.collection::<Order>("invoices").await.unwrap();
        let photos = database.files("photos", ("user", "name")).await.unwrap();
        let notes = database.files("notes", "user").await.unwrap();
        let price = async |collection: &Collection<Order>, id| {
            let found = collection.get(("user1", id)).await.unwrap();
            found.map(|order| order.price)
        };
        let saved = |new, old| if is_saved { new } else { old };
        assert_eq!(price(&orders, 1).await, saved(None, Some(10)));
        assert_eq!(price(&orders, 2).await, saved(Some(round), None));
        // The one from the first round.
        assert_eq!(price(&orders, 3).await, saved(Some(round), Some(1)));
        assert_eq!(price(&invoices, 1).await, saved(Some(round), Some(10)));
        assert_eq!(price(&invoices, 2).await, saved(Some(10 + round), Some(10)));
        for (name, is_there) in [("new", is_saved), ("old", !is_saved)] {
            let found = photos.get(("user1", name)).await.unwrap();
            assert!(found.as_deref() == is_there.then_some(&photo[..]));
        }
        let note = notes.get("user1").await.unwrap().unwrap();
        assert_eq!(&note[..] == b"new", is_saved);
    }
    database.close().await;
}

/// The first error is about an object that is not new, or one that has changed.
#[tokio::test]
async fn a_transaction_says_what_was_in_its_way() {
    let database = Database::open(folder("in the way")).await.unwrap();
    let orders = database.collection("orders").await.unwrap();
    let photos = database.files("photos", ("user", "name")).await.unwrap();
    orders.insert(&order("user1", 1, 1)).await.unwrap();

    let mut transaction = database.transaction();
    transaction.put(&orders, &order("user1", 2, 2)).unwrap();
    transaction.insert(&orders, &order("user1", 1, 2)).unwrap();
    let result = transaction.commit().await;
    assert!(matches!(result, Err(Error::Exists)), "{result:?}");

    // Somebody else adds the file after it was looked for.
    let mut transaction = database.transaction();
    transaction.put(&orders, &order("user1", 2, 2)).unwrap();
    let (address, bytes) = (("user1", "beach.jpg"), &b"mine"[..]);
    let photo = transaction.insert_file(&photos, address, bytes, None);
    photo.await.unwrap();
    photos.insert(address, &b"first"[..], None).await.unwrap();
    let result = transaction.commit().await;
    assert!(matches!(result, Err(Error::Exists)), "{result:?}");
    assert_eq!(photos.get(address).await.unwrap().unwrap()[..], *b"first");

    let mut transaction = database.transaction();
    transaction.put(&orders, &order("user1", 2, 2)).unwrap();
    let update = transaction.update(&orders, ("user1", 1), |order| order.price = 5);
    update.await.unwrap();
    assert!(orders.delete(("user1", 1)).await.unwrap());
    let result = transaction.commit().await;
    assert!(matches!(result, Err(Error::Changed)), "{result:?}");
    assert_eq!(orders.get(("user1", 1)).await.unwrap(), None);
    assert_eq!(orders.get(("user1", 2)).await.unwrap(), None);
    database.close().await;
}

/// Gives a few bytes and then an error.
struct Broken(usize);

impl AsyncRead for Broken {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.0 == 0 {
            return Poll::Ready(Err(io::Error::other("the client is gone")));
        }
        let count = self.0.min(buffer.remaining());
        self.0 -= count;
        buffer.put_slice(&vec![1; count]);
        Poll::Ready(Ok(()))
    }
}

/// What is refused is not in the transaction. The rest can still be saved.
#[tokio::test]
async fn what_does_not_belong_together_is_refused() {
    let database = Database::open(folder("refused")).await.unwrap();
    let other = Database::open(folder("refused by the other"))
        .await
        .unwrap();
    let orders = database.collection("orders").await.unwrap();
    let photos = database.files("photos", ("user", "name")).await.unwrap();
    let notes = database.files("notes", "user").await.unwrap();
    for one in [order("user1", 1, 1), order("user2", 1, 1)] {
        orders.insert(&one).await.unwrap();
    }

    let version = async |address| {
        let found = orders.get_with_version(address).await.unwrap();
        found.unwrap().1
    };
    let bytes = &b"bytes"[..];
    let mut transaction = database.transaction();
    transaction.put(&orders, &order("user1", 1, 2)).unwrap();
    let photo = transaction.put_file(&photos, ("user1", "a"), bytes, None);
    photo.await.unwrap();
    // Another partition key, or an ID that would be one.
    let two = order("user2", 1, 5);
    for result in [
        transaction.insert(&orders, &two),
        transaction.put(&orders, &two),
        transaction.replace(&orders, &two, version(two.address()).await),
        transaction.delete(&orders, two.address()),
        transaction.update(&orders, two.address(), |_| {}).await,
        transaction
            .insert_file(&photos, ("user2", "a"), bytes, None)
            .await,
        transaction
            .put_file(&photos, ("user2", "a"), bytes, None)
            .await,
        transaction.delete_file(&photos, ("user2", "a")),
        transaction.put_file(&notes, "user2", bytes, None).await,
    ] {
        assert!(is_invalid(&result), "{result:?}");
    }
    // The same object again. One of the two changes would get lost.
    let one = order("user1", 1, 5);
    for result in [
        transaction.put(&orders, &one),
        transaction.delete(&orders, one.address()),
        transaction.update(&orders, one.address(), |_| {}).await,
        transaction.replace(&orders, &one, version(one.address()).await),
        transaction
            .put_file(&photos, ("user1", "a"), bytes, None)
            .await,
        transaction.delete_file(&photos, ("user1", "a")),
    ] {
        assert!(is_invalid(&result), "{result:?}");
    }
    // Files that do not arrive.
    for count in [10, 1_000_000] {
        let input = Broken(count);
        let result = transaction.insert_file(&photos, ("user1", "b"), input, None);
        assert!(matches!(result.await, Err(Error::Input(_))));
        let input = tokio::io::repeat(1).take(count as u64);
        let size = Some(count as u64 + 1);
        let result = transaction.put_file(&photos, ("user1", "b"), input, size);
        assert!(is_invalid(&result.await));
    }
    transaction.commit().await.unwrap();
    let found = orders.get(("user1", 1)).await.unwrap();
    assert_eq!(found, Some(order("user1", 1, 2)));
    let found = orders.get(("user2", 1)).await.unwrap();
    assert_eq!(found, Some(order("user2", 1, 1)));
    assert!(photos.get(("user1", "a")).await.unwrap().is_some());
    assert!(photos.get(("user1", "b")).await.unwrap().is_none());

    // Only the commit knows the database.
    let strangers = other.collection::<Order>("orders").await.unwrap();
    for is_mixed in [false, true] {
        let mut transaction = database.transaction();
        if is_mixed {
            transaction.put(&orders, &order("user1", 9, 9)).unwrap();
        }
        transaction.put(&strangers, &order("user1", 8, 8)).unwrap();
        assert!(is_invalid(&transaction.commit().await));
    }
    assert_eq!(orders.get(("user1", 9)).await.unwrap(), None);
    assert_eq!(strangers.get(("user1", 8)).await.unwrap(), None);
    other.close().await;
    database.close().await;
}

/// If a change does not fit any more, its check is not in the transaction either. So it does not matter
/// what others do with its object.
#[tokio::test]
async fn a_change_that_does_not_fit_leaves_no_check_behind() {
    let database = Database::open(folder("does not fit")).await.unwrap();
    let orders = database.collection("orders").await.unwrap();
    let photos = database.files("photos", ("user", "name")).await.unwrap();
    for order_id in 1..=3 {
        orders.insert(&order("user1", order_id, 1)).await.unwrap();
    }
    let found = orders.get_with_version(("user1", 2)).await.unwrap();
    let (_, version) = found.unwrap();

    let mut transaction = database.transaction();
    let bytes = vec![1; 200_000];
    let (mut size, mut count) = (bytes.len(), 0);
    while size > 0 {
        let name = count.to_string();
        let (address, photo) = (("user1", &*name), &bytes[..size]);
        let photo = transaction.put_file(&photos, address, photo, Some(size as u64));
        match photo.await {
            Ok(()) => count += 1,
            Err(Error::TooLarge(_)) => size /= 2,
            Err(error) => panic!("{error}"),
        }
    }
    let new = ("user1", "beach.jpg");
    for result in [
        transaction.insert(&orders, &order("user1", 1, 5)),
        transaction.replace(&orders, &order("user1", 2, 5), version),
        transaction
            .update(&orders, ("user1", 3), |order| order.price = 5)
            .await,
        transaction
            .insert_file(&photos, new, &b"mine"[..], None)
            .await,
    ] {
        assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
    }
    for order_id in 2..=3 {
        orders.put(&order("user1", order_id, 2)).await.unwrap();
    }
    photos.insert(new, &b"first"[..], None).await.unwrap();
    transaction.commit().await.unwrap();

    for (order_id, price) in [(1, 1), (2, 2), (3, 2)] {
        let found = orders.get(("user1", order_id)).await.unwrap();
        assert_eq!(found, Some(order("user1", order_id, price)));
    }
    assert_eq!(photos.get(new).await.unwrap().unwrap()[..], *b"first");
    let mut all = photos.list("user1").unwrap();
    let mut saved = 0;
    while all.next().await.unwrap().is_some() {
        saved += 1;
    }
    assert_eq!(saved, count + 1);
    database.close().await;
}

/// Without a commit, nothing is saved, and files that were written already are gone again.
#[tokio::test]
async fn a_transaction_that_is_dropped_saves_nothing() {
    let database = Database::open(folder("dropped")).await.unwrap();
    let orders = database.collection("orders").await.unwrap();
    let photos = database.files("photos", ("user", "name")).await.unwrap();
    orders.insert(&order("user1", 1, 1)).await.unwrap();
    let before = database.stores().remove(0);
    let mut transaction = database.transaction();
    transaction.insert(&orders, &order("user1", 2, 1)).unwrap();
    let update = transaction.update(&orders, ("user1", 1), |order| order.price = 5);
    update.await.unwrap();
    let video = tokio::io::repeat(1).take(20 << 20);
    let video = transaction.insert_file(&photos, ("user1", "video"), video, None);
    video.await.unwrap();
    assert!(database.stores()[0].used > before.used + (20 << 20));
    drop(transaction);
    let after = database.stores().remove(0);
    assert!(after.used < before.used + (2 << 20));
    assert_eq!(after.saves, before.saves);
    let found = orders.get(("user1", 1)).await.unwrap();
    assert_eq!(found, Some(order("user1", 1, 1)));
    assert_eq!(orders.get(("user1", 2)).await.unwrap(), None);
    assert!(photos.get(("user1", "video")).await.unwrap().is_none());
    database.close().await;
}

/// A database with two folders, and a partition key for each of them.
async fn two_folders(name: &str) -> (Arc<Database>, [String; 2]) {
    let folders = [1, 2].map(|number| Folder::new(folder(&format!("{name} {number}"))));
    let database = Database::open_with(folders, Options::default());
    let database = database.await.unwrap();
    let probes = database.files("probes", "user").await.unwrap();
    let mut users = [None, None];
    for number in 0.. {
        let user = format!("user{number}");
        let before = database.stores()[0].saves;
        probes.put(&user, &b"probe"[..], None).await.unwrap();
        let is_first = database.stores()[0].saves > before;
        users[usize::from(!is_first)].get_or_insert(user);
        if let [Some(first), Some(second)] = &users {
            let users = [first.clone(), second.clone()];
            assert!(database.drop_collection("probes").await.unwrap());
            return (Arc::new(database), users);
        }
    }
    unreachable!()
}

/// Cheap numbers that look random.
struct Random(u64);

impl Random {
    fn below(&mut self, end: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mixed = (self.0 ^ (self.0 >> 31)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        (mixed ^ (mixed >> 29)) % end
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Record)]
struct Counter {
    #[partition_key]
    user: String,
    #[id]
    number: u64,
    /// Is another one each time that the counter is added.
    life: u64,
    left: u64,
    right: u64,
}

/// How often each side of each life of a counter was raised. The left one is `true`.
type Raised = HashMap<(String, u64, bool), u64>;
/// How often each counter was added, less how often it was deleted.
type Balance = HashMap<String, i64>;

/// Many tasks add, change and delete the same few objects. Every change that was confirmed is there in the end, and
/// is there once: of those counters that stay all the time, and of those that are deleted and added again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_change_gets_lost() {
    const TASKS: u64 = 24;
    const EACH: u64 = 80;
    let (database, users) = two_folders("many tasks").await;
    let counters = database.collection("counters").await.unwrap();
    let counter = |user: &str, number, life| Counter {
        user: user.to_owned(),
        number,
        life,
        left: 0,
        right: 0,
    };
    for user in &users {
        counters.insert(&counter(user, 0, 0)).await.unwrap();
    }
    let tasks = (0..TASKS).map(|task| {
        let (counters, users) = (counters.clone(), users.clone());
        tokio::spawn(async move {
            let mut random = Random(task);
            let mut raised = Raised::new();
            let mut balance = Balance::new();
            let mut runs = 0;
            for round in 0..EACH {
                let user = &users[random.below(2) as usize];
                // Number 0 is never deleted.
                let number = random.below(2);
                let is_left = task % 2 == 0;
                match random.below(6) {
                    0 if number > 0 => {
                        let was_there = counters.delete((user, number)).await.unwrap();
                        *balance.entry(user.clone()).or_default() -= i64::from(was_there);
                    }
                    1 | 2 if number > 0 => {
                        let life = 1 + task * EACH + round;
                        match counters.insert(&counter(user, number, life)).await {
                            Ok(()) => *balance.entry(user.clone()).or_default() += 1,
                            Err(Error::Exists) => {}
                            Err(error) => panic!("{error}"),
                        }
                    }
                    // Both sides are raised in their own way.
                    3 => loop {
                        let found = counters.get_with_version((user, number)).await;
                        let Some((mut counter, version)) = found.unwrap() else {
                            break;
                        };
                        let side = if is_left {
                            &mut counter.left
                        } else {
                            &mut counter.right
                        };
                        *side += 1;
                        runs += 1;
                        match counters.replace(&counter, version).await {
                            Ok(()) => {
                                let key = (user.clone(), counter.life, is_left);
                                *raised.entry(key).or_default() += 1;
                                break;
                            }
                            Err(Error::Changed) => {}
                            Err(error) => panic!("{error}"),
                        }
                    },
                    _ => {
                        let mut life = 0;
                        let result = counters.update((user, number), |counter: &mut Counter| {
                            let side = if is_left {
                                &mut counter.left
                            } else {
                                &mut counter.right
                            };
                            *side += 1;
                            runs += 1;
                            life = counter.life;
                        });
                        match result.await {
                            Ok(()) => {
                                *raised.entry((user.clone(), life, is_left)).or_default() += 1
                            }
                            Err(Error::NotFound) => assert_eq!(number, 1),
                            Err(error) => panic!("{error}"),
                        }
                    }
                }
            }
            (raised, balance, runs)
        })
    });
    let (mut raised, mut balance) = (Raised::new(), Balance::new());
    let mut runs = 0;
    for task in tasks.collect::<Vec<_>>() {
        let (own_raised, own_balance, own_runs) = task.await.unwrap();
        for (key, count) in own_raised {
            *raised.entry(key).or_default() += count;
        }
        for (key, count) in own_balance {
            *balance.entry(key).or_default() += count;
        }
        runs += own_runs;
    }
    // They really did get in each other's way.
    let saved: u64 = raised.values().sum();
    assert!(runs > saved + 100, "{runs} {saved}");
    for user in &users {
        let mut there = 0;
        for number in 0..2 {
            let Some(counter) = counters.get((user, number)).await.unwrap() else {
                assert_eq!(number, 1);
                continue;
            };
            there += i64::from(number == 1);
            let side = |is_left| raised.get(&(user.clone(), counter.life, is_left)).copied();
            assert_eq!(counter.left, side(true).unwrap_or(0), "{counter:?}");
            assert_eq!(counter.right, side(false).unwrap_or(0), "{counter:?}");
        }
        // Added once for each time that it was deleted, and once more if it is there.
        assert_eq!(balance.get(user).copied().unwrap_or(0), there);
    }
    Arc::into_inner(database).unwrap().close().await;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Record)]
struct Account {
    #[id]
    user: String,
    payments: u64,
    balance: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Record)]
struct Payment {
    #[partition_key]
    user: String,
    #[id]
    number: u64,
    amount: i64,
}

/// Adds a payment. If the account has changed since it was read, there can be one with this number.
async fn pay(
    database: &Database,
    accounts: &Collection<Account>,
    payments: &Collection<Payment>,
    user: &str,
    amount: i64,
) -> Result<i64, Error> {
    let found = accounts.get_with_version(user).await?;
    let (mut account, version) = found.expect("nobody deletes it");
    let (user, number) = (user.to_owned(), account.payments);
    account.payments += 1;
    account.balance += amount;
    let payment = Payment {
        user,
        number,
        amount,
    };
    let mut transaction = database.transaction();
    transaction.insert(payments, &payment)?;
    transaction.replace(accounts, &account, version)?;
    transaction.commit().await?;
    Ok(amount)
}

/// Takes the last payment back, if there is one.
async fn take_back(
    database: &Database,
    accounts: &Collection<Account>,
    payments: &Collection<Payment>,
    user: &str,
) -> Result<i64, Error> {
    let account = accounts.get(user).await?.expect("nobody deletes it");
    let Some(last) = account.payments.checked_sub(1) else {
        return Ok(0);
    };
    let payment = payments.get((user, last)).await?;
    let amount = payment.ok_or(Error::Changed)?.amount;
    let mut transaction = database.transaction();
    transaction.delete(payments, (user, last))?;
    let mut is_last = false;
    let change = |account: &mut Account| {
        is_last = account.payments == last + 1;
        account.payments = last;
        account.balance -= amount;
    };
    transaction.update(accounts, user, change).await?;
    if !is_last {
        return Err(Error::Changed);
    }
    transaction.commit().await?;
    Ok(-amount)
}

/// Each transaction changes an account and adds or deletes its last payment. So the balance is always the sum of the
/// payments, and they have no gaps.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transactions_are_tried_again() {
    const TASKS: u64 = 16;
    const EACH: u64 = 30;
    let (database, users) = two_folders("transactions").await;
    let accounts = database.collection("accounts").await.unwrap();
    let payments = database.collection("payments").await.unwrap();
    for user in &users {
        let user = user.clone();
        let account = Account {
            user,
            payments: 0,
            balance: 0,
        };
        accounts.insert(&account).await.unwrap();
    }
    let tasks = (0..TASKS).map(|task| {
        let database = Arc::clone(&database);
        let (accounts, payments, users) = (accounts.clone(), payments.clone(), users.clone());
        tokio::spawn(async move {
            let mut random = Random(task + 1000);
            let (mut sums, mut changed, mut there) = ([0; 2], 0, 0);
            for _ in 0..EACH {
                let at = random.below(2) as usize;
                let amount = random.below(1000) as i64;
                for tries in 0.. {
                    // If a change got lost, the two do not fit together, and it would never end.
                    assert!(
                        tries < 10_000,
                        "an account and its payments do not fit together"
                    );
                    let user = &users[at];
                    let result = match amount % 3 {
                        0 => take_back(&database, &accounts, &payments, user).await,
                        _ => pay(&database, &accounts, &payments, user, amount).await,
                    };
                    match result {
                        Ok(more) => {
                            sums[at] += more;
                            break;
                        }
                        Err(Error::Changed) => changed += 1,
                        Err(Error::Exists) => there += 1,
                        Err(error) => panic!("{error}"),
                    }
                }
            }
            (sums, changed, there)
        })
    });
    let (mut sums, mut changed, mut there) = ([0; 2], 0, 0);
    for task in tasks.collect::<Vec<_>>() {
        let (own, own_changed, own_there) = task.await.unwrap();
        sums = [sums[0] + own[0], sums[1] + own[1]];
        changed += own_changed;
        there += own_there;
    }
    // Both of them happen.
    assert!(changed > 10 && there > 10, "{changed} {there}");
    for (user, sum) in users.iter().zip(sums) {
        let account = accounts.get(user).await.unwrap().unwrap();
        assert_eq!(account.balance, sum);
        let mut all = payments.list(user).unwrap();
        let (mut number, mut balance) = (0, 0);
        while let Some(payment) = all.next().await.unwrap() {
            assert_eq!(payment.number, number);
            number += 1;
            balance += payment.amount;
        }
        assert_eq!((number, balance), (account.payments, sum));
    }
    Arc::into_inner(database).unwrap().close().await;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Record)]
struct Job {
    #[partition_key]
    user: String,
    #[id]
    number: u64,
    task: u64,
}

/// Every job is taken by one task only, together with something in another collection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_one_task_adds_an_object() {
    const JOBS: u64 = 30;
    let (database, users) = two_folders("jobs").await;
    let jobs = database.collection("jobs").await.unwrap();
    let last = database.collection("last").await.unwrap();
    let tasks = (0..16).map(|task| {
        let database = Arc::clone(&database);
        let (jobs, last, users) = (jobs.clone(), last.clone(), users.clone());
        tokio::spawn(async move {
            let mut taken = Vec::with_capacity(JOBS as usize);
            for number in 0..JOBS {
                let user = users[(number % 2) as usize].clone();
                let job = Job { user, number, task };
                let mut transaction = database.transaction();
                transaction.insert(&jobs, &job).unwrap();
                transaction.put(&last, &job).unwrap();
                match transaction.commit().await {
                    Ok(()) => taken.push(job),
                    Err(Error::Exists) => {}
                    Err(error) => panic!("{error}"),
                }
            }
            taken
        })
    });
    let mut taken = Vec::with_capacity(JOBS as usize);
    for task in tasks.collect::<Vec<_>>() {
        taken.extend(task.await.unwrap());
    }
    assert_eq!(taken.len() as u64, JOBS);
    for job in taken {
        for collection in [&jobs, &last] {
            let found = collection.get(job.address()).await.unwrap();
            assert_eq!(found.as_ref(), Some(&job));
        }
    }
    Arc::into_inner(database).unwrap().close().await;
}
