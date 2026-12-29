//! Measures the database on a real disk. It takes about a minute and 4 GB.
//!
//! ```text
//! cargo run --release --example speed -- [cache=<MiB>] <new folder> [<another one> ...]
//! ```
//!
//! The folders decide which disks are measured. They must not exist yet, and are deleted
//! at the end. The operating system keeps recently used data in memory, so most of the
//! reads here do not reach the disk itself. `cache` is how much memory each folder can take for
//! saved objects.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use staticdb::{Changes, Database, Error, Files, Folder, Keys, Options, Record};
use tokio::io::AsyncReadExt;

const RUN: Duration = Duration::from_secs(2);
/// How many objects are read back at random.
const FILLED: u64 = 5_000_000;
/// One of this many objects is read much more often than the others.
const OFTEN: u64 = 100;

/// Changes that are saved together. A single object has a partition key of its own. If there are more,
/// all of them have the same one, because they could not be in one commit otherwise.
fn objects(collections: &[Files; 2], from: u64, count: u64) -> Result<Changes, Error> {
    let [plain, grouped] = collections;
    let mut changes = Changes::new();
    if count == 1 {
        changes.set(plain, &key(from), [7; 100])?;
        return Ok(changes);
    }
    let group = (from / count).to_le_bytes();
    for number in from..from + count {
        changes.set(grouped, (&group, &key(number)), [7; 100])?;
    }
    Ok(changes)
}

/// About as large as the other objects.
#[derive(Serialize, Deserialize, Record)]
struct Order {
    #[key]
    id: String,
    text: String,
    price: u32,
}

/// Always 20 bytes.
fn key(number: u64) -> String {
    format!("key{number:017}")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut folders: Vec<_> = std::env::args().skip(1).collect();
    let mut options = Options::default();
    if let Some(size) = folders
        .first()
        .and_then(|first| first.strip_prefix("cache="))
    {
        options.cache_memory = size.parse::<usize>()? << 20;
        folders.remove(0);
    }
    if folders.is_empty() {
        return Err("which new folder?".into());
    }
    if folders.iter().any(|folder| Path::new(folder).exists()) {
        return Err("a folder already exists".into());
    }
    let result = measure(&folders, options).await;
    for folder in &folders {
        std::fs::remove_dir_all(folder)?;
    }
    Ok(result?)
}

async fn measure(folders: &[String], options: Options) -> Result<(), Error> {
    let open = || Database::open_with(folders.iter().map(Folder::new), options.clone());
    let start = Instant::now();
    let database = Arc::new(open().await?);
    println!("a new database: {:.0} ms", millis(start.elapsed()));
    let start = Instant::now();
    let collections = [
        database.create_files("plain", Keys::Plain).await?,
        database
            .create_files("grouped", Keys::WithPartition)
            .await?,
    ];
    println!(
        "a new collection: {:.1} ms\n",
        millis(start.elapsed()) / 2.0
    );
    println!("objects of 100 bytes with keys of 20 bytes\n");
    println!("callers  objects per commit  commits/s  objects/s  average wait");
    // Each commit takes the next free numbers. The ones up to FILLED come later.
    let next = Arc::new(AtomicU64::new(FILLED));
    for (callers, size) in [(1, 1), (16, 1), (256, 1), (4096, 1), (1, 1000), (16, 1000)] {
        let start = Instant::now();
        let commits = run(callers, || {
            let (database, next) = (Arc::clone(&database), Arc::clone(&next));
            let collections = collections.clone();
            async move {
                let mut commits = 0;
                while start.elapsed() < RUN {
                    let from = next.fetch_add(size, Ordering::Relaxed);
                    database.commit(objects(&collections, from, size)?).await?;
                    commits += 1;
                }
                Ok(commits)
            }
        });
        report(callers, size, commits.await?, start.elapsed());
    }

    let start = Instant::now();
    let next = Arc::new(AtomicU64::new(0));
    let filled = run(16, || {
        let (database, next) = (Arc::clone(&database), Arc::clone(&next));
        let collections = collections.clone();
        async move {
            let mut count = 0;
            loop {
                let from = next.fetch_add(1000, Ordering::Relaxed);
                if from >= FILLED {
                    return Ok(count);
                }
                database.commit(objects(&collections, from, 1000)?).await?;
                count += 1000;
            }
        }
    });
    let rate = per_second(filled.await?, start.elapsed());
    println!("\n{FILLED} objects written without a break: {rate:.0}/s");

    println!("\ncallers  reads/s of random objects  of missing keys  9 of 10 from the same 1%");
    for callers in [1, 16, 256, 4096] {
        let mut rates = [0.0; 3];
        for (rate, (first, often)) in
            rates
                .iter_mut()
                .zip([(0, false), (1 << 40, false), (0, true)])
        {
            let start = Instant::now();
            let seed = AtomicU64::new(0);
            let reads = run(callers, || {
                let grouped = collections[1].clone();
                let mut random = seed.fetch_add(1 << 32, Ordering::Relaxed);
                async move {
                    let mut reads = 0;
                    while start.elapsed() < RUN {
                        random = random.wrapping_add(1);
                        let mut number = random.wrapping_mul(0x9E37_79B9_7F4A_7C15) % FILLED;
                        if often && random % 10 != 0 {
                            number -= number % OFTEN;
                        }
                        let group = (number / 1000).to_le_bytes();
                        let object = grouped.get((&group, &key(first + number))).await?;
                        assert_eq!(object.is_some(), first == 0);
                        reads += 1;
                    }
                    Ok(reads)
                }
            });
            *rate = per_second(reads.await?, start.elapsed());
        }
        println!(
            "{callers:>7}  {:>25.0}  {:>15.0}  {:>24.0}",
            rates[0], rates[1], rates[2]
        );
    }

    measure_structs(&database).await?;
    measure_large_values(&database, &collections[0]).await?;

    Arc::into_inner(database)
        .expect("every task has finished")
        .close()
        .await;
    let start = Instant::now();
    let database = open().await?;
    println!(
        "\nopening again: {} commits read back in {:.2} s",
        database.recovery().commits,
        start.elapsed().as_secs_f64()
    );
    database.close().await;
    Ok(())
}

/// The same as with bytes, so the difference is what the structs cost.
async fn measure_structs(database: &Database) -> Result<(), Error> {
    let orders = database.create_collection::<Order>("orders").await?;
    let mut rates = [0.0; 2];
    for (rate, is_put) in rates.iter_mut().zip([true, false]) {
        let start = Instant::now();
        let next = Arc::new(AtomicU64::new(0));
        let count = run(256, || {
            let (orders, next) = (orders.clone(), Arc::clone(&next));
            async move {
                let mut count = 0;
                while start.elapsed() < RUN {
                    let number = next.fetch_add(1, Ordering::Relaxed);
                    if is_put {
                        let (id, text) = (key(number), "text".repeat(15));
                        orders.put(&Order { id, text, price: 7 }).await?;
                    } else {
                        orders.get(&key(number % 10_000)).await?;
                    }
                    count += 1;
                }
                Ok(count)
            }
        });
        *rate = per_second(count.await?, start.elapsed());
    }
    let [puts, gets] = rates;
    println!("\nstructs, 256 callers: {puts:.0} saved/s one by one, {gets:.0} read/s");
    Ok(())
}

/// Uploads and downloads values that have slots of their own.
async fn measure_large_values(database: &Arc<Database>, plain: &Files) -> Result<(), Error> {
    println!("\ncallers  size of each value  uploads/s  downloads/s");
    for (callers, size, each) in [(1, 1 << 30, 1), (1, 300_000, 200), (16, 300_000, 100)] {
        let mut rates = [0.0; 2];
        for (rate, is_upload) in rates.iter_mut().zip([true, false]) {
            let start = Instant::now();
            let number = AtomicU64::new(0);
            let count = run(callers, || {
                let (database, plain) = (Arc::clone(database), plain.clone());
                let caller = number.fetch_add(1, Ordering::Relaxed);
                async move {
                    for value in 0..each {
                        let key = format!("large {size} {caller} {value}");
                        if is_upload {
                            let input = tokio::io::repeat(7).take(size);
                            let value = plain.upload(&key, input, Some(size)).await?;
                            let mut changes = Changes::new();
                            changes.set_uploaded(&plain, &key, value)?;
                            database.commit(changes).await?;
                        } else {
                            let stream = plain.get_stream(&key).await?;
                            let mut stream = stream.expect("it was just uploaded");
                            let mut sink = tokio::io::sink();
                            let copied = tokio::io::copy(&mut stream, &mut sink).await;
                            assert_eq!(copied.expect("the disk works"), size);
                        }
                    }
                    Ok(each)
                }
            });
            *rate = per_second(count.await?, start.elapsed());
        }
        println!(
            "{callers:>7}  {size:>18}  {:>9.1}  {:>11.1}",
            rates[0], rates[1]
        );
    }
    Ok(())
}

/// Runs this many tasks at once and adds up what they count.
async fn run<F>(callers: u64, mut task: impl FnMut() -> F) -> Result<u64, Error>
where
    F: Future<Output = Result<u64, Error>> + Send + 'static,
{
    let tasks: Vec<_> = (0..callers).map(|_| tokio::spawn(task())).collect();
    let mut total = 0;
    for task in tasks {
        total += task.await.expect("the task does not panic")?;
    }
    Ok(total)
}

fn millis(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.0
}

#[expect(clippy::cast_precision_loss, reason = "these numbers are small")]
fn per_second(count: u64, time: Duration) -> f64 {
    count as f64 / time.as_secs_f64()
}

#[expect(clippy::cast_precision_loss, reason = "these numbers are small")]
fn report(callers: u64, size: u64, commits: u64, time: Duration) {
    println!(
        "{callers:>7}  {size:>18}  {:>9.0}  {:>9.0}  {:>9.2} ms",
        per_second(commits, time),
        per_second(commits * size, time),
        time.as_secs_f64() * 1000.0 * callers as f64 / commits as f64,
    );
}
