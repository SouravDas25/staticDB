//! Measures the engine on a real disk. It takes about 40 seconds and 1.5 GB.
//!
//! ```text
//! cargo run --release --example speed -- <new folder>
//! ```
//!
//! The folder decides which disk is measured. It must not exist yet, and is deleted
//! at the end. The operating system keeps recently used data in memory, so most of the
//! reads here do not reach the disk itself.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use staticdb::{Changes, DataType, Error, Store};

const RUN: Duration = Duration::from_secs(2);
/// How many objects are read back at random.
const FILLED: u64 = 5_000_000;

fn objects(from: u64, count: u64) -> Result<Changes, Error> {
    let mut changes = Changes::new();
    for number in from..from + count {
        changes.set(&key(number), [7; 100], DataType::Block)?;
    }
    Ok(changes)
}

/// Always 20 bytes.
fn key(number: u64) -> String {
    format!("key{number:017}")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let folder = std::env::args().nth(1).ok_or("which new folder?")?;
    if Path::new(&folder).exists() {
        return Err("the folder already exists".into());
    }
    let result = measure(&folder).await;
    std::fs::remove_dir_all(&folder)?;
    Ok(result?)
}

async fn measure(folder: &str) -> Result<(), Error> {
    let store = Arc::new(Store::open(folder).await?);
    println!("objects of 100 bytes with keys of 20 bytes\n");
    println!("callers  objects per commit  commits/s  objects/s  average wait");
    // Each commit takes the next free numbers. The ones up to FILLED come later.
    let next = Arc::new(AtomicU64::new(FILLED));
    for (callers, size) in [(1, 1), (16, 1), (256, 1), (4096, 1), (1, 1000), (16, 1000)] {
        let start = Instant::now();
        let commits = run(callers, || {
            let (store, next) = (Arc::clone(&store), Arc::clone(&next));
            async move {
                let mut commits = 0;
                while start.elapsed() < RUN {
                    let from = next.fetch_add(size, Ordering::Relaxed);
                    store.commit(objects(from, size)?).await?;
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
        let (store, next) = (Arc::clone(&store), Arc::clone(&next));
        async move {
            let mut count = 0;
            loop {
                let from = next.fetch_add(1000, Ordering::Relaxed);
                if from >= FILLED {
                    return Ok(count);
                }
                store.commit(objects(from, 1000)?).await?;
                count += 1000;
            }
        }
    });
    let rate = per_second(filled.await?, start.elapsed());
    println!("\n{FILLED} objects written without a break: {rate:.0}/s");

    println!("\ncallers  reads/s of random objects  of missing keys");
    for callers in [1, 16, 256, 4096] {
        let mut rates = [0.0; 2];
        for (rate, first) in rates.iter_mut().zip([0, 1 << 40]) {
            let start = Instant::now();
            let seed = AtomicU64::new(0);
            let reads = run(callers, || {
                let store = Arc::clone(&store);
                let mut random = seed.fetch_add(1 << 32, Ordering::Relaxed);
                async move {
                    let mut reads = 0;
                    while start.elapsed() < RUN {
                        random = random.wrapping_add(1);
                        let number = random.wrapping_mul(0x9E37_79B9_7F4A_7C15) % FILLED;
                        let object = store.get(&key(first + number)).await?;
                        assert_eq!(object.is_some(), first == 0);
                        reads += 1;
                    }
                    Ok(reads)
                }
            });
            *rate = per_second(reads.await?, start.elapsed());
        }
        println!("{callers:>7}  {:>25.0}  {:>15.0}", rates[0], rates[1]);
    }

    Arc::into_inner(store)
        .expect("every task has finished")
        .close()
        .await;
    let start = Instant::now();
    let store = Store::open(folder).await?;
    println!(
        "\nopening again: {} commits read back in {:.2} s",
        store.recovery().commits,
        start.elapsed().as_secs_f64()
    );
    store.close().await;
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
