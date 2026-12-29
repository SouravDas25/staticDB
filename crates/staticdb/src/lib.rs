//! StaticDB: a key-value store that never loses a confirmed commit.
//!
//! A [`Database`] is spread over one or more folders, usually one on each SSD. Programs save structs
//! in a [`Collection`] and get structs back. Photos and other files go to [`Files`]. Several changes
//! can be saved together in a [`Transaction`]. See `docs/rust-engine-design.md` for the design and the
//! order of work.
//!
//! ```no_run
//! use serde::{Deserialize, Serialize};
//! use staticdb::{Database, Error, Record};
//!
//! #[derive(Serialize, Deserialize, Record)]
//! struct Order {
//!     #[partition_key]
//!     user: String,
//!     #[id]
//!     order_id: u64,
//!     price: u32,
//! }
//!
//! # async fn example(order: Order) -> Result<(), Error> {
//! let database = Database::open("my-data").await?;
//! let orders = database.collection::<Order>("orders").await?;
//! orders.insert(&order).await?;
//! let order: Option<Order> = orders.get(("user1", 17)).await?;
//! orders.update(("user1", 17), |order| order.price = 60).await?;
//!
//! let mut all = orders.list("user1")?;
//! while let Some(order) = all.next().await? {
//!     println!("{} costs {}", order.order_id, order.price);
//! }
//! let was_there = orders.delete(("user1", 17)).await?;
//! database.close().await;
//! # Ok(())
//! # }
//! ```
//!
//! This is the only crate that is meant for programs, and the only one that knows structs. The work is
//! done in `staticdb-store`, which gets bytes.

mod collection;
mod database;
mod files;
mod key;
mod record;
mod transaction;

pub use collection::{Collection, List};
pub use database::Database;
pub use files::{FileList, Files, ListedFile};
pub use key::{AsKey, FileKeys, NoPartitionKey};
pub use record::Record;
pub use staticdb_derive::Record;
pub use staticdb_store::{
    Address, Error, Fill, Folder, KeyType, Options, OwnedPart, Part, Recovery, Status, ValueStream,
    Version,
};
pub use transaction::Transaction;

/// The version of this library.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
