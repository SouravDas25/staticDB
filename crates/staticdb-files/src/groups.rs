//! What every file starts with, and the groups that the WAL and the manifest are made of. The
//! layouts are described under "File formats" in the design document.

use std::ops::Range;

use staticdb_types::{Input, Problem};

/// The size of the header.
pub const HEADER: usize = 40;
/// The size of what comes before the entries of a group.
pub const GROUP_HEAD: usize = 24;

const SIGNATURE: [u8; 8] = [0x89, b'S', b'D', b'B', 0x0D, 0x0A, 0x1A, 0x0A];
const VERSION: u16 = 10;

/// Random bytes in the header of a WAL or manifest file that start each of its groups.
/// They keep data inside a value from being taken for a group.
pub type Marker = [u8; 8];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Wal = 1,
    Manifest = 2,
    Pages = 3,
    Store = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileHeader {
    pub kind: FileKind,
    pub file_no: u64,
    pub marker: Marker,
    pub store_no: u32,
}

impl FileHeader {
    pub fn encode(&self) -> [u8; HEADER] {
        let mut out = [0; HEADER];
        out[0..8].copy_from_slice(&SIGNATURE);
        out[8..10].copy_from_slice(&VERSION.to_le_bytes());
        out[10] = self.kind as u8;
        // 11: reserved. 12 to 16: flags. Both are 0 for now.
        out[16..24].copy_from_slice(&self.file_no.to_le_bytes());
        out[24..32].copy_from_slice(&self.marker);
        out[32..36].copy_from_slice(&self.store_no.to_le_bytes());
        let checksum = crc32fast::hash(&out[..36]);
        out[36..40].copy_from_slice(&checksum.to_le_bytes());
        out
    }

    /// Reads a header and returns its marker. It has to be of this kind, and belong
    /// to this file and store.
    pub fn read(
        bytes: &[u8],
        kind: FileKind,
        file_no: u64,
        store_no: u32,
    ) -> Result<Marker, Problem> {
        let head = bytes.get(..HEADER).ok_or("the file is too short")?;
        if head[..8] != SIGNATURE {
            return Err("this is not a StaticDB file");
        }
        let marker = head[24..32].try_into().expect("8 bytes");
        let expected = Self {
            kind,
            file_no,
            marker,
            store_no,
        };
        if head == expected.encode() {
            return Ok(marker);
        }
        // Find out why, for a useful message.
        let checksum = u32::from_le_bytes(head[36..40].try_into().expect("4 bytes"));
        Err(if checksum != crc32fast::hash(&head[..36]) {
            "the header's checksum is wrong"
        } else if head[8..10] != VERSION.to_le_bytes() || head[11..16] != [0; 5] {
            "the file was written by another version of StaticDB"
        } else {
            "the file belongs somewhere else"
        })
    }
}

/// Writes one group to the end of `out`. `write` adds its entries.
pub fn write_group(
    out: &mut Vec<u8>,
    marker: Marker,
    group_no: u64,
    write: impl FnOnce(&mut Vec<u8>),
) {
    let start = out.len();
    out.extend_from_slice(&marker);
    out.extend_from_slice(&[0; 8]); // The checksum and length are filled in below.
    out.extend_from_slice(&group_no.to_le_bytes());
    write(out);
    let entries = length(out.len() - start - GROUP_HEAD);
    out[start + 12..start + 16].copy_from_slice(&entries);
    let checksum = crc32fast::hash(&out[start + 12..]);
    out[start + 8..start + 12].copy_from_slice(&checksum.to_le_bytes());
}

fn length(length: usize) -> [u8; 4] {
    u32::try_from(length)
        .expect("a group is far below 4 GiB")
        .to_le_bytes()
}

/// A group whose checksum is right.
#[derive(Debug)]
pub struct Group<'a> {
    pub number: u64,
    pub entries: &'a [u8],
}

impl<'a> Group<'a> {
    /// The group at the start of `bytes`, if it is complete and undamaged.
    pub fn read(bytes: &'a [u8], marker: Marker) -> Option<Self> {
        let mut input = Input(bytes);
        if input.array() != Some(marker) {
            return None;
        }
        let checksum = input.u32()?;
        let checked = input.0;
        let entries = input.u32()? as usize;
        let number = input.u64()?;
        let entries = input.take(entries)?;
        let checked = &checked[..GROUP_HEAD - 12 + entries.len()];
        (crc32fast::hash(checked) == checksum).then_some(Self { number, entries })
    }

    pub const fn size(&self) -> usize {
        GROUP_HEAD + self.entries.len()
    }
}

/// Where groups with a number above `group_no` start in `bytes`.
pub fn find_later_group(bytes: &[u8], marker: Marker, group_no: u64) -> Option<Range<usize>> {
    (0..bytes.len().saturating_sub(GROUP_HEAD - 1))
        .filter(|&at| bytes[at..at + 8] == marker)
        .find_map(|at| {
            let group = Group::read(&bytes[at..], marker)?;
            (group.number > group_no).then(|| at..at + group.size())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKER: Marker = *b"\xFFmarker!";

    #[test]
    fn a_changed_or_cut_group_is_never_accepted() {
        let mut out = Vec::new();
        write_group(&mut out, MARKER, 1, |out| {
            out.extend_from_slice(b"some entries")
        });
        for cut in 0..out.len() {
            assert!(Group::read(&out[..cut], MARKER).is_none());
        }
        for bit in 0..out.len() * 8 {
            let mut bad = out.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(Group::read(&bad, MARKER).is_none(), "bit {bit}");
        }
        assert!(Group::read(&out, *b"\xFFanother").is_none());
    }

    #[test]
    fn later_groups_are_found_anywhere() {
        let mut out = vec![0xFF; 100];
        write_group(&mut out, MARKER, 4, |out| {
            out.extend_from_slice(b"some entries")
        });
        let end = out.len();
        out.extend_from_slice(&MARKER);
        assert_eq!(find_later_group(&out, MARKER, 3), Some(100..end));
        assert_eq!(find_later_group(&out, MARKER, 4), None);
        assert_eq!(find_later_group(&out, *b"\xFFanother", 0), None);
        assert_eq!(find_later_group(&MARKER, MARKER, 0), None);
        assert_eq!(find_later_group(&[], MARKER, 0), None);
    }

    #[test]
    fn headers_only_fit_their_own_file() {
        let header = FileHeader {
            kind: FileKind::Wal,
            file_no: 12,
            marker: MARKER,
            store_no: 3,
        };
        let bytes = header.encode();
        assert_eq!(FileHeader::read(&bytes, FileKind::Wal, 12, 3), Ok(MARKER));
        assert!(FileHeader::read(&bytes, FileKind::Store, 12, 3).is_err());
        assert!(FileHeader::read(&bytes, FileKind::Wal, 13, 3).is_err());
        assert!(FileHeader::read(&bytes, FileKind::Wal, 12, 4).is_err());
        assert!(FileHeader::read(&bytes[..39], FileKind::Wal, 12, 3).is_err());
        for bit in 0..HEADER * 8 {
            let mut bad = bytes;
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(FileHeader::read(&bad, FileKind::Wal, 12, 3).is_err());
        }
    }

    /// Whatever changes in any file, the version has to change with it. Then nobody takes an older file
    /// for a damaged one.
    #[test]
    fn files_of_other_versions_are_refused() {
        let header = FileHeader {
            kind: FileKind::Store,
            file_no: 0,
            marker: [0; 8],
            store_no: 1,
        };
        for version in 8..12 {
            let mut bytes = header.encode();
            assert_eq!(bytes[8..10], [10, 0]);
            bytes[8] = version;
            let checksum = crc32fast::hash(&bytes[..36]);
            bytes[36..].copy_from_slice(&checksum.to_le_bytes());
            let expected = match version {
                10 => Ok([0; 8]),
                _ => Err("the file was written by another version of StaticDB"),
            };
            assert_eq!(FileHeader::read(&bytes, FileKind::Store, 0, 1), expected);
        }
    }
}
