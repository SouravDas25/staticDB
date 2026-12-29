//! Saves commits, and shows them to readers in order.
//!
//! A commit is first saved in the WAL. Right after that, readers can see it.

use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use crate::changes::{Change as KeyChange, Changes};
use crate::large::LargeChanges;
use crate::memtable::Memtable;
use crate::wal::Wal;
use staticdb_files::{Lock, Place, SaveError};
use staticdb_types::{CommitNo, Error, KeyId, Version};
use tokio::sync::oneshot;

use super::checks::{Attempt, Newest, Tried, Verified};
use super::layers::{FullTable, Recent};
use super::shared::{Shared, lock};

/// How many full memory tables can wait until they are saved. Then commits wait too.
pub(super) const MOST_WAITING: usize = 1;

/// A commit that somebody wants to be saved.
pub struct Waiting {
    pub changes: Changes,
    pub ticket: Ticket,
    /// Set if it is certain already that it will not be saved.
    pub refused: Option<Error>,
}

/// Waits for the result of a commit.
pub type Reply = oneshot::Sender<Result<(), Error>>;

/// Who has to know what becomes of a commit.
pub enum Ticket {
    /// It has no checks.
    Own(Reply),
    /// It is only saved if its checks hold.
    Checked(Box<Attempt>),
}

impl Waiting {
    pub const fn new(changes: Changes, ticket: Ticket) -> Self {
        Self {
            changes,
            ticket,
            refused: None,
        }
    }

    /// Says that it is saved with this number, or that its checks have failed.
    fn answer(self, number: Option<CommitNo>) {
        // The caller may have stopped waiting.
        match self.ticket {
            Ticket::Own(reply) => drop(reply.send(Ok(()))),
            Ticket::Checked(attempt) => {
                let saved = number.map(|number| Tried::Saved(Version(number)));
                drop(attempt.reply.send(saved.ok_or(Error::Changed)));
            }
        }
    }

    /// Says that it is not saved.
    pub fn refuse(self, error: &Error) {
        let error = error.clone();
        match self.ticket {
            Ticket::Own(reply) => drop(reply.send(Err(error))),
            Ticket::Checked(attempt) => drop(attempt.reply.send(Err(error))),
        }
    }
}

/// A commit and its number. One without a number is not saved, because its checks have failed. It
/// still has its place in the order.
type Numbered = (Waiting, Option<CommitNo>);

/// An open store. Exactly one thread owns it and makes the commits.
pub struct Store {
    pub(super) shared: Arc<Shared>,
    /// Where new changes go. The layers have it too.
    pub(super) recent: Arc<Recent>,
    /// How large its memory table may get.
    pub(super) memory_limit: usize,
    pub(super) wal: Wal,
    /// The last commit in the WAL file before this one.
    pub(super) last_before: CommitNo,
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

    /// The last commit that is saved. Readers can see it.
    pub fn last_saved(&self) -> CommitNo {
        self.shared.last_commit()
    }

    /// Whether a full memory table has to be saved before the next commit.
    pub fn must_wait(&self) -> bool {
        self.memory_is_full() && self.shared.now().0.full.len() >= MOST_WAITING
    }

    fn memory_is_full(&self) -> bool {
        // The WAL is usually smaller, but the slots of large values are listed only there.
        let size = self
            .recent
            .memory
            .memory()
            .max(usize::try_from(self.wal.size()).unwrap_or(0));
        size >= self.memory_limit && !self.recent_is_empty()
    }

    pub(super) fn recent_is_empty(&self) -> bool {
        self.last_saved() == self.last_before
    }

    /// Saves these commits with one flush, shows them to readers, and tells everybody what became
    /// of their commit.
    ///
    /// Together they must fit in one group. See `entries::MAX_ENTRIES`. Large values have to be on
    /// the disk already.
    pub fn save(&mut self, group: Vec<Waiting>) {
        let group = self.admit(group);
        let has_any = group.iter().any(|(_, number)| number.is_some());
        let result = if has_any { self.write(&group) } else { Ok(()) };
        match result {
            Ok(()) => self.show(group),
            Err(error) => {
                for (waiting, number) in group {
                    match number {
                        Some(_) => waiting.refuse(&error),
                        // What made its check fail may be in this group, and is not there after all.
                        None => waiting.refuse(&unwritten(&error)),
                    }
                }
            }
        }
    }

    /// Decides which of these commits are saved, and which numbers they get. Those that nobody can
    /// decide about get their answer right away.
    fn admit(&self, group: Vec<Waiting>) -> Vec<Numbered> {
        let mut newest = Newest::before(self, &group);
        let mut last = self.last_saved();
        let mut admitted = Vec::with_capacity(group.len());
        for mut waiting in group {
            if let Some(error) = waiting.refused.take() {
                waiting.refuse(&error);
                continue;
            }
            let verified = match (&waiting.ticket, &newest) {
                (Ticket::Checked(attempt), Some(newest)) => {
                    newest.verify(&attempt.looked, &self.shared.hasher)
                }
                _ => Verified::Yes,
            };
            match verified {
                Verified::Yes => {
                    // The others get no number, because the WAL has no gaps.
                    last = CommitNo(last.0 + 1);
                    if let Some(newest) = &mut newest {
                        newest.add(&waiting.changes, last);
                    }
                    admitted.push((waiting, Some(last)));
                }
                Verified::No => admitted.push((waiting, None)),
                Verified::Unknown => look_again(waiting),
            }
        }
        admitted
    }

    /// Writes those that have a number to the WAL.
    fn write(&mut self, group: &[Numbered]) -> Result<(), Error> {
        if self.shared.is_stopped() {
            return Err(Error::Unavailable);
        }
        if self.memory_is_full() {
            assert!(!self.must_wait(), "a full table has to be saved first");
            self.start_memory_table()?;
        }
        let size = self.wal.size();
        let result = self.wal.save(saved(group));
        self.check_wal(result)?;
        self.shared.space.wal_grew(self.wal.size() - size);
        Ok(())
    }

    /// Stops the whole store together with the WAL. The WAL may already say that new large
    /// values are in use, so nobody else may get their slots.
    fn check_wal<T>(&self, result: Result<T, SaveError>) -> Result<T, Error> {
        if self.wal.is_stopped() {
            self.shared.stop();
        }
        result.map_err(Error::from)
    }

    /// Shows these commits to readers, all at the same moment, and then answers those who wait for
    /// them, in their order. So if checks have failed, everybody can see why. Otherwise the caller
    /// would read the same version again, and fail again.
    fn show(&self, group: Vec<Numbered>) {
        if let Some((last, _)) = saved(&group).last() {
            let hasher = &self.shared.hasher;
            for (number, changes) in saved(&group) {
                let changes = changes.iter();
                let changes =
                    changes.map(|(key, change)| (hasher.hash(key), key.into(), change.stored()));
                self.recent.memory.add(number, changes);
            }
            self.make_visible(last, self.new_large(&group));
        }
        for (waiting, number) in group {
            waiting.answer(number);
        }
    }

    /// The new large value of each key that is changed, or `None` if it has none now.
    fn new_large(&self, group: &[Numbered]) -> Vec<(KeyId, Option<Arc<Place>>)> {
        let changes = || saved(group).map(|(_, changes)| changes);
        if !changes().any(Changes::has_uploaded) && self.shared.large_values() == 0 {
            // Then there is nothing to replace either.
            return Vec::new();
        }
        let new = |change: &KeyChange| match change {
            KeyChange::SetLarge(_, large) => Some(Arc::clone(large)),
            KeyChange::Set(_) | KeyChange::Delete => None,
        };
        let changes = changes().flat_map(Changes::iter);
        let changes = changes.map(|(key, change)| (self.shared.hasher.id(key), new(change)));
        changes.collect()
    }

    /// Lets readers see everything up to this commit, with these large values.
    fn make_visible(&self, last: CommitNo, large: Vec<(KeyId, Option<Arc<Place>>)>) {
        let mut old = Vec::new();
        {
            let values = self.shared.large.write();
            let mut values = values.unwrap_or_else(PoisonError::into_inner);
            let mut changed = lock(&self.recent.large);
            for (id, new) in large {
                let info = new.as_ref().map(|large| large.info());
                let before = values.set(id, new);
                if info.is_some() || before.is_some() {
                    changed.insert(id, info);
                }
                old.extend(before);
            }
            // Whoever finds that a value was replaced can see the commit that did it.
            self.shared.visible.store(last.0, Ordering::Release);
        }
        // The slots of the old values are free from here on, unless someone still reads them.
        if !old.is_empty() {
            drop(old);
            self.shared.freed.store(true, Ordering::Relaxed);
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
        }
        Ok(())
    }

    /// Starts a new memory table and a new WAL file. They always go together, so a WAL
    /// file can be deleted once its memory table is saved.
    fn start_memory_table(&mut self) -> Result<(), Error> {
        let wal_size = self.wal.size();
        let result = self.wal.start_file();
        let next_wal = self.check_wal(result)?;
        self.shared.space.wal_grew(self.wal.size());
        // Commits to keys that are not needed any more all came before that was known.
        let cleared = self.shared.clearing().number;
        let recent = Arc::new(Recent::new(
            Memtable::default(),
            LargeChanges::new(),
            cleared,
        ));
        let full = FullTable {
            recent: std::mem::replace(&mut self.recent, Arc::clone(&recent)),
            last_commit: self.last_saved(),
            next_wal,
            wal_size,
        };
        self.last_before = self.last_saved();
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

/// Those that are saved, with their numbers.
fn saved(group: &[Numbered]) -> impl Iterator<Item = (CommitNo, &Changes)> {
    let all = group.iter();
    all.filter_map(|(waiting, number)| Some(((*number)?, &waiting.changes)))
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
