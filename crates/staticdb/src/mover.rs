//! Moves ranges of keys between stores, and decides when.
//!
//! It works in small steps. The data of one range is copied to the new store as a finished
//! sorted table. Then a joint commit hands the range over, all or nothing. So every key
//! has exactly one owner at every moment, also after a crash. Until that commit, nothing
//! refers to the copy.

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::io;
use std::ops::ControlFlow;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use crate::database::Inner;
use crate::error::Error;
use crate::handover::{Handover, Taken};
use crate::large::{Large, UnflushedValue};
use crate::object::{Changes, Pointer, Stored};
use crate::pages::{OwnerId, PageFile};
use crate::ranges::{HashRange, Ranges, Territory};
use crate::shard::{KeyHash, KeyId};
use crate::store::Shared;
use crate::table::Entry;
use crate::worker::{Status, Store, writer_stopped};

/// Sizes that tests make small.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pace {
    /// About how many bytes one step moves, without large values. Meanwhile, commits to these
    /// keys wait.
    pub step: u64,
    /// One step takes no more large values once it has this many bytes of them.
    pub large_step: u64,
    /// How often the mover looks whether something has to move.
    pub check: Duration,
}

impl Pace {
    pub const NORMAL: Self = Self {
        step: 64 << 20,
        large_step: 1 << 30,
        check: Duration::from_secs(5),
    };
}

/// All hashes together count as if they had this share of all limits as data already. So a new
/// SSD gets its share of the keys even while there is little data.
const ASSUMED: f64 = 0.1;
/// Data moves once the fill levels of two stores are this far apart.
const APART: f64 = 0.1;
/// No store gets so much that it would be fuller than this.
const MOST: f64 = 0.75;
/// With this many tables that are not merged, a store gets nothing more for now.
const MANY_TABLES: usize = 6;
/// After this many steps, both stores save what they have in memory. Before that, the new
/// tables cannot be merged, and the old data cannot be dropped.
const STEPS_UNTIL_SAVED: u32 = 4;
/// How often the mover waits for old data to be cleaned up. A damaged table is never cleaned, and
/// must not keep everything else from moving.
const MOST_WAITS: u32 = 20;

/// The thread that moves data.
pub(crate) struct Mover {
    signal: Arc<Signal>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
pub(crate) struct Signal {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    must_end: bool,
    must_look: bool,
    /// Stores that have to be emptied, and who waits for that.
    drains: Vec<Drain>,
}

struct Drain {
    store_no: u32,
    reply: oneshot::Sender<Result<(), Error>>,
}

impl Signal {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state());
        self.changed.notify_all();
    }

    /// Waits for as long as this, unless there is something new. Gives `false` if the thread
    /// has to end.
    fn rest(&self, time: Duration) -> bool {
        let is_calm = |state: &mut State| !state.must_end && !state.must_look;
        let result = self.changed.wait_timeout_while(self.state(), time, is_calm);
        let (mut state, _) = result.unwrap_or_else(PoisonError::into_inner);
        state.must_look = false;
        !state.must_end
    }

    /// Empties this store.
    pub fn drain(&self, store_no: u32) -> oneshot::Receiver<Result<(), Error>> {
        let (reply, result) = oneshot::channel();
        self.change(|state| {
            state.must_look = true;
            state.drains.push(Drain { store_no, reply });
        });
        result
    }

    /// Which store has to be emptied first.
    fn drained(&self) -> Option<u32> {
        let mut state = self.state();
        // Whoever stops waiting wants nothing any more.
        state.drains.retain(|drain| !drain.reply.is_closed());
        state.drains.first().map(|drain| drain.store_no)
    }

    fn answer(&self, store_no: u32, result: &Result<(), Error>) {
        let mut state = self.state();
        for drain in state
            .drains
            .extract_if(.., |drain| drain.store_no == store_no)
        {
            // The caller may have stopped waiting.
            let _ = drain.reply.send(result.clone());
        }
    }
}

impl Mover {
    pub fn start(inner: Arc<Inner>, pace: Pace) -> io::Result<Self> {
        let signal = Arc::<Signal>::default();
        let own = Arc::clone(&signal);
        let thread = thread::Builder::new()
            .name("staticdb-mover".to_owned())
            .spawn(move || run(&inner, pace, &own))?;
        Ok(Self {
            signal,
            thread: Some(thread),
        })
    }

    pub const fn signal(&self) -> &Arc<Signal> {
        &self.signal
    }

    /// Waits until it has finished the step that it is at.
    pub fn end(mut self) {
        self.signal.change(|state| state.must_end = true);
        if let Some(thread) = self.thread.take() {
            // It fails only if the thread panicked, and then it is gone.
            let _ = thread.join();
        }
    }
}

impl Drop for Mover {
    /// It ends by itself after the step that it is at. Until then, it keeps the stores open.
    fn drop(&mut self) {
        self.signal.change(|state| state.must_end = true);
    }
}

/// What has to move, and how much of it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Plan {
    /// Places in the list of stores.
    from: usize,
    to: usize,
    /// How much of the weight of `from` has to go. See [`Weight`].
    amount: f64,
}

/// How much a store has to carry: its data, and an assumed amount for its share of the keys.
#[derive(Debug, Clone, Copy)]
struct Weight {
    used: f64,
    share: f64,
    limit: f64,
    /// It takes part in moving data.
    can_move: bool,
    /// It has to be emptied, or is empty and no longer belongs to the database.
    is_leaving: bool,
}

#[expect(clippy::cast_precision_loss, reason = "these are only estimates")]
fn weights(stores: &[Status], leaving: impl Fn(u32) -> bool) -> Vec<Weight> {
    let weight = |store: &Status| Weight {
        used: store.used as f64,
        share: store.share,
        limit: store.limit as f64,
        can_move: !store.is_stopped,
        is_leaving: leaving(store.store),
    };
    stores.iter().map(weight).collect()
}

/// Decides what to move, or gives `None` if everything is good as it is.
fn plan(stores: &[Weight]) -> Option<Plan> {
    let staying = || stores.iter().filter(|store| !store.is_leaving);
    let limits: f64 = staying().map(|store| store.limit).sum();
    let assumed = limits * ASSUMED;
    let weight = |store: &Weight| assumed.mul_add(store.share, store.used);
    let level = |at: usize| weight(&stores[at]) / stores[at].limit;

    // Only stores that take something without getting too full.
    let room = |at: usize| stores[at].limit.mul_add(MOST, -stores[at].used);
    let can_take = |at: &usize| {
        let store = &stores[*at];
        store.can_move && !store.is_leaving && room(*at) > 0.0
    };
    let all = 0..stores.len();
    let by_level = |a: &usize, b: &usize| level(*a).total_cmp(&level(*b));
    let to = all.clone().filter(can_take).min_by(by_level)?;

    let has_to_leave = |at: &usize| {
        let store = &stores[*at];
        store.can_move && store.is_leaving && store.share > 0.0
    };
    if let Some(from) = all.clone().find(has_to_leave) {
        return Some(Plan {
            from,
            to,
            amount: f64::INFINITY,
        });
    }
    let can_give = |at: &usize| stores[*at].can_move && !stores[*at].is_leaving;
    let from = all.filter(can_give).max_by(by_level)?;
    if level(from) - level(to) <= APART {
        return None;
    }
    let average = staying().map(weight).sum::<f64>() / limits;
    let too_much = (level(from) - average) * stores[from].limit;
    let too_little = (average - level(to)) * stores[to].limit;
    let amount = too_much.min(too_little).min(room(to));
    (amount > 0.0).then_some(Plan { from, to, amount })
}

/// Chooses the next range to move: one that the old store has, and that the new one can take.
/// It is at most as wide as this share of all hashes.
pub(crate) fn choose(
    from: &Territory,
    to: &Territory,
    avoid: &Ranges,
    share: f64,
) -> Option<HashRange> {
    let mut allowed = from.own.clone();
    for range in to.given.iter().map(|(range, _)| *range).chain(avoid.iter()) {
        allowed.remove(range);
    }
    // A range right after one that the new store has makes that one longer. Otherwise, there
    // would be more and more of them.
    let is_next = |range: &HashRange| {
        let before = range.first.0.checked_sub(1).map(KeyHash);
        before.is_some_and(|before| to.own.contains(before))
    };
    let mut best = allowed
        .iter()
        .find(is_next)
        .or_else(|| allowed.iter().next())?;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "it is limited to what fits"
    )]
    let width = (share * 2_f64.powi(64)).clamp(1.0, 2_f64.powi(63)) as u64;
    if share < 1.0 {
        let last = best.first.0.saturating_add(width - 1);
        best.last = best.last.min(KeyHash(last));
    }
    Some(best)
}

fn run(inner: &Arc<Inner>, pace: Pace, signal: &Signal) {
    let mut work = Work {
        inner,
        pace,
        signal,
        plan: None,
        avoid: Ranges::default(),
        waits: 0,
        steps: 0,
    };
    loop {
        let start = Instant::now();
        let drained = signal.drained();
        let rest = match work.go_on(drained) {
            Ok(Progress::Moved) if drained.is_some() => Duration::ZERO,
            // The other work of the stores is more important.
            Ok(Progress::Moved) => start.elapsed(),
            Ok(Progress::MustWait) => Duration::from_millis(20),
            Ok(Progress::Nothing) => pace.check,
            Err(error) => {
                work.plan = None;
                if let Some(store_no) = drained {
                    signal.answer(store_no, &Err(error));
                }
                pace.check
            }
        };
        if !signal.rest(rest) {
            work.stop();
            return;
        }
    }
}

enum Progress {
    Moved,
    /// A store first has to finish something else.
    MustWait,
    Nothing,
}

struct Work<'a> {
    inner: &'a Arc<Inner>,
    pace: Pace,
    signal: &'a Signal,
    plan: Option<Plan>,
    /// Ranges that could not be moved.
    avoid: Ranges,
    /// How often it has waited for old data to be cleaned up.
    waits: u32,
    /// How many steps were done since the stores saved their memory.
    steps: u32,
}

impl Work<'_> {
    fn stores(&self) -> &[Arc<Store>] {
        self.inner.stores()
    }

    /// Does the next step of the plan, or makes a new one.
    fn go_on(&mut self, drained: Option<u32>) -> Result<Progress, Error> {
        if let Some(store_no) = drained {
            let store = self.inner.numbered(store_no)?;
            if store.shared().is_stopped() {
                return Err(Error::Unavailable);
            }
            if store.shared().territory().own.is_empty() {
                self.stop();
                let result = self.inner.remove(store_no);
                self.signal.answer(store_no, &result);
                return Ok(Progress::MustWait);
            }
        }
        let is_leaving = |store_no| drained == Some(store_no) || self.inner.is_removed(store_no);
        let statuses: Vec<_> = self.stores().iter().map(|store| store.status()).collect();
        let weights = weights(&statuses, is_leaving);
        let is_drain = |plan: &Plan| weights[plan.from].is_leaving;
        if self
            .plan
            .is_some_and(|plan| plan.amount <= 0.0 || is_drain(&plan) != drained.is_some())
        {
            self.stop();
        }
        let plan = match self.plan {
            Some(plan) => plan,
            None => {
                // What was moved still takes up space for a while. Until that is over, nobody
                // knows how full the stores really are.
                let is_clean = |store: &Arc<Store>| store.shared().territory().given.is_empty();
                let is_clean = self.stores().iter().all(is_clean);
                if drained.is_none() && !is_clean && self.waits < MOST_WAITS {
                    self.waits += 1;
                    return Ok(Progress::Nothing);
                }
                self.waits = 0;
                match plan(&weights) {
                    Some(plan) => *self.plan.insert(plan),
                    None if drained.is_some() => {
                        let store_no = self.fullest(drained);
                        return Err(Error::StoreFull(store_no));
                    }
                    None => return Ok(Progress::Nothing),
                }
            }
        };

        let store = |at: usize| Arc::clone(&self.stores()[at]);
        let (from, to) = (store(plan.from), store(plan.to));
        if to.shared().waiting_tables() >= MANY_TABLES {
            if self.steps > 0 {
                self.save_both(plan);
            }
            return Ok(Progress::MustWait);
        }
        if to.status().free < 2 * self.pace.step {
            // Another one may have more room.
            self.stop();
            return match drained {
                Some(_) => Err(Error::StoreFull(to.number())),
                None => Ok(Progress::Nothing),
            };
        }
        let share = share_for(&weights, plan);
        let (own, theirs) = (from.shared().territory(), to.shared().territory());
        let Some(range) = choose(&own, &theirs, &self.avoid, share) else {
            // The new store still has old data there, or it cannot be read.
            self.save_both(plan);
            self.stop();
            return match drained {
                Some(_) if !self.avoid.is_empty() => Err(Error::Unavailable),
                Some(_) => Ok(Progress::MustWait),
                None => Ok(Progress::Nothing),
            };
        };
        for store in [&from, &to] {
            store.set_cleaning(false);
        }
        match move_range(self.inner, plan.from, plan.to, range, self.pace) {
            Ok((range, bytes)) => {
                let assumed = assumed(&weights) * range.share();
                #[expect(clippy::cast_precision_loss, reason = "it is only an estimate")]
                let amount = bytes as f64 + assumed;
                if let Some(plan) = &mut self.plan {
                    plan.amount -= amount;
                }
                self.steps += 1;
                if self.steps >= STEPS_UNTIL_SAVED {
                    self.save_both(plan);
                }
                Ok(Progress::Moved)
            }
            Err(error) => {
                if matches!(error, Error::Damaged { .. }) {
                    self.avoid.add(range);
                }
                self.stop();
                Err(error)
            }
        }
    }

    /// The store that is to blame if nothing can be moved.
    fn fullest(&self, drained: Option<u32>) -> u32 {
        let stores = self.stores().iter();
        let others = stores.filter(|store| Some(store.number()) != drained);
        others
            .map(|store| store.number())
            .next()
            .unwrap_or_default()
    }

    /// Ends the plan. The old data can be cleaned up now.
    fn stop(&mut self) {
        if let Some(plan) = self.plan.take() {
            self.save_both(plan);
        }
        for store in self.stores() {
            store.set_cleaning(true);
        }
    }

    fn save_both(&mut self, plan: Plan) {
        self.steps = 0;
        self.stores()[plan.from].save_memory();
        self.stores()[plan.to].save_memory();
    }
}

fn assumed(weights: &[Weight]) -> f64 {
    let staying = weights.iter().filter(|store| !store.is_leaving);
    staying.map(|store| store.limit).sum::<f64>() * ASSUMED
}

/// How wide a range can be so that it does not have more than what the plan needs. One step
/// ends early anyway if there is too much in it.
fn share_for(weights: &[Weight], plan: Plan) -> f64 {
    let from = &weights[plan.from];
    if plan.amount.is_infinite() || from.share <= 0.0 {
        return 1.0;
    }
    let weight = from.used / from.share + assumed(weights);
    (plan.amount / weight).min(1.0)
}

/// Copies of large values that are on the new disk already.
type Copies = HashMap<(KeyId, OwnerId), (UnflushedValue, OwnerId)>;

/// Moves the first part of this range that is not too large for one step. Gives the range that
/// was moved, and how many bytes it had.
pub(crate) fn move_range(
    inner: &Arc<Inner>,
    from: usize,
    to: usize,
    range: HashRange,
    pace: Pace,
) -> Result<(HashRange, u64), Error> {
    let (old, new) = (&inner.stores()[from], &inner.stores()[to]);
    let mut step = Step::new(old.shared(), new.shared())?;
    let (range, bytes) = step.prepare(range, pace)?;
    // From here on, commits to these keys wait.
    let _closed = inner.close(range);
    // Those that were started before are done after this. A commit without changes does it.
    let (reply, result) = oneshot::channel();
    inner.send_alone(from, Changes::new(), reply);
    result.blocking_recv().map_err(|_| writer_stopped())??;

    let taken = step.copy(range)?;
    let give = Changes::handing_over(Handover::Give(range))?;
    let take = Changes::handing_over(Handover::Take(Arc::new(taken)))?;
    let (reply, result) = oneshot::channel();
    inner.hand_over(vec![(from, give), (to, take)], range, to, reply);
    result.blocking_recv().map_err(|_| writer_stopped())??;
    Ok((range, bytes))
}

/// The work of one step.
pub(crate) struct Step<'a> {
    old: &'a Arc<Shared>,
    new: &'a Arc<Shared>,
    old_file: PageFile,
    new_file: PageFile,
    copies: Copies,
    most_small: usize,
}

impl<'a> Step<'a> {
    pub fn new(old: &'a Arc<Shared>, new: &'a Arc<Shared>) -> io::Result<Self> {
        Ok(Self {
            old,
            new,
            old_file: old.open_file()?,
            new_file: new.open_file()?,
            copies: Copies::new(),
            most_small: old.most_small(),
        })
    }

    /// Decides how much this step can move, and copies the large values in it. Everything can
    /// still change meanwhile.
    pub fn prepare(&mut self, mut range: HashRange, pace: Pace) -> Result<(HashRange, u64), Error> {
        let mut large = Vec::new();
        let (mut small_bytes, mut large_bytes) = (0, 0);
        let mut last = None;
        let hasher = self.old.hasher();
        let next = self.old.scan(range, &mut self.old_file, |key, entry| {
            // All keys with the same hash have to move together.
            let is_enough = small_bytes >= pace.step || large_bytes >= pace.large_step;
            if is_enough && last != Some(key.hash) {
                return Ok(ControlFlow::Break(()));
            }
            last = Some(key.hash);
            small_bytes += (key.key.len() + entry.bytes.len()) as u64;
            if let Some(pointer) = pointer(entry) {
                large_bytes += pointer.size;
                large.push((hasher.id(key.key), pointer.owner));
            }
            Ok(ControlFlow::Continue(()))
        })?;
        if let Some(next) = next {
            range.last = KeyHash(next.0 - 1);
        }
        for (key, owner) in large {
            // It may have been replaced since.
            if let Some(value) = self.old.large_value(key, owner) {
                let copy = self.copy_large(&value)?;
                self.copies.insert((key, owner), copy);
            }
        }
        Ok((range, small_bytes + large_bytes))
    }

    fn copy_large(&mut self, value: &Large) -> Result<(UnflushedValue, OwnerId), Error> {
        let mut writing = self.new.start_upload(Some(value.size()))?;
        let mut part = Vec::new();
        let mut done = 0;
        while done < value.size() {
            part.clear();
            value.read(&mut self.old_file, done, self.most_small, &mut part)?;
            self.new
                .write_upload(&mut writing, &mut self.new_file, &part)?;
            done += part.len() as u64;
        }
        let owner = writing.owner();
        Ok((writing.finish(), owner))
    }

    /// Writes everything in this range to the new store. Nothing in it can change now.
    pub fn copy(&mut self, range: HashRange) -> Result<Taken, Error> {
        let (old, new) = (self.old, self.new);
        let hasher = old.hasher();
        // These objects are older than anything that the new store will ever have for their
        // keys. The number only has to be one that its readers can see.
        let commit_no = new.last_commit();
        let mut builder = None;
        let mut large = Vec::new();
        let mut scan_file = old.open_file()?;
        old.scan(range, &mut scan_file, |key, entry| {
            let builder = builder.get_or_insert_with(|| new.builder(commit_no));
            let mut place = [0; _];
            let stored;
            let mut entry = *entry;
            if let Some(pointer) = pointer(&entry) {
                let id = hasher.id(key.key);
                let copy = match self.copies.remove(&(id, pointer.owner)) {
                    Some(copy) => copy,
                    // It is a new one, or the one from before was gone too soon.
                    None => {
                        let value = old.large_value(id, pointer.owner);
                        let problem = "a large value is not listed";
                        let value = value.ok_or_else(|| Error::damaged("MANIFEST", 0, problem))?;
                        self.copy_large(&value)?
                    }
                };
                stored = Stored::Large(Pointer {
                    owner: copy.1,
                    ..pointer
                });
                large.push((id, key.hash, copy.0));
                entry = Entry::new(Some(&stored), &mut place);
            }
            let result = builder.add(key, commit_no, entry);
            result.map_err(|error| new.not_written(error))?;
            Ok(ControlFlow::Continue(()))
        })?;
        let table = builder.map(|builder| builder.finish()).transpose();
        let table = table.map_err(|error| new.not_written(error))?;
        // One flush for everything.
        let flushed = new.flush()?;
        let large = large.into_iter();
        let large = large.map(|(id, hash, value)| (id, hash, value.after(&flushed)));
        Ok(Taken {
            range,
            table: table.map(|table| Arc::new(table.after(&flushed))),
            large: large.collect(),
        })
    }
}

/// Where a large value is, if the entry is one.
fn pointer(entry: &Entry<'_>) -> Option<Pointer> {
    match entry.stored() {
        Some(Stored::Large(pointer)) => Some(pointer),
        _ => None,
    }
}
