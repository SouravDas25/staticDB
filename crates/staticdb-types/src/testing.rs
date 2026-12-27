//! For the tests of all crates.

use crate::object::{Key, MAX_KEY};

/// Repeatable random numbers (`SplitMix64`), so that a failed test can be run again.
#[derive(Debug, Clone)]
pub struct Random(pub u64);

impl Random {
    #[expect(clippy::should_implement_trait, reason = "it never ends")]
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^ (x >> 31)
    }

    /// A number from 0 up to, but not including, `limit`.
    pub fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next() % limit as u64).unwrap()
    }

    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub fn bytes(&mut self, count: usize) -> Vec<u8> {
        (0..count).map(|_| self.next().to_le_bytes()[0]).collect()
    }
}

/// A key that is made of these parts.
pub fn joined(parts: &[&[u8]]) -> Key {
    Key::from(&parts.concat()[..])
}

/// A key for each number, all of them different. They only have bytes that are easy to get
/// wrong. Most are not text, many are the start of another one, and some have a group in braces.
pub fn odd_key(mut number: usize) -> Key {
    const BYTES: [u8; 6] = [0x00, 0xFF, b'{', b'}', 0xC3, b'a'];
    let mut key = Vec::new();
    loop {
        key.push(BYTES[number % BYTES.len()]);
        match (number / BYTES.len()).checked_sub(1) {
            Some(rest) => number = rest,
            None => return Key::from(&key[..]),
        }
    }
}

/// The start of a key in a group whose name is not text. No [`odd_key`] starts like this.
pub const ODD_GROUP: &[u8] = b"{\xFE\0}";

/// Every kind of key: each byte alone, all of them together, the longest ones, one that is the
/// start of another, and a large group. They are in order.
pub fn all_kinds_of_keys() -> Vec<Key> {
    let every_byte: Vec<u8> = (0..=u8::MAX).collect();
    let mut keys: Vec<_> = every_byte.iter().map(|&byte| Key::from([byte])).collect();
    keys.extend((0..300).map(odd_key));
    keys.extend((0..300).map(|number| joined(&[ODD_GROUP, &odd_key(number)])));
    for byte in [0x00, 0xFF] {
        keys.extend([MAX_KEY - 1, MAX_KEY].map(|length| Key::from(&vec![byte; length][..])));
    }
    let longest = [ODD_GROUP, &every_byte.repeat(MAX_KEY / 256 + 1)].concat();
    keys.extend([&every_byte[..], &longest[..MAX_KEY]].map(Key::from));
    keys.sort();
    keys.dedup();
    keys
}
