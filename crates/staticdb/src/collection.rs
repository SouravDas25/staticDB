//! A collection of structs.

use std::fmt;
use std::marker::PhantomData;

use crate::record::{Record, from_bytes, to_bytes};
use staticdb_store::{Address, Changes, Error, Version};

/// A collection of structs, like a table. Made or found with [`Database::collection`].
///
/// Each struct is found by its address. If it has a partition key, that is a pair of the partition key and
/// the ID, like `("user1", 17)`. Otherwise, it is just the ID. The struct says which types they have, and the
/// compiler checks them:
///
/// ```no_run
/// # #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
/// # struct Order {
/// #     #[partition_key]
/// #     user: String,
/// #     #[id]
/// #     order_id: u64,
/// # }
/// # async fn example(orders: staticdb::Collection<Order>) -> Result<(), staticdb::Error> {
/// let order = orders.get(("user1", 17)).await?;
/// # Ok(())
/// # }
/// ```
///
/// The ID is a number, and not text:
///
/// ```compile_fail,E0308
/// # #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
/// # struct Order {
/// #     #[partition_key]
/// #     user: String,
/// #     #[id]
/// #     order_id: u64,
/// # }
/// # async fn example(orders: staticdb::Collection<Order>) -> Result<(), staticdb::Error> {
/// let order = orders.get(("user1", "17")).await?;
/// # Ok(())
/// # }
/// ```
///
/// The partition key is missing:
///
/// ```compile_fail,E0308
/// # #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
/// # struct Order {
/// #     #[partition_key]
/// #     user: String,
/// #     #[id]
/// #     order_id: u64,
/// # }
/// # async fn example(orders: staticdb::Collection<Order>) -> Result<(), staticdb::Error> {
/// let order = orders.get(17).await?;
/// # Ok(())
/// # }
/// ```
///
/// Cloning it is cheap, and it can be kept for as long as the program likes. It does not keep the
/// database open. After [`Database::close`], everything gives [`Error::Unavailable`]. Once the
/// collection is [dropped][`Database::drop_collection`], everything gives [`Error::Invalid`], also if there is a new one
/// with the same name.
///
/// [`Database::collection`]: crate::Database::collection
/// [`Database::close`]: crate::Database::close
/// [`Database::drop_collection`]: crate::Database::drop_collection
pub struct Collection<T> {
    pub(crate) store: staticdb_store::Collection,
    record: PhantomData<fn() -> T>,
}

/// What has to be true right before a struct is saved.
pub(crate) enum Check {
    Nothing,
    IsNew,
    Is(Version),
}

impl<T: Record> Collection<T> {
    pub(crate) const fn new(store: staticdb_store::Collection) -> Self {
        Self {
            store,
            record: PhantomData,
        }
    }

    /// The name that it was created with.
    #[must_use]
    pub fn name(&self) -> &str {
        self.store.name()
    }

    /// Adds a struct, but only if there is none with the same keys yet.
    ///
    /// Once it returns `Ok`, the struct survives a crash or power cut. To save several structs together, see
    /// [`Database::transaction`](crate::Database::transaction).
    ///
    /// # Errors
    ///
    /// * [`Error::Exists`]: there is one with the same keys already. If an answer never arrived and the
    ///   program tries again, it can be its own.
    /// * [`Error::Struct`]: it cannot be turned into bytes.
    /// * [`Error::Invalid`]: one of its keys is empty or a number over `i64::MAX`, or the collection was
    ///   dropped.
    /// * [`Error::TooLarge`]: its keys have more than 65,529 bytes together, or all of it is over
    ///   [`Options::largest_value`](crate::Options::largest_value).
    /// * [`Error::NotSaved`]: it is safe to try again.
    /// * [`Error::StoreFull`]: there is no room. Deleting still works.
    /// * [`Error::ResultUnknown`]: opening the database again shows whether it was saved.
    /// * [`Error::Unavailable`]: the database is closed or has to be opened again, the folder for this
    ///   partition key is missing, or the collection may be deleted, which only a missing folder could tell.
    /// * [`Error::Damaged`] or [`Error::Io`]: the disk could not say whether there is one.
    pub async fn insert(&self, record: &T) -> Result<(), Error> {
        self.save(record, Check::IsNew).await
    }

    /// Saves a struct, whether there is one with the same keys or not.
    ///
    /// # Errors
    ///
    /// The same as for [`Collection::insert`], but never [`Error::Exists`].
    pub async fn put(&self, record: &T) -> Result<(), Error> {
        self.save(record, Check::Nothing).await
    }

    /// The struct at this address, or `None` if there is none. It never waits for commits.
    ///
    /// # Errors
    ///
    /// * [`Error::Struct`]: something is there, but it does not fit this struct.
    /// * [`Error::Invalid`] or [`Error::TooLarge`]: there can never be a struct at this address, or
    ///   the collection was dropped.
    /// * [`Error::Damaged`]: the disk no longer has what was written to it. Other structs can still
    ///   be read.
    /// * [`Error::Unavailable`]: the folder that has the struct is missing, or the database is closed.
    /// * [`Error::Io`]: the disk could not be read.
    pub async fn get(&self, address: T::Address<'_>) -> Result<Option<T>, Error> {
        let bytes = self.store.get(T::in_store(address)?).await?;
        bytes.map(|bytes| from_bytes(&bytes)).transpose()
    }

    /// Changes the struct at this address with this function, and saves it.
    ///
    /// If somebody else changes it at the same time, it is read again, and the function runs again. So no
    /// change gets lost, but the function can run more than once. It cannot change the partition key or
    /// the ID. Fields that the struct does not have are lost, see [`Record`].
    ///
    /// ```no_run
    /// # #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
    /// # struct Order {
    /// #     #[partition_key]
    /// #     user: String,
    /// #     #[id]
    /// #     order_id: u64,
    /// #     price: u32,
    /// # }
    /// # async fn example(orders: staticdb::Collection<Order>) -> Result<(), staticdb::Error> {
    /// orders.update(("user1", 17), |order| order.price += 5).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// * [`Error::NotFound`]: there is none.
    /// * [`Error::Invalid`]: the function has changed the partition key or the ID.
    /// * [`Error::Struct`]: what is there does not fit this struct.
    /// * Everything else that [`Collection::insert`] gives, but never [`Error::Exists`].
    pub async fn update(
        &self,
        address: T::Address<'_>,
        mut change: impl FnMut(&mut T),
    ) -> Result<(), Error> {
        let address = T::in_store(address)?;
        loop {
            let mut changes = Changes::new();
            self.add_update(&mut changes, address, &mut change).await?;
            match self.store.commit(changes).await {
                // Somebody else was faster, so look at it again.
                Err(Error::Changed) => {}
                result => return result,
            }
        }
    }

    /// Deletes the struct at this address, and says whether there was one.
    ///
    /// # Errors
    ///
    /// The same as for [`Collection::insert`], but never [`Error::Exists`].
    pub async fn delete(&self, address: T::Address<'_>) -> Result<bool, Error> {
        self.store.delete(T::in_store(address)?).await
    }

    /// Everything with this partition key, sorted by ID.
    ///
    /// What is there all the time comes exactly once. What is saved or deleted meanwhile can be in the
    /// list or not, always as it was at some moment during the list. A list of any length needs little memory.
    ///
    /// ```no_run
    /// # #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
    /// # struct Order {
    /// #     #[partition_key]
    /// #     user: String,
    /// #     #[id]
    /// #     order_id: u64,
    /// # }
    /// # async fn example(orders: staticdb::Collection<Order>) -> Result<(), staticdb::Error> {
    /// let mut all = orders.list("user1")?;
    /// while let Some(order) = all.next().await? {
    ///     println!("{}", order.order_id);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Structs without a partition key do not have this:
    ///
    /// ```compile_fail,E0308
    /// # #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
    /// # struct User {
    /// #     #[id]
    /// #     name: String,
    /// # }
    /// # fn example(users: staticdb::Collection<User>) -> Result<(), staticdb::Error> {
    /// let mut all = users.list("user1")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`] or [`Error::TooLarge`]: this can never be a partition key, or the collection was
    ///   dropped.
    /// * [`Error::Unavailable`]: the folder with this partition key is missing, or the database is closed.
    pub fn list(&self, partition_key: T::PartitionKey<'_>) -> Result<List<T>, Error> {
        let partition_key = T::part(partition_key)?;
        self.store.list(Some(partition_key)).map(List::new)
    }

    /// Everything in the collection, in no useful order. This reads the whole database, also what is in other
    /// collections, so it can take long.
    ///
    /// Otherwise, it is like [`Collection::list`].
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`]: the collection was dropped.
    /// * [`Error::Unavailable`]: a folder is missing, or the database is closed.
    pub fn list_all(&self) -> Result<List<T>, Error> {
        self.store.list(None).map(List::new)
    }

    /// The struct at this address and which version of it this is, for [`Collection::replace`].
    ///
    /// # Errors
    ///
    /// The same as for [`Collection::get`].
    pub async fn get_with_version(
        &self,
        address: T::Address<'_>,
    ) -> Result<Option<(T, Version)>, Error> {
        self.read(T::in_store(address)?).await
    }

    /// Saves a struct, but only if nobody has saved or deleted it since this version of it was read. Its
    /// keys have to be the same as then.
    ///
    /// This is for a change that takes long or needs others. Otherwise, [`Collection::update`] is shorter.
    ///
    /// ```no_run
    /// # #[derive(serde::Serialize, serde::Deserialize, staticdb::Record)]
    /// # struct Order {
    /// #     #[partition_key]
    /// #     user: String,
    /// #     #[id]
    /// #     order_id: u64,
    /// #     price: u32,
    /// # }
    /// # async fn new_price(order: &Order) -> u32 { 5 }
    /// # async fn example(orders: staticdb::Collection<Order>) -> Result<(), staticdb::Error> {
    /// if let Some((mut order, version)) = orders.get_with_version(("user1", 17)).await? {
    ///     order.price = new_price(&order).await;
    ///     orders.replace(&order, version).await?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Changed`] if it is not the current version any more, and otherwise the same as for
    /// [`Collection::put`].
    pub async fn replace(&self, record: &T, version: Version) -> Result<(), Error> {
        self.save(record, Check::Is(version)).await
    }

    async fn save(&self, record: &T, check: Check) -> Result<(), Error> {
        let mut changes = Changes::new();
        self.add(&mut changes, record, check)?;
        self.store.commit(changes).await
    }

    async fn read(&self, address: Address<'_>) -> Result<Option<(T, Version)>, Error> {
        let Some((bytes, version)) = self.store.get_with_version(address).await? else {
            return Ok(None);
        };
        Ok(Some((from_bytes(&bytes)?, version)))
    }

    /// Adds this struct to a commit.
    pub(crate) fn add(&self, changes: &mut Changes, record: &T, check: Check) -> Result<(), Error> {
        let bytes = to_bytes(record)?;
        let address = T::in_store(record.address())?;
        // The check comes first, so the struct is never saved without it.
        match check {
            Check::Nothing => {}
            Check::IsNew => changes.check_new(&self.store, address)?,
            Check::Is(version) => changes.check(&self.store, address, version)?,
        }
        changes.set(&self.store, address, bytes)
    }

    /// Reads the struct at this address, changes it, and adds it to a commit.
    pub(crate) async fn add_update(
        &self,
        changes: &mut Changes,
        address: Address<'_>,
        change: impl FnOnce(&mut T),
    ) -> Result<(), Error> {
        let found = self.read(address).await?;
        let (mut record, version) = found.ok_or(Error::NotFound)?;
        change(&mut record);
        if T::in_store(record.address())? != address {
            let problem = "an update cannot change the partition key or the ID";
            return Err(Error::Invalid(problem));
        }
        self.add(changes, &record, Check::Is(version))
    }
}

/// Written by hand, because the struct itself does not have to be `Clone`.
impl<T> Clone for Collection<T> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            record: PhantomData,
        }
    }
}

impl<T> fmt::Debug for Collection<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.store.fmt(f)
    }
}

/// Some or all of the structs in a collection. Made with [`Collection::list`] or [`Collection::list_all`].
///
/// They are read in small parts while the list goes on. In between, it keeps nothing open.
pub struct List<T> {
    list: staticdb_store::List,
    record: PhantomData<fn() -> T>,
}

impl<T: Record> List<T> {
    const fn new(list: staticdb_store::List) -> Self {
        let record = PhantomData;
        Self { list, record }
    }

    /// The next one, or `None` at the end.
    ///
    /// After an error, the list is not at its end. The next call tries the same place again, so nothing is
    /// left out silently. Only an object that does not fit the struct gives its error once, and the next
    /// call goes on after it.
    ///
    /// # Errors
    ///
    /// * [`Error::Struct`]: an object does not fit this struct.
    /// * [`Error::Invalid`]: the collection was dropped.
    /// * [`Error::Unavailable`]: the database is closed.
    /// * [`Error::Damaged`]: the disk no longer has what was written to it.
    /// * [`Error::Io`]: the disk could not be read.
    pub async fn next(&mut self) -> Result<Option<T>, Error> {
        let Some(object) = self.list.next().await? else {
            return Ok(None);
        };
        let bytes = object
            .value
            .expect("only files are listed without their bytes");
        from_bytes(&bytes).map(Some)
    }
}
