//! Each rule by itself.

use std::ops::Range;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;

use super::*;
use crate::clearing::{Marks, look_through, write_again};
use crate::levels::Part;
use crate::store::layers::Layers;
use staticdb_files::PAGES;
use staticdb_files::testing::{SLOT, SLOT_DATA, position};
use staticdb_types::{Bound, Partition};

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;

/// Nothing is merged before there are a hundred tables.
const UNMERGED: Settings = Settings {
    merging: Limits {
        new_tables: 100,
        smallest_level: 1 << 20,
        table: 1 << 10,
        ..SMALL.merging
    },
    ..LARGE
};

/// What can leave something out.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Work {
    Read,
    Merge,
    Save,
}

/// One of a few keys, all of which have the same length.
fn key(collection: &str, number: usize) -> String {
    format!("{{{number:03}}}{collection}")
}

/// A store, and what it has to have.
struct Bench {
    disk: FakeDisk,
    store: Store,
    settings: Settings,
    gone: Gone,
    said: ClearingNo,
    expected: Objects,
}

impl Bench {
    fn new(settings: Settings) -> Self {
        let disk = FakeDisk::new(1);
        let (store, _) = open(&disk, settings).unwrap();
        Self {
            disk,
            store,
            settings,
            gone: Gone::default(),
            said: ClearingNo(0),
            expected: Objects::new(),
        }
    }

    fn put(&mut self, collection: &str, numbers: Range<usize>, size: usize) {
        for number in numbers {
            let changes = set(key(collection, number), &vec![number as u8; size]);
            self.expected = after(&self.expected, std::slice::from_ref(&changes));
            commit(&mut self.store, &[changes]).unwrap();
        }
    }

    fn delete(&mut self, collection: &str, numbers: Range<usize>) {
        for number in numbers {
            let mut changes = Changes::new();
            changes.delete(key(collection, number)).unwrap();
            self.expected = after(&self.expected, std::slice::from_ref(&changes));
            commit(&mut self.store, &[changes]).unwrap();
        }
    }

    /// Saves what is in memory as one table.
    fn save(&mut self) {
        save_all(&mut self.store).unwrap();
    }

    /// Deletes a collection, but does not tell the store yet.
    fn delete_all(&mut self, collection: &str) {
        self.gone.delete(collection);
        self.expected.retain(|key, _| self.gone.is_needed(key));
    }

    fn clear(&mut self, collection: &str) {
        self.delete_all(collection);
        self.gone.tell_store(&mut self.store);
    }

    fn shared(&self) -> &Shared {
        self.store.shared()
    }

    fn layers(&self) -> Arc<Layers> {
        self.shared().now().0
    }

    /// All tables, oldest first.
    fn parts(&self) -> Vec<Part> {
        self.layers().tables.all().cloned().collect()
    }

    fn marks(&self) -> Vec<[u64; 2]> {
        let marks = |part: &Part| [part.marks.cleared.0, part.marks.read.0];
        self.parts().iter().map(marks).collect()
    }

    fn owners(&self) -> Vec<OwnerId> {
        self.parts().iter().map(|part| part.table.owner()).collect()
    }

    /// Does one step, and does not wait for a turn.
    fn step(&self) -> Done {
        *lock(&self.shared().merging) = 0;
        let mut files = [self.shared().open_file().unwrap()];
        self.shared().merge_tables(&mut files, None).unwrap()
    }

    /// Does everything that the threads of a store would do, and gives what it says then.
    fn finish(&mut self) -> u64 {
        while self.shared().should_save_early() || self.shared().has_full_table() {
            self.save();
        }
        while self.step() != Done::Nothing {}
        assert!(self.shared().is_idle());
        self.check()
    }

    /// Nothing is wrong, now and after a power cut. Gives the number that the store says.
    fn check(&mut self) -> u64 {
        assert_eq!(objects(&self.store), self.expected);
        check_readers(&self.store, self.expected.keys().cloned());
        check_slots(&self.store);
        self.said = check_cleared(&self.store, &self.gone, self.said);
        let again = self.open_after(|disk| disk.after_power_cut(1)).unwrap();
        assert_eq!(objects(&again), self.expected);
        check_slots(&again);
        check_cleared(&again, &self.gone, self.said);
        self.shared().cleared().0
    }

    fn open_after(&self, next: impl Fn(&FakeDisk) -> FakeDisk) -> Result<Store, Error> {
        self.open_on(&next(&self.disk))
    }

    fn open_on(&self, disk: &FakeDisk) -> Result<Store, Error> {
        let disk = Arc::new(disk.clone());
        let opened = Store::open_with(disk, self.settings, NO_LIMIT, |opening| {
            self.gone.tell(opening)
        });
        opened.map(|(store, _)| store)
    }

    fn restart(&mut self) {
        self.disk = self.disk.after_power_cut(2);
        self.store = self.open_on(&self.disk).unwrap();
    }
}

/// What is not needed any more never gets into a table, and its large values are free.
#[test]
fn saving_leaves_out_what_is_not_needed() {
    let mut bench = Bench::new(UNMERGED);
    bench.put("red", 0..5, 50);
    bench.put("red", 5..7, BIG);
    bench.delete("red", 3..4);
    bench.put("blue", 0..5, 50);
    bench.put("blue", 5..6, BIG);
    assert_eq!(bench.shared().large_values(), 3);
    assert!(!bench.shared().should_save_early());

    bench.clear("red");
    assert_eq!(bench.check(), 0, "it is still in memory");
    assert!(bench.shared().should_save_early());
    bench.store.save_early().unwrap();
    assert!(!bench.shared().should_save_early(), "once is enough");
    assert_eq!(bench.check(), 0, "it is still in a full memory table");
    bench.shared().save_full_table().unwrap();
    assert_eq!(bench.shared().saved_objects(), 6);
    assert_eq!(bench.shared().large_values(), 1);
    // Nobody has to read the table for that.
    assert_eq!(bench.check(), 1);
    assert!(bench.shared().is_idle());

    // Nothing is left of these, not even a table.
    bench.put("green", 0..5, 50);
    bench.put("green", 5..7, BIG);
    bench.clear("green");
    bench.save();
    assert_eq!((bench.parts().len(), bench.check()), (1, 1));
    // The table from before still has to be read for the new number.
    assert_eq!(bench.finish(), 2);
}

/// A key had a large value that is in the manifest, and got another one in memory. Neither of them may
/// be listed afterwards, although only the second one is left out while saving.
#[test]
fn an_older_large_value_does_not_come_back() {
    let mut bench = Bench::new(UNMERGED);
    bench.put("red", 0..1, BIG);
    bench.put("blue", 0..20, 500);
    bench.save();
    bench.put("red", 0..1, BIG + 1);
    // The first one is free, so this can have its slots.
    bench.put("blue", 0..1, BIG);
    bench.clear("red");
    bench.save();
    assert_eq!(bench.shared().large_values(), 1);
    bench.check();
    assert_eq!(bench.finish(), 0, "too little to write the table again");
    merge_all(&bench.store, true);
    assert_eq!(bench.check(), 1);
}

/// Merging leaves it out in every level, deletes too, before anybody reads the tables.
#[test]
fn merging_leaves_out_what_is_not_needed() {
    let settings = Settings {
        memory_table: 1 << 30,
        merging: Limits {
            table: 4,
            ..SMALL.merging
        },
        ..SMALL
    };
    let mut bench = Bench::new(settings);
    bench.put("blue", 0..100, 1000);
    bench.put("red", 0..100, 1000);
    bench.save();
    merge_all(&bench.store, true);
    // The next ones go to a level above that.
    for part in 0..3 {
        let numbers = part * 20..(part + 1) * 20;
        bench.delete("red", numbers.clone());
        bench.put("red", 200 + part..201 + part, BIG);
        bench.put("blue", numbers, 900);
        bench.save();
    }
    bench.clear("red");
    let before = unneeded(&bench.store, &bench.gone, ClearingNo(1));
    assert_eq!(bench.step(), Done::Step);
    let layers = bench.layers();
    let level = layers.tables.levels.last().unwrap();
    assert!(layers.tables.new.is_empty() && layers.tables.levels.len() > 1);
    let all_cleared = |part: &Part| part.marks == Marks::cleared(ClearingNo(1));
    assert!(level.iter().all(all_cleared));
    // 60 deletes, 3 keys and their large values are gone. Older objects are still there.
    let now = unneeded(&bench.store, &bench.gone, ClearingNo(1));
    assert_eq!((before - now, now), (66, 100));
    drop(layers);
    assert_eq!((bench.check(), bench.shared().large_values()), (0, 0));
    assert_eq!(bench.finish(), 1);
}

/// A table is written again if a tenth of it is not needed, but not for a byte less.
#[test]
fn a_tenth_is_enough_to_write_a_table_again() {
    for (missing, is_written) in [(0, true), (1, false)] {
        let mut bench = Bench::new(UNMERGED);
        bench.put("red_", 0..1, 100 - missing);
        bench.put("blue", 0..9, 100);
        bench.save();
        let before = bench.owners();
        bench.clear("red_");
        assert_eq!(bench.step(), Done::Cleared);
        assert_eq!(bench.owners() != before, is_written);
        let expected = if is_written { [1, 1] } else { [0, 1] };
        assert_eq!(bench.marks(), [expected]);
        // Nobody reads it again, also after a restart.
        assert_eq!(bench.step(), Done::Nothing);
        assert_eq!(bench.finish(), expected[0]);
        bench.restart();
        assert_eq!(bench.marks(), [expected]);
        assert_eq!(bench.finish(), expected[0]);

        // The next number counts everything that is left.
        bench.put("blue", 10..11, 0);
        bench.clear("blu");
        assert_eq!(bench.finish(), if is_written { 2 } else { 0 });
        // Somebody wants everything to be gone.
        merge_all(&bench.store, true);
        assert_eq!(bench.check(), 2);
        assert_eq!(bench.shared().saved_objects(), 10);
    }
}

/// Large values are free as soon as somebody has read their keys, also if the table stays.
#[test]
fn dead_large_values_are_freed_at_once() {
    let mut bench = Bench::new(UNMERGED);
    bench.put("red", 0..4, BIG);
    bench.put("red", 4..5, 10);
    bench.put("blue", 0..20, 500);
    bench.put("blue", 20..22, BIG);
    bench.save();
    let before = (bench.owners(), slots_in_use(&bench.shared().pages));
    bench.clear("red");
    assert_eq!(bench.step(), Done::Cleared);
    assert_eq!(bench.owners(), before.0);
    assert_eq!(bench.shared().large_values(), 2);
    assert_eq!(slots_in_use(&bench.shared().pages), before.1 - 4);
    assert_eq!(bench.finish(), 0);

    // Nothing but large values.
    let mut bench = Bench::new(UNMERGED);
    bench.put("red", 0..4, BIG);
    bench.save();
    bench.clear("red");
    assert_eq!(bench.finish(), 1);
    assert_eq!(slots_in_use(&bench.shared().pages), 0);
}

/// Somebody still reads a value that is not needed any more. It stays the same until the end.
#[test]
fn a_value_that_is_being_read_keeps_its_room() {
    let mut bench = Bench::new(Settings {
        cache: 0,
        ..UNMERGED
    });
    bench.put("red", 0..2, BIG);
    bench.save();
    let name = Key::from(key("red", 1).as_bytes());
    let found = bench.shared().get(&name).unwrap();
    let mut file = bench.shared().open_file().unwrap();
    let found = match found {
        Answer::Known(found) => found,
        Answer::OnDisk(search) => bench.shared().search(&search, &mut file).unwrap(),
    };
    let Some(Value::Large(_, value)) = here(found) else {
        panic!("it is large");
    };
    // This read begins before and ends after it.
    let Answer::OnDisk(slow) = bench.shared().get(key("red", 0).as_bytes()).unwrap() else {
        panic!("it was never read");
    };
    let in_use = slots_in_use(&bench.shared().pages);
    bench.clear("red");
    while bench.step() != Done::Nothing {}
    bench.put("blue", 0..5, BIG);
    // The table and the value stay, and the new values are somewhere else.
    assert_eq!(slots_in_use(&bench.shared().pages), in_use - 1 + 5);
    assert_eq!(read_large(&value, &mut file), [1; BIG]);
    let found = bench.shared().search(&slow, &mut file).unwrap();
    assert!(
        here(found).is_none(),
        "its value is gone, but that is no damage"
    );
    drop((value, slow));
    check_slots(&bench.store);
}

/// A read began before it was known that its object is not needed. The value is gone by now, but its
/// table still says that there is one.
#[test]
fn a_slow_read_finds_nothing_instead_of_damage() {
    let mut bench = Bench::new(Settings {
        cache: 0,
        ..UNMERGED
    });
    bench.put("red", 0..1, BIG);
    bench.put("blue", 0..20, 500);
    bench.save();
    let name = key("red", 0);
    let Answer::OnDisk(slow) = bench.shared().get(name.as_bytes()).unwrap() else {
        panic!("nothing is in the cache");
    };
    bench.clear("red");
    assert_eq!((bench.finish(), bench.shared().large_values()), (0, 0));
    let mut file = bench.shared().open_file().unwrap();
    assert!(here(bench.shared().search(&slow, &mut file).unwrap()).is_none());
    drop(slow);
    bench.check();
}

#[test]
fn tables_with_only_deletes_or_nothing_dead() {
    // Only deletes of objects that are not needed.
    let mut bench = Bench::new(UNMERGED);
    bench.delete("red", 0..5);
    bench.save();
    bench.clear("red");
    assert_eq!((bench.finish(), bench.parts().len()), (1, 0));

    // A few of them among others.
    let mut bench = Bench::new(UNMERGED);
    bench.delete("red", 0..1);
    bench.delete("blu", 0..9);
    bench.save();
    bench.clear("red");
    assert_eq!((bench.finish(), bench.shared().saved_objects()), (1, 9));

    // Nothing at all. The table stays, but is marked.
    let mut bench = Bench::new(UNMERGED);
    bench.put("blue", 0..5, 100);
    bench.delete("blue", 4..5);
    bench.save();
    let before = bench.owners();
    bench.clear("red");
    assert_eq!((bench.finish(), bench.owners()), (1, before));
    assert_eq!(bench.marks(), [[1, 1]]);
}

/// New tables are in order. One that is written again stays where it is, or an old object would be
/// above a newer one.
#[test]
fn a_new_table_keeps_its_place() {
    let mut bench = Bench::new(UNMERGED);
    for round in 0..3 {
        bench.put("red", round * 10..round * 10 + 5, 100);
        bench.put("blue", 0..5, 100 + round);
        bench.save();
    }
    bench.clear("red");
    // The oldest one comes first.
    assert_eq!(bench.step(), Done::Cleared);
    assert_eq!(bench.marks(), [[1, 1], [0, 0], [0, 0]]);
    bench.check();
    assert_eq!(bench.finish(), 1);
    bench.restart();
    assert_eq!(bench.finish(), 1);
    assert_eq!(bench.parts().len(), 3);
}

/// The front of a table can have been merged into a deeper level already. It does not count any more,
/// and it is not written again.
#[test]
fn what_was_merged_already_is_left_out() {
    let mut bench = Bench::new(UNMERGED);
    bench.put("red", 0..10, 100);
    bench.put("blue", 0..10, 100);
    bench.save();
    bench.clear("red");
    let shared = bench.shared();
    let mut file = shared.open_file().unwrap();
    let all = bench.parts().remove(0);
    let objects = scan(shared, &all, &mut file);
    assert_eq!(objects.len(), 20);
    let clearing = shared.clearing();
    for (at, (first, ..)) in objects.iter().enumerate() {
        let start = Bound {
            hash: shared.hasher.hash(first),
            key: Some(first.clone()),
        };
        let part = Part {
            start,
            ..all.clone()
        };
        let (gone, left): (Vec<_>, Vec<_>) = objects[at..]
            .iter()
            .cloned()
            .partition(|(key, ..)| !bench.gone.is_needed(key));

        let questions = clearing.ask(ClearingNo(0));
        let (hasher, closing) = (&shared.hasher, &shared.closing);
        let found = look_through(&part, &questions, hasher, &mut file, closing).unwrap();
        assert_eq!(found.bytes > 0, !gone.is_empty());
        assert_eq!(found.all_bytes == found.bytes, left.is_empty());
        let pages = &shared.pages;
        let table = write_again(&part, true, &questions, pages, hasher, &mut file, closing);
        let written = table.unwrap().map(|table| Part {
            table: Arc::new(table),
            start: Bound::START,
            ..all.clone()
        });
        let written = written.map(|part| scan(shared, &part, &mut file));
        assert_eq!(written.unwrap_or_default(), left);
    }
}

/// Every key is asked for once for each number, and nobody asks again after a restart.
#[test]
fn each_table_is_read_once_for_each_number() {
    let settings = Settings {
        merging: Limits {
            table: 3,
            ..SMALL.merging
        },
        ..SMALL
    };
    let mut bench = Bench::new(settings);
    for round in 0..4 {
        bench.put("blue", 0..60, 400 + round);
        bench.put("red", round * 2..round * 2 + 2, 5);
    }
    bench.save();
    merge_all(&bench.store, true);
    let count = bench.shared().saved_objects() as usize;
    assert!(bench.parts().len() > 3);
    bench.gone.delete("red");
    bench.expected.retain(|key, _| bench.gone.is_needed(key));
    let counted = |gone: &Gone, calls: &Arc<AtomicUsize>| -> IsNeeded {
        let (function, calls) = (gone.function(), Arc::clone(calls));
        Arc::new(move |key| {
            calls.fetch_add(1, Ordering::Relaxed);
            function(key)
        })
    };
    let calls = Arc::new(AtomicUsize::new(0));
    bench
        .store
        .clear_out(ClearingNo(1), counted(&bench.gone, &calls));
    // The same number again, or a lower one, changes nothing.
    for number in [1, 0] {
        bench
            .store
            .clear_out(ClearingNo(number), Arc::new(|_| panic!("nobody asks this")));
    }
    let half = bench.parts().len() / 2;
    (0..half).for_each(|_| assert_eq!(bench.step(), Done::Cleared));
    let marks = bench.marks();
    assert_eq!(marks.iter().filter(|marks| marks[1] == 1).count(), half);

    // In the middle of it, the program ends. The rest is read afterwards.
    let disk = bench.disk.after_power_cut(5);
    let shared = Arc::new(disk.clone());
    let (again, _) = Store::open_with(shared, settings, NO_LIMIT, |opening| {
        opening.clearing(ClearingNo(1), counted(&bench.gone, &calls))
    })
    .unwrap();
    while merge(&again, false).unwrap() {}
    // Nothing had to be written again, so nobody asked for any key twice.
    assert_eq!(calls.load(Ordering::Relaxed), count);
    assert_eq!(objects(&again), bench.expected);
    check_cleared(&again, &bench.gone, ClearingNo(0));
}

/// Something fails while a large value goes. As long as the manifest still lists it, nobody else may
/// get its slots, or the store could not be opened again.
#[test]
fn nothing_is_freed_before_the_manifest_says_so() {
    let mut failed = [0; 3];
    for work in [Work::Read, Work::Merge, Work::Save] {
        for step in 1.. {
            let new_tables = if work == Work::Merge { 2 } else { 100 };
            let mut bench = Bench::new(Settings {
                merging: Limits {
                    new_tables,
                    ..UNMERGED.merging
                },
                ..UNMERGED
            });
            // The manifest already has large values of these keys.
            bench.put("red", 0..4, BIG);
            bench.put("blue", 0..4, 100);
            bench.save();
            match work {
                Work::Read => {}
                Work::Merge => {
                    bench.put("blue", 4..8, 100);
                    bench.save();
                }
                Work::Save => bench.put("red", 0..4, BIG + 1),
            }
            bench.clear("red");
            if work == Work::Save {
                bench.store.save_early().unwrap();
            }
            bench.disk.plan(Fault::Fail(step));
            let result = match work {
                Work::Save => bench.shared().save_full_table(),
                _ => merge(&bench.store, false).map(drop),
            };
            bench.disk.plan(Fault::None);
            if result.is_ok() {
                assert_eq!(bench.shared().large_values(), 0);
                break;
            }
            failed[work as usize] += 1;
            // Reading a table saves twice: first that they are gone, and then the new table.
            let left = bench.shared().large_values();
            assert!(left == 4 || (work, left) == (Work::Read, 0), "{step}");
            check_slots(&bench.store);
            if !bench.store.is_stopped() {
                bench.put("green", 0..6, BIG);
                bench.check();
                assert_eq!(bench.shared().large_values(), left + 6);
            }
            bench.restart();
            bench.check();
            bench.finish();
            merge_all(&bench.store, true);
            assert_eq!(bench.check(), 1);
        }
    }
    // Writing or flushing the page file or the manifest.
    assert!(failed.iter().all(|&count| count >= 2), "{failed:?}");
}

/// The other side of a function that waits at its first question.
pub(in crate::store::tests) struct Stopped {
    asked: mpsc::Receiver<()>,
    go_on: mpsc::Sender<()>,
}

impl Stopped {
    /// Does this between the first question and its answer. If it panics, the function goes on.
    pub(in crate::store::tests) fn meanwhile(self, work: impl FnOnce()) {
        let limit = std::time::Duration::from_secs(20);
        self.asked.recv_timeout(limit).expect("somebody asks");
        work();
        self.go_on.send(()).unwrap();
    }
}

pub(in crate::store::tests) fn stopping(gone: &Gone) -> (IsNeeded, Stopped) {
    let (has_asked, asked) = mpsc::channel();
    let (go_on, may_go_on) = mpsc::channel();
    let (function, first) = (gone.function(), std::sync::Mutex::new(Some(may_go_on)));
    let is_needed = move |key: &[u8]| {
        if let Some(may_go_on) = lock(&first).take() {
            has_asked.send(()).unwrap();
            may_go_on.recv().unwrap();
        }
        function(key)
    };
    (Arc::new(is_needed), Stopped { asked, go_on })
}

/// The number goes up while a table is read, merged or saved. What is written then is marked only for
/// the number whose function was asked.
#[test]
fn the_number_goes_up_in_the_middle() {
    // The first time, everything is still needed, so the table stays and only gets a mark.
    for (work, first) in [
        (Work::Read, "none"),
        (Work::Read, "red"),
        (Work::Merge, "red"),
        (Work::Save, "red"),
    ] {
        let new_tables = if work == Work::Merge { 3 } else { 100 };
        let mut bench = Bench::new(Settings {
            merging: Limits {
                new_tables,
                ..UNMERGED.merging
            },
            ..UNMERGED
        });
        for round in 0..3 {
            bench.put("red", round * 5..round * 5 + 5, 200);
            bench.put("blue", round * 5..round * 5 + 5, 200);
            bench.put("green", round * 5..round * 5 + 5, 200);
            if work == Work::Merge {
                bench.save();
            }
        }
        if work == Work::Read {
            bench.save();
        }
        bench.delete_all(first);
        let (is_needed, stopped) = stopping(&bench.gone);
        bench.store.clear_out(ClearingNo(1), is_needed);
        if work == Work::Save {
            bench.store.save_early().unwrap();
        }
        let shared = Arc::clone(bench.store.shared());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut files = [shared.open_file().unwrap()];
                match work {
                    Work::Save => shared.save_full_table().unwrap(),
                    _ => drop(shared.merge_tables(&mut files, None).unwrap()),
                }
            });
            stopped.meanwhile(|| {
                bench.delete_all("blue");
                bench.gone.tell_store(&mut bench.store);
                assert_eq!(shared.cleared(), ClearingNo(0));
            });
        });
        assert_eq!(bench.marks(), [[1, 1]], "{work:?}");
        assert_eq!(unneeded(&bench.store, &bench.gone, ClearingNo(1)), 0);
        assert_eq!(unneeded(&bench.store, &bench.gone, ClearingNo(2)), 15);
        assert_eq!(bench.check(), 1);
        assert_eq!(bench.finish(), 2, "{work:?}");
        let expected = if first == "red" { 15 } else { 30 };
        assert_eq!(bench.shared().saved_objects(), expected);
    }
}

/// The function panics for one key. Whatever has this key keeps its old mark, and all others are
/// cleared.
#[test]
fn a_panic_is_no_answer() {
    let failing = |gone: &Gone| -> IsNeeded {
        let function = gone.function();
        let bad = key("blue", 25);
        Arc::new(move |key| {
            assert_ne!(key, bad.as_bytes(), "this is on purpose");
            function(key)
        })
    };
    let mut bench = Bench::new(UNMERGED);
    for part in 0..4 {
        let numbers = part * 10..(part + 1) * 10;
        bench.put("blue", numbers.clone(), 100);
        bench.put("red", numbers, 100);
        bench.save();
    }
    bench.delete_all("red");
    let function = failing(&bench.gone);
    bench.store.clear_out(ClearingNo(1), function);
    while bench.step() != Done::Nothing {}
    assert_eq!(bench.marks(), [[1, 1], [1, 1], [0, 0], [1, 1]]);
    assert!(bench.shared().is_idle());
    assert_eq!(bench.check(), 0);

    // Merging and saving go on too, with whatever is not certain.
    merge_all(&bench.store, true);
    assert_eq!(bench.parts().len(), 1);
    assert_eq!(bench.marks(), [[0, 0]]);
    assert_eq!(bench.check(), 0);
    bench.put("blue", 20..30, 50);
    bench.save();
    assert_eq!(bench.marks(), [[0, 0]; 2]);
    // Nobody copies something that is not certain.
    let new = Bench::new(UNMERGED);
    let transfer = Transfer::new(bench.store.shared(), new.store.shared()).unwrap();
    let result = transfer.copy(HashRange::ALL);
    assert!(matches!(result, Err(Error::Invalid(_))));
    drop(result);
    check_slots(&new.store);

    // With the next number, or after the next opening, it is tried again.
    for is_restart in [false, true] {
        bench.delete_all(if is_restart { "yellow" } else { "green" });
        match is_restart {
            true => bench.restart(),
            false => bench.gone.tell_store(&mut bench.store),
        }
        merge_all(&bench.store, true);
        assert_eq!(bench.check(), bench.gone.number.0);
        assert_eq!(bench.shared().saved_objects(), 40);
    }
}

/// Damages the first block of this table.
fn damage(disk: &FakeDisk, part: &Part) {
    let at = usize::try_from(position(part.table.place(), 0)).unwrap();
    let mut bytes = disk.read(PAGES);
    bytes[at + 1000] ^= 1;
    disk.overwrite(PAGES, &bytes);
}

/// Nobody can tell what is in a damaged table. It stays, and holds back only its own mark. The table
/// after it in a level stays as well, even if nothing in it is needed.
#[test]
fn a_damaged_table_stays() {
    let mut bench = Bench::new(LARGE);
    // In the order of their hashes, these are blue, red and blue again.
    let hasher = bench.store.hasher().clone();
    let mut numbers: Vec<_> = (0..300).collect();
    numbers.sort_by_key(|number| hasher.hash(format!("{number:03}").as_bytes()));
    for (at, number) in numbers.iter().enumerate() {
        let collection = ["blue", "red", "blue"][at / 100];
        bench.put(collection, *number..number + 1, 1000);
    }
    bench.save();
    merge_all(&bench.store, true);
    let parts = bench.parts();
    let has = |part: &Part, collection: &str| {
        let mut file = bench.shared().open_file().unwrap();
        let objects = scan(bench.shared(), part, &mut file);
        objects
            .iter()
            .any(|(key, ..)| collection_of(key) == Some(collection.as_bytes()))
    };
    let only_red = parts.iter().position(|part| !has(part, "blue")).unwrap();
    assert!((1..3).all(|next| !has(&parts[only_red + next], "blue")));
    let damaged = &parts[only_red];
    damage(&bench.disk, damaged);
    bench.clear("red");
    while bench.step() != Done::Nothing {}
    let after = bench.parts();
    let is_there = |part: &Part| {
        let mut after = after.iter();
        after.any(|other| Arc::ptr_eq(&other.table, &part.table))
    };
    assert!(damaged.table.is_damaged() && is_there(damaged));
    assert!(is_there(&parts[only_red + 1]), "it has to stay");
    assert!(!is_there(&parts[only_red + 2]));
    assert_eq!(bench.shared().cleared(), ClearingNo(0));
    let marks = bench.marks();
    assert_eq!(marks.iter().filter(|marks| **marks != [1, 1]).count(), 2);
    assert!(bench.shared().is_idle());
    // Everything ends although it stays.
    merge_all(&bench.store, true);
    assert_eq!(bench.shared().cleared(), ClearingNo(0));
}

/// Something else takes all that is free.
fn take_all_room(bench: &Bench) -> Writing {
    let pages = &bench.shared().pages;
    pages.set_limit(0);
    let mut other = pages.start();
    let room = Room::For(pages.room() / SLOT * SLOT_DATA);
    pages.reserve(&mut other, room).unwrap();
    assert_eq!(pages.room(), 0);
    other
}

/// There is no room to write a table again. The others come first, and can make some.
#[test]
fn others_make_room_for_a_table() {
    let settings = Settings {
        growth: SLOT,
        ..UNMERGED
    };
    let mut bench = Bench::new(settings);
    bench.put("red", 0..30, 1000);
    bench.put("blue", 0..30, 1000);
    bench.save();
    bench.put("red", 30..34, BIG);
    bench.put("blue", 30..60, 1000);
    bench.save();
    let other = take_all_room(&bench);
    bench.clear("red");
    assert_eq!(bench.step(), Done::Cleared);
    assert_eq!(bench.marks(), [[0, 0], [0, 0]], "there was no room");
    assert_eq!(bench.step(), Done::Cleared);
    assert_eq!(bench.marks(), [[0, 0], [0, 1]]);
    assert_eq!(bench.step(), Done::Cleared);
    assert_eq!(bench.marks(), [[1, 1], [0, 1]]);
    drop(other);
    bench.check();

    // If nobody makes room, it ends with an error and is tried again later.
    let mut bench = Bench::new(settings);
    bench.put("red", 0..30, 1000);
    bench.put("blue", 0..30, 1000);
    bench.save();
    let other = take_all_room(&bench);
    bench.clear("red");
    assert_eq!(bench.step(), Done::Cleared);
    for _ in 0..3 {
        let error = merge(&bench.store, false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!(bench.shared().cleared(), ClearingNo(0));
    }
    drop(other);
    assert_eq!(bench.finish(), 1);
}

/// It is the turn of a table for which there is no room. Merging goes on all the same, and makes some.
#[test]
fn a_table_without_room_does_not_stop_merging() {
    let mut bench = Bench::new(Settings {
        growth: SLOT,
        merging: Limits {
            table: 8,
            ..SMALL.merging
        },
        ..LARGE
    });
    bench.put("red", 0..100, 1000);
    bench.put("blue", 0..100, 1000);
    bench.save();
    merge_all(&bench.store, true);
    // The last tables have nothing else than this, so they can go without reading them.
    let given = HashRange {
        first: KeyHash(u64::MAX / 4 * 3),
        last: KeyHash(u64::MAX),
    };
    hand_over(&mut bench.store, Handover::Give(given)).unwrap();
    let hasher = bench.store.hasher().clone();
    let is_given = |key: &Key| given.contains(hasher.hash(key));
    bench.expected.retain(|key, _| !is_given(key));
    bench.save();
    let other = take_all_room(&bench);
    bench.clear("red");
    let count = bench.parts().len();
    assert!(count > 5);
    while bench.parts().len() == count {
        // The next turn is always the one for reading a table.
        *lock(&bench.shared().merging) = 2;
        assert!(merge(&bench.store, false).unwrap());
    }
    // Now there is room for the others.
    while bench.step() != Done::Nothing {}
    drop(other);
    assert_eq!(bench.finish(), 1);
}

/// There is always something to merge. Reading tables, and writing those again that have something
/// that was given away, still have their turn.
#[test]
fn clearing_has_its_turn_while_others_merge() {
    let mut bench = Bench::new(LARGE);
    bench.put("red", 0..100, 1000);
    bench.put("blue", 100..200, 1000);
    bench.save();
    merge_all(&bench.store, true);
    let given = Partition(100).range();
    let given = HashRange {
        first: given.first,
        last: KeyHash(given.first.0 + (1 << 60)),
    };
    let store = &mut bench.store;
    hand_over(store, Handover::Give(given)).unwrap();
    bench.clear("red");
    let mut rounds = 0;
    let is_done = |bench: &Bench| {
        let layers = bench.layers();
        let mut old = layers.tables.levels[0].iter();
        let is_read = old.all(|part| part.marks.read == ClearingNo(1));
        is_read && bench.shared().listed_now().1.territory.given.is_empty()
    };
    // Each time, there are enough new tables for the next step.
    while !is_done(&bench) {
        rounds += 1;
        assert!(rounds < 2000, "it never had its turn");
        while bench.layers().tables.new.len() < 3 {
            let name = format!("{{{}}}new/{rounds}", rounds % 7);
            let mut changes = Changes::new();
            if !given.contains(bench.store.hasher().hash(name.as_bytes())) {
                changes.set(name, vec![1; 10], DataType::Block).unwrap();
            }
            changes.delete("never there").unwrap();
            if given.contains(bench.store.hasher().hash(b"never there")) {
                changes = set("{1}x", b"x");
            }
            commit(&mut bench.store, &[changes]).unwrap();
            bench.save();
        }
        assert!(merge(&bench.store, false).unwrap());
    }
    check_cleared(&bench.store, &bench.gone, ClearingNo(0));
    check_slots(&bench.store);
}

/// The next opening has to know at least as much as the last one.
#[test]
fn an_older_number_is_refused() {
    let mut bench = Bench::new(UNMERGED);
    bench.put("red", 0..5, 100);
    bench.put("blue", 0..5, 100);
    bench.save();
    let before = bench.gone.clone();
    bench.clear("red");
    assert_eq!(bench.finish(), 1);
    let now = std::mem::replace(&mut bench.gone, before);
    let result = bench.open_after(FakeDisk::after_kill);
    assert!(matches!(result, Err(Error::Invalid(_))));
    bench.gone = now;
    let again = bench.open_after(FakeDisk::after_kill).unwrap();
    assert_eq!(again.shared().cleared(), ClearingNo(1));
    // A higher one is what usually comes next.
    bench.gone.delete("blue");
    let again = bench.open_after(FakeDisk::after_kill).unwrap();
    assert_eq!(again.shared().cleared(), ClearingNo(1));
    merge_all(&again, false);
    assert_eq!(again.shared().cleared(), ClearingNo(2));
}

/// What the WAL still has can be older than the number. If all of it is needed, nobody has to save it
/// early. If not, it holds the number back.
#[test]
fn memory_from_the_wal_is_asked_for() {
    let mut bench = Bench::new(UNMERGED);
    bench.put("red", 0..5, 100);
    bench.put("red", 5..6, BIG);
    bench.store.save_early().unwrap();
    bench.put("blue", 0..5, 100);
    bench.delete_all("green");
    bench.restart();
    assert!(!bench.shared().should_save_early());
    assert_eq!(bench.check(), 1);
    bench.delete_all("red");
    bench.restart();
    assert_eq!(bench.check(), 0);
    assert!(
        !bench.shared().should_save_early(),
        "the other one comes first"
    );
    bench.shared().save_full_table().unwrap();
    assert_eq!(bench.check(), 2);
    assert_eq!((bench.parts().len(), bench.shared().large_values()), (0, 0));
    bench.delete_all("blue");
    bench.restart();
    assert_eq!(bench.check(), 0);
    assert!(bench.shared().should_save_early());
    assert_eq!(bench.finish(), 3);
}

/// After a failed flush, nobody knows what is on the disk. A commit can be there that nobody can see.
#[test]
fn a_stopped_store_is_certain_of_nothing() {
    let mut bench = Bench::new(UNMERGED);
    bench.disk.plan(Fault::Fail(2));
    let error = commit(&mut bench.store, &[set(key("red", 0), b"1")]).unwrap_err();
    assert!(matches!(error, Error::ResultUnknown(_)));
    bench.clear("red");
    assert_eq!(bench.shared().cleared(), ClearingNo(0));
    bench.disk = bench.disk.after_kill();
    bench.store = bench.open_on(&bench.disk).unwrap();
    assert_eq!(unneeded(&bench.store, &bench.gone, ClearingNo(1)), 1);
    assert_eq!(bench.check(), 0);
    assert_eq!(bench.finish(), 1);
}
