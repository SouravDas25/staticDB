//! Turns bytes on disk into types and back. The layouts are described under
//! "File formats" in the design document.
//!
//! Nothing here touches a file, and nothing read from disk is trusted.

use std::ops::Range;

use crate::handover::{Handover, HandoverInfo};
use crate::joint::{JointHead, JointNo, Settled};
use crate::object::{Change, Changes, CommitNo, DataType, Object, Pointer, Stored};
use crate::pages::OwnerId;
use crate::slots::SlotRange;

pub(crate) const MAX_KEY: usize = u16::MAX as usize;
pub(crate) const MAX_LABEL: usize = u8::MAX as usize;
/// The most that the changes of one commit can take.
pub(crate) const MAX_CHANGES: usize = 64 << 20;
/// The most that the entries of one group can take. One commit always fits.
pub(crate) const MAX_ENTRIES: usize = MAX_CHANGES + MOST_ENTRY_HEAD;

pub(crate) const HEADER: usize = 40;
pub(crate) const GROUP_HEAD: usize = 24;
const ENTRY_HEAD: usize = 16;
/// What a part of a joint commit over 1000 stores takes on top of its changes.
pub(crate) const MOST_ENTRY_HEAD: usize = ENTRY_HEAD + 20 + 4 * 1000;
pub(crate) const CHANGE_HEAD: usize = 8;
/// The owner number and size of a large value, in front of its slot ranges.
pub(crate) const POINTER_HEAD: usize = 16;
pub(crate) const RANGE: usize = 8;

const SIGNATURE: [u8; 8] = [0x89, b'S', b'D', b'B', 0x0D, 0x0A, 0x1A, 0x0A];
const VERSION: u16 = 2;
const COMMIT: u8 = 1;
const JOINT_PART: u8 = 2;
const SETTLED: u8 = 3;
const PUT: u8 = 1;
const DELETE: u8 = 2;
const PUT_LARGE: u8 = 3;

/// What is wrong with the bytes.
pub(crate) type Problem = &'static str;

/// Random bytes in the header of a WAL or manifest file that start each of its groups.
/// They keep data inside a value from being taken for a group.
pub(crate) type Marker = [u8; 8];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileKind {
    Wal = 1,
    Manifest = 2,
    Pages = 3,
    Store = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileHeader {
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

/// The contents of the `STORE` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoreFile {
    pub database_id: [u8; 16],
    pub hash_secret: [u8; 16],
    pub members: Members,
}

/// Which stores belong to a database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Members {
    /// The list with the highest version is right. 0 means that the database is still being
    /// made.
    pub version: u64,
    /// The number of the next store that is added.
    pub next_no: u32,
    /// The number and the random id of each store.
    pub stores: Vec<(u32, StoreId)>,
}

/// Random bytes that tell a store from any other.
pub(crate) type StoreId = [u8; 16];

impl StoreFile {
    pub fn encode(&self, store_no: u32) -> Vec<u8> {
        let header = FileHeader {
            kind: FileKind::Store,
            file_no: 0,
            marker: [0; 8],
            store_no,
        };
        let mut out = header.encode().to_vec();
        out.extend_from_slice(&self.database_id);
        out.extend_from_slice(&self.hash_secret);
        out.extend_from_slice(&self.members.version.to_le_bytes());
        out.extend_from_slice(&self.members.next_no.to_le_bytes());
        out.extend_from_slice(&length(self.members.stores.len()));
        for (number, id) in &self.members.stores {
            out.extend_from_slice(&number.to_le_bytes());
            out.extend_from_slice(id);
        }
        let checksum = crc32fast::hash(&out[HEADER..]);
        out.extend_from_slice(&checksum.to_le_bytes());
        out
    }

    /// Also gives the number of the store that the file belongs to.
    pub fn read(bytes: &[u8]) -> Result<(u32, Self), Problem> {
        const SHORT: Problem = "the file is too short";
        let store_no = bytes.get(32..36).ok_or(SHORT)?;
        let store_no = u32::from_le_bytes(store_no.try_into().expect("4 bytes"));
        FileHeader::read(bytes, FileKind::Store, 0, store_no)?;
        let checked = bytes.len().checked_sub(4).filter(|end| *end >= HEADER);
        let (checked, checksum) = bytes[HEADER..].split_at(checked.ok_or(SHORT)? - HEADER);
        if checksum != crc32fast::hash(checked).to_le_bytes() {
            return Err("the checksum is wrong");
        }
        let mut input = Input(checked);
        let database_id = input.array().ok_or(SHORT)?;
        let hash_secret = input.array().ok_or(SHORT)?;
        let version = input.u64().ok_or(SHORT)?;
        let next_no = input.u32().ok_or(SHORT)?;
        let count = input.u32().ok_or(SHORT)?;
        let mut stores = Vec::new();
        for _ in 0..count {
            stores.push((input.u32().ok_or(SHORT)?, input.array().ok_or(SHORT)?));
        }
        if !input.0.is_empty() {
            return Err("the file is too long");
        }
        if !stores.is_sorted_by(|(a, _), (b, _)| a < b)
            || stores.last().is_none_or(|(last, _)| *last >= next_no)
        {
            return Err("the list of stores makes no sense");
        }
        let members = Members {
            version,
            next_no,
            stores,
        };
        let store = Self {
            database_id,
            hash_secret,
            members,
        };
        Ok((store_no, store))
    }
}

/// Writes one group to the end of `out`. `write` adds its entries.
pub(crate) fn write_group(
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

/// Writes one entry for each commit.
pub(crate) fn write_commits<'a>(
    out: &mut Vec<u8>,
    commits: impl IntoIterator<Item = (CommitNo, Option<&'a JointHead>, &'a Changes)>,
) {
    for (commit_no, joint, changes) in commits {
        let kind = if joint.is_some() { JOINT_PART } else { COMMIT };
        write_entry(out, commit_no, kind, |out| {
            if let Some(joint) = joint {
                write_joint_no(out, joint.number);
                out.extend_from_slice(&length(joint.stores.len()));
                for store in &*joint.stores {
                    out.extend_from_slice(&store.to_le_bytes());
                }
            }
            for (key, change) in changes.iter() {
                write_change(out, key, change);
            }
            if let Some(handover) = changes.handover() {
                let value = handover.encode();
                out.extend_from_slice(&[handover.kind(), 0, 0, 0]);
                out.extend_from_slice(&length(value.len()));
                out.extend_from_slice(&value);
            }
        });
    }
}

/// Writes the entry that says which joint commits are settled.
pub(crate) fn write_settled(out: &mut Vec<u8>, settled: &Settled) {
    write_entry(out, CommitNo(0), SETTLED, |out| {
        write_joint_no(out, settled.up_to);
        for number in &settled.given_up {
            write_joint_no(out, *number);
        }
    });
}

fn write_entry(out: &mut Vec<u8>, commit_no: CommitNo, kind: u8, write: impl FnOnce(&mut Vec<u8>)) {
    out.extend_from_slice(&commit_no.0.to_le_bytes());
    out.extend_from_slice(&[kind, 0, 0, 0]);
    out.extend_from_slice(&[0; 4]); // The length is filled in below.
    let start = out.len();
    write(out);
    let length = length(out.len() - start);
    out[start - 4..start].copy_from_slice(&length);
}

pub(crate) fn write_joint_no(out: &mut Vec<u8>, number: JointNo) {
    out.extend_from_slice(&number.opening.to_le_bytes());
    out.extend_from_slice(&number.count.to_le_bytes());
}

fn write_change(out: &mut Vec<u8>, key: &str, change: &Change) {
    let mut place = Vec::new();
    let (kind, data_type, value) = match change {
        Change::Delete => (DELETE, &DataType::Block, &[][..]),
        Change::Set(object) => (PUT, &object.data_type, &object.bytes[..]),
        Change::SetLarge(data_type, large) => {
            place.extend_from_slice(&large.owner().0.to_le_bytes());
            place.extend_from_slice(&large.size().to_le_bytes());
            write_ranges(&mut place, large.ranges());
            (PUT_LARGE, data_type, &place[..])
        }
    };
    let label = match data_type {
        DataType::Block => "",
        label @ DataType::Label(_) => label.as_str(),
    };
    out.push(kind);
    out.push(u8::try_from(label.len()).expect("labels are checked when they are made"));
    let key_length = u16::try_from(key.len()).expect("keys are checked by Changes");
    out.extend_from_slice(&key_length.to_le_bytes());
    out.extend_from_slice(&length(value.len()));
    out.extend_from_slice(key.as_bytes());
    out.extend_from_slice(label.as_bytes());
    out.extend_from_slice(value);
}

pub(crate) fn write_ranges(out: &mut Vec<u8>, ranges: &[SlotRange]) {
    for range in ranges {
        out.extend_from_slice(&range.first.to_le_bytes());
        out.extend_from_slice(&range.count.to_le_bytes());
    }
}

fn length(length: usize) -> [u8; 4] {
    u32::try_from(length)
        .expect("a group is far below 4 GiB")
        .to_le_bytes()
}

/// A group whose checksum is right.
#[derive(Debug)]
pub(crate) struct Group<'a> {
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

    /// The entries in this group.
    pub fn entries(&self) -> Result<Vec<Entry>, Problem> {
        let mut input = Input(self.entries);
        let mut entries = Vec::new();
        while !input.0.is_empty() {
            entries.push(read_entry(&mut input)?);
        }
        Ok(entries)
    }
}

/// Where groups with a number above `group_no` start in `bytes`.
pub(crate) fn find_later_group(
    bytes: &[u8],
    marker: Marker,
    group_no: u64,
) -> Option<Range<usize>> {
    (0..bytes.len().saturating_sub(GROUP_HEAD - 1))
        .filter(|&at| bytes[at..at + 8] == marker)
        .find_map(|at| {
            let group = Group::read(&bytes[at..], marker)?;
            (group.number > group_no).then(|| at..at + group.size())
        })
}

/// One entry of the WAL.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    Commit(Commit),
    Settled(Settled),
}

/// One commit, read back from the WAL.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Commit {
    pub number: CommitNo,
    /// Set if other stores have a part of it too.
    pub joint: Option<JointHead>,
    /// `None` deletes the key.
    pub changes: Vec<(String, Option<Stored>, Vec<SlotRange>)>,
    pub handover: Option<HandoverInfo>,
}

fn read_entry(input: &mut Input<'_>) -> Result<Entry, Problem> {
    const SHORT: Problem = "a commit is cut off";
    let number = CommitNo(input.u64().ok_or(SHORT)?);
    let kind: [u8; 4] = input.array().ok_or(SHORT)?;
    let size = input.u32().ok_or(SHORT)? as usize;
    let mut input = Input(input.take(size).ok_or(SHORT)?);
    let mut joint = None;
    match kind {
        [COMMIT, 0, 0, 0] => {}
        [JOINT_PART, 0, 0, 0] => {
            let number = input.joint_no().ok_or(SHORT)?;
            let count = input.u32().ok_or(SHORT)?;
            let mut stores = Vec::new();
            for _ in 0..count {
                stores.push(input.u32().ok_or(SHORT)?);
            }
            let stores = stores.into();
            joint = Some(JointHead { number, stores });
        }
        [SETTLED, 0, 0, 0] => {
            let up_to = input.joint_no().ok_or(SHORT)?;
            let mut given_up = Vec::new();
            while !input.0.is_empty() {
                given_up.push(input.joint_no().ok_or(SHORT)?);
            }
            return Ok(Entry::Settled(Settled { up_to, given_up }));
        }
        _ => return Err("an entry is of an unknown kind"),
    }
    let mut changes = Vec::new();
    let mut handover = None;
    while let Some(&kind) = input.0.first() {
        if ![Handover::GIVE, Handover::TAKE].contains(&kind) {
            changes.push(read_change(&mut input)?);
            continue;
        }
        if input.u32() != Some(kind.into()) || joint.is_none() || handover.is_some() {
            return Err("a handover is in the wrong place");
        }
        let size = input.u32().ok_or(SHORT)? as usize;
        let value = input.take(size).ok_or(SHORT)?;
        handover = Some(HandoverInfo::read(kind, value)?);
    }
    Ok(Entry::Commit(Commit {
        number,
        joint,
        changes,
        handover,
    }))
}

/// Gives the key, what is saved for it, and the slots of a large value.
fn read_change(input: &mut Input<'_>) -> Result<(String, Option<Stored>, Vec<SlotRange>), Problem> {
    const SHORT: Problem = "a change is cut off";
    let [kind, label_length] = input.array().ok_or(SHORT)?;
    let key_length = u16::from_le_bytes(input.array().ok_or(SHORT)?);
    let value_length = input.u32().ok_or(SHORT)? as usize;
    let key = input.take(key_length.into()).ok_or(SHORT)?;
    let label = input.take(label_length.into()).ok_or(SHORT)?;
    let value = input.take(value_length).ok_or(SHORT)?;

    let key = str::from_utf8(key).map_err(|_| "a key is not UTF-8")?;
    if key.is_empty() {
        return Err("a key is empty");
    }
    let data_type = if label.is_empty() {
        DataType::Block
    } else {
        str::from_utf8(label)
            .ok()
            .and_then(|label| DataType::label(label).ok())
            .ok_or("a data type is not printable ASCII")?
    };
    let mut ranges = Vec::new();
    let stored = match kind {
        PUT => Some(Stored::Small(Object {
            data_type,
            bytes: value.into(),
        })),
        DELETE if label.is_empty() && value.is_empty() => None,
        PUT_LARGE => {
            let mut input = Input(value);
            let owner = OwnerId(input.u64().ok_or(SHORT)?);
            let size = input.u64().ok_or(SHORT)?;
            ranges = input.ranges()?;
            Some(Stored::Large(Pointer {
                data_type,
                owner,
                size,
            }))
        }
        _ => return Err("a change is of an unknown kind"),
    };
    Ok((key.to_owned(), stored, ranges))
}

/// Writes a number in as few bytes as it needs: 7 bits in each, lowest first, and the
/// top bit set in all but the last.
pub(crate) fn write_short(out: &mut Vec<u8>, mut number: u64) {
    while number >= 0x80 {
        out.push(number.to_le_bytes()[0] | 0x80);
        number >>= 7;
    }
    out.push(number.to_le_bytes()[0]);
}

/// Bytes that are read from the front.
#[derive(Debug, Clone)]
pub(crate) struct Input<'a>(pub &'a [u8]);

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

    pub fn joint_no(&mut self) -> Option<JointNo> {
        Some(JointNo {
            opening: self.u64()?,
            count: self.u64()?,
        })
    }

    /// All the rest, as slot ranges.
    pub fn ranges(&mut self) -> Result<Vec<SlotRange>, Problem> {
        let mut ranges = Vec::with_capacity(self.0.len() / RANGE);
        while !self.0.is_empty() {
            let mut number = || self.u32().ok_or("a slot range is cut off");
            ranges.push(SlotRange {
                first: number()?,
                count: number()?,
            });
        }
        Ok(ranges)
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
    use crate::large::{Large, LargeInfo};
    use crate::object::{Upload, Uploaded};

    const MARKER: Marker = *b"\xFFmarker!";

    fn sample() -> Changes {
        let mut changes = Changes::new();
        changes.set("empty", *b"", DataType::Block).unwrap();
        let png = DataType::label("image/png").unwrap();
        changes.set("photo", *b"\x89PNG", png).unwrap();
        changes.delete("schlüssel").unwrap();
        changes
    }

    #[test]
    fn large_values_are_saved_as_their_place() {
        let map = crate::slots::SlotMap::new(10);
        let ranges = [
            SlotRange { first: 2, count: 3 },
            SlotRange { first: 9, count: 1 },
        ];
        let info = LargeInfo {
            owner: OwnerId(77),
            size: 200_000,
            ranges: ranges.to_vec(),
        };
        let large = Large::new(&info, map.claim(&ranges).unwrap());
        let mut changes = Changes::new();
        let text = DataType::label("text").unwrap();
        let upload = Upload(Uploaded::Large(large.into()));
        changes.set_uploaded("ab", upload, text.clone()).unwrap();
        let mut out = Vec::new();
        write_commit_group(&mut out, 7, [(CommitNo(9), None, &changes)]);
        // The change follows the heads of the group and the entry.
        assert_eq!(out.len(), 40 + 8 + 2 + 4 + 32);
        assert_eq!(out[40..48], [3, 4, 2, 0, 32, 0, 0, 0]);
        assert_eq!(&out[48..54], b"abtext");
        assert_eq!(out[54..62], 77_u64.to_le_bytes());
        assert_eq!(out[62..70], 200_000_u64.to_le_bytes());
        let numbers = [2_u32, 3, 9, 1].map(u32::to_le_bytes).concat();
        assert_eq!(out[70..], numbers);

        let commits = commits_in(&Group::read(&out, MARKER).unwrap());
        let expected = Stored::Large(Pointer {
            data_type: text,
            owner: OwnerId(77),
            size: 200_000,
        });
        let change = ("ab".to_owned(), Some(expected), ranges.to_vec());
        assert_eq!(commits[0].changes, [change]);
    }

    fn write_commit_group<'a>(
        out: &mut Vec<u8>,
        group_no: u64,
        commits: impl IntoIterator<Item = (CommitNo, Option<&'a JointHead>, &'a Changes)>,
    ) {
        write_group(out, MARKER, group_no, |out| write_commits(out, commits));
    }

    fn commits_in(group: &Group<'_>) -> Vec<Commit> {
        let entries = group.entries().unwrap().into_iter();
        let commits = entries.map(|entry| match entry {
            Entry::Commit(commit) => commit,
            Entry::Settled(_) => panic!("there are only commits"),
        });
        commits.collect()
    }

    #[test]
    fn joint_commits_come_back() {
        let number = |opening, count| JointNo { opening, count };
        let head = JointHead {
            number: number(3, 4),
            stores: [1, 5].into(),
        };
        let mut changes = Changes::new();
        changes.delete("a").unwrap();
        let settled = Settled {
            up_to: number(3, 2),
            given_up: vec![number(2, 9), number(3, 1)],
        };
        let mut out = Vec::new();
        write_group(&mut out, MARKER, 1, |out| {
            write_settled(out, &settled);
            write_commits(out, [(CommitNo(8), Some(&head), &changes)]);
        });
        // The note comes first.
        assert_eq!(
            out[24..40],
            [0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 48, 0, 0, 0]
        );
        assert_eq!(
            out[40..56],
            [3, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]
        );
        let part = &out[24 + 16 + 48..];
        assert_eq!(
            part[..16],
            [8, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 37, 0, 0, 0]
        );
        assert_eq!(
            part[16..32],
            [3, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(part[32..44], [2, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0]);
        assert_eq!(part[44..], [2, 0, 1, 0, 0, 0, 0, 0, b'a']);

        let entries = Group::read(&out, MARKER).unwrap().entries().unwrap();
        let commit = Commit {
            number: CommitNo(8),
            joint: Some(head),
            changes: vec![("a".to_owned(), None, Vec::new())],
            handover: None,
        };
        assert_eq!(entries, [Entry::Settled(settled), Entry::Commit(commit)]);
    }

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

    #[test]
    fn the_layout_matches_the_design() {
        let mut changes = Changes::new();
        let text = DataType::label("text").unwrap();
        changes.set("ab", *b"xyz", text).unwrap();
        let mut out = Vec::new();
        write_commit_group(&mut out, 7, [(CommitNo(9), None, &changes)]);

        assert_eq!(out.len(), 24 + 16 + 8 + 2 + 4 + 3);
        assert_eq!(out[0..8], MARKER);
        assert_eq!(out[8..12], crc32fast::hash(&out[12..]).to_le_bytes());
        assert_eq!(out[12..16], 33_u32.to_le_bytes());
        assert_eq!(out[16..24], 7_u64.to_le_bytes());
        // The entry.
        assert_eq!(out[24..32], 9_u64.to_le_bytes());
        assert_eq!(out[32..36], [1, 0, 0, 0]);
        assert_eq!(out[36..40], 17_u32.to_le_bytes());
        // The change.
        assert_eq!(out[40..48], [1, 4, 2, 0, 3, 0, 0, 0]);
        assert_eq!(&out[48..], b"abtextxyz");
    }

    #[test]
    fn groups_come_back_unchanged() {
        let changes = sample();
        let mut out = b"before".to_vec();
        let commits = [
            (CommitNo(5), None, &changes),
            (CommitNo(6), None, &Changes::new()),
        ];
        write_commit_group(&mut out, 3, commits);
        out.extend_from_slice(b"after");

        let group = Group::read(&out[6..], MARKER).unwrap();
        assert_eq!((group.number, group.size()), (3, out.len() - 11));
        let read = commits_in(&group);
        assert_eq!(read.len(), 2);
        assert_eq!([read[0].number, read[1].number], [CommitNo(5), CommitNo(6)]);
        let expected: Vec<_> = changes
            .iter()
            .map(|(key, change)| (key.to_owned(), change.stored(), Vec::new()))
            .collect();
        assert_eq!(read[0].changes, expected);
        assert!(read[1].changes.is_empty());
    }

    #[test]
    fn a_changed_or_cut_group_is_never_accepted() {
        let changes = sample();
        let mut out = Vec::new();
        write_commit_group(&mut out, 1, [(CommitNo(1), None, &changes)]);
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

    /// Bytes that pass the checksum can still be nonsense from another version. They
    /// must give an error and never a panic.
    #[test]
    fn nonsense_inside_a_group_is_an_error() {
        let changes = sample();
        let mut out = Vec::new();
        write_commit_group(&mut out, 1, [(CommitNo(1), None, &changes)]);
        let entries = &out[GROUP_HEAD..];
        for cut in 1..entries.len() {
            let entries = &entries[..cut];
            assert!(Group { number: 1, entries }.entries().is_err(), "cut {cut}");
        }
        for at in 0..entries.len() {
            for value in [0, 1, 2, 3, 0x7F, 0xFF] {
                let mut bad = entries.to_vec();
                bad[at] = value;
                // Many of these are still well-formed. This only checks for panics.
                let _ = Group {
                    number: 1,
                    entries: &bad,
                }
                .entries();
            }
        }
    }

    #[test]
    fn later_groups_are_found_anywhere() {
        let changes = sample();
        let mut out = vec![0xFF; 100];
        write_commit_group(&mut out, 4, [(CommitNo(1), None, &changes)]);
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

    #[test]
    fn the_store_file_is_checked() {
        let store = StoreFile {
            database_id: [1; 16],
            hash_secret: [2; 16],
            members: Members {
                version: 3,
                next_no: 9,
                stores: vec![(1, [3; 16]), (4, [4; 16])],
            },
        };
        let bytes = store.encode(4);
        assert_eq!(bytes.len(), HEADER + 48 + 2 * 20 + 4);
        assert_eq!(StoreFile::read(&bytes), Ok((4, store.clone())));
        for bad in [vec![], vec![(9, [3; 16])], vec![(4, [3; 16]), (4, [4; 16])]] {
            let mut store = store.clone();
            store.members.stores = bad;
            assert!(StoreFile::read(&store.encode(4)).is_err());
        }
        for bit in 0..bytes.len() * 8 {
            let mut bad = bytes.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(StoreFile::read(&bad).is_err());
        }
        for cut in 0..bytes.len() {
            assert!(StoreFile::read(&bytes[..cut]).is_err());
        }
    }
}
