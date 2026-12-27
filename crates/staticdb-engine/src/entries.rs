//! The entries of the WAL: commits, and notes about joint commits. The layouts are described
//! under "File formats" in the design document.

use crate::changes::{Change, Changes};
use crate::handover::{Handover, HandoverInfo};
use crate::stored::{Pointer, Stored};
use staticdb_disk::{Group, OwnerId, SlotRange, read_ranges, write_ranges};
use staticdb_joint::{JointHead, Settled, read_joint_no, write_joint_no};
use staticdb_types::{CommitNo, DataType, Input, Object, Problem};

/// The most that the changes of one commit can take.
pub const MAX_CHANGES: usize = 64 << 20;
/// The most that the entries of one group can take. One commit always fits.
pub const MAX_ENTRIES: usize = MAX_CHANGES + MOST_ENTRY_HEAD;

const ENTRY_HEAD: usize = 16;
/// What a part of a joint commit over 1000 stores takes on top of its changes.
pub const MOST_ENTRY_HEAD: usize = ENTRY_HEAD + 20 + 4 * 1000;
pub const CHANGE_HEAD: usize = 8;
/// The owner number and size of a large value, in front of its slot ranges.
pub const POINTER_HEAD: usize = 16;

const COMMIT: u8 = 1;
const JOINT_PART: u8 = 2;
const SETTLED: u8 = 3;
const PUT: u8 = 1;
const DELETE: u8 = 2;
const PUT_LARGE: u8 = 3;

/// Writes one entry for each commit.
pub fn write_commits<'a>(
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
pub fn write_settled(out: &mut Vec<u8>, settled: &Settled) {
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

/// The entries in a group of the WAL.
pub fn entries(group: &Group<'_>) -> Result<Vec<Entry>, Problem> {
    let mut input = Input(group.entries);
    let mut entries = Vec::new();
    while !input.0.is_empty() {
        entries.push(read_entry(&mut input)?);
    }
    Ok(entries)
}

/// One entry of the WAL.
#[derive(Debug, PartialEq, Eq)]
pub enum Entry {
    Commit(Commit),
    Settled(Settled),
}

/// One commit, read back from the WAL.
#[derive(Debug, PartialEq, Eq)]
pub struct Commit {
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
            let number = read_joint_no(&mut input).ok_or(SHORT)?;
            let count = input.u32().ok_or(SHORT)?;
            let mut stores = Vec::new();
            for _ in 0..count {
                stores.push(input.u32().ok_or(SHORT)?);
            }
            let stores = stores.into();
            joint = Some(JointHead { number, stores });
        }
        [SETTLED, 0, 0, 0] => {
            let up_to = read_joint_no(&mut input).ok_or(SHORT)?;
            let mut given_up = Vec::new();
            while !input.0.is_empty() {
                given_up.push(read_joint_no(&mut input).ok_or(SHORT)?);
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
            ranges = read_ranges(&mut input)?;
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

fn length(length: usize) -> [u8; 4] {
    u32::try_from(length)
        .expect("a group is far below 4 GiB")
        .to_le_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::{Upload, Uploaded};
    use crate::large::{Large, LargeInfo};
    use staticdb_disk::{GROUP_HEAD, Marker, write_group};
    use staticdb_joint::JointNo;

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
        let map = staticdb_disk::SlotMap::new(10);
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
        let entries = entries(group).unwrap().into_iter();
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

        let entries = entries(&Group::read(&out, MARKER).unwrap()).unwrap();
        let commit = Commit {
            number: CommitNo(8),
            joint: Some(head),
            changes: vec![("a".to_owned(), None, Vec::new())],
            handover: None,
        };
        assert_eq!(entries, [Entry::Settled(settled), Entry::Commit(commit)]);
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
            let group = Group { number: 1, entries };
            assert!(super::entries(&group).is_err(), "cut {cut}");
        }
        for at in 0..entries.len() {
            for value in [0, 1, 2, 3, 0x7F, 0xFF] {
                let mut bad = entries.to_vec();
                bad[at] = value;
                // Many of these are still well-formed. This only checks for panics.
                let _ = super::entries(&Group {
                    number: 1,
                    entries: &bad,
                });
            }
        }
    }
}
