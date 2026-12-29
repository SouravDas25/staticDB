//! Which collections there are.
//!
//! The list is saved in the `STORE` file of every disk, together with the list of stores (see
//! `members`). A collection can be used once every disk has it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};

use staticdb_types::{Error, Problem};

/// What is decided when a collection is created. It never changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kind {
    /// Only lists make a difference between objects and files.
    pub holds: Holds,
    /// Decides on which SSD something is. All with the same one are together, and an ID only has to be
    /// unique among them. Without a partition key, the ID decides.
    pub partition_key: Option<KeyField>,
    /// Tells apart what has the same partition key.
    pub id: KeyField,
}

/// What is in a collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holds {
    /// Lists have their bytes.
    Objects,
    /// Lists only have their sizes.
    Files,
}

/// The partition key or the ID of a collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyField {
    /// It follows the same rules as the name of a collection.
    pub name: Arc<str>,
    /// All keys have this type.
    pub ty: KeyType,
}

/// The type of a [`Part`](crate::Part) of an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(missing_docs, reason = "the names say it")]
pub enum KeyType {
    Text,
    Number,
    Bytes,
}

impl Kind {
    /// Whether there can be a collection of this kind.
    pub(crate) fn check(&self) -> Result<(), Problem> {
        check_name(&self.id.name)?;
        match &self.partition_key {
            Some(field) if field.name == self.id.name => {
                Err("the partition key and the ID need different names")
            }
            Some(field) => check_name(&field.name),
            None => Ok(()),
        }
    }
}

/// Stands for a collection in every key. No other collection ever gets the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct CollectionNo(pub u32);

/// What is known about a collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub number: CollectionNo,
    pub kind: Kind,
    pub name: Arc<str>,
    /// The list says that it may be deleted by now. Whoever has a [`Collection`](crate::Collection)
    /// only sees this if a folder is missing, see `members::List`.
    pub is_closing: bool,
    is_deleted: IsDeleted,
}

/// All copies of an entry have the same one. It is not in the file, so it makes no difference when two
/// entries are compared.
#[derive(Debug, Clone, Default)]
struct IsDeleted(Arc<AtomicBool>);

impl PartialEq for IsDeleted {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for IsDeleted {}

impl Entry {
    pub fn new(number: CollectionNo, kind: Kind, name: &str) -> Self {
        Self {
            number,
            kind,
            name: name.into(),
            is_closing: false,
            is_deleted: IsDeleted::default(),
        }
    }

    /// From now on, nobody can use it any more, whoever still has it.
    pub fn set_deleted(&self) {
        self.is_deleted.0.store(true, Ordering::Release);
    }

    pub fn check_exists(&self) -> Result<(), Error> {
        match self.is_deleted.0.load(Ordering::Acquire) {
            true => Err(Error::Invalid("the collection was deleted")),
            false => Ok(()),
        }
    }

    /// Whether a commit can change something in it.
    pub fn check_changes(&self) -> Result<(), Error> {
        self.check_exists()?;
        match self.is_closing {
            true => Err(Error::Unavailable),
            false => Ok(()),
        }
    }

    /// Whoever creates a collection that is there already has to want the same kind.
    pub fn check_kind(&self, kind: &Kind) -> Result<(), Error> {
        let problem =
            "there is a collection with this name that has another kind of keys or other contents";
        match self.kind == *kind {
            true => Ok(()),
            false => Err(Error::Invalid(problem)),
        }
    }
}

/// Whether this can be the name of a collection, a partition key or an ID.
pub(crate) fn check_name(name: &str) -> Result<(), Problem> {
    if name.is_empty() || name.len() > u8::MAX.into() {
        return Err("a name needs 1 to 255 bytes");
    }
    if name.chars().any(char::is_control) {
        return Err("a name cannot have control characters");
    }
    Ok(())
}

/// The collections that can be used, by their names. Finding one never needs a disk.
#[derive(Debug, Default)]
pub(crate) struct Collections(RwLock<BTreeMap<Arc<str>, Entry>>);

impl Collections {
    /// Every disk has these now.
    pub fn set(&self, entries: &[Entry]) {
        let entries = entries.iter().cloned();
        let by_name = entries.map(|entry| (Arc::clone(&entry.name), entry));
        let by_name = by_name.collect();
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = by_name;
    }

    /// Whoever looks for it does not find it any more.
    pub fn remove(&self, name: &str) {
        let mut by_name = self.0.write().unwrap_or_else(PoisonError::into_inner);
        by_name.remove(name);
    }

    fn by_name(&self) -> RwLockReadGuard<'_, BTreeMap<Arc<str>, Entry>> {
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn find(&self, name: &str) -> Option<Entry> {
        self.by_name().get(name).cloned()
    }

    /// All of them, sorted by name.
    pub fn all(&self) -> Vec<Entry> {
        self.by_name().values().cloned().collect()
    }
}

/// Kinds of collections for the tests of all modules.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    pub const TYPES: [KeyType; 3] = [KeyType::Text, KeyType::Number, KeyType::Bytes];

    /// The names of the keys are `user` and `id`.
    pub fn kind(partition_key: Option<KeyType>, id: KeyType) -> Kind {
        let field = |name: &str, ty| KeyField {
            name: name.into(),
            ty,
        };
        Kind {
            holds: Holds::Objects,
            partition_key: partition_key.map(|ty| field("user", ty)),
            id: field("id", id),
        }
    }

    /// Every kind that there can be with these names.
    pub fn all_kinds() -> Vec<Kind> {
        let mut all = Vec::with_capacity(24);
        for partition_key in [None].into_iter().chain(TYPES.map(Some)) {
            for id in TYPES {
                let kind = kind(partition_key, id);
                let holds = Holds::Files;
                all.extend([kind.clone(), Kind { holds, ..kind }]);
            }
        }
        all
    }

    /// Every kind that differs from this one in a single thing.
    pub fn other_kinds(kind: &Kind) -> Vec<Kind> {
        let others = |field: &KeyField| {
            let types = TYPES.into_iter().filter(|ty| *ty != field.ty);
            let mut all: Vec<_> = types
                .map(|ty| KeyField {
                    ty,
                    ..field.clone()
                })
                .collect();
            let name = "another".into();
            all.push(KeyField {
                name,
                ..field.clone()
            });
            all
        };
        let mut all = Vec::new();
        all.push(Kind {
            holds: match kind.holds {
                Holds::Objects => Holds::Files,
                Holds::Files => Holds::Objects,
            },
            ..kind.clone()
        });
        for id in others(&kind.id) {
            all.push(Kind { id, ..kind.clone() });
        }
        let partition_keys = match &kind.partition_key {
            Some(field) => others(field).into_iter().map(Some).chain([None]).collect(),
            None => vec![Some(KeyField {
                name: "another".into(),
                ty: kind.id.ty,
            })],
        };
        for partition_key in partition_keys {
            all.push(Kind {
                partition_key,
                ..kind.clone()
            });
        }
        all
    }
}
