//! What a store will have once everything before a commit is visible. It decides which commits are
//! allowed: those to keys that the store has and that are not moving, and the steps of a move that
//! are possible now.

use std::sync::Arc;

use crate::handover::{Handover, Note};
use staticdb_types::{
    CommitNo, Error, HashRange, KeyHasher, Leaving, MoveNo, Moving, Problem, Ranges, Territory,
};

use super::commits::Store;
use super::layers::{CHECKED, Move};

/// The error for a commit to keys that another store has.
pub(super) const ELSEWHERE: Error = Error::Invalid("the keys do not belong to this store");
/// The error for a commit to keys that this store only reads.
const LOCKED: Error = Error::Invalid("the keys are moving to another store");

const USED: Problem = "the number of a move is used already";
const NOT_ALONE: Problem = "a joint commit that moves other keys is not decided yet";

pub(super) struct Planned {
    territory: Arc<Territory>,
    /// Partitions that no commit may change, so that they can move. That is only in memory. After a
    /// crash, or if the move is given up, commits can change them again.
    pub(super) closed: Vec<Moving>,
    /// The last number that partitions were closed with.
    pub(super) last_closed: Option<MoveNo>,
    /// The part of a joint commit that hands a range over. Nobody knows yet whether it counts.
    undecided: Option<Handover>,
    /// No commit may change these keys, although the store has them.
    locked: Ranges,
}

impl Planned {
    pub(super) fn new(store: &Store) -> Self {
        let mut planned = Self {
            territory: store.territory(),
            closed: store.closed.clone(),
            last_closed: store.last_closed,
            undecided: None,
            locked: Ranges::default(),
        };
        for pending in &store.pending {
            match (pending.changes.handover(), pending.number) {
                (Some(handover), _) if handover.is_joint() => {
                    planned.undecided = Some(handover.clone());
                }
                (Some(handover), Some(number)) => {
                    planned.apply(handover, number).expect(CHECKED);
                }
                _ => {}
            }
        }
        planned.lock();
        planned
    }

    fn apply(&mut self, handover: &Handover, number: CommitNo) -> Result<(), Problem> {
        let mut territory = Territory::clone(&self.territory);
        Move::new(handover, number).apply(&mut territory)?;
        self.territory = Arc::new(territory);
        Ok(())
    }

    fn lock(&mut self) {
        let closed = self.closed.iter().map(|moving| &moving.ranges);
        let leaving = self.territory.leaving.iter();
        let ranges = closed.chain(leaving.map(|leaving| &leaving.ranges));
        self.locked = ranges.flat_map(Ranges::iter).collect();
        if let Some(Handover::Give(range)) = self.undecided {
            self.locked.add(range);
        }
    }

    /// Checks whether these keys belong to this store and can be changed. The database makes sure
    /// of it, but if it was ever wrong, data would be lost.
    pub(super) fn check_keys<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a [u8]>,
        hasher: &KeyHasher,
    ) -> Result<(), Error> {
        let own = &self.territory.own;
        if self.locked.is_empty() && own.covers(HashRange::ALL) {
            return Ok(());
        }
        for key in keys {
            let hash = hasher.hash(key);
            if !own.contains(hash) {
                return Err(ELSEWHERE);
            }
            if self.locked.contains(hash) {
                return Err(LOCKED);
            }
        }
        Ok(())
    }

    /// Checks whether keys can move like this in the commit with this number. If so, whatever comes
    /// later has to go by it.
    pub(super) fn hand_over(
        &mut self,
        handover: &Handover,
        number: CommitNo,
        store_no: u32,
    ) -> Result<(), Error> {
        if handover.is_joint() {
            self.hand_over_together(handover)
                .map_err(|_| ELSEWHERE.clone())?;
            self.undecided = Some(handover.clone());
        } else {
            self.check_note(handover, store_no)
                .and_then(|()| self.apply(handover, number))
                .map_err(Error::Invalid)?;
            if let Handover::Note(Note::Given(leaving)) = handover {
                // It is locked for good now.
                self.closed.retain(|moving| moving.number != leaving.number);
            }
        }
        self.lock();
        Ok(())
    }

    fn hand_over_together(&self, handover: &Handover) -> Result<(), Problem> {
        if self.undecided.is_some() {
            return Err(NOT_ALONE);
        }
        match handover {
            Handover::Give(range) => {
                self.check_open(*range)?;
                self.territory.can_give(*range)
            }
            Handover::Take(taken) => self.territory.can_take(taken.range),
            Handover::Copied(_) | Handover::Note(_) => unreachable!("they are saved alone"),
        }
    }

    /// Checks what the territory does not know.
    fn check_note(&self, handover: &Handover, store_no: u32) -> Result<(), Problem> {
        if self.undecided.is_some() {
            return Err(NOT_ALONE);
        }
        match handover {
            Handover::Copied(copied) if copied.moving.from == store_no => {
                Err("a store has a copy of its own keys")
            }
            Handover::Copied(copied) => self.check_unused(copied.moving.number),
            Handover::Note(Note::Given(leaving)) if leaving.to == store_no => {
                Err("a store gave keys to itself")
            }
            Handover::Note(Note::Given(leaving)) => self.check_closed(leaving),
            _ => Ok(()),
        }
    }

    fn check_closed(&self, leaving: &Leaving) -> Result<(), Problem> {
        let is_same =
            |moving: &Moving| moving.number == leaving.number && moving.ranges == leaving.ranges;
        match self.closed.iter().any(is_same) {
            true => Ok(()),
            false => Err("a store gave away partitions that were not closed for it"),
        }
    }

    fn check_open(&self, range: HashRange) -> Result<(), Problem> {
        match self
            .closed
            .iter()
            .any(|moving| moving.ranges.overlaps(range))
        {
            true => Err("partitions are closed already"),
            false => Ok(()),
        }
    }

    fn check_unused(&self, number: MoveNo) -> Result<(), Problem> {
        match self.closed.iter().any(|moving| moving.number == number) {
            true => Err(USED),
            false => self.territory.check_unused(number),
        }
    }

    /// Closes partitions for all commits after this last one.
    pub(super) fn close(&mut self, moving: &mut Moving, last: CommitNo) -> Result<(), Error> {
        self.can_close(moving).map_err(Error::Invalid)?;
        moving.last_commit = last;
        self.last_closed = Some(moving.number);
        self.closed.push(moving.clone());
        self.lock();
        Ok(())
    }

    fn can_close(&self, moving: &Moving) -> Result<(), Problem> {
        if self.undecided.is_some() {
            return Err(NOT_ALONE);
        }
        if moving.ranges.is_empty() {
            return Err("no partitions were given");
        }
        // Otherwise a copy that is left over from an earlier try could be taken for the one from
        // this try.
        if self.last_closed.is_some_and(|last| moving.number <= last) {
            return Err(USED);
        }
        self.territory.check_unused(moving.number)?;
        for range in moving.ranges.iter() {
            self.check_open(range)?;
            self.territory.can_give(range)?;
        }
        Ok(())
    }

    /// Lets commits change these partitions again.
    pub(super) fn open(&mut self, number: MoveNo) -> Result<(), Error> {
        let before = self.closed.len();
        self.closed.retain(|moving| moving.number != number);
        if self.closed.len() == before {
            return Err(Error::Invalid("no partitions are closed with this number"));
        }
        self.lock();
        Ok(())
    }
}
