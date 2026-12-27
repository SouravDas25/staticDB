//! Values that are too large for sorted tables. Each one has a place of its own in the page
//! file, so it can be written while it arrives, and merging tables never copies it.
//!
//! The disk gets the data first. Only then does a commit say that it belongs to a key.

use std::collections::HashMap;
use std::sync::Arc;

use staticdb_files::{OwnerId, Place, PlaceInfo};
use staticdb_types::{HashRange, Input, KeyHash, KeyId, Problem};

/// Everything about a large value, for the manifest or a handover.
pub fn write_large(out: &mut Vec<u8>, key: KeyId, hash: KeyHash, place: &PlaceInfo) {
    out.extend_from_slice(&key.0.to_le_bytes());
    out.extend_from_slice(&hash.0.to_le_bytes());
    place.write(out);
}

/// Everything in the input is one large value.
pub fn read_large(input: &mut Input<'_>) -> Result<(KeyId, KeyHash, PlaceInfo), Problem> {
    const SHORT: Problem = "a large value is cut off";
    let key = KeyId(u128::from_le_bytes(input.array().ok_or(SHORT)?));
    let hash = KeyHash(input.u64().ok_or(SHORT)?);
    Ok((key, hash, PlaceInfo::read(input)?))
}

/// The large value of every key that has one, with the hash of the key.
#[derive(Debug, Default)]
pub struct LargeValues(HashMap<KeyId, (KeyHash, Arc<Place>)>);

impl LargeValues {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Sets the value of a key, or that it has none, and gives the one from before.
    pub fn set(
        &mut self,
        key: KeyId,
        hash: KeyHash,
        value: Option<Arc<Place>>,
    ) -> Option<Arc<Place>> {
        let before = match value {
            Some(value) => self.0.insert(key, (hash, value)),
            None => self.0.remove(&key),
        };
        before.map(|(_, value)| value)
    }

    /// The value of this key, unless it has been replaced since.
    pub fn get(&self, key: KeyId, owner: OwnerId) -> Option<Arc<Place>> {
        let (_, value) = self.0.get(&key)?;
        (value.owner() == owner).then(|| Arc::clone(value))
    }

    /// The keys in this range that have a large value.
    pub fn in_range(&self, range: HashRange) -> Vec<(KeyId, KeyHash)> {
        let all = self.0.iter();
        let inside = all.filter(|(_, (hash, _))| range.contains(*hash));
        inside.map(|(key, (hash, _))| (*key, *hash)).collect()
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn iter(&self) -> impl Iterator<Item = &Arc<Place>> {
        self.0.values().map(|(_, value)| value)
    }
}
