//! What a sentence is about.

use rmpv::Value;
use staticdb_store::{Address, Collection, Holds};

use crate::Result;
use crate::sentence::Fields;
use crate::values::{Row, cell, read_object, to_part};

/// What a sentence is about: a collection, and its partition key and its ID if they are given.
pub struct Place {
    pub collection: Collection,
    /// The names of the partition key, if there is one, and of the ID.
    pub names: Vec<String>,
    pub keys: Row,
}

impl Place {
    pub fn new(collection: Collection, fields: &Fields) -> Result<Self> {
        let (mut names, mut keys) = (Vec::with_capacity(2), Row::with_capacity(2));
        let kind = collection.kind();
        for field in kind.partition_key.iter().chain([&kind.id]) {
            let name = field.name.to_string();
            if let Some((_, given)) = fields.iter().find(|(other, _)| *other == name) {
                keys.push((name.as_str().into(), given.key(field)?));
            }
            names.push(name);
        }
        Ok(Self {
            collection,
            names,
            keys,
        })
    }

    /// Whether it is a single object or file.
    pub fn is_one(&self) -> bool {
        self.keys.len() == self.names.len()
    }

    pub fn is_file(&self) -> bool {
        self.collection.kind().holds == Holds::Files
    }

    /// Only if it is a single one.
    pub fn address(&self) -> Address<'_> {
        match &self.keys[..] {
            [(_, partition_key), (_, id)] => (to_part(partition_key), to_part(id)).into(),
            keys => to_part(&keys[0].1).into(),
        }
    }

    pub fn describe(&self) -> String {
        let key = |(name, key): &(Value, Value)| format!("{} = {}", cell(name), cell(key));
        self.keys.iter().map(key).collect::<Vec<_>>().join(", ")
    }

    /// The problem if there is nothing.
    pub fn none(&self) -> String {
        format!("There is none with {}.", self.describe())
    }

    /// What is shown: the keys first, and then the other fields of an object or the size of a file.
    pub fn row(&self, mut keys: Row, object: Option<&[u8]>, size: u64) -> Result<Row> {
        let Some(object) = object else {
            keys.push(("size".into(), size.into()));
            return Ok(keys);
        };
        let is_key = |name: &Value| self.names.iter().any(|key| name.as_str() == Some(key));
        let fields = read_object(object)?.into_iter();
        keys.extend(fields.filter(|(name, _)| !is_key(name)));
        Ok(keys)
    }
}
