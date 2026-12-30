//! Values that are too large for sorted tables. Each one has a place of its own in the page
//! file, so it can be written while it arrives, and merging tables never copies it.
//!
//! The disk gets the data first. Only then does a commit say that it belongs to a key.

use std::collections::HashMap;
use std::sync::Arc;

use staticdb_files::{OwnerId, Place, PlaceInfo};
use staticdb_types::{Input, KeyId, Problem};

/// Which large value of which key it is.
pub type LargeId = (KeyId, OwnerId);

/// The new large value of each of these keys, or `None` if it no longer has one.
pub type LargeChanges = HashMap<KeyId, Option<PlaceInfo>>;

/// Everything about a large value, for the manifest.
pub fn write_large(out: &mut Vec<u8>, key: KeyId, place: &PlaceInfo) {
    out.extend_from_slice(&key.0.to_le_bytes());
    place.write(out);
}

/// Everything in the input is one large value.
pub fn read_large(input: &mut Input<'_>) -> Result<(KeyId, PlaceInfo), Problem> {
    let key = input.array().ok_or("a large value is cut off")?;
    Ok((KeyId(u128::from_le_bytes(key)), PlaceInfo::read(input)?))
}

/// The large value of every key that has one.
#[derive(Debug, Default)]
pub struct LargeValues(HashMap<KeyId, Arc<Place>>);

impl LargeValues {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn has(&self, key: KeyId) -> bool {
        self.0.contains_key(&key)
    }

    /// Sets the value of a key, or that it has none, and gives the one from before.
    pub fn set(&mut self, key: KeyId, value: Option<Arc<Place>>) -> Option<Arc<Place>> {
        match value {
            Some(value) => self.0.insert(key, value),
            None => self.0.remove(&key),
        }
    }

    /// The value of this key, unless it has been replaced since.
    pub fn get(&self, key: KeyId, owner: OwnerId) -> Option<Arc<Place>> {
        let value = self.0.get(&key)?;
        (value.owner() == owner).then(|| Arc::clone(value))
    }

    /// Takes this value out, unless the key has another one by now.
    pub fn take(&mut self, (key, owner): LargeId) -> Option<Arc<Place>> {
        self.get(key, owner)?;
        self.0.remove(&key)
    }

    /// Which value each key has.
    #[cfg(test)]
    pub fn ids(&self) -> impl Iterator<Item = LargeId> {
        self.0.iter().map(|(key, value)| (*key, value.owner()))
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn iter(&self) -> impl Iterator<Item = &Arc<Place>> {
        self.0.values()
    }
}
