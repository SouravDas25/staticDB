//! The entries of the WAL, which are commits. The layout is described under "File formats" in the
//! design document.

use crate::changes::{Change, Changes, MAX_CHANGES};
use crate::stored::Stored;
use staticdb_files::{Group, PlaceInfo};
use staticdb_types::{CommitNo, Input, Key, Problem};

/// The most that the entries of one group can take. One commit always fits.
pub const MAX_ENTRIES: usize = MAX_CHANGES + ENTRY_HEAD;
/// What a commit takes on top of its changes.
pub const ENTRY_HEAD: usize = 16;

const COMMIT: u8 = 1;
const PUT: u8 = 1;
const DELETE: u8 = 2;
const PUT_LARGE: u8 = 3;

/// Writes one entry for each commit.
pub fn write_commits<'a>(
    out: &mut Vec<u8>,
    commits: impl IntoIterator<Item = (CommitNo, &'a Changes)>,
) {
    for (commit_no, changes) in commits {
        out.reserve(ENTRY_HEAD + changes.size());
        out.extend_from_slice(&commit_no.0.to_le_bytes());
        out.extend_from_slice(&[COMMIT, 0, 0, 0]);
        out.extend_from_slice(&[0; 4]); // The length is filled in below.
        let start = out.len();
        for (key, change) in changes.iter() {
            write_change(out, key, change);
        }
        let length = length(out.len() - start);
        out[start - 4..start].copy_from_slice(&length);
    }
}

fn write_change(out: &mut Vec<u8>, key: &[u8], change: &Change) {
    let mut place = Vec::new();
    let (kind, value) = match change {
        Change::Delete => (DELETE, &[][..]),
        Change::Set(bytes) => (PUT, &bytes[..]),
        Change::SetLarge(large) => {
            large.info().write(&mut place);
            (PUT_LARGE, &place[..])
        }
    };
    out.push(kind);
    let key_length = u16::try_from(key.len()).expect("keys are checked by Changes");
    out.extend_from_slice(&key_length.to_le_bytes());
    out.extend_from_slice(&length(value.len()));
    out.extend_from_slice(key);
    out.extend_from_slice(value);
}

/// The commits in a group of the WAL.
pub fn read_commits(group: &Group<'_>) -> Result<Vec<Commit>, Problem> {
    let mut input = Input(group.entries);
    let mut commits = Vec::new();
    while !input.0.is_empty() {
        commits.push(read_commit(&mut input)?);
    }
    Ok(commits)
}

/// One commit, read back from the WAL.
#[derive(Debug, PartialEq, Eq)]
pub struct Commit {
    pub number: CommitNo,
    /// What is saved for each key, and the place of a large value. `None` deletes the key.
    pub changes: Vec<(Key, Option<Stored>, Option<PlaceInfo>)>,
}

fn read_commit(input: &mut Input<'_>) -> Result<Commit, Problem> {
    const SHORT: Problem = "a commit is cut off";
    let number = CommitNo(input.u64().ok_or(SHORT)?);
    let kind: [u8; 4] = input.array().ok_or(SHORT)?;
    let size = input.u32().ok_or(SHORT)? as usize;
    let mut input = Input(input.take(size).ok_or(SHORT)?);
    if kind != [COMMIT, 0, 0, 0] {
        return Err("an entry is of an unknown kind");
    }
    let mut changes = Vec::new();
    while !input.0.is_empty() {
        changes.push(read_change(&mut input)?);
    }
    Ok(Commit { number, changes })
}

/// Gives the key, what is saved for it, and the place of a large value.
fn read_change(input: &mut Input<'_>) -> Result<(Key, Option<Stored>, Option<PlaceInfo>), Problem> {
    const SHORT: Problem = "a change is cut off";
    let [kind] = input.array().ok_or(SHORT)?;
    let key_length = u16::from_le_bytes(input.array().ok_or(SHORT)?);
    let value_length = input.u32().ok_or(SHORT)? as usize;
    let key = input.take(key_length.into()).ok_or(SHORT)?;
    let value = input.take(value_length).ok_or(SHORT)?;

    if key.is_empty() {
        return Err("a key is empty");
    }
    let mut place = None;
    let stored = match kind {
        PUT => Some(Stored::Small(value.into())),
        DELETE if value.is_empty() => None,
        PUT_LARGE => {
            let info = place.insert(PlaceInfo::read(&mut Input(value))?);
            Some(Stored::Large(info.owner()))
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
    use staticdb_files::fake::FakeDisk;
    use staticdb_files::testing::{SLOT, place_info};
    use staticdb_files::{GROUP_HEAD, Marker, OwnerId, Pages, Room, write_group};
    use staticdb_types::testing::all_kinds_of_keys;

    const MARKER: Marker = *b"\xFFmarker!";

    fn sample() -> Changes {
        let mut changes = Changes::new();
        changes.set("empty", *b"").unwrap();
        changes.set("photo", *b"\x89PNG").unwrap();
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
        let upload = Upload(Uploaded::Large(large.into()));
        changes.set_uploaded("ab", upload).unwrap();
        let mut out = Vec::new();
        write_commit_group(&mut out, 7, [(CommitNo(9), &changes)]);
        // The change follows the heads of the group and the entry.
        assert_eq!(out.len(), 40 + 7 + 2 + 32);
        assert_eq!(out.len(), 40 + changes.size());
        assert_eq!(out[40..47], [3, 2, 0, 32, 0, 0, 0]);
        assert_eq!(&out[47..49], b"ab");
        assert_eq!(out[49..57], 77_u64.to_le_bytes());
        assert_eq!(out[57..65], 200_000_u64.to_le_bytes());
        let numbers = [2_u32, 3, 9, 1].map(u32::to_le_bytes).concat();
        assert_eq!(out[65..], numbers);

        let commits = read_commits(&Group::read(&out, MARKER).unwrap()).unwrap();
        let expected = Stored::Large(OwnerId(77));
        let change = ((*b"ab").into(), Some(expected), Some(info));
        assert_eq!(commits[0].changes, [change]);
    }

    fn write_commit_group<'a>(
        out: &mut Vec<u8>,
        group_no: u64,
        commits: impl IntoIterator<Item = (CommitNo, &'a Changes)>,
    ) {
        write_group(out, MARKER, group_no, |out| write_commits(out, commits));
    }

    #[test]
    fn the_layout_matches_the_design() {
        let mut changes = Changes::new();
        changes.set("ab", *b"xyz").unwrap();
        let mut out = Vec::new();
        write_commit_group(&mut out, 7, [(CommitNo(9), &changes)]);

        assert_eq!(out.len(), 24 + 16 + 7 + 2 + 3);
        assert_eq!(out.len(), 24 + 16 + changes.size());
        assert_eq!(out[0..8], MARKER);
        assert_eq!(out[12..16], 28_u32.to_le_bytes());
        assert_eq!(out[16..24], 7_u64.to_le_bytes());
        // The entry.
        assert_eq!(out[24..32], 9_u64.to_le_bytes());
        assert_eq!(out[32..36], [1, 0, 0, 0]);
        assert_eq!(out[36..40], 12_u32.to_le_bytes());
        // The change.
        assert_eq!(out[40..47], [1, 2, 0, 3, 0, 0, 0]);
        assert_eq!(&out[47..], b"abxyz");
    }

    #[test]
    fn groups_come_back_unchanged() {
        let changes = sample();
        let mut out = b"before".to_vec();
        let commits = [(CommitNo(5), &changes), (CommitNo(6), &Changes::new())];
        write_commit_group(&mut out, 3, commits);
        out.extend_from_slice(b"after");

        let group = Group::read(&out[6..], MARKER).unwrap();
        assert_eq!((group.number, group.size()), (3, out.len() - 11));
        let read = read_commits(&group).unwrap();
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
                _ => changes.set(key, &key[1..]).unwrap(),
            }
        }
        let mut out = Vec::new();
        write_commit_group(&mut out, 1, [(CommitNo(1), &changes)]);
        let mut commits = read_commits(&Group::read(&out, MARKER).unwrap()).unwrap();
        let commit = commits.remove(0);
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
        write_commits(&mut out, [(CommitNo(1), &changes)]);
        let read = |entries: &[u8]| read_commits(&Group { number: 1, entries });
        assert!(read(&out).is_ok());
        // The key is the last byte. Now it is cut off, and both lengths say so.
        out.pop();
        out[12] -= 1;
        out[ENTRY_HEAD + 1] = 0;
        assert_eq!(read(&out), Err("a key is empty"));
    }

    /// A delete has no value.
    #[test]
    fn a_change_of_an_unknown_kind_is_an_error() {
        let mut changes = Changes::new();
        changes.set("a", *b"b").unwrap();
        let mut entries = Vec::new();
        write_commits(&mut entries, [(CommitNo(1), &changes)]);
        for kind in [0, DELETE, 4, 0xFF] {
            entries[ENTRY_HEAD] = kind;
            let group = Group {
                number: 1,
                entries: &entries,
            };
            assert_eq!(read_commits(&group), Err("a change is of an unknown kind"));
        }
    }

    /// Bytes that pass the checksum can still be nonsense from another version. They
    /// must give an error and never a panic.
    #[test]
    fn nonsense_inside_a_group_is_an_error() {
        let changes = sample();
        let mut out = Vec::new();
        write_commit_group(&mut out, 1, [(CommitNo(1), &changes)]);
        let entries = &out[GROUP_HEAD..];
        for cut in 1..entries.len() {
            let entries = &entries[..cut];
            let group = Group { number: 1, entries };
            assert!(read_commits(&group).is_err(), "cut {cut}");
        }
        for at in 0..entries.len() {
            for value in [0, 1, 2, 3, 0x7F, 0xFF] {
                let mut bad = entries.to_vec();
                bad[at] = value;
                let result = read_commits(&Group {
                    number: 1,
                    entries: &bad,
                });
                // Many of these are still well-formed. Apart from the kind of the entry, this only
                // checks for panics.
                assert!(at != 8 || value == COMMIT || result.is_err());
            }
        }
    }
}
