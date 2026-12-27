//! Commits that several stores save together.
//!
//! Each store saves its part with a flush of its own, all at the same time. The commit
//! counts once every store has its part, and none of them has given it up. Nothing else has
//! to be written for that. Afterwards each store notes that it is settled, so that it does
//! not have to ask the others after a crash.
//!
//! This crate only decides. It knows nothing about files, and gets from the stores what it has
//! to know. It can change at any time.

#![allow(
    missing_docs,
    reason = "only other crates of StaticDB use it, and most names say enough"
)]

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::oneshot;

use staticdb_types::{Error, Input};

/// The number of a joint commit. In every WAL, they are in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct JointNo {
    /// Every opening of the database has a higher number than the ones before.
    pub opening: u64,
    pub count: u64,
}

/// For the WAL and the manifest.
pub fn write_joint_no(out: &mut Vec<u8>, number: JointNo) {
    out.extend_from_slice(&number.opening.to_le_bytes());
    out.extend_from_slice(&number.count.to_le_bytes());
}

/// Reads what [`write_joint_no`] wrote.
pub fn read_joint_no(input: &mut Input<'_>) -> Option<JointNo> {
    Some(JointNo {
        opening: input.u64()?,
        count: input.u64()?,
    })
}

/// What each part says about the whole commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JointHead {
    pub number: JointNo,
    /// The numbers of all stores that have a part.
    pub stores: Arc<[u32]>,
}

/// What a store writes down about joint commits, as part of its WAL.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Settled {
    /// All parts up to this one are settled.
    pub up_to: JointNo,
    /// Those that do not count. They can also be later ones.
    pub given_up: Vec<JointNo>,
}

/// Everything that a store has written down about joint commits.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Notes {
    /// The number of the last opening of the database.
    pub opening: u64,
    /// Everything from before this opening is settled in all stores.
    pub oldest: u64,
    /// The last one that is settled, for each opening.
    pub settled: BTreeMap<u64, u64>,
    pub given_up: BTreeSet<JointNo>,
}

impl Notes {
    pub fn add(&mut self, settled: &Settled) {
        let up_to = settled.up_to;
        if up_to != JointNo::default() {
            let last = self.settled.entry(up_to.opening).or_default();
            *last = up_to.count.max(*last);
        }
        self.given_up.extend(&settled.given_up);
    }

    /// Notes that the database was opened again.
    pub fn open(&mut self, opening: u64, oldest: u64) {
        self.opening = opening;
        self.oldest = oldest;
        self.settled = self.settled.split_off(&oldest);
        self.given_up = self.given_up.split_off(&JointNo {
            opening: oldest,
            count: 0,
        });
    }

    /// Whether a part that this store has counts, or `None` if it is not settled yet.
    pub fn counts(&self, number: JointNo) -> Option<bool> {
        if self.given_up.contains(&number) {
            return Some(false);
        }
        let last = self.settled.get(&number.opening)?;
        (number.count <= *last).then_some(true)
    }
}

/// What a store knows about joint commits once its WAL has been read.
#[derive(Debug, Clone, Default)]
pub struct Standing {
    pub store_no: u32,
    pub notes: Notes,
    /// The parts it has that are not settled.
    pub held: Vec<JointHead>,
    /// The parts in its WAL that count for certain.
    pub counted: Vec<JointHead>,
}

/// What becomes of a joint commit after a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Counts,
    GivenUp,
    /// Only a store that is missing could tell.
    InDoubt,
}

/// This store has lost something that others know it had.
#[derive(Debug, PartialEq, Eq)]
pub struct Lost(pub u32);

/// What a store says about a commit of which it should have a part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Has,
    Counts,
    GivenUp,
    NeverHad,
    /// It is so old that it was settled everywhere long ago.
    Past,
}

impl Standing {
    fn answer(&self, number: JointNo) -> Answer {
        if number.opening < self.notes.oldest {
            return Answer::Past;
        }
        match self.notes.counts(number) {
            Some(true) => Answer::Counts,
            Some(false) => Answer::GivenUp,
            None if self.held.iter().any(|head| head.number == number) => Answer::Has,
            None => Answer::NeverHad,
        }
    }
}

/// Decides about every joint commit that is not settled in all of these stores. The same
/// facts always lead to the same result.
pub fn settle(stores: &[Standing]) -> Result<BTreeMap<JointNo, Outcome>, Lost> {
    let by_number: BTreeMap<u32, &Standing> =
        stores.iter().map(|store| (store.store_no, store)).collect();
    let answers = |head: &JointHead| -> Vec<(u32, Option<Answer>)> {
        let ask = |no: &u32| {
            let store = by_number.get(no);
            (*no, store.map(|store| store.answer(head.number)))
        };
        head.stores.iter().map(ask).collect()
    };
    let is_no = |answer: Option<Answer>| matches!(answer, Some(Answer::GivenUp | Answer::NeverHad));

    for head in stores.iter().flat_map(|store| &store.counted) {
        let lost = answers(head).into_iter().find(|(_, answer)| is_no(*answer));
        if let Some((store_no, _)) = lost {
            return Err(Lost(store_no));
        }
    }
    let mut outcomes = BTreeMap::new();
    for store in stores {
        for head in &store.held {
            let answers = answers(head);
            let has = |wanted| answers.iter().any(|(_, answer)| *answer == wanted);
            if has(Some(Answer::Past)) {
                // It was settled here as well once, and that is gone.
                return Err(Lost(store.store_no));
            }
            let no = answers.iter().find(|(_, answer)| is_no(*answer));
            let outcome = match no {
                Some((store_no, _)) if has(Some(Answer::Counts)) => return Err(Lost(*store_no)),
                Some(_) => Outcome::GivenUp,
                None if has(Some(Answer::Counts)) || !has(None) => Outcome::Counts,
                None => Outcome::InDoubt,
            };
            outcomes.insert(head.number, outcome);
        }
    }
    Ok(outcomes)
}

/// Waits for the result of a commit.
pub type Reply = oneshot::Sender<Result<(), Error>>;

/// Makes the writer of a store look again at what it waits for.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// What a store shows to its readers when a joint commit becomes visible.
pub trait Half: Sized + Send {
    /// Shows all of them at the same moment, and does `then` while nobody can look.
    fn show_together(halves: Vec<Self>, then: Option<Then>);
}

/// Done at the moment when readers can see a joint commit.
pub type Then = Box<dyn FnOnce() + Send>;

/// A joint commit that is being saved. All of its parts share it.
pub struct Joint<H> {
    head: JointHead,
    /// One for each store, in the same order.
    wake: Vec<Wake>,
    state: Mutex<State<H>>,
}

struct State<H> {
    parts: Vec<PartState>,
    verdict: Verdict,
    /// The first thing that went wrong.
    error: Option<Error>,
    reply: Option<Reply>,
    /// The stores that are ready to show their part to readers.
    halves: Vec<H>,
    /// Done at the moment when readers can see the commit.
    then: Option<Then>,
    is_visible: bool,
}

#[derive(Default)]
struct PartState {
    saved: Option<Report>,
    /// It has a part, but could not write down that the commit is given up.
    cannot_give_up: bool,
    /// The store is ready to show it.
    has_arrived: bool,
    /// The store has written down how it ended.
    is_noted: bool,
    /// Nobody works on it any more.
    is_gone: bool,
}

/// What became of one part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Report {
    Saved,
    /// It was certainly not saved, and never will be.
    Missing,
    Unknown,
}

/// What is known about the whole commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Open,
    Counts,
    GivenUp,
    /// Nobody can tell until the database is opened again.
    InDoubt,
}

impl<H: Half> Joint<H> {
    /// `then` is done at the moment when readers can see the commit. Gives a part for each
    /// store.
    pub fn start(
        head: JointHead,
        wake: Vec<Wake>,
        reply: Reply,
        then: Option<Then>,
    ) -> Vec<Arc<JointPart<H>>> {
        assert_eq!(head.stores.len(), wake.len());
        let count = wake.len();
        let joint = Arc::new(Self {
            head,
            wake,
            state: Mutex::new(State {
                parts: std::iter::repeat_with(PartState::default)
                    .take(count)
                    .collect(),
                verdict: Verdict::Open,
                error: None,
                reply: Some(reply),
                halves: Vec::with_capacity(count),
                then,
                is_visible: false,
            }),
        });
        let part = |at| {
            let joint = Arc::clone(&joint);
            Arc::new(JointPart { joint, at })
        };
        (0..count).map(part).collect()
    }

    fn state(&self) -> MutexGuard<'_, State<H>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, change: impl FnOnce(&mut State<H>)) {
        let mut state = self.state();
        let before = state.progress();
        change(&mut state);
        state.decide();
        let is_same = state.progress() == before;
        drop(state);
        if !is_same {
            for wake in &self.wake {
                wake();
            }
        }
    }
}

impl<H: Half> State<H> {
    /// If this changes, a writer can have something to do.
    fn progress(&self) -> (Verdict, bool, bool) {
        (self.verdict, self.is_waiting(), self.is_visible)
    }

    fn has(&self, report: Report) -> bool {
        self.parts.iter().any(|part| part.saved == Some(report))
    }

    fn has_certain_error(&self) -> bool {
        !matches!(self.error, None | Some(Error::ResultUnknown(_)))
    }

    /// Whether somebody could write down that the commit is given up.
    fn can_be_given_up(&self) -> bool {
        let mut parts = self.parts.iter();
        parts.any(|part| part.saved == Some(Report::Saved) && !part.cannot_give_up && !part.is_gone)
    }

    fn is_waiting(&self) -> bool {
        self.parts.iter().any(|part| part.saved.is_none())
    }

    fn decide(&mut self) {
        if self.verdict != Verdict::Open {
            return;
        }
        self.verdict = if self.has(Report::Missing) {
            Verdict::GivenUp
        } else if self.is_waiting() {
            Verdict::Open
        } else if !self.has(Report::Unknown) {
            Verdict::Counts
        } else if self.can_be_given_up() {
            Verdict::Open
        } else {
            Verdict::InDoubt
        };
        self.answer_failure();
    }

    fn answer_failure(&mut self) {
        let error = match (self.verdict, self.error.clone()) {
            (Verdict::Open | Verdict::Counts, _) | (_, None) => return,
            // Now it is certain that nothing was saved.
            (Verdict::GivenUp, Some(Error::ResultUnknown(error))) => Error::NotSaved(error),
            (_, Some(error)) => error,
        };
        if let Some(reply) = self.reply.take() {
            // The caller may have stopped waiting.
            let _ = reply.send(Err(error));
        }
    }

    /// Shows the commit to readers once all stores are ready.
    fn show(&mut self) {
        if self.is_visible || self.parts.iter().any(|part| !part.has_arrived) {
            return;
        }
        H::show_together(std::mem::take(&mut self.halves), self.then.take());
        self.is_visible = true;
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Ok(()));
        }
    }
}

/// The part of one store in a joint commit. Its writer has it until everything is settled.
pub struct JointPart<H: Half> {
    joint: Arc<Joint<H>>,
    at: usize,
}

impl<H: Half> JointPart<H> {
    pub fn head(&self) -> &JointHead {
        &self.joint.head
    }

    pub fn number(&self) -> JointNo {
        self.joint.head.number
    }

    fn change(&self, change: impl FnOnce(&mut PartState)) {
        self.joint.change(|state| change(&mut state.parts[self.at]));
    }

    /// The part is on the disk and stays there.
    pub fn saved(&self) {
        self.change(|part| part.saved = Some(Report::Saved));
    }

    /// The part was not saved. With [`Error::ResultUnknown`], nobody knows that.
    pub fn failed(&self, error: Error) {
        self.joint.change(|state| {
            let report = match error {
                Error::ResultUnknown(_) => Report::Unknown,
                _ => Report::Missing,
            };
            state.parts[self.at].saved = Some(report);
            // The one that is certain says more.
            if state.error.is_none() || report == Report::Missing && !state.has_certain_error() {
                state.error = Some(error);
            }
        });
    }

    pub fn verdict(&self) -> Verdict {
        self.joint.state().verdict
    }

    /// Whether this store has to write down that the commit is given up. Until then, it
    /// could still count after a crash.
    pub fn has_to_give_up(&self) -> bool {
        let state = self.joint.state();
        let part = &state.parts[self.at];
        state.verdict == Verdict::Open
            && !state.is_waiting()
            && part.saved == Some(Report::Saved)
            && !part.cannot_give_up
    }

    /// It is written down and flushed.
    pub fn gave_up(&self) {
        self.joint.change(|state| {
            if state.verdict == Verdict::Open {
                state.verdict = Verdict::GivenUp;
                state.answer_failure();
            }
        });
    }

    pub fn could_not_give_up(&self) {
        self.change(|part| part.cannot_give_up = true);
    }

    /// Everything before this part is visible in this store. The commit becomes visible with
    /// the last store that gets here.
    pub fn arrive(&self, half: H) {
        self.joint.change(|state| {
            state.halves.push(half);
            state.parts[self.at].has_arrived = true;
            state.show();
        });
    }

    pub fn has_arrived(&self) -> bool {
        self.joint.state().parts[self.at].has_arrived
    }

    pub fn is_visible(&self) -> bool {
        self.joint.state().is_visible
    }

    /// This store will not ask the others about it any more.
    pub fn noted(&self) {
        self.joint.state().parts[self.at].is_noted = true;
    }

    /// Whether no store will ever ask about it again.
    pub fn is_noted_everywhere(&self) -> bool {
        self.joint.state().parts.iter().all(|part| part.is_noted)
    }
}

impl<H: Half> Drop for JointPart<H> {
    /// Lets nobody wait for a writer that is gone, even if it panicked.
    fn drop(&mut self) {
        let mut state = self.joint.state();
        let is_done = state.is_visible || state.verdict == Verdict::GivenUp;
        state.parts[self.at].is_gone = true;
        if is_done {
            return;
        }
        drop(state);
        self.joint.change(|state| {
            let part = &mut state.parts[self.at];
            part.has_arrived = true;
            if part.saved.is_none() {
                part.saved = Some(Report::Unknown);
                let error = std::io::Error::other("a writer thread stopped");
                state
                    .error
                    .get_or_insert(Error::ResultUnknown(Arc::new(error)));
            }
            if state.verdict == Verdict::Counts {
                state.show();
            }
        });
    }
}
