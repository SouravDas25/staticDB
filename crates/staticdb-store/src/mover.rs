//! Moves partitions between stores, and decides when.
//!
//! It works in small steps. The data of some partitions that are next to each other is copied to
//! the new store as a finished sorted table. Then a joint commit hands them over, all or nothing. So
//! every partition has exactly one owner at every moment, also after a crash. Until that commit,
//! nothing refers to the copy. A partition always moves as a whole, however large it is.
//!
//! When something has to move is decided here. Who gets it is up to the [`Placement`].

#[cfg(test)]
mod tests;

use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::options::Pace;
use crate::placement::{Placement, Taker};
use crate::problems::no_answer;
use tokio::sync::oneshot;

use crate::router::Router;
use staticdb_disk::{Changes, Status, Store, Transfer};
use staticdb_types::{Error, HashRange, Partition, Ranges, Territory};

/// All partitions together count as if they had this share of all limits as data already. So a new
/// SSD gets its share of them even while there is little data.
const ASSUMED: f64 = 0.1;
/// Data moves once the fill levels of two stores are this far apart.
const APART: f64 = 0.05;
/// No store gets so much that it would be fuller than this.
const MOST: f64 = 0.75;
/// With this many tables that are not merged, a store gets nothing more for now.
const MANY_TABLES: usize = 6;
/// After this many steps, the stores save what they have in memory. Before that, the new tables
/// cannot be merged, and the old data cannot be dropped.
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
    pub fn start(
        router: Arc<Router>,
        pace: Pace,
        placement: &'static dyn Placement,
    ) -> io::Result<Self> {
        let signal = Arc::<Signal>::default();
        let own = Arc::clone(&signal);
        let thread = thread::Builder::new()
            .name("staticdb-mover".to_owned())
            .spawn(move || run(&router, pace, placement, &own))?;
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
#[derive(Debug, Clone, PartialEq)]
struct Plan {
    /// A place in the list of stores.
    from: usize,
    /// How much of the weight of `from` has to go. See [`Weight`].
    amount: f64,
    /// The stores that should get something, the emptiest one first. If `from` only has too much, it
    /// is in the list too, at the end, because a part of it can stay.
    takers: Vec<Taker>,
    /// Something has moved already.
    has_moved: bool,
}

/// How much a store has to carry: its data, and an assumed amount for its share of the keys.
#[derive(Debug, Clone, Copy)]
struct Weight {
    number: u32,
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
        number: store.store,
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
    let free = |at: usize| stores[at].limit.mul_add(MOST, -stores[at].used);
    let can_take = |at: &usize| {
        let store = &stores[*at];
        store.can_move && !store.is_leaving && free(*at) > 0.0
    };
    let all = 0..stores.len();
    let by_level = |a: &usize, b: &usize| level(*a).total_cmp(&level(*b));
    let mut able: Vec<_> = all.clone().filter(can_take).collect();
    able.sort_by(by_level);
    let emptiest = *able.first()?;
    let taker = |at: usize, room: f64| Taker {
        number: stores[at].number,
        room,
    };

    let has_to_leave = |at: &usize| {
        let store = &stores[*at];
        store.can_move && store.is_leaving && store.share > 0.0
    };
    if let Some(from) = all.clone().find(has_to_leave) {
        // Those with more room get more of it.
        let all_free: f64 = able.iter().map(|at| free(*at)).sum();
        let part = (weight(&stores[from]) / all_free).min(1.0);
        let takers = able.iter().map(|at| taker(*at, free(*at) * part));
        return Some(Plan {
            from,
            amount: f64::INFINITY,
            takers: takers.collect(),
            has_moved: false,
        });
    }
    let can_give = |at: &usize| stores[*at].can_move && !stores[*at].is_leaving;
    let from = all.filter(can_give).max_by(by_level)?;
    if level(from) - level(emptiest) <= APART {
        return None;
    }
    let average = staying().map(weight).sum::<f64>() / limits;
    // Until it is as full as all of them are on average.
    let missing = |at: usize| (average - level(at)) * stores[at].limit;
    let mut takers = Vec::with_capacity(able.len() + 1);
    for at in able {
        let room = missing(at).min(free(at));
        if room > 0.0 {
            takers.push(taker(at, room));
        }
    }
    if takers.is_empty() {
        return None;
    }
    // A strategy can also say that something stays where it is.
    takers.push(taker(from, missing(from)));
    let amount = -missing(from);
    (amount > 0.0).then_some(Plan {
        from,
        amount,
        takers,
        has_moved: false,
    })
}

/// What becomes of the next partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Choice {
    /// This one goes to that store, given as a place in the list of stores.
    Move(Partition, usize),
    /// None of the stores has room.
    NoRoom,
    /// None can move now.
    Nothing,
}

/// Which partitions a store can give, and who gets them.
pub(crate) struct Chooser<'a, P> {
    /// The store that they come from, as a place in the list of stores.
    pub from: usize,
    pub territories: &'a [Arc<Territory>],
    /// These cannot be moved.
    pub avoid: &'a Ranges,
    /// Says who gets a partition, as a place in the list of stores.
    pub place: P,
}

impl<P: Fn(Partition) -> Option<usize>> Chooser<'_, P> {
    /// Whether this store can get this partition now. It must have nothing of it any more.
    fn can_go(&self, partition: Partition, to: usize) -> bool {
        let range = partition.range();
        let mut given = self.territories[to].given.iter();
        to != self.from
            && !self.avoid.overlaps(range)
            && !given.any(|(given, _)| given.overlaps(range))
    }

    /// The next partition to move. If possible, it comes right after what the new store has. Then
    /// that range gets longer. Otherwise, there would be more and more ranges.
    pub fn first(&self) -> Choice {
        let mut first = Choice::Nothing;
        for range in self.territories[self.from].own.iter() {
            for partition in range.partitions().into_iter().flatten().map(Partition) {
                let Some(to) = (self.place)(partition) else {
                    return match first {
                        Choice::Nothing => Choice::NoRoom,
                        first => first,
                    };
                };
                if !self.can_go(partition, to) {
                    continue;
                }
                let before = partition
                    .0
                    .checked_sub(1)
                    .map(|before| Partition(before).range());
                if before.is_some_and(|before| self.territories[to].own.overlaps(before)) {
                    return Choice::Move(partition, to);
                }
                if first == Choice::Nothing {
                    first = Choice::Move(partition, to);
                }
                // Those that follow have this one before them.
                break;
            }
        }
        first
    }

    /// This partition and those right after it that go to the same store, at most this many.
    pub fn with_next(&self, first: Partition, to: usize, most: u16) -> HashRange {
        let own = &self.territories[self.from].own;
        let mut range = first.range();
        for next in (first.0..=u16::MAX)
            .skip(1)
            .map(Partition)
            .take(usize::from(most) - 1)
        {
            let is_next =
                own.covers(next.range()) && (self.place)(next) == Some(to) && self.can_go(next, to);
            if !is_next {
                break;
            }
            range.last = next.range().last;
        }
        range
    }
}

fn run(router: &Arc<Router>, pace: Pace, placement: &dyn Placement, signal: &Signal) {
    let mut work = Work {
        router,
        pace,
        placement,
        signal,
        plan: None,
        avoid: Ranges::default(),
        waits: 0,
        steps: 0,
        busy: vec![false; router.stores().len()],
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
    router: &'a Arc<Router>,
    pace: Pace,
    placement: &'a dyn Placement,
    signal: &'a Signal,
    plan: Option<Plan>,
    /// What could not be moved.
    avoid: Ranges,
    /// How often it has waited for old data to be cleaned up.
    waits: u32,
    /// How many steps were done since the stores saved their memory.
    steps: u32,
    /// Which stores took part in those steps.
    busy: Vec<bool>,
}

impl Work<'_> {
    fn stores(&self) -> &[Arc<Store>] {
        self.router.stores()
    }

    /// Does the next step of the plan, or makes a new one.
    fn go_on(&mut self, drained: Option<u32>) -> Result<Progress, Error> {
        if let Some(store_no) = drained {
            let store = self.router.numbered(store_no)?;
            if store.is_stopped() {
                return Err(Error::Unavailable);
            }
            if store.territory().own.is_empty() {
                self.stop();
                let result = self.router.remove(store_no);
                self.signal.answer(store_no, &result);
                return Ok(Progress::MustWait);
            }
        }
        let is_leaving = |store_no| drained == Some(store_no) || self.router.is_leaving(store_no);
        let statuses: Vec<_> = self.stores().iter().map(|store| store.status()).collect();
        let weights = weights(&statuses, is_leaving);
        let is_drain = |plan: &Plan| weights[plan.from].is_leaving;
        let has_ended = |plan: &Plan| plan.amount <= 0.0 || is_drain(plan) != drained.is_some();
        if self.plan.as_ref().is_some_and(has_ended) {
            self.stop();
        }
        let plan = match &self.plan {
            Some(plan) => plan.clone(),
            None => {
                // What was moved still takes up space for a while. Until that is over, nobody
                // knows how full the stores really are.
                let is_clean = |store: &Arc<Store>| store.territory().given.is_empty();
                let is_clean = self.stores().iter().all(is_clean);
                if drained.is_none() && !is_clean && self.waits < MOST_WAITS {
                    self.waits += 1;
                    return Ok(Progress::Nothing);
                }
                self.waits = 0;
                match plan(&weights) {
                    Some(plan) => self.plan.insert(plan).clone(),
                    None if drained.is_some() => {
                        let store_no = self.fullest(drained);
                        return Err(Error::StoreFull(store_no));
                    }
                    None => return Ok(Progress::Nothing),
                }
            }
        };

        // Some of them cannot take anything right now. What stays where it is needs nothing.
        let (mut takers, mut is_waiting) = (Vec::with_capacity(plan.takers.len()), false);
        for taker in &plan.takers {
            let store = self.router.numbered(taker.number)?;
            if self.at(taker.number) == Some(plan.from) {
                takers.push(taker.clone());
            } else if store.waiting_tables() >= MANY_TABLES {
                is_waiting = true;
            } else if store.status().free >= 2 * self.pace.step {
                takers.push(taker.clone());
            }
        }
        let territories: Vec<_> = self
            .stores()
            .iter()
            .map(|store| store.territory())
            .collect();
        let chooser = Chooser {
            from: plan.from,
            territories: &territories,
            avoid: &self.avoid,
            place: |partition| {
                let taker = self.placement.place(partition, &takers)?;
                self.at(takers[taker].number)
            },
        };
        let (first, to_at) = match chooser.first() {
            Choice::Move(first, to) => (first, to),
            // It was only an estimate how much each of them would have to take. With a new plan,
            // those that are ready can take more.
            Choice::NoRoom if drained.is_some() && plan.has_moved => {
                self.stop();
                return Ok(Progress::MustWait);
            }
            Choice::NoRoom if is_waiting => {
                if self.steps > 0 {
                    self.save_memory();
                }
                return Ok(Progress::MustWait);
            }
            Choice::NoRoom => {
                self.stop();
                return match drained {
                    Some(_) => Err(Error::StoreFull(self.fullest(drained))),
                    None => Ok(Progress::Nothing),
                };
            }
            Choice::Nothing => {
                // The others still have old data there, or it cannot be read.
                self.stop();
                return match drained {
                    Some(_) if !self.avoid.is_empty() => Err(Error::Unavailable),
                    Some(_) => Ok(Progress::MustWait),
                    None => Ok(Progress::Nothing),
                };
            }
        };
        let store = |at: usize| Arc::clone(&self.stores()[at]);
        let (from, to) = (store(plan.from), store(to_at));
        let is_to = |taker: &Taker| taker.number == to.number();
        let room = takers.iter().find(|taker| is_to(taker));
        let amount = room.map_or(0.0, |taker| taker.room).min(plan.amount);
        let most = partitions_with(&weights, plan.from, amount);
        let range = chooser.with_next(first, to_at, most);
        for store in [&from, &to] {
            store.set_cleaning(false);
        }
        match move_range(self.router, plan.from, to_at, range, self.pace) {
            Ok((range, bytes)) => {
                let assumed = assumed(&weights) * range.share();
                #[expect(clippy::cast_precision_loss, reason = "it is only an estimate")]
                let amount = bytes as f64 + assumed;
                if let Some(plan) = &mut self.plan {
                    plan.has_moved = true;
                    plan.amount -= amount;
                    let mut takers = plan.takers.iter_mut();
                    if let Some(taker) = takers.find(|taker| is_to(taker)) {
                        taker.room -= amount;
                    }
                }
                self.busy[plan.from] = true;
                self.busy[to_at] = true;
                self.steps += 1;
                if self.steps >= STEPS_UNTIL_SAVED {
                    self.save_memory();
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

    /// The place of the store with this number in the list of stores.
    fn at(&self, store_no: u32) -> Option<usize> {
        let mut stores = self.stores().iter();
        stores.position(|store| store.number() == store_no)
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
        if self.plan.take().is_some() {
            self.save_memory();
        }
        for store in self.stores() {
            store.set_cleaning(true);
        }
    }

    /// Saves the memory of all stores that took part in moving something, or that still know of old
    /// data.
    fn save_memory(&mut self) {
        self.steps = 0;
        for (at, store) in self.router.stores().iter().enumerate() {
            let was_busy = std::mem::take(&mut self.busy[at]);
            if was_busy || !store.territory().given.is_empty() {
                store.save_memory();
            }
        }
    }
}

fn assumed(weights: &[Weight]) -> f64 {
    let staying = weights.iter().filter(|store| !store.is_leaving);
    staying.map(|store| store.limit).sum::<f64>() * ASSUMED
}

/// How many partitions can move at once so that they do not have more than this amount. A step ends
/// early anyway if there is too much in them.
fn partitions_with(weights: &[Weight], from: usize, amount: f64) -> u16 {
    let from = &weights[from];
    let weight = from.used / from.share.max(f64::MIN_POSITIVE) + assumed(weights);
    #[expect(clippy::cast_precision_loss, reason = "the number is small")]
    let count = amount / weight * Partition::COUNT as f64;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "it is limited to what fits"
    )]
    let count = count.clamp(1.0, u16::MAX.into()) as u16;
    count
}

/// Moves the first partitions of this range, as many as are not too large for one step. If the first
/// one alone is too large, it moves alone. Gives the range that was moved, and how many bytes it
/// had.
fn move_range(
    router: &Arc<Router>,
    from: usize,
    to: usize,
    range: HashRange,
    pace: Pace,
) -> Result<(HashRange, u64), Error> {
    let mut transfer = Transfer::between(&router.stores()[from], &router.stores()[to])?;
    let (range, bytes) = transfer.prepare(range, pace.step, pace.large_step)?;
    let partitions = range.partitions();
    let partitions = partitions.ok_or(Error::Invalid("a partition can only move as a whole"))?;
    // From here on, commits to these partitions wait.
    let _closed = router.close(partitions.clone());
    // Those that were started before are done after this. A commit without changes does it.
    let (reply, result) = oneshot::channel();
    router.send_alone(from, Changes::new(), reply);
    result.blocking_recv().map_err(|_| no_answer())??;

    let [give, take] = transfer.copy(range)?;
    let (reply, result) = oneshot::channel();
    router.hand_over(vec![(from, give), (to, take)], partitions, to, reply);
    result.blocking_recv().map_err(|_| no_answer())??;
    Ok((range, bytes))
}
