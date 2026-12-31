//! Crashes and failures at every step while two collections are cleared out, one after the other, and
//! the store has other work.

use super::*;

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;

fn key(collection: &str, number: usize) -> Key {
    in_group(number.to_string(), format!("{collection}/x"))
}

/// A store, and what it has to have.
struct Run {
    disk: FakeDisk,
    settings: Settings,
    store: Store,
    gone: Gone,
    /// The highest number that it has said. That has to stay true, also after a crash.
    said: ClearingNo,
    sure: Versioned,
    /// What it has instead if the last commit counts, of which nobody knows that.
    maybe: Option<Versioned>,
}

impl Run {
    /// A new store in which some objects are in levels, some in new tables and some in the WAL.
    fn new(kind: usize) -> Self {
        let seed = kind as u64;
        let disk = FakeDisk::new(seed);
        let settings = with_cache(SMALL, seed);
        let mut run = Self {
            store: open(&disk, settings).unwrap().0,
            disk,
            settings,
            gone: Gone::default(),
            said: ClearingNo(0),
            sure: Versioned::new(),
            maybe: None,
        };
        let mut random = Random(seed);
        for round in 0..2 {
            for number in 0..12 {
                for collection in ["a", "b", "c"] {
                    let size = if random.chance(15) {
                        BIG
                    } else {
                        random.below(500)
                    };
                    let value = random.bytes(size);
                    assert!(run.put(collection, number, &value));
                }
            }
            if round == 0 {
                save_all(&mut run.store).unwrap();
                merge_all(&run.store, kind == 0);
            }
        }
        run.disk.plan(Fault::None);
        run
    }

    /// The same store on another disk, as it is after a crash.
    fn after(&self, disk: FakeDisk) -> Self {
        let mut run = Self {
            store: self.open_on(&disk),
            disk,
            settings: self.settings,
            gone: self.gone.clone(),
            said: self.said,
            sure: Versioned::new(),
            maybe: None,
        };
        run.sure = run.found();
        assert!(run.sure == self.sure || Some(&run.sure) == self.maybe.as_ref());
        run.check();
        run
    }

    fn open_on(&self, disk: &FakeDisk) -> Store {
        let disk = Arc::new(disk.clone());
        let opened = Store::open_with(disk, self.settings, NO_LIMIT, |opening| {
            self.gone.tell(opening)
        });
        opened.unwrap().0
    }

    /// Whether it is saved.
    fn put(&mut self, collection: &str, number: usize, value: &[u8]) -> bool {
        let changes = [set(key(collection, number), value)];
        let next = CommitNo(self.store.last_saved().0 + 1);
        let after = versions_after(&self.sure, &changes, next);
        match commit(&mut self.store, &changes) {
            Ok(_) => self.sure = after,
            Err(Error::ResultUnknown { .. }) => {
                self.maybe = Some(after);
                return false;
            }
            Err(_) => return false,
        }
        true
    }

    fn delete_all(&mut self, collection: &str) {
        self.gone.delete(collection);
        let maybe = self.maybe.iter_mut();
        for objects in maybe.chain([&mut self.sure]) {
            objects.retain(|key, _| self.gone.is_needed(key));
        }
        self.gone.tell_store(&mut self.store);
    }

    fn found(&self) -> Versioned {
        let mut found = versioned_objects(&self.store);
        found.retain(|key, _| self.gone.is_needed(key));
        found
    }

    fn check(&mut self) {
        assert_eq!(self.found(), self.sure);
        if !self.store.is_stopped() {
            check_slots(&self.store);
        }
        self.said = check_cleared(&self.store, &self.gone, self.said);
    }

    /// Deletes both collections. When something fails, it goes on as far as that is possible, but
    /// stops at once if the disk has no power any more.
    fn work(&mut self, kind: usize) {
        for round in 0..40 {
            let mut results = Vec::new();
            if let Some(at) = [2, 7].iter().position(|when| *when == round) {
                self.delete_all(["a", "b"][at]);
            }
            let store = &mut self.store;
            // Each kind does this in another order.
            for step in 0..3 {
                results.push(match (step + kind) % 3 {
                    0 if store.shared().should_save_early() => store.save_early().is_ok(),
                    0 => true,
                    1 => store.shared().save_full_table().is_ok(),
                    _ => merge(store, kind == 3 && round % 4 == 3).is_ok(),
                });
            }
            // Only what is still needed is changed.
            let value = vec![round as u8; if round % 3 == 0 { BIG } else { 100 }];
            if round < 2 {
                results.push(self.put(["a", "b"][round], 3, &value));
            }
            for number in [round % 5, 20] {
                results.push(self.put("c", number, &value));
            }
            let has_power = !self.disk.power_is_off();
            assert!(has_power || results.contains(&false));
            let is_done = self.store.is_stopped() || self.store.shared().is_idle();
            if !has_power || (is_done && round > 12) {
                break;
            }
            // The store never says too much.
            self.check();
        }
    }

    /// Goes on until everything is cleared out.
    fn finish(&mut self) {
        let shared = Arc::clone(self.store.shared());
        while shared.should_save_early() || shared.has_full_table() {
            save_all(&mut self.store).unwrap();
        }
        merge_all(&self.store, false);
        assert!(shared.is_idle());
        self.check();
        // Too little for writing a table again can still be there.
        merge_all(&self.store, true);
        self.check();
        assert_eq!(self.said, self.gone.number);
        assert_eq!(unneeded(&self.store, &self.gone, self.gone.number), 0);
    }

    /// Whether everything is cleared out.
    fn has_finished(&self) -> bool {
        self.store.shared().cleared() == self.gone.number
    }

    /// After a crash, a new pass finishes, also if there is another crash in the middle of it.
    fn finish_after_crash(&mut self, seed: u64) {
        if !seed.is_multiple_of(2) {
            if self.store.shared().should_save_early() {
                save_all(&mut self.store).unwrap();
            }
            merge(&self.store, false).unwrap();
            self.check();
            *self = self.after(self.disk.after_power_cut(seed));
        }
        self.finish();
    }
}

/// Every step of the whole work, with each of these faults.
fn cases(faults: &[fn(u64) -> Fault]) -> Vec<(usize, Fault)> {
    let mut cases = Vec::new();
    for kind in 0..4 {
        let mut run = Run::new(kind);
        run.work(kind);
        let steps = run.disk.steps();
        println!("kind {kind}: {steps} steps");
        assert!(steps > 50);
        run.finish();
        let steps = 1..=steps;
        cases.extend(steps.flat_map(|step| faults.iter().map(move |fault| (kind, fault(step)))));
    }
    cases
}

#[test]
fn power_cut_at_every_step_of_clearing() {
    let cases = cases(&[Fault::PowerCut]);
    let counts = on_threads(&cases, |&(kind, fault)| {
        let mut run = Run::new(kind);
        run.disk.plan(fault);
        run.work(kind);
        assert!(run.disk.power_is_off());
        let mut counts = [0; 2];
        for seed in 0..10 {
            let mut again = run.after(run.disk.after_power_cut(seed));
            counts[usize::from(again.has_finished())] += 1;
            again.finish_after_crash(seed);
        }
        counts
    });
    println!("went on, had finished: {counts:?}");
    assert!(counts.iter().all(|&count| count > 100));
}

/// The disk fails at every step, in every way. If the store does not stop, it goes on by itself. If
/// it does, it says nothing until it is opened again.
#[test]
fn every_failure_at_every_step_of_clearing() {
    let cases = cases(&[Fault::Fail, Fault::Forget, Fault::Broken]);
    let counts = on_threads(&cases, |&(kind, fault)| {
        let mut run = Run::new(kind);
        run.disk.plan(fault);
        run.work(kind);
        run.check();
        let mut counts = [0; 3];
        for seed in 0..4 {
            let disk = match seed {
                0 => run.disk.after_kill(),
                _ => run.disk.after_power_cut(seed),
            };
            let mut again = run.after(disk);
            counts[usize::from(again.has_finished())] += 1;
            again.finish_after_crash(seed);
        }
        if run.store.is_stopped() {
            assert_eq!(run.store.shared().cleared(), ClearingNo(0));
        } else {
            counts[2] += 1;
            run.disk.plan(Fault::None);
            // What could not be done before is done now, without opening it again.
            run.finish();
        }
        counts
    });
    println!("went on, had finished, went on without a restart: {counts:?}");
    assert!(counts.iter().all(|&count| count > 50));
}
