//! Commits that are only saved if the objects that they are based on are still the same.
//!
//! The writer checks that right before it writes the commit, in the order of the commits. It never
//! waits for the disk, because all other commits would wait with it. So this takes two steps:
//!
//! 1. The caller looks up which versions there are, which may need the disk. It also notes the
//!    last commit that counted for this.
//! 2. When it is the commit's turn, the writer looks for a newer change to its keys: among the
//!    commits before it that are not in a memory table yet, and in the memory tables. If there is
//!    none, what was looked up is still true, as long as no commit from after the lookup is in a
//!    sorted table by now. Otherwise nobody can tell, and the caller has to look again. That is
//!    rare, because a whole memory table has to be saved in between.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::oneshot;

use crate::changes::{Change, Changes};
use staticdb_files::PageFile;
use staticdb_joint::Verdict;
use staticdb_types::{CommitNo, Error, Key, KeyHasher, Version, check_key};

use super::commits::{Store, Ticket, Waiting};
use super::layers::Layers;
use super::planned::ELSEWHERE;
use super::shared::{Answer, Found, Search, Shared};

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
/// They are not a part of [`Changes`], because programs make those, and cannot use checks yet. When
/// a range moves to another store today, its objects get other versions there.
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
                Answer::Known(Found::Here(found)) => found.map(|(_, version)| version),
                Answer::Known(Found::Elsewhere) => return Err(ELSEWHERE),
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
    /// The last change to each of these keys that is not in a memory table yet, if there is one.
    waiting: HashMap<Key, Option<Last>>,
    layers: Arc<Layers>,
    /// The last commit in the sorted tables of these layers.
    last_sorted: CommitNo,
}

/// What the last change to a key leaves there.
#[derive(Debug, Clone, Copy)]
enum Last {
    Version(Option<Version>),
    /// It is a joint commit, and nobody knows yet whether it counts.
    Undecided,
}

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
        let mut waiting = HashMap::with_capacity(count);
        waiting.extend(keys().flatten().map(|key| (key.into(), None)));
        // Both have to be from the same moment. If a memory table left the layers in between, its
        // commits would be in neither.
        let (layers, borders) = store.shared.listed_now();
        let mut newest = Self {
            waiting,
            layers,
            last_sorted: borders.last_commit,
        };
        for pending in &store.pending {
            if let Some(number) = pending.number {
                newest.add(&pending.changes, &pending.ticket, number);
            }
        }
        Some(newest)
    }

    /// Adds a commit that comes after all others so far.
    pub(super) fn add(&mut self, changes: &Changes, ticket: &Ticket, number: CommitNo) {
        let counts = match ticket {
            Ticket::Own(_) | Ticket::Checked(_) | Ticket::Close(_) | Ticket::Open(_) => true,
            Ticket::Part(part) => match part.verdict() {
                Verdict::Counts => true,
                Verdict::GivenUp => return,
                Verdict::Open | Verdict::InDoubt => false,
            },
        };
        for (key, change) in changes.iter() {
            if let Some(last) = self.waiting.get_mut(key) {
                *last = Some(match change {
                    _ if !counts => Last::Undecided,
                    Change::Delete => Last::Version(None),
                    Change::Set(_) | Change::SetLarge(..) => Last::Version(Some(Version(number))),
                });
            }
        }
    }

    /// Whether the checks hold for a commit that comes right after all that were added.
    pub(super) fn verify(&self, looked: &Looked, hasher: &KeyHasher) -> Verified {
        let mut result = Verified::Yes;
        for ((key, expected), found) in looked.checks.all.iter().zip(&looked.found) {
            let last = self.waiting[key].or_else(|| self.in_memory(key, hasher));
            let now = match last {
                // If it counts, the check fails. If not, it does no harm to read the object again.
                Some(Last::Undecided) => return Verified::No,
                Some(Last::Version(version)) => version,
                None if self.last_sorted <= looked.since => *found,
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

    /// The last change to this key in the memory tables, whether readers can see it or not.
    fn in_memory(&self, key: &[u8], hasher: &KeyHasher) -> Option<Last> {
        let last = CommitNo(u64::MAX);
        let stored = self.layers.in_memory(hasher.hash(key), key, last)?;
        Some(Last::Version(stored.map(|(_, version)| version)))
    }
}
