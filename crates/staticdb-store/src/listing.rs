//! Lists of what is in a collection, over all disks.

use std::ops::RangeInclusive;
use std::sync::Arc;
use std::vec;

use crate::address::{OwnedPart, Part, partition_key, prefix, read_back, split};
use crate::collection::Collection;
use crate::collections::Holds;
use crate::problems::in_store;
use staticdb_disk::{ListedValue, Listing};
use staticdb_types::{Error, Key};

/// All or some of what is in a collection. Made with [`Collection::list`].
///
/// It is read in parts of at most 1,000 objects or about 256 KiB, each when the one before it is used
/// up. In between, nothing is held: a list that nobody goes on with keeps neither the database nor its
/// folders open, and no old data on the disk.
pub struct List {
    collection: Collection,
    listing: Listing,
    /// The numbers of the stores that are not read to their end yet.
    stores: RangeInclusive<u32>,
    /// The next part of the first of them comes after this key.
    after: Option<Key>,
    /// What is left of the last part.
    part: vec::IntoIter<(Key, ListedValue)>,
}

/// One of the objects or files in a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// `None` if the collection has no partition keys.
    pub partition_key: Option<OwnedPart>,
    /// Together with the partition key, this is its address.
    pub id: OwnedPart,
    /// The bytes of an object. `None` for files, which are not read.
    pub value: Option<Arc<[u8]>>,
    /// How many bytes it has.
    pub size: u64,
}

impl List {
    pub(crate) fn new(collection: &Collection, of: Option<Part<'_>>) -> Result<Self, Error> {
        let entry = collection.entry();
        let prefix = of.map(|of| prefix(of, entry)).transpose()?;
        let router = collection.router()?;
        let (listing, stores) = if let Some(prefix) = prefix {
            let store_no = router.store_for(partition_key(&prefix))?.number();
            (Listing::Prefix(prefix), store_no..=store_no)
        } else {
            let number = entry.number;
            // If a key makes no sense, nobody knows whether it belongs here. That is an error later.
            let is_wanted = move |key: &[u8]| split(key).is_none_or(|(_, of, _)| of == number);
            (Listing::Only(Arc::new(is_wanted)), router.all_stores()?)
        };
        Ok(Self {
            collection: collection.clone(),
            listing,
            stores,
            after: None,
            part: Vec::new().into_iter(),
        })
    }

    /// The next one, or `None` at the end.
    ///
    /// After an error, or if the caller stops waiting, the next call goes on at the same place. So
    /// nothing is ever left out.
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`]: the collection was deleted.
    /// * [`Error::Unavailable`]: the database is closed.
    /// * [`Error::Damaged`]: the disk no longer has what was written to it.
    /// * [`Error::Io`]: the disk could not be read.
    pub async fn next(&mut self) -> Result<Option<Listed>, Error> {
        loop {
            while let Some((key, value)) = self.part.as_slice().first() {
                let listed = self.look_at(key, value).await?;
                self.part.next();
                if listed.is_some() {
                    return Ok(listed);
                }
            }
            let Some(store_no) = self.stores.clone().next() else {
                return Ok(None);
            };
            let router = self.collection.router()?;
            router.check_running()?;
            let store = router.numbered(store_no)?;
            let part = store.list(&self.listing, self.after.clone()).await;
            // If it was deleted meanwhile, some of its objects can be gone already.
            self.collection.entry().check_exists()?;
            let part = part.map_err(|error| in_store(error, store_no))?;
            if part.next.is_none() {
                self.stores.next();
            }
            self.after = part.next;
            self.part = part.objects.into_iter();
        }
    }

    /// Gives nothing if a large object is gone since its part was read.
    async fn look_at(&self, key: &[u8], value: &ListedValue) -> Result<Option<Listed>, Error> {
        let kind = self.collection.kind();
        let address = read_back(key, kind).ok_or_else(|| {
            let problem = "a key does not fit the partition key and ID of its collection";
            Error::damaged(self.collection.name(), 0, problem)
        })?;
        let (size, value) = match (value, kind.holds) {
            (ListedValue::Large(size), Holds::Files) => (*size, None),
            (ListedValue::Large(_), Holds::Objects) => {
                let Some(value) = self.collection.get(address).await? else {
                    return Ok(None);
                };
                (value.len() as u64, Some(value))
            }
            (ListedValue::Small(value), holds) => {
                let kept = (holds == Holds::Objects).then(|| Arc::clone(value));
                (value.len() as u64, kept)
            }
        };
        Ok(Some(Listed {
            partition_key: address.partition_key.map(OwnedPart::from),
            id: address.id.into(),
            value,
            size,
        }))
    }
}
