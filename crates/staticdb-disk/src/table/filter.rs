//! A Bloom filter: says for certain that a key is not in a table, or that it may be.

/// With 10 bits and 7 probes, about 1 in 120 missing keys looks as if it was there.
const BITS_PER_KEY: usize = 10;
const PROBES: usize = 7;

/// No bytes at all means that there is no filter, so any key may be there.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Filter(pub Box<[u8]>);

impl Filter {
    /// A filter for the keys with these hashes.
    pub fn new(hashes: &[u64]) -> Self {
        let mut bytes = vec![0; (hashes.len() * BITS_PER_KEY).div_ceil(8)];
        for &hash in hashes {
            for bit in probes(hash, bytes.len()) {
                bytes[bit / 8] |= 1 << (bit % 8);
            }
        }
        Self(bytes.into())
    }

    pub fn may_contain(&self, hash: u64) -> bool {
        self.0.is_empty()
            || probes(hash, self.0.len()).all(|bit| self.0[bit / 8] & (1 << (bit % 8)) != 0)
    }
}

/// The bits that belong to a key.
fn probes(hash: u64, bytes: usize) -> impl Iterator<Item = usize> {
    // The keys of a shard all have similar hashes, so mix them first (`SplitMix64`).
    let mut x = hash;
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    let first = x ^ (x >> 31);
    let step = first.rotate_left(32) | 1;
    let bits = bytes as u128 * 8;
    (0..PROBES as u64).map(move |probe| {
        let at = u128::from(first.wrapping_add(step.wrapping_mul(probe)));
        usize::try_from((at * bits) >> 64).expect("it is less than the number of bits")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use staticdb_types::testing::Random;

    #[test]
    fn it_never_misses_a_key_and_is_rarely_wrong() {
        let mut random = Random(1);
        for (count, similar) in [(1, false), (100, false), (20_000, false), (20_000, true)] {
            // Similar hashes, as in one small shard.
            let mut hash = || random.next() >> if similar { 20 } else { 0 };
            let hashes: Vec<_> = (0..count).map(|_| hash()).collect();
            let filter = Filter::new(&hashes);
            assert!(hashes.iter().all(|&hash| filter.may_contain(hash)));
            if count > 1000 {
                let wrong = (0..100_000).filter(|_| filter.may_contain(hash())).count();
                assert!((400..1300).contains(&wrong), "{wrong} of 100,000");
            }
        }
        assert!(Filter::new(&[]).may_contain(5));
    }

    /// The filter is saved, so the bits of a key must never change.
    #[test]
    fn the_format_stays_the_same() {
        let filter = Filter::new(&[1, 2, u64::MAX]);
        assert_eq!(filter.0.len(), 4);
        let bits: Vec<_> = probes(1, 125).collect();
        assert_eq!(bits, [338, 400, 463, 526, 588, 651, 714]);
    }
}
