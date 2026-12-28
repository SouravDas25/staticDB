//! The entries of the WAL: commits, and notes about joint commits. The layouts are described
//! under "File formats" in the design document.

use crate::changes::{Change, Changes, MAX_CHANGES};
use crate::handover::HandoverInfo;
use crate::stored::{Pointer, Stored};
use staticdb_files::{Group, PlaceInfo};
use staticdb_joint::{JointHead, Settled, read_joint_no, write_joint_no};
use staticdb_types::{CommitNo, DataType, Input, Key, Object, Problem};

/// The most that the entries of one group can take. One commit always fits.
pub const MAX_ENTRIES: usize = MAX_CHANGES + MOST_ENTRY_HEAD;

const ENTRY_HEAD: usize = 16;
/// What a part of a joint commit over 1000 stores takes on top of its changes.
pub const MOST_ENTRY_HEAD: usize = ENTRY_HEAD + 20 + 4 * 1000;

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

fn write_change(out: &mut Vec<u8>, key: &[u8], change: &Change) {
    let mut place = Vec::new();
    let (kind, data_type, value) = match change {
        Change::Delete => (DELETE, &DataType::Block, &[][..]),
        Change::Set(object) => (PUT, &object.data_type, &object.bytes[..]),
        Change::SetLarge(data_type, large) => {
            large.info().write(&mut place);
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
    out.extend_from_slice(key);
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
    /// What is saved for each key, and the place of a large value. `None` deletes the key.
    pub changes: Vec<(Key, Option<Stored>, Option<PlaceInfo>)>,
    pub handover: Option<Box<HandoverInfo>>,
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
        if !HandoverInfo::has_kind(kind) {
            changes.push(read_change(&mut input)?);
            continue;
        }
        if input.u32() != Some(kind.into()) || handover.is_some() {
            return Err("a handover is in the wrong place");
        }
        let size = input.u32().ok_or(SHORT)? as usize;
        let value = input.take(size).ok_or(SHORT)?;
        let read = HandoverInfo::read(kind, value, joint.is_some())?;
        handover = Some(Box::new(read));
    }
    Ok(Entry::Commit(Commit {
        number,
        joint,
        changes,
        handover,
    }))
}

/// Gives the key, what is saved for it, and the place of a large value.
fn read_change(input: &mut Input<'_>) -> Result<(Key, Option<Stored>, Option<PlaceInfo>), Problem> {
    const SHORT: Problem = "a change is cut off";
    let [kind, label_length] = input.array().ok_or(SHORT)?;
    let key_length = u16::from_le_bytes(input.array().ok_or(SHORT)?);
    let value_length = input.u32().ok_or(SHORT)? as usize;
    let key = input.take(key_length.into()).ok_or(SHORT)?;
    let label = input.take(label_length.into()).ok_or(SHORT)?;
    let value = input.take(value_length).ok_or(SHORT)?;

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
    let mut place = None;
    let stored = match kind {
        PUT => Some(Stored::Small(Object {
            data_type,
            bytes: value.into(),
        })),
        DELETE if label.is_empty() && value.is_empty() => None,
        PUT_LARGE => {
            let info = place.insert(PlaceInfo::read(&mut Input(value))?);
            Some(Stored::Large(Pointer {
                data_type,
                owner: info.owner(),
                size: info.size(),
            }))
        }
        _ => return Err("a change is of an unknown kind"),
    };
    Ok((key.into(), stored, place))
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
    use crate::handover::{Copied, CopyInfo, Handover, Note, next_commit};
    use staticdb_files::fake::FakeDisk;
    use staticdb_files::testing::{SLOT, place_info};
    use staticdb_files::{GROUP_HEAD, Marker, OwnerId, Pages, Room, write_group};
    use staticdb_joint::JointNo;
    use staticdb_types::testing::all_kinds_of_keys;
    use staticdb_types::{ClearingNo, KeyId, Leaving, MoveNo, Moving, Partition};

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
        let disk = FakeDisk::new(1);
        Pages::create(&disk, 1).unwrap();
        let pages = Pages::open(std::sync::Arc::new(disk), 1, SLOT).unwrap();
        // Now the file is long enough.
        let mut other = pages.start();
        pages.reserve(&mut other, Room::For(10 * SLOT)).unwrap();
        drop(other);
        let info = place_info(OwnerId(77), 200_000, &[(2, 3), (9, 1)]);
        let large = pages.claim(&info).unwrap();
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
        let change = ((*b"ab").into(), Some(expected), Some(info));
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
            changes: vec![((*b"a").into(), None, None)],
            handover: None,
        };
        assert_eq!(entries, [Entry::Settled(settled), Entry::Commit(commit)]);
    }

    /// A copy from another store, without a table. Its large values are 100,000 bytes long.
    fn copied(disk: &FakeDisk, large: u32) -> (Copied, Vec<PlaceInfo>) {
        Pages::create(disk, 1).unwrap();
        let pages = Pages::open(std::sync::Arc::new(disk.clone()), 1, SLOT).unwrap();
        let mut other = pages.start();
        pages.reserve(&mut other, Room::For(10 * SLOT)).unwrap();
        drop(other);
        let infos = (0..large)
            .map(|at| place_info(OwnerId(70 + u64::from(at)), 100_000, &[(1 + 2 * at, 2)]));
        let infos: Vec<_> = infos.collect();
        let places = infos.iter().zip(20..).map(|(info, id)| {
            let place = pages.claim(info).unwrap();
            let hash = Partition(3).range().first;
            (KeyId(id), hash, std::sync::Arc::new(place))
        });
        let copied = Copied {
            moving: Moving {
                number: MoveNo {
                    opening: 1,
                    count: 2,
                },
                from: 5,
                ranges: [3, 7].map(Partition).into_iter().collect(),
                last_commit: CommitNo(6),
            },
            table: None,
            large: places.collect(),
            cleared: ClearingNo::MAX,
        };
        (copied, infos)
    }

    /// Each note is alone in its commit, and only one of them says by itself from where the numbers
    /// go on.
    #[test]
    fn notes_about_moves_come_back() {
        let disk = FakeDisk::new(1);
        let (copied, infos) = copied(&disk, 2);
        let moving = copied.moving.clone();
        let number = moving.number;
        let copy = CopyInfo {
            table: None,
            large: copied
                .large
                .iter()
                .zip(infos)
                .map(|((id, hash, _), info)| (*id, *hash, info))
                .collect(),
        };
        let leaving = Leaving {
            number,
            to: 8,
            ranges: moving.ranges.clone(),
        };
        let notes = [
            (7, 16 + 4 + 4 + 32, Note::Given(leaving)),
            (8, 16 + 8, Note::Owns(number, CommitNo(6))),
            (9, 16, Note::Dropped(number)),
            (10, 16, Note::Released(number)),
        ];
        let notes = notes.map(|(kind, size, note)| {
            let info = HandoverInfo::Note(note.clone());
            (kind, size, Handover::Note(note), info)
        });
        // The move, no table, and the two large values with their lengths.
        let size = 16 + 4 + 8 + 4 + 32 + 4 + 2 * (4 + 24 + 16 + 8);
        let first = (
            6,
            size,
            Handover::Copied(std::sync::Arc::new(copied)),
            HandoverInfo::Copied(moving, copy),
        );
        for (kind, size, handover, info) in std::iter::once(first).chain(notes) {
            let next = match handover.note() {
                Some(Note::Owns(..)) => 7,
                _ => 4,
            };
            assert_eq!(next_commit(CommitNo(3), handover.note()), CommitNo(next));
            assert_eq!(next_commit(CommitNo(9), handover.note()), CommitNo(10));
            let changes = Changes::handing_over(handover).unwrap();
            assert_eq!(changes.size(), 8 + size);
            let mut out = Vec::new();
            write_commits(&mut out, [(CommitNo(9), None, &changes)]);
            assert_eq!(out.len(), 16 + 8 + size);
            assert_eq!(out[16..20], [kind, 0, 0, 0]);
            assert_eq!(out[20..24], length(size));
            assert_eq!([24, 32].map(|at| out[at]), [1, 2]);
            let read = |entries: &[u8]| super::entries(&Group { number: 1, entries });
            let commit = Commit {
                number: CommitNo(9),
                joint: None,
                changes: Vec::new(),
                handover: Some(Box::new(info)),
            };
            assert_eq!(read(&out), Ok(vec![Entry::Commit(commit)]));
            // It is never cut off, longer, twice in a commit or a part of a joint one.
            let resized = |entry: &[u8]| {
                let mut entry = entry.to_vec();
                let rest = length(entry.len() - 16);
                entry[12..16].copy_from_slice(&rest);
                read(&entry)
            };
            for cut in 17..out.len() {
                assert!(resized(&out[..cut]).is_err(), "{kind}, cut {cut}");
            }
            assert!(resized(&[&out[..], &out[16..]].concat()).is_err());
            let mut longer = [&out[..], &[0; 3]].concat();
            longer[20..24].copy_from_slice(&length(size + 3));
            assert!(resized(&longer).is_err());
            let head = JointHead {
                number: JointNo::default(),
                stores: [1].into(),
            };
            let mut out = Vec::new();
            write_commits(&mut out, [(CommitNo(9), Some(&head), &changes)]);
            assert!(read(&out).is_err());
        }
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
            .map(|(key, change)| (key.into(), change.stored(), None))
            .collect();
        assert_eq!(read[0].changes, expected);
        assert!(read[1].changes.is_empty());
    }

    #[test]
    fn any_bytes_can_be_a_key() {
        let mut changes = Changes::new();
        let keys = all_kinds_of_keys();
        for (number, key) in keys.iter().enumerate() {
            match number % 3 {
                0 => changes.delete(key).unwrap(),
                _ => changes.set(key, &key[1..], DataType::Block).unwrap(),
            }
        }
        let mut out = Vec::new();
        write_commit_group(&mut out, 1, [(CommitNo(1), None, &changes)]);
        let commit = commits_in(&Group::read(&out, MARKER).unwrap()).remove(0);
        assert_eq!(commit.changes.len(), keys.len());
        for ((key, stored, place), expected) in commit.changes.into_iter().zip(&keys) {
            let change = changes
                .iter()
                .find(|(key, _)| **key == **expected)
                .unwrap()
                .1;
            assert!(*key == **expected && place.is_none());
            assert_eq!(stored, change.stored());
        }
    }

    #[test]
    fn a_change_without_a_key_is_an_error() {
        let mut changes = Changes::new();
        changes.delete([0]).unwrap();
        let mut out = Vec::new();
        write_commits(&mut out, [(CommitNo(1), None, &changes)]);
        let read = |entries: &[u8]| super::entries(&Group { number: 1, entries });
        assert!(read(&out).is_ok());
        // The key is the last byte. Now it is cut off, and both lengths say so.
        out.pop();
        out[12] -= 1;
        out[ENTRY_HEAD + 2] = 0;
        assert_eq!(read(&out), Err("a key is empty"));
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
