//! Reading and writing numbers and bytes, for all file formats.
//!
//! Nothing that is read from a disk is trusted.

/// What is wrong with the bytes.
pub type Problem = &'static str;

/// Writes a number in as few bytes as it needs: 7 bits in each, lowest first, and the
/// top bit set in all but the last.
pub fn write_short(out: &mut Vec<u8>, mut number: u64) {
    while number >= 0x80 {
        out.push(number.to_le_bytes()[0] | 0x80);
        number >>= 7;
    }
    out.push(number.to_le_bytes()[0]);
}

/// Bytes that are read from the front.
#[derive(Debug, Clone)]
pub struct Input<'a>(pub &'a [u8]);

impl<'a> Input<'a> {
    pub fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    pub fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    pub fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    pub fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }

    /// A number from [`write_short`].
    pub fn short(&mut self) -> Option<u64> {
        let mut number = 0;
        for shift in (0..64).step_by(7) {
            let [byte] = self.array()?;
            let bits = u64::from(byte & 0x7F);
            if bits << shift >> shift != bits {
                return None;
            }
            number |= bits << shift;
            if byte < 0x80 {
                return Some(number);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_numbers_come_back() {
        let mut numbers = vec![0, 1, 0x7F, 0x80, 300, u64::from(u32::MAX), u64::MAX];
        numbers.extend((0..64).map(|bit| 1 << bit));
        for number in numbers {
            let mut out = Vec::new();
            write_short(&mut out, number);
            let bits = 64 - (number | 1).leading_zeros() as usize;
            assert_eq!(out.len(), bits.div_ceil(7), "{number}");
            for cut in 0..out.len() {
                assert_eq!(Input(&out[..cut]).short(), None);
            }
            out.push(9);
            let mut input = Input(&out);
            assert_eq!(input.short(), Some(number));
            assert_eq!(input.0, [9]);
        }
        // These would need more than 64 bits.
        assert_eq!(Input(&[0xFF; 20]).short(), None);
        let too_large = [&[0xFF; 9][..], &[2]].concat();
        assert_eq!(Input(&too_large).short(), None);
    }
}
