//! Saves commits, and shows them to readers in order.
//!
//! A commit is first saved in the WAL. Most can be shown right after that. A joint commit first
//! has to be saved by other stores too, and whatever comes after it waits as well.
//!
//! What a store notes when partitions move is saved in the same way, so it has its place in the
//! order of all commits.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, MutexGuard, PoisonError, RwLockWriteGuard};

use crate::changes::{Change as KeyChange, Changes};
use crate::clearing::Marks;
use crate::handover::{Copied, Handover, Note, next_commit};
use crate::large::LargeValues;
use crate::levels::Part;
use crate::memtable::Memtable;
use crate::table::Table;
use crate::wal::Wal;
use staticdb_files::{Lock, Place, SaveError};
use staticdb_joint::{Joint, JointHead, JointNo, JointPart, Reply, Settled, Then, Verdict, Wake};
use staticdb_types::{
    Bound, ClearingNo, CommitNo, Error, KeyHash, KeyHasher, KeyId, MoveNo, Moving, Partition,
    Ranges, Territory, Version,
};
use tokio::sync::oneshot;

use super::checks::{Attempt, Newest, Tried, Verified};
use super::layers::{CHECKED, Extra, FullTable, Layers, Move, Recent};
use super::planned::Planned;
use super::shared::{Shared, lock};

/// How many full memory tables can wait until they are saved. Then commits wait too.
pub(super) const MOST_WAITING: usize = 1;

/// The error for a copy that was made before some of its objects were no longer needed.
const OLD_COPY: Error = Error::Invalid("the copy can have objects that are not needed any more");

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
        let mut objects = Objects {
            values: values.unwrap_or_else(PoisonError::into_inner),
            extra: lock(&self.recent.extra),
            copies: lock(&self.shared.copies),
        };
        match handover {
            Handover::Give(range) => {
                objects.give_away(&[*range].into_iter().collect(), old);
            }
            Handover::Take(taken) => {
                let table = taken.table.as_ref();
                objects.take_in(table, &taken.large, taken.cleared, self.number, layers);
            }
            Handover::Copied(copied) => {
                let number = copied.moving.number;
                objects.extra.add_copy(number, copied.info());
                objects.copies.insert(number, Arc::clone(copied));
            }
            Handover::Note(Note::Given(_)) => {}
            Handover::Note(Note::Owns(number, _)) => {
                let copied = objects.end_copy(*number);
                let table = copied.table.as_ref();
                objects.take_in(table, &copied.large, copied.cleared, self.number, layers);
            }
            Handover::Note(Note::Dropped(number)) => {
                let copied = objects.end_copy(*number);
                old.extend(copied.large.iter().map(|(.., large)| Arc::clone(large)));
                self.shared.freed.store(true, Ordering::Relaxed);
            }
            Handover::Note(Note::Released(number)) => {
                let leaving = layers.territory.leaving(*number).expect(CHECKED);
                objects.give_away(&leaving.ranges, old);
            }
        }
        let step = Move::new(handover, self.number);
        let territory = Arc::make_mut(&mut layers.territory);
        step.apply(territory).expect(CHECKED);
        objects.extra.moves.push(step);
    }
}

/// What changes when keys move, apart from the layers.
struct Objects<'a> {
    values: RwLockWriteGuard<'a, LargeValues>,
    extra: MutexGuard<'a, Extra>,
    copies: MutexGuard<'a, BTreeMap<MoveNo, Arc<Copied>>>,
}

impl Objects<'_> {
    /// From now on, the store has nothing in these ranges.
    fn give_away(&mut self, ranges: &Ranges, old: &mut Vec<Arc<Place>>) {
        for (id, hash) in self.values.in_ranges(ranges) {
            old.extend(self.values.set(id, hash, None));
            self.extra.large.insert(id, None);
        }
    }

    /// From this commit on, the store also has these objects.
    fn take_in(
        &mut self,
        table: Option<&Arc<Table>>,
        large: &[(KeyId, KeyHash, Arc<Place>)],
        cleared: ClearingNo,
        number: CommitNo,
        layers: &mut Layers,
    ) {
        for (id, hash, large) in large {
            let before = self.values.set(*id, *hash, Some(Arc::clone(large)));
            assert!(before.is_none(), "the store had none of these keys");
            self.extra.large.insert(*id, Some((*hash, large.info())));
        }
        if let Some(table) = table {
            let part = Part {
                table: Arc::clone(table),
                start: Bound::START,
                // It has nothing that the store ever gave away, or the store could not have taken
                // it. Whatever is given away from now on has a higher number, and so do all commits
                // that are saved from now on, wherever the ones in this table are from.
                clean: number,
                marks: Marks::cleared(cleared),
            };
            layers.tables.taken.push(part.clone());
            self.extra.taken.push(part);
        }
    }

    /// The copy with this number is no longer one that nobody uses.
    fn end_copy(&mut self, number: MoveNo) -> Arc<Copied> {
        self.extra.remove_copy(number);
        self.copies.remove(&number).expect(CHECKED)
    }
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
    /// It has no changes and is not saved. No later commit can change these partitions.
    Close(Box<Closing>),
    /// Takes that back.
    Open(Box<Reopening>),
}

/// What closing partitions waits with. The answer comes once everything before it is visible, and
/// says which commit was the last one.
pub struct Closing {
    pub moving: Moving,
    pub reply: oneshot::Sender<Result<Moving, Error>>,
}

/// What opening them again waits with.
pub struct Reopening {
    pub number: MoveNo,
    pub reply: Reply,
}

impl Ticket {
    /// One for each store that has a part of this joint commit, in the same order. `wake` makes
    /// the writer of each store look again at what it waits for. See [`crate::Store::wake`].
    pub fn joint(head: JointHead, wake: Vec<Wake>, reply: Reply, then: Option<Then>) -> Vec<Self> {
        let parts = Joint::start(head, wake, reply, then).into_iter();
        parts.map(Self::Part).collect()
    }
}

impl Waiting {
    /// Closes these partitions, so that they can move to another store. On each store, the numbers
    /// have to go up.
    pub fn closing(
        number: MoveNo,
        partitions: impl IntoIterator<Item = Partition>,
        store_no: u32,
    ) -> (Self, oneshot::Receiver<Result<Moving, Error>>) {
        let (reply, result) = oneshot::channel();
        let moving = Moving {
            number,
            from: store_no,
            ranges: partitions.into_iter().collect(),
            last_commit: CommitNo(0),
        };
        let ticket = Ticket::Close(Box::new(Closing { moving, reply }));
        (Self::new(Changes::new(), ticket), result)
    }

    /// Lets commits change the partitions again that were closed with this number.
    pub fn reopening(number: MoveNo) -> (Self, oneshot::Receiver<Result<(), Error>>) {
        let (reply, result) = oneshot::channel();
        let ticket = Ticket::Open(Box::new(Reopening { number, reply }));
        (Self::new(Changes::new(), ticket), result)
    }

    /// Whether it needs no room in memory.
    fn is_small(&self) -> bool {
        match self.ticket {
            Ticket::Close(_) | Ticket::Open(_) => true,
            _ => self.changes.handover().and_then(Handover::note).is_some(),
        }
    }

    pub const fn new(changes: Changes, ticket: Ticket) -> Self {
        Self {
            changes,
            ticket,
            refused: None,
        }
    }
}

/// A commit that is saved, but not shown to readers yet.
pub(super) struct Pending {
    /// `None` if it was not saved after all, because it is a joint commit that was given up, or
    /// because its checks failed. Closing partitions is never saved.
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
    /// Partitions that are about to move, and the last number that some were closed with. See
    /// [`Planned`].
    pub(super) closed: Vec<Moving>,
    pub(super) last_closed: Option<MoveNo>,
    // Unlocks when everything else is gone.
    pub(super) _lock: Lock,
}

impl Store {
    pub const fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    pub fn number(&self) -> u32 {
        self.shared.store_no()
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
        let (admitted, planned) = self.admit(group);
        let has_any = admitted.iter().any(|(_, number)| number.is_some());
        let result = if has_any {
            self.write(&admitted)
        } else {
            Ok(())
        };
        if result.is_ok() {
            self.closed = planned.closed;
            self.last_closed = planned.last_closed;
        }
        for (waiting, number) in admitted {
            match (&result, number, &waiting.ticket) {
                (Ok(()), Some(number), ticket) => {
                    self.last_commit = number;
                    if let Ticket::Part(part) = ticket {
                        part.saved();
                    }
                    let pending = self.pending(Some(number), waiting);
                    self.pending.push_back(pending);
                }
                (Err(error), Some(_), _) => self.refuse_one(waiting, error),
                // What made its check fail may be in this group, and is not there after all.
                // Closing goes by the last commit, which is another one now.
                (Err(error), None, Ticket::Checked(_) | Ticket::Close(_)) => {
                    self.refuse_one(waiting, &unwritten(error));
                }
                // This has nothing to do with the others.
                (_, None, Ticket::Open(opening)) => {
                    let number = opening.number;
                    self.closed.retain(|moving| moving.number != number);
                    self.skip(waiting);
                }
                (_, None, _) => self.skip(waiting),
            }
        }
        self.settle();
    }

    /// Decides which of these commits are saved, and which numbers they get. Those without one are
    /// not, but keep their place in the order. See [`Store::skip`].
    fn admit(&mut self, group: Vec<Waiting>) -> (Vec<(Waiting, Option<CommitNo>)>, Planned) {
        let mut newest = Newest::before(self, &group);
        let mut planned = Planned::new(self);
        let mut last = self.last_commit;
        let mut admitted: Vec<(Waiting, Option<CommitNo>)> = Vec::with_capacity(group.len());
        for mut waiting in group {
            let note = waiting.changes.handover().and_then(Handover::note);
            let next = next_commit(last, note);
            let refused = waiting.refused.take();
            let refused =
                refused.or_else(|| self.plan(&mut planned, &mut waiting, last, next).err());
            match (refused, &waiting.ticket) {
                (Some(error), Ticket::Part(part)) => {
                    part.failed(error);
                    self.note_skipped(&Arc::clone(part));
                    admitted.push((waiting, None));
                }
                (Some(error), _) => self.refuse_one(waiting, &error),
                (None, Ticket::Close(_) | Ticket::Open(_)) => admitted.push((waiting, None)),
                // There is no point in saving a part if another one is missing.
                (None, Ticket::Part(part)) if part.verdict() == Verdict::GivenUp => {
                    self.note_skipped(&Arc::clone(part));
                    admitted.push((waiting, None));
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
                            last = next;
                            if let Some(newest) = &mut newest {
                                newest.add(&waiting.changes, ticket, last);
                            }
                            admitted.push((waiting, Some(last)));
                        }
                        Verified::No => admitted.push((waiting, None)),
                        Verified::Unknown => look_again(waiting),
                    }
                }
            }
        }
        (admitted, planned)
    }

    /// Checks whether a commit is possible after all that were planned so far, and adds it to them.
    fn plan(
        &self,
        planned: &mut Planned,
        waiting: &mut Waiting,
        last: CommitNo,
        next: CommitNo,
    ) -> Result<(), Error> {
        let changes = &waiting.changes;
        match &mut waiting.ticket {
            Ticket::Close(_) | Ticket::Open(_) if self.shared.is_stopped() => {
                return Err(Error::Unavailable);
            }
            Ticket::Close(closing) => return planned.close(&mut closing.moving, last),
            Ticket::Open(opening) => return planned.open(opening.number),
            _ => {}
        }
        if let Some(handover) = changes.handover() {
            if handover.is_joint() != matches!(waiting.ticket, Ticket::Part(_)) {
                return Err(Error::Invalid("keys cannot move with this kind of commit"));
            }
            if let Handover::Copied(copied) = handover
                && !copied.places().all(|place| self.shared.has(place))
            {
                return Err(Error::Invalid("the copy is on the disk of another store"));
            }
            // The store may have said already that it has nothing unneeded up to its number. This is
            // the thread that changes the number, so it cannot go up meanwhile.
            let number = self.shared.clearing().number;
            if handover.cleared().is_some_and(|cleared| cleared < number) {
                return Err(OLD_COPY);
            }
            return planned.hand_over(handover, next, self.shared.store_no);
        }
        let checked = match &waiting.ticket {
            Ticket::Checked(attempt) => Some(attempt.looked.checks().keys()),
            _ => None,
        };
        let keys = changes.keys().chain(checked.into_iter().flatten());
        planned.check_keys(keys, &self.shared.hasher)
    }

    /// Writes those that have a number to the WAL.
    pub(super) fn write(&mut self, group: &[(Waiting, Option<CommitNo>)]) -> Result<(), Error> {
        if self.shared.is_stopped() {
            return Err(Error::Unavailable);
        }
        let is_small = group.iter().all(|(waiting, _)| waiting.is_small());
        if self.memory_is_full() && !(is_small && self.must_wait()) {
            assert!(!self.must_wait(), "a full table has to be saved first");
            self.start_memory_table()?;
        }
        let commits = group.iter().filter_map(|(waiting, number)| {
            let joint = match &waiting.ticket {
                Ticket::Part(part) => Some(part.head()),
                _ => None,
            };
            Some(((*number)?, joint, &waiting.changes))
        });
        let size = self.wal.size();
        let result = self.wal.save(self.note.as_ref(), commits);
        self.check_wal(result)?;
        self.shared.space.wal_grew(self.wal.size() - size);
        self.note_is_saved();
        Ok(())
    }

    /// Tells everybody that their commit was not saved, because there is no room for more in memory.
    /// Whatever takes hardly any is done all the same. Giving up a copy may be what makes room.
    pub fn refuse(&mut self, group: Vec<Waiting>, error: &Error) {
        let (small, large): (Vec<_>, Vec<_>) = group.into_iter().partition(Waiting::is_small);
        for waiting in large {
            self.refuse_one(waiting, error);
        }
        self.save(small);
    }

    pub(super) fn refuse_one(&mut self, waiting: Waiting, error: &Error) {
        match waiting.ticket {
            Ticket::Own(reply) => {
                // The caller may have stopped waiting.
                let _ = reply.send(Err(error.clone()));
            }
            Ticket::Close(closing) => {
                let _ = closing.reply.send(Err(error.clone()));
            }
            Ticket::Open(opening) => {
                let _ = opening.reply.send(Err(error.clone()));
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
                Ticket::Checked(_) if first.number.is_none() => self.answer_unsaved(),
                Ticket::Close(_) | Ticket::Open(_) => self.answer_unsaved(),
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
                && pending.changes.handover().is_none()
                && Arc::ptr_eq(&pending.recent, &recent)
        };
        let count = self.pending.iter().take_while(|next| is_next(next)).count();
        // Whatever moves keys is shown alone, while nobody reads.
        let is_move = count == 0;
        let group: Vec<_> = self.pending.drain(..count.max(1)).collect();
        let half = self.half(&group);
        if is_move {
            make_visible(vec![half], None);
        } else {
            let mut old = Vec::new();
            half.show(&mut old);
            if !old.is_empty() {
                drop(old);
                self.shared.freed.store(true, Ordering::Relaxed);
            }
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

    /// The first one in the order was not saved, and everything before it is visible now.
    fn answer_unsaved(&mut self) -> bool {
        // The caller may have stopped waiting.
        match self.pending.pop_front().expect("there is one").ticket {
            // Its checks failed. By now, everybody can see why.
            Ticket::Checked(attempt) => drop(attempt.reply.send(Err(Error::Changed))),
            Ticket::Close(closing) => drop(closing.reply.send(Ok(closing.moving))),
            Ticket::Open(opening) => drop(opening.reply.send(Ok(()))),
            Ticket::Own(_) | Ticket::Part(_) => unreachable!("they are answered elsewhere"),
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
        // Commits to keys that are not needed any more all came before that was known.
        let cleared = self.shared.clearing().number;
        let recent = Arc::new(Recent::new(Memtable::default(), Extra::default(), cleared));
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
