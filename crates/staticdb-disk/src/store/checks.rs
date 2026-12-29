//! Commits that are only saved if the objects that they are based on are still the same.
//!
//! The writer checks that right before it writes the commit, in the order of the commits. It never
//! waits for the disk, because all other commits would wait with it. So this takes two steps:
//!
//! 1. The caller looks up which versions there are, which may need the disk. It also notes the
//!    last commit that counted for this.
//! 2. When it is the commit's turn, the writer looks for a newer change to its keys: among the
//!    commits before it in the same group, and in the memory tables. If there is none, what was
//!    looked up is still true, as long as no commit from after the lookup is in a sorted table by
//!    now. Otherwise nobody can tell, and the caller has to look again. That is rare, because a
//!    whole memory table has to be saved in between.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::oneshot;

use crate::changes::{Change, Changes};
use staticdb_files::PageFile;
use staticdb_types::{CommitNo, Error, Key, KeyHasher, Version, check_key};

use super::commits::{Store, Ticket, Waiting};
use super::layers::Layers;
use super::shared::{Answer, Search, Shared};

/// The most that the checks of one commit can take. That is enough for 17,000 keys of 20 bytes, and
/// the writer needs a few milliseconds for them.
const MAX_CHECKS: usize = 1 << 20;
/// What a check takes on top of its key.
const CHECK_HEAD: usize = size_of::<Check>();

/// The version that a key has to have. `None` means that there has to be no object.
type Check = (Key, Option<Version>);

/// Which versions of some objects a commit is based on. It is only saved if they are the current
/// ones.
///
/// They are not a part of [`Changes`], because programs make those, and cannot use checks yet.
#[derive(Debug, Clone, Default)]
pub struct Checks {
    all: Vec<Check>,
    size: usize,
}

impl Checks {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds that the object of this key has to have this version. With `None`, there has to be no
    /// object. One that was deleted is no object.
    pub fn add(&mut self, key: impl AsRef<[u8]>, version: Option<Version>) -> Result<(), Error> {
        let key = key.as_ref();
        check_key(key)?;
        let size = self.size + CHECK_HEAD + key.len();
        if size > MAX_CHECKS {
            return Err(Error::TooLarge(
                "one commit can have at most 1 MiB of checks",
            ));
        }
        self.size = size;
        self.all.push((key.into(), version));
        Ok(())
    }

    pub(super) fn keys(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.all.iter().map(|(key, _)| &**key)
    }
}

/// Which versions the keys of some checks had at one moment.
pub struct Looked {
    checks: Arc<Checks>,
    /// In the same order.
    found: Vec<Option<Version>>,
    /// The last commit that counted.
    since: CommitNo,
}

impl Looked {
    /// Whether a check had already failed at that moment.
    pub fn has_changed(&self) -> bool {
        let mut pairs = self.checks.all.iter().zip(&self.found);
        pairs.any(|((_, expected), found)| expected != found)
    }

    pub(super) fn checks(&self) -> &Checks {
        &self.checks
    }
}

/// What can be looked up without using the disk.
pub enum LookUp {
    Known(Looked),
    OnDisk(Unfinished),
}

/// A lookup that needs the disk for some of its keys.
pub struct Unfinished {
    looked: Looked,
    /// Which of the keys these are for.
    searches: Vec<(usize, Search)>,
}

impl Shared {
    /// Looks up which versions the keys of these checks have now, all at the same moment.
    pub fn look_up(&self, checks: &Arc<Checks>) -> Result<LookUp, Error> {
        let view = self.view();
        let mut found = Vec::with_capacity(checks.all.len());
        let mut searches = Vec::new();
        for (at, key) in checks.keys().enumerate() {
            found.push(match self.look(key, view.clone())? {
                Answer::Known(found) => found.map(|(_, version)| version),
                Answer::OnDisk(search) => {
                    searches.push((at, search));
                    None
                }
            });
        }
        let looked = Looked {
            checks: Arc::clone(checks),
            found,
            since: view.limit,
        };
        Ok(match searches.is_empty() {
            true => LookUp::Known(looked),
            false => LookUp::OnDisk(Unfinished { looked, searches }),
        })
    }

    /// Finishes a lookup that needs the disk.
    pub fn finish_look_up(
        &self,
        unfinished: Unfinished,
        file: &mut PageFile,
    ) -> Result<Looked, Error> {
        let mut looked = unfinished.looked;
        for (at, search) in &unfinished.searches {
            let found = self.find(search, file)?;
            looked.found[*at] = found.map(|(_, version)| version);
        }
        Ok(looked)
    }
}

/// What a commit with checks waits with.
pub struct Attempt {
    pub looked: Looked,
    pub reply: oneshot::Sender<Result<Tried, Error>>,
}

/// What becomes of a commit with checks if nothing is wrong with it.
#[derive(Debug)]
pub enum Tried {
    /// It is saved. Every object that it changed has this version now.
    Saved(Version),
    /// The writer could not tell whether the checks hold, so they have to be looked up again. The
    /// changes come back.
    LookAgain(Changes),
}

/// Whether the checks of a commit hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verified {
    Yes,
    No,
    /// Only the disk could tell.
    Unknown,
}

/// What the writer knows about the keys that the commits of one group have checks for.
pub(super) struct Newest {
    /// The last change to each of these keys in the group so far, if there is one.
    group: HashMap<Key, Option<Last>>,
    layers: Arc<Layers>,
}

/// The version that a key has after the last change to it, or `None` if that was a delete.
#[derive(Debug, Clone, Copy)]
struct Last(Option<Version>);

impl Newest {
    /// Gives `None` if no commit in this group has checks. Then there is nothing to know.
    pub(super) fn before(store: &Store, group: &[Waiting]) -> Option<Self> {
        let keys = || {
            group.iter().filter_map(|waiting| match &waiting.ticket {
                Ticket::Checked(attempt) => Some(attempt.looked.checks().keys()),
                _ => None,
            })
        };
        let count = keys().map(|keys| keys.len()).sum();
        if count == 0 {
            return None;
        }
        let mut none_yet = HashMap::with_capacity(count);
        none_yet.extend(keys().flatten().map(|key| (key.into(), None)));
        Some(Self {
            group: none_yet,
            layers: store.shared.now().0,
        })
    }

    /// Adds a commit that comes after all others so far.
    pub(super) fn add(&mut self, changes: &Changes, number: CommitNo) {
        for (key, change) in changes.iter() {
            if let Some(last) = self.group.get_mut(key) {
                *last = Some(Last(match change {
                    Change::Delete => None,
                    Change::Set(_) | Change::SetLarge(..) => Some(Version(number)),
                }));
            }
        }
    }

    /// Whether the checks hold for a commit that comes right after all that were added.
    pub(super) fn verify(&self, looked: &Looked, hasher: &KeyHasher) -> Verified {
        let mut result = Verified::Yes;
        for ((key, expected), found) in looked.checks.all.iter().zip(&looked.found) {
            let last = self.group[key].or_else(|| self.in_memory(key, hasher));
            let now = match last {
                Some(Last(version)) => version,
                None if self.layers.last_sorted <= looked.since => *found,
                None => {
                    result = Verified::Unknown;
                    continue;
                }
            };
            if now != *expected {
                return Verified::No;
            }
        }
        result
    }

    /// The last change to this key in the memory tables.
    fn in_memory(&self, key: &[u8], hasher: &KeyHasher) -> Option<Last> {
        let last = CommitNo(u64::MAX);
        let stored = self.layers.in_memory(hasher.hash(key), key, last)?;
        Some(Last(stored.map(|(_, version)| version)))
    }
}
