//! Decides how to go on with moves of partitions after a crash or a failed flush.
//!
//! This belongs to whoever has several stores. So far only tests need it, until the crate
//! `staticdb-store` moves partitions in this way.

use std::sync::Arc;

use staticdb_types::{MoveNo, Ranges, Territory};

/// What a store has to do about a move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Todo {
    /// See [`crate::Store::drop_copy`].
    Drop,
    /// See [`crate::Store::own_copy`].
    Own,
    /// See [`crate::Store::release_partitions`].
    Release,
}

/// Something that a store can do now about a move that was not finished. All of these are safe in
/// any order. Once they are done, or if one fails, this has to be called again, because there can be
/// more: the old store releases partitions only when the new one is certain to own them.
///
/// | Old store | New store | Then |
/// |---|---|---|
/// | Has not given them away with this number | Has a copy | The new one drops it |
/// | Has given them away with this number | Has a copy with this number | The new one owns it |
/// | Has given them away | Has no copy | It has owned it, so the old one releases them |
/// | Is missing | Has a copy | Nobody can tell, so it stays |
/// | Has given them away | Is missing | It stays, and nobody has them for now |
///
/// The stores that are given here have to say what is on their disks. One that has stopped after a
/// failed flush does not know that, so it counts as missing until it is opened again.
pub fn unfinished_moves(stores: &[(u32, Arc<Territory>)]) -> Vec<(u32, MoveNo, Todo)> {
    let find = |number: u32| {
        let mut stores = stores.iter();
        let found = stores.find(|(store_no, _)| *store_no == number);
        found.map(|(_, territory)| territory)
    };
    let mut todo = Vec::new();
    for (new_no, new) in stores {
        for copy in &new.copies {
            let Some(old) = find(copy.from) else { continue };
            let mut leaving = old.leaving.iter();
            let is_given = leaving.any(|given| given.number == copy.number && given.to == *new_no);
            let what = if is_given { Todo::Own } else { Todo::Drop };
            todo.push((*new_no, copy.number, what));
        }
    }
    for (old_no, old) in stores {
        for given in &old.leaving {
            let Some(new) = find(given.to) else { continue };
            let mut copies = new.copies.iter();
            if copies.any(|copy| copy.number == given.number && copy.from == *old_no) {
                continue;
            }
            // Some of them can be in other stores by now. If one of those is missing, this waits.
            let others = stores.iter().filter(|(store_no, _)| store_no != old_no);
            let owned: Ranges = others.flat_map(|(_, other)| other.own.iter()).collect();
            if given.ranges.iter().all(|range| owned.covers(range)) {
                todo.push((*old_no, given.number, Todo::Release));
            }
        }
    }
    todo
}

#[cfg(test)]
mod tests {
    use super::*;
    use staticdb_types::{CommitNo, Leaving, Moving, Partition};

    const fn number(count: u64) -> MoveNo {
        MoveNo { opening: 1, count }
    }

    fn ranges(partitions: &[u16]) -> Ranges {
        let partitions = partitions.iter().copied();
        partitions.map(Partition).collect()
    }

    /// What a store says that has these partitions. It has given some of them away with a number and
    /// to a store, and has copies with a number and from a store.
    fn store(
        own: &[u16],
        given: &[(u64, u32, &[u16])],
        copies: &[(u64, u32, &[u16])],
    ) -> Arc<Territory> {
        let mut territory = Territory::new(ranges(own));
        for (count, to, partitions) in given {
            let leaving = Leaving {
                number: number(*count),
                to: *to,
                ranges: ranges(partitions),
            };
            territory.leave(leaving).unwrap();
        }
        for (count, from, partitions) in copies {
            let moving = Moving {
                number: number(*count),
                from: *from,
                ranges: ranges(partitions),
                last_commit: CommitNo(9),
            };
            territory.add_copy(moving).unwrap();
        }
        Arc::new(territory)
    }

    #[test]
    fn each_row_of_the_table() {
        let decide = |stores: &[(u32, Arc<Territory>)]| {
            let mut found = unfinished_moves(stores);
            let backwards: Vec<_> = stores.iter().rev().cloned().collect();
            let mut other = unfinished_moves(&backwards);
            found.sort_by_key(|(store_no, number, _)| (*store_no, *number));
            other.sort_by_key(|(store_no, number, _)| (*store_no, *number));
            assert_eq!(found, other, "the order of the stores makes no difference");
            found
        };
        let moved: &[u16] = &[4, 5, 8];
        let has = store(&[4, 5, 6, 8], &[], &[]);
        let gave = store(&[4, 5, 6, 8], &[(1, 2, moved)], &[]);
        let copy = store(&[7], &[], &[(1, 1, moved)]);
        let owns = store(&[4, 5, 7, 8], &[], &[]);
        let nothing: &[(u32, MoveNo, Todo)] = &[];
        for (old, new, expected) in [
            (Some(&has), Some(&copy), &[(2, number(1), Todo::Drop)][..]),
            (Some(&gave), Some(&copy), &[(2, number(1), Todo::Own)]),
            (Some(&gave), Some(&owns), &[(1, number(1), Todo::Release)]),
            (None, Some(&copy), nothing),
            (Some(&gave), None, nothing),
            (Some(&has), None, nothing),
            (None, Some(&owns), nothing),
        ] {
            let stores = [(1, old), (2, new)];
            let there = stores.into_iter();
            let there: Vec<_> = there
                .filter_map(|(store_no, store)| Some((store_no, Arc::clone(store?))))
                .collect();
            assert_eq!(decide(&there), expected);
        }

        // The number, and which store it is, have to be the same on both sides.
        for other in [(2, 2, moved), (1, 3, moved)] {
            let gave = store(&[4, 5, 6, 8], &[other], &[]);
            let found = decide(&[(1, gave), (2, Arc::clone(&copy))]);
            assert_eq!(found, [(2, number(1), Todo::Drop)]);
        }
        let other_copy = store(&[4, 5, 8], &[], &[(1, 3, &[9])]);
        let gave_all = [(1, Arc::clone(&gave)), (2, other_copy)];
        assert_eq!(decide(&gave_all), [(1, number(1), Todo::Release)]);
        // The new store has lost them. Nobody else has them, so they stay readable.
        let lost = store(&[7], &[], &[]);
        assert_eq!(decide(&[(1, Arc::clone(&gave)), (2, lost)]), nothing);

        // Some of them have gone on to a third store. That has to be there too.
        let part = store(&[4, 5, 7], &[], &[]);
        let third = store(&[8], &[], &[]);
        let all = [(1, gave), (2, part), (3, third)];
        assert_eq!(decide(&all[..2]), nothing);
        assert_eq!(decide(&all), [(1, number(1), Todo::Release)]);
        let part = store(&[4, 5, 7, 8], &[(2, 3, &[8])], &[]);
        let third = store(&[], &[], &[(2, 2, &[8])]);
        let found = decide(&[all[0].clone(), (2, part), (3, third)]);
        assert_eq!(
            found,
            [(1, number(1), Todo::Release), (3, number(2), Todo::Own)]
        );
    }
}
