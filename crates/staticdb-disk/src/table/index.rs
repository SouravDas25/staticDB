//! Finds the block in which an object starts.

use staticdb_types::{Input, Key, KeyHash, Problem, write_short};

/// One entry for each block in which an object starts, about the first such object.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Index {
    hashes: Vec<KeyHash>,
    /// The numbers of the blocks. Empty while entry 0 is block 0, entry 1 is block 1 and
    /// so on, which is normal for small objects.
    blocks: Vec<u32>,
    /// The keys of some of those objects, each with its entry's number. A key is needed
    /// only if the object before it has the same hash, as in a large key group.
    keys: Vec<(u32, Key)>,
}

impl Index {
    /// Adds the first object of a block. Its key is needed if the object before it has
    /// the same hash.
    pub fn add(&mut self, block: u32, hash: KeyHash, key: Option<&[u8]>) {
        let entry = u32::try_from(self.hashes.len()).expect("there are fewer than 2^32 blocks");
        if self.blocks.is_empty() && block != entry {
            self.blocks = (0..entry).collect();
        }
        if !self.blocks.is_empty() || block != entry {
            self.blocks.push(block);
        }
        if let Some(key) = key {
            self.keys.push((entry, key.into()));
        }
        self.hashes.push(hash);
    }

    /// The only block in which this key can start, or `None` if it is not in the table.
    pub fn find(&self, hash: KeyHash, key: &[u8]) -> Option<u32> {
        // The last entry that does not come after the key.
        let same = self.hashes.partition_point(|&first| first < hash);
        let later = self.hashes.partition_point(|&first| first <= hash);
        let entry = if same == later {
            same.checked_sub(1)?
        } else {
            let from = self
                .keys
                .partition_point(|&(entry, _)| (entry as usize) < same);
            let to = self
                .keys
                .partition_point(|&(entry, _)| (entry as usize) < later);
            let keys = &self.keys[from..to];
            match keys.partition_point(|(_, first)| **first <= *key) {
                0 => {
                    // Without a key, it is the first object of all with this hash.
                    let has_key = keys
                        .first()
                        .is_some_and(|&(entry, _)| entry as usize == same);
                    same.checked_sub(usize::from(has_key))?
                }
                after => keys[after - 1].0 as usize,
            }
        };
        Some(match self.blocks.get(entry) {
            Some(&block) => block,
            None => u32::try_from(entry).expect("there are fewer than 2^32 blocks"),
        })
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        write_short(out, self.hashes.len() as u64);
        let mut keys = self.keys.iter().peekable();
        let mut last = None;
        for (entry, hash) in (0_u32..).zip(&self.hashes) {
            let block = self.blocks.get(entry as usize).copied().unwrap_or(entry);
            let skipped = last.map_or(block, |last| block - last - 1);
            let key = keys.next_if(|(with_key, _)| *with_key == entry);
            write_short(out, u64::from(skipped) << 1 | u64::from(key.is_some()));
            out.extend_from_slice(&hash.0.to_le_bytes());
            if let Some((_, key)) = key {
                write_short(out, key.len() as u64);
                out.extend_from_slice(key);
            }
            last = Some(block);
        }
    }

    /// Reads an index for a table with this many blocks of objects. There can be nothing after it.
    pub fn read(bytes: &[u8], blocks: u32) -> Result<Self, Problem> {
        const SHORT: Problem = "a table's index is cut off";
        let mut input = Input(bytes);
        let count = input.short().ok_or(SHORT)?;
        // Each entry has at least 9 bytes. If the number is damaged, it can be far too high.
        let most = input.0.len() / 9;
        let mut index = Self {
            hashes: Vec::with_capacity(usize::try_from(count).unwrap_or(most).min(most)),
            ..Self::default()
        };
        let mut next_block = 0;
        for _ in 0..count {
            let skipped = input.short().ok_or(SHORT)?;
            let block = u32::try_from(skipped >> 1)
                .ok()
                .and_then(|skipped| skipped.checked_add(next_block))
                .filter(|&block| block < blocks)
                .ok_or("a table's index has too many blocks")?;
            let hash = KeyHash(input.u64().ok_or(SHORT)?);
            if index.hashes.last().is_some_and(|&last| last > hash) {
                return Err("a table's index is not sorted");
            }
            let key = if skipped & 1 == 1 {
                let length = input.short().ok_or(SHORT)?;
                let length = usize::try_from(length).map_err(|_| SHORT)?;
                Some(input.take(length).ok_or(SHORT)?)
            } else {
                None
            };
            index.add(block, hash, key);
            next_block = block + 1;
        }
        if !input.0.is_empty() {
            return Err("a table's index is too long");
        }
        index.hashes.shrink_to_fit();
        index.blocks.shrink_to_fit();
        index.keys.shrink_to_fit();
        Ok(index)
    }

    /// About how many bytes of memory it takes.
    pub fn memory(&self) -> usize {
        self.hashes.capacity() * size_of::<KeyHash>()
            + self.blocks.capacity() * size_of::<u32>()
            + self.keys.capacity() * size_of::<(u32, Key)>()
            + self.keys.iter().map(|(_, key)| key.len()).sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use staticdb_types::testing::{Random, odd_key};

    /// Checks every key, also missing ones, against a list of what starts where.
    #[test]
    fn it_finds_the_right_block() {
        let key = |number: usize| match number % 4 {
            0 => odd_key(number),
            _ => Key::from(format!("{number:02}").as_bytes()),
        };
        for seed in 0..2000 {
            let mut random = Random(seed);
            // Few hashes and keys, so that many are the same.
            let hashes = 1 + random.below(6);
            let mut objects: Vec<_> = (0..random.below(40))
                .map(|_| {
                    let hash = KeyHash(random.below(hashes) as u64 * 2 + 1);
                    (hash, key(random.below(50) * 2))
                })
                .collect();
            objects.sort();
            objects.dedup();
            let (mut index, mut starts) = (Index::default(), Vec::new());
            let mut block = 0;
            let mut before: Option<&(KeyHash, Key)> = None;
            let gaps = random.chance(50);
            for object in &objects {
                let is_first = starts.last().is_none_or(|&(_, last)| last != block);
                if is_first {
                    let same = before.is_some_and(|before| before.0 == object.0);
                    index.add(block, object.0, same.then_some(&object.1));
                }
                starts.push((object, block));
                before = Some(object);
                if random.chance(40) {
                    block += 1 + u32::try_from(random.below(1 + usize::from(gaps) * 3)).unwrap();
                }
            }

            let mut bytes = Vec::new();
            index.write(&mut bytes);
            assert_eq!(Index::read(&bytes, block + 1).unwrap(), index);

            for hash in 0..=2 * hashes as u64 + 1 {
                for number in 0..=100 {
                    let target = (KeyHash(hash), key(number));
                    let found = index.find(target.0, &target.1);
                    if let Some((_, block)) = starts.iter().find(|(object, _)| **object == target) {
                        assert_eq!(found, Some(*block), "seed {seed}, {target:?}");
                    }
                    // A missing key can give any block, but only one that exists.
                    assert!(found.is_none_or(|at| starts.iter().any(|&(_, block)| block == at)));
                }
            }
        }
    }

    #[test]
    fn dense_tables_take_eight_bytes_per_block() {
        let mut index = Index::default();
        for block in 0..1000 {
            index.add(block, KeyHash(u64::from(block)), None);
        }
        let mut bytes = Vec::new();
        index.write(&mut bytes);
        assert_eq!(bytes.len(), 2 + 9 * 1000);
        assert_eq!(Index::read(&bytes, 1000).unwrap().memory(), 8 * 1000);
    }

    #[test]
    fn nonsense_is_an_error() {
        let mut index = Index::default();
        index.add(0, KeyHash(5), None);
        index.add(2, KeyHash(5), Some(b"key"));
        index.add(7, KeyHash(6), None);
        let mut bytes = Vec::new();
        index.write(&mut bytes);
        assert_eq!(Index::read(&bytes, 8).unwrap(), index);
        assert!(Index::read(&bytes, 7).is_err());
        for cut in 0..bytes.len() {
            assert!(Index::read(&bytes[..cut], 8).is_err(), "cut {cut}");
        }
        assert!(Index::read(&[&bytes[..], &[0]].concat(), 8).is_err());
        // It says that it has very many entries, but there are none. That must not take any memory.
        let mut empty = Vec::new();
        write_short(&mut empty, u64::MAX);
        assert!(Index::read(&empty, 8).is_err());
        for at in 0..bytes.len() {
            for value in [0, 1, 0x7F, 0xFF] {
                let mut bad = bytes.clone();
                bad[at] = value;
                // Some of these are still well-formed. This only checks for panics.
                let _ = Index::read(&bad, 8);
            }
        }
    }
}
