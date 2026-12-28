//! Saves commits, and shows them to readers in order.
//!
//! A commit is first saved in the WAL. Most can be shown right after that. A joint commit first
//! has to be saved by other stores too, and whatever comes after it waits as well.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};

use crate::changes::{Change as KeyChange, Changes};
use crate::handover::{Handover, Taken};
use crate::levels::Part;
use crate::wal::Wal;
use staticdb_files::{Lock, Place, SaveError};
use staticdb_joint::{Joint, JointHead, JointNo, JointPart, Reply, Settled, Then, Verdict, Wake};
use staticdb_types::{
    Bound, CommitNo, Error, HashRange, KeyHash, KeyHasher, KeyId, Territory, Version,
};

use super::checks::{Attempt, Newest, Tried, Verified};
use super::layers::{FullTable, Layers, Move, Recent};
use super::shared::{Shared, lock};

/// How many full memory tables can wait until they are saved. Then commits wait too.
pub(super) const MOST_WAITING: usize = 1;

/// The error for a commit to keys that another store has.
pub(super) const ELSEWHERE: Error = Error::Invalid("the keys do not belong to this store");

/// What a store shows to its readers when a commit becomes visible.
pub struct Half {
    pub(super) shared: Arc<Shared>,
    /// Readers may see everything up to this commit.
    pub(super) number: CommitNo,
    pub(super) recent: Arc<Recent>,
    /// The new large value of each key that is changed, or `None` if it has none.
    pub(super) large: Vec<(KeyId, KeyHash, Option<Arc<Place>>)>,
    pub(super) handover: Option<Handover>,
}

impl staticdb_joint::Half for Half {
    fn show_together(halves: Vec<Self>, then: Option<Then>) {
        make_visible(halves, then);
    }
}

/// Shows a joint commit to the readers of all of its stores at the same moment, and does
/// `then` while nobody can look.
pub(super) fn make_visible(mut halves: Vec<Half>, then: Option<Then>) {
    halves.sort_by_key(|half| half.shared.store_no);
    let mut old = Vec::new();
    let mut locked: Vec<_> = halves
        .iter()
        .map(|half| {
            let layers = half.shared.layers.write();
            layers.unwrap_or_else(PoisonError::into_inner)
        })
        .collect();
    for (half, layers) in halves.iter().zip(&mut locked) {
        if let Some(handover) = &half.handover {
            half.hand_over(handover, Arc::make_mut(layers), &mut old);
        }
        half.show(&mut old);
    }
    if let Some(then) = then {
        then();
    }
    drop(locked);
    // The slots of the old values are free from here on, unless someone still reads them.
    if !old.is_empty() {
        drop(old);
        for half in &halves {
            half.shared.freed.store(true, Ordering::Relaxed);
        }
    }
}

impl Half {
    /// Lets readers see the changes, and collects the large values that they replace.
    pub(super) fn show(&self, old: &mut Vec<Arc<Place>>) {
        let shared = &self.shared;
        let values = shared.large.write();
        let mut values = values.unwrap_or_else(PoisonError::into_inner);
        let mut extra = lock(&self.recent.extra);
        for (id, hash, new) in &self.large {
            let info = new.as_ref().map(|large| (*hash, large.info()));
            let before = values.set(*id, *hash, new.clone());
            if info.is_some() || before.is_some() {
                extra.large.insert(*id, info);
            }
            old.extend(before);
        }
        // Whoever finds that a value was replaced can see the commit that did it.
        shared.visible.store(self.number.0, Ordering::Release);
    }

    /// Changes which keys the store has. Nobody reads meanwhile.
    pub(super) fn hand_over(
        &self,
        handover: &Handover,
        layers: &mut Layers,
        old: &mut Vec<Arc<Place>>,
    ) {
        let values = self.shared.large.write();
        let mut values = values.unwrap_or_else(PoisonError::into_inner);
        let mut extra = lock(&self.recent.extra);
        let step = match handover {
            Handover::Give(range) => {
                for (id, hash) in values.in_range(*range) {
                    old.extend(values.set(id, hash, None));
                    extra.large.insert(id, None);
                }
                Move::Gave(*range, self.number)
            }
            Handover::Take(taken) => {
                for (id, hash, large) in &taken.large {
                    let before = values.set(*id, *hash, Some(Arc::clone(large)));
                    assert!(before.is_none(), "the store had none of these keys");
                    extra.large.insert(*id, Some((*hash, large.info())));
                }
                if let Some(part) = taken_part(taken, self.number) {
                    layers.tables.taken.push(part.clone());
                    extra.taken.push(part);
                }
                Move::Took(taken.range)
            }
        };
        step.apply(Arc::make_mut(&mut layers.territory));
        extra.moves.push(step);
    }
}

/// It has nothing that the store ever gave away, or the store could not have taken it.
pub(super) fn taken_part(taken: &Taken, number: CommitNo) -> Option<Part> {
    let table = Arc::clone(taken.table.as_ref()?);
    Some(Part {
        table,
        start: Bound::START,
        clean: number,
    })
}

/// A commit that somebody wants to be saved.
pub struct Waiting {
    pub changes: Changes,
    pub ticket: Ticket,
    /// Set if it is certain already that it will not be saved.
    pub refused: Option<Error>,
}

/// Who has to know what becomes of a commit.
pub enum Ticket {
    /// All of it is in this store.
    Own(Reply),
    /// The same, but it is only saved if its checks hold. So one with checks is never a part of a
    /// joint commit.
    Checked(Box<Attempt>),
    /// Other stores have parts of it too.
    Part(Arc<JointPart<Half>>),
}

impl Ticket {
    /// One for each store that has a part of this joint commit, in the same order. `wake` makes
    /// the writer of each store look again at what it waits for. See [`crate::Store::wake`].
    pub fn joint(head: JointHead, wake: Vec<Wake>, reply: Reply, then: Option<Then>) -> Vec<Self> {
        let parts = Joint::start(head, wake, reply, then).into_iter();
        parts.map(Self::Part).collect()
    }
}

/// A commit that is saved, but not shown to readers yet.
pub(super) struct Pending {
    /// `None` if it was not saved after all, because it is a joint commit that was given up, or
    /// because its checks failed.
    pub(super) number: Option<CommitNo>,
    pub(super) changes: Changes,
    pub(super) ticket: Ticket,
    /// The WAL file that it is in, and where its changes go.
    pub(super) file_no: u64,
    pub(super) recent: Arc<Recent>,
    /// It is written down that it was given up, or it will be with the next group.
    pub(super) is_noted: bool,
}

/// An open store. Exactly one thread owns it and makes the commits.
pub struct Store {
    pub(super) shared: Arc<Shared>,
    /// Where new changes go. The layers have it too.
    pub(super) recent: Arc<Recent>,
    /// How large its memory table may get.
    pub(super) memory_limit: usize,
    pub(super) wal: Wal,
    /// The last commit that is saved.
    pub(super) last_commit: CommitNo,
    /// The last commit in the WAL file before this one.
    pub(super) last_before: CommitNo,
    /// What is saved, but not shown to readers yet, in order.
    pub(super) pending: VecDeque<Pending>,
    /// What has to be written down about joint commits with the next group.
    pub(super) note: Option<Settled>,
    /// Those in the note that were given up.
    pub(super) unnoted: Vec<Arc<JointPart<Half>>>,
    // Unlocks when everything else is gone.
    pub(super) _lock: Lock,
}

impl Store {
    pub const fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Which keys the store has.
    pub fn territory(&self) -> Arc<Territory> {
        self.shared.territory()
    }

    pub fn hasher(&self) -> &KeyHasher {
        &self.shared.hasher
    }

    /// The last commit that is saved. Readers may not see it yet.
    pub const fn last_saved(&self) -> CommitNo {
        self.last_commit
    }

    /// Whether a full memory table has to be saved before the next commit.
    pub fn must_wait(&self) -> bool {
        self.memory_is_full() && self.shared.now().0.full.len() >= MOST_WAITING
    }

    /// Whether that also has to wait for other stores, because the table has joint commits
    /// that are not settled.
    pub fn must_wait_for_others(&self) -> bool {
        if !self.memory_is_full() {
            return false;
        }
        // Both have to be true at the same moment. Another thread may save the table right now,
        // and after that, nobody wakes this one.
        let full = &self.shared.now().0.full;
        full.len() >= MOST_WAITING && !full[0].is_complete()
    }

    pub(super) fn memory_is_full(&self) -> bool {
        // The WAL is usually smaller, but the slots of large values are listed only there.
        let size = self
            .recent
            .memory
            .memory()
            .max(usize::try_from(self.wal.size()).unwrap_or(0));
        size >= self.memory_limit && !self.recent_is_empty()
    }

    pub(super) fn recent_is_empty(&self) -> bool {
        self.last_commit == self.last_before
    }

    /// Whether there are commits that readers do not see yet.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Whether something about joint commits should be written down soon.
    pub const fn has_note(&self) -> bool {
        self.note.is_some()
    }

    /// Saves these commits with one flush. Everybody gets an answer as soon as it is known
    /// what becomes of their commit.
    ///
    /// Together they must fit in one group. See `format::MAX_ENTRIES`. Large values have to
    /// be on the disk already.
    pub fn save(&mut self, group: Vec<Waiting>) {
        let admitted = self.admit(group);
        let has_any = admitted.iter().any(|(_, is_saved)| *is_saved);
        let result = if has_any {
            self.write(&admitted)
        } else {
            Ok(())
        };
        for (waiting, is_saved) in admitted {
            match (&result, is_saved, &waiting.ticket) {
                (Ok(()), true, ticket) => {
                    self.last_commit.0 += 1;
                    if let Ticket::Part(part) = ticket {
                        part.saved();
                    }
                    let pending = self.pending(Some(self.last_commit), waiting);
                    self.pending.push_back(pending);
                }
                (Err(error), true, _) => self.refuse_one(waiting, error),
                // What made its check fail may be in this group, and is not there after all.
                (Err(error), false, Ticket::Checked(_)) => {
                    self.refuse_one(waiting, &unwritten(error));
                }
                (_, false, _) => self.skip(waiting),
            }
        }
        self.settle();
    }

    /// Decides which of these commits are saved. Those with `false` are not, but keep their place
    /// in the order. See [`Store::skip`].
    fn admit(&mut self, group: Vec<Waiting>) -> Vec<(Waiting, bool)> {
        let mut newest = Newest::before(self, &group);
        let mut last = self.last_commit;
        let mut admitted: Vec<(Waiting, bool)> = Vec::with_capacity(group.len());
        for mut waiting in group {
            let refused = waiting.refused.take().or_else(|| {
                let before = admitted.iter().map(|(before, _)| &before.changes);
                (!self.can_have(&waiting, before)).then_some(ELSEWHERE)
            });
            match (refused, &waiting.ticket) {
                (Some(error), Ticket::Own(_) | Ticket::Checked(_)) => {
                    self.refuse_one(waiting, &error);
                }
                (Some(error), Ticket::Part(part)) => {
                    part.failed(error);
                    self.note_skipped(&Arc::clone(part));
                    admitted.push((waiting, false));
                }
                // There is no point in saving a part if another one is missing.
                (None, Ticket::Part(part)) if part.verdict() == Verdict::GivenUp => {
                    self.note_skipped(&Arc::clone(part));
                    admitted.push((waiting, false));
                }
                (None, ticket) => {
                    let verified = match (&newest, ticket) {
                        (Some(newest), Ticket::Checked(attempt)) => {
                            newest.verify(&attempt.looked, &self.shared.hasher)
                        }
                        _ => Verified::Yes,
                    };
                    match verified {
                        Verified::Yes => {
                            // The others get no number, because the WAL has no gaps.
                            last.0 += 1;
                            if let Some(newest) = &mut newest {
                                newest.add(&waiting.changes, ticket, last);
                            }
                            admitted.push((waiting, true));
                        }
                        Verified::No => admitted.push((waiting, false)),
                        Verified::Unknown => look_again(waiting),
                    }
                }
            }
        }
        admitted
    }

    /// Writes those that are to be saved to the WAL.
    pub(super) fn write(&mut self, group: &[(Waiting, bool)]) -> Result<(), Error> {
        if self.shared.is_stopped() {
            return Err(Error::Unavailable);
        }
        if self.memory_is_full() {
            assert!(!self.must_wait(), "a full table has to be saved first");
            self.start_memory_table()?;
        }
        let first = self.last_commit.0 + 1;
        let commits = group.iter().filter(|(_, is_saved)| *is_saved);
        let commits = (first..).map(CommitNo).zip(commits);
        let commits = commits.map(|(number, (waiting, _))| {
            let joint = match &waiting.ticket {
                Ticket::Own(_) | Ticket::Checked(_) => None,
                Ticket::Part(part) => Some(part.head()),
            };
            (number, joint, &waiting.changes)
        });
        let size = self.wal.size();
        let result = self.wal.save(self.note.as_ref(), commits);
        self.check_wal(result)?;
        self.shared.space.wal_grew(self.wal.size() - size);
        self.note_is_saved();
        Ok(())
    }

    /// Checks whether these keys belong to this store, or can be given away or taken. The
    /// database makes sure of it, but if it was ever wrong, data would be lost.
    pub(super) fn can_have<'a>(
        &'a self,
        waiting: &Waiting,
        before: impl Iterator<Item = &'a Changes>,
    ) -> bool {
        let changes = &waiting.changes;
        let territory = self.shared.territory();
        let pending = self.pending.iter().map(|pending| &pending.changes);
        let is_moving = pending.chain(before).find_map(Changes::handover);
        if let Some(handover) = changes.handover() {
            // One after another.
            return is_moving.is_none()
                && match handover {
                    Handover::Give(range) => territory.can_give(*range).is_ok(),
                    Handover::Take(taken) => territory.can_take(taken.range).is_ok(),
                };
        }
        if is_moving.is_none() && territory.own.covers(HashRange::ALL) {
            return true;
        }
        let gone = match is_moving {
            Some(Handover::Give(range)) => Some(*range),
            _ => None,
        };
        let checked = match &waiting.ticket {
            Ticket::Checked(attempt) => Some(attempt.looked.checks().keys()),
            Ticket::Own(_) | Ticket::Part(_) => None,
        };
        let keys = changes.keys().chain(checked.into_iter().flatten());
        let mut hashes = keys.map(|key| self.shared.hasher.hash(key));
        hashes.all(|hash| {
            territory.own.contains(hash) && gone.is_none_or(|gone| !gone.contains(hash))
        })
    }

    /// Tells everybody that their commit was not saved.
    pub fn refuse(&mut self, group: Vec<Waiting>, error: &Error) {
        for waiting in group {
            self.refuse_one(waiting, error);
        }
        self.settle();
    }

    pub(super) fn refuse_one(&mut self, waiting: Waiting, error: &Error) {
        match waiting.ticket {
            Ticket::Own(reply) => {
                // The caller may have stopped waiting.
                let _ = reply.send(Err(error.clone()));
            }
            Ticket::Checked(attempt) => {
                let _ = attempt.reply.send(Err(error.clone()));
            }
            Ticket::Part(ref part) => {
                part.failed(error.clone());
                self.note_skipped(&Arc::clone(part));
                self.skip(waiting);
            }
        }
    }

    /// Remembers to write down that this part will never be there. Otherwise it would later
    /// look as if it had been settled like those before and after it. That is why it has to
    /// be written at the latest together with the next part.
    pub(super) fn note_skipped(&mut self, part: &Arc<JointPart<Half>>) {
        let note = self.note.get_or_insert_default();
        note.given_up.push(part.number());
        self.unnoted.push(Arc::clone(part));
    }

    /// Keeps the place of a commit that is not saved in the order of all others. If its checks
    /// failed, the answer has to wait until everything before it is visible. Otherwise the caller
    /// would read the same version again, and fail again.
    pub(super) fn skip(&mut self, waiting: Waiting) {
        let mut pending = self.pending(None, waiting);
        pending.is_noted = true;
        self.pending.push_back(pending);
    }

    pub(super) fn pending(&self, number: Option<CommitNo>, waiting: Waiting) -> Pending {
        Pending {
            number,
            changes: waiting.changes,
            ticket: waiting.ticket,
            file_no: self.wal.file_no(),
            recent: Arc::clone(&self.recent),
            is_noted: false,
        }
    }

    /// Stops the whole store together with the WAL. The WAL may already say that new large
    /// values are in use, so nobody else may get their slots.
    pub(super) fn check_wal<T>(&self, result: Result<T, SaveError>) -> Result<T, Error> {
        if self.wal.is_stopped() {
            self.shared.stop();
        }
        result.map_err(Error::from)
    }

    /// Shows readers everything that is settled by now, and answers those who wait for it.
    /// Another store may have settled something since.
    pub fn settle(&mut self) {
        self.give_up_together();
        while let Some(first) = self.pending.front() {
            let is_done = match &first.ticket {
                Ticket::Checked(_) if first.number.is_none() => self.answer_changed(),
                Ticket::Own(_) | Ticket::Checked(_) => self.show_own(),
                Ticket::Part(part) => match part.verdict() {
                    Verdict::Open => false,
                    Verdict::GivenUp => self.drop_part(),
                    Verdict::Counts => self.show_part(),
                    Verdict::InDoubt => self.doubt_part(),
                },
            };
            if !is_done {
                break;
            }
        }
        // Whatever belongs to a full table comes before everything that is newer.
        let next = self.pending.front().map(|pending| pending.file_no);
        for full in &self.shared.now().0.full {
            if next.is_none_or(|next| next > full.file_no) {
                full.is_complete.store(true, Ordering::Release);
            }
        }
    }

    /// Writes down that commits are given up, if that has to be certain before anybody is
    /// told. See [`JointPart::has_to_give_up`].
    pub(super) fn give_up_together(&mut self) {
        let mut given_up = Vec::new();
        for (at, pending) in self.pending.iter().enumerate() {
            if let Ticket::Part(part) = &pending.ticket
                && part.has_to_give_up()
            {
                given_up.push((at, part.number()));
            }
        }
        if given_up.is_empty() {
            return;
        }
        let mut note = self.note.clone().unwrap_or_default();
        let numbers = given_up.iter().map(|(_, number)| *number);
        note.given_up.extend(numbers);
        let is_saved = !self.shared.is_stopped() && {
            let size = self.wal.size();
            let result = self.wal.save(Some(&note), []);
            self.shared.space.wal_grew(self.wal.size() - size);
            self.check_wal(result).is_ok()
        };
        if is_saved {
            self.note_is_saved();
        }
        for (at, _) in given_up {
            let pending = &mut self.pending[at];
            pending.is_noted = is_saved;
            let Ticket::Part(part) = &pending.ticket else {
                unreachable!("only joint commits can be given up");
            };
            if is_saved {
                part.noted();
                part.gave_up();
            } else {
                part.could_not_give_up();
            }
        }
    }

    /// Shows the commits at the front that are only in this store.
    pub(super) fn show_own(&mut self) -> bool {
        let recent = Arc::clone(&self.pending[0].recent);
        let is_next = |pending: &Pending| {
            !matches!(pending.ticket, Ticket::Part(_))
                && pending.number.is_some()
                && Arc::ptr_eq(&pending.recent, &recent)
        };
        let count = self.pending.iter().take_while(|next| is_next(next)).count();
        let group: Vec<_> = self.pending.drain(..count).collect();
        let mut old = Vec::new();
        self.half(&group).show(&mut old);
        if !old.is_empty() {
            drop(old);
            self.shared.freed.store(true, Ordering::Relaxed);
        }
        for pending in group {
            match (pending.ticket, pending.number) {
                (Ticket::Own(reply), _) => {
                    let _ = reply.send(Ok(()));
                }
                (Ticket::Checked(attempt), Some(number)) => {
                    let _ = attempt.reply.send(Ok(Tried::Saved(Version(number))));
                }
                _ => unreachable!("they are not in this group"),
            }
        }
        true
    }

    /// The checks of the first pending commit failed. By now, everybody can see why.
    fn answer_changed(&mut self) -> bool {
        let first = self.pending.pop_front().expect("there is one");
        if let Ticket::Checked(attempt) = first.ticket {
            let _ = attempt.reply.send(Err(Error::Changed));
        }
        true
    }

    /// Adds these changes to the memory table. Readers do not see them yet.
    pub(super) fn half(&self, group: &[Pending]) -> Half {
        let last = group.last().expect("there is at least one");
        let hasher = &self.shared.hasher;
        for pending in group {
            let changes = pending.changes.iter();
            let changes =
                changes.map(|(key, change)| (hasher.hash(key), key.into(), change.stored()));
            let number = pending.number.expect("it is saved");
            pending.recent.memory.add(number, changes);
        }
        let changes = || group.iter().map(|pending| &pending.changes);
        let new = |change: &KeyChange| match change {
            KeyChange::SetLarge(_, large) => Some(Arc::clone(large)),
            KeyChange::Set(_) | KeyChange::Delete => None,
        };
        let large = if changes().any(Changes::has_uploaded) || self.shared.large_values() > 0 {
            let changes = changes().flat_map(Changes::iter);
            let changes =
                changes.map(|(key, change)| (hasher.id(key), hasher.hash(key), new(change)));
            changes.collect()
        } else {
            // Then there is nothing to replace either.
            Vec::new()
        };
        self.certain_again(group);
        Half {
            shared: Arc::clone(&self.shared),
            number: last.number.expect("it is saved"),
            recent: Arc::clone(&last.recent),
            large,
            handover: last.changes.handover().cloned(),
        }
    }

    /// Whatever was in doubt about these keys no longer matters.
    pub(super) fn certain_again(&self, group: &[Pending]) {
        if self.shared.now().0.doubt.is_empty() {
            return;
        }
        let keys = group.iter().flat_map(|pending| pending.changes.iter());
        let keys: Vec<_> = keys.map(|(key, _)| self.shared.hasher.id(key)).collect();
        self.shared.change_layers(|layers| {
            let doubt = Arc::make_mut(&mut layers.doubt);
            for key in &keys {
                doubt.keys.remove(key);
            }
        });
    }

    /// The first pending commit counts. It is shown once all of its stores got this far.
    pub(super) fn show_part(&mut self) -> bool {
        let first = &self.pending[0];
        let Ticket::Part(part) = &first.ticket else {
            unreachable!("only joint commits get here");
        };
        if !part.has_arrived() {
            part.arrive(self.half(std::slice::from_ref(first)));
        }
        if !part.is_visible() {
            return false;
        }
        let number = part.number();
        self.end_part(number, None);
        true
    }

    /// The first pending commit was given up.
    pub(super) fn drop_part(&mut self) -> bool {
        let first = self.pending.front().expect("there is one");
        let is_noted = first.is_noted;
        if let Some(number) = first.number {
            // It keeps its number, but has no changes.
            self.shared.visible.store(number.0, Ordering::Release);
        }
        let Ticket::Part(part) = &first.ticket else {
            unreachable!("only joint commits get here");
        };
        self.end_part(part.number(), Some(is_noted));
        true
    }

    /// Removes the first pending commit, and remembers how it ended. `given_up` says
    /// whether that is written down already.
    pub(super) fn end_part(&mut self, number: JointNo, given_up: Option<bool>) {
        let first = self.pending.pop_front().expect("there is one");
        let mut extra = lock(&first.recent.extra);
        extra.settle(number);
        let note = self.note.get_or_insert_default();
        note.up_to = number;
        if let Some(is_noted) = given_up
            && let Ticket::Part(part) = first.ticket
        {
            extra.given_up.push((number, Some(Arc::clone(&part))));
            if !is_noted {
                note.given_up.push(number);
                self.unnoted.push(part);
            }
        }
    }

    /// Nobody can tell whether the first pending commit counts. Its keys cannot be read any
    /// more, and the store has stopped.
    pub(super) fn doubt_part(&mut self) -> bool {
        self.shared.stop();
        let first = self.pending.pop_front().expect("there is one");
        self.shared.change_layers(|layers| {
            let doubt = Arc::make_mut(&mut layers.doubt);
            doubt.add(&first.changes, &self.shared.hasher);
        });
        if let Some(number) = first.number {
            self.shared.visible.store(number.0, Ordering::Release);
        }
        true
    }

    /// Writes down what is known about joint commits. It is also done with every group.
    pub fn save_note(&mut self) -> Result<(), Error> {
        if self.note.is_none() || self.shared.is_stopped() {
            return Ok(());
        }
        let size = self.wal.size();
        let result = self.wal.save(self.note.as_ref(), []);
        self.check_wal(result)?;
        self.shared.space.wal_grew(self.wal.size() - size);
        self.note_is_saved();
        Ok(())
    }

    pub(super) fn note_is_saved(&mut self) {
        self.note = None;
        for part in self.unnoted.drain(..) {
            part.noted();
        }
    }

    /// Makes the memory table count as full, so that it is saved. It does nothing if there
    /// are no commits in it.
    pub fn save_early(&mut self) -> Result<(), Error> {
        if self.shared.is_stopped() {
            return Err(Error::Unavailable);
        }
        if !self.recent_is_empty() {
            self.start_memory_table()?;
            self.settle();
        }
        Ok(())
    }

    /// Starts a new memory table and a new WAL file. They always go together, so a WAL
    /// file can be deleted once its memory table is saved.
    pub(super) fn start_memory_table(&mut self) -> Result<(), Error> {
        let (file_no, wal_size) = (self.wal.file_no(), self.wal.size());
        let result = self.wal.start_file();
        let next_wal = self.check_wal(result)?;
        self.shared.space.wal_grew(self.wal.size());
        let recent = Arc::new(Recent::default());
        let next = self.pending.front().map(|pending| pending.file_no);
        let full = FullTable {
            recent: std::mem::replace(&mut self.recent, Arc::clone(&recent)),
            file_no,
            last_commit: self.last_commit,
            next_wal,
            wal_size,
            is_complete: AtomicBool::new(next.is_none_or(|next| next > file_no)),
        };
        self.last_before = self.last_commit;
        self.shared.change_layers(|layers| {
            layers.recent = recent;
            layers.full.push(Arc::new(full));
        });
        Ok(())
    }

    /// Whether every commit is refused until the store is opened again.
    #[cfg(any(test, feature = "testing"))]
    pub fn is_stopped(&self) -> bool {
        assert!(self.shared.is_stopped() || !self.wal.is_stopped());
        self.shared.is_stopped()
    }
}

/// Gives a commit back, because nobody can tell without the disk whether its checks hold.
fn look_again(waiting: Waiting) {
    if let Ticket::Checked(attempt) = waiting.ticket {
        // The caller may have stopped waiting.
        let _ = attempt.reply.send(Ok(Tried::LookAgain(waiting.changes)));
    }
}

/// The error for a commit that was not even tried to be written, because its group failed.
fn unwritten(error: &Error) -> Error {
    match error {
        // It is certain that this one is not saved, but the store has stopped.
        Error::ResultUnknown(_) => Error::Unavailable,
        error => error.clone(),
    }
}
