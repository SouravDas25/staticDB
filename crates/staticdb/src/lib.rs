//! StaticDB: a key-value store that never loses a confirmed commit.
//!
//! A [`Database`] is spread over one or more folders, usually one on each SSD. Programs save structs
//! in a [`Collection`] and get structs back. Photos and other files go to [`Files`]. Several
//! [`Changes`] can be saved together. See `docs/rust-engine-design.md` for the design and the order
//! of work.
//!
//! ```no_run
//! use serde::{Deserialize, Serialize};
//! use staticdb::{Database, Error, Record};
//!
//! #[derive(Serialize, Deserialize, Record)]
//! struct Order {
//!     #[partition_key]
//!     user: String,
//!     #[key]
//!     id: String,
//!     price: u32,
//! }
//!
//! # async fn example(order: Order) -> Result<(), Error> {
//! let database = Database::open("my-data").await?;
//! let orders = database.create_collection::<Order>("orders").await?;
//! orders.put(&order).await?;
//! let order: Option<Order> = orders.get(("user1", "order-17")).await?;
//! orders.delete(("user1", "order-17")).await?;
//! database.close().await;
//! # Ok(())
//! # }
//! ```
//!
//! This is the only crate that is meant for programs, and the only one that knows structs. The work is
//! done in `staticdb-store`, which gets bytes.

mod changes;
mod collection;
mod database;
mod files;
mod keys;
mod record;

pub use changes::Changes;
pub use collection::Collection;
pub use database::Database;
pub use files::Files;
pub use keys::{Address, Keys};
pub use record::Record;
pub use staticdb_derive::Record;
pub use staticdb_store::{
    Error, Fill, Folder, Options, Recovery, Status, Upload, ValueStream, Version,
};

/// The version of this library.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
