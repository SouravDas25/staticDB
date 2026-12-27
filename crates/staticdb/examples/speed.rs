//! Measures the engine on a real disk. It takes about 20 seconds.
//!
//! ```text
//! cargo run --release --example speed -- <new folder>
//! ```
//!
//! The folder decides which disk is measured. It must not exist yet, and is deleted
//! at the end.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use staticdb::{Changes, DataType, Error, Store};

const RUN: Duration = Duration::from_secs(3);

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
    let mut next = 0;

    println!("objects of 100 bytes with keys of 20 bytes\n");
    println!("callers  objects per commit  commits/s  objects/s  average wait");
    for (callers, size) in [(1, 1), (16, 1), (256, 1), (4096, 1), (1, 1000), (16, 1000)] {
        let start = Instant::now();
        let tasks: Vec<_> = (0..callers)
            .map(|caller| {
                let store = Arc::clone(&store);
                tokio::spawn(async move {
                    let mut commits = 0;
                    while start.elapsed() < RUN {
                        let from = next + (commits * callers + caller) * size;
                        store.commit(objects(from, size)?).await?;
                        commits += 1;
                    }
                    Ok::<_, Error>(commits)
                })
            })
            .collect();
        let (mut commits, mut most) = (0, 0);
        for task in tasks {
            let count = task.await.expect("the task does not panic")?;
            commits += count;
            most = most.max(count);
        }
        let seconds = start.elapsed().as_secs_f64();
        next += (most * callers + callers) * size;
        #[expect(clippy::cast_precision_loss, reason = "these numbers are small")]
        let (commits, callers_f, size_f) = (commits as f64, callers as f64, size as f64);
        println!(
            "{callers:>7}  {size:>18}  {:>9.0}  {:>9.0}  {:>9.2} ms",
            commits / seconds,
            commits * size_f / seconds,
            seconds * 1000.0 * callers_f / commits,
        );
    }

    let start = Instant::now();
    let (mut reads, mut found) = (0_u32, 0_u32);
    while start.elapsed() < Duration::from_secs(1) {
        for _ in 0..1000 {
            let number = u64::from(reads).wrapping_mul(0x9E37_79B9_7F4A_7C15) % next;
            found += u32::from(store.get(&key(number)).await?.is_some());
            reads += 1;
        }
    }
    println!("\nreads from memory, one caller: {reads}/s ({found} found)");

    Arc::into_inner(store)
        .expect("every task has finished")
        .close()
        .await;
    let start = Instant::now();
    let store = Store::open(folder).await?;
    println!(
        "opening again: {} commits in {:.2} s",
        store.recovery().commits,
        start.elapsed().as_secs_f64()
    );
    store.close().await;
    Ok(())
}
