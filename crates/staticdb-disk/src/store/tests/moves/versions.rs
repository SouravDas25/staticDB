//! Versions that were looked up, and reads that began, before partitions moved.

use super::*;

/// What happens to the object at some moments of the journey.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Nothing,
    Small,
    Large,
    Delete,
}

const CHANGES: [Change; 4] = [
    Change::Nothing,
    Change::Small,
    Change::Large,
    Change::Delete,
];

/// How many moments a journey has.
const MOMENTS: usize = 31;
const MOVED: Partition = Partition(1000);

/// The partition goes to the other store, back, and there again. Its object is changed in between.
struct Journey {
    stores: Stores,
    story: Story,
    trip: Trip,
    changes: [Change; 3],
}

impl Journey {
    fn new(settings: Settings, changes: [Change; 3]) -> Self {
        let mut stores = Stores::new(2, 1, settings);
        let mut story = Story::default();
        fill(&mut stores, &mut story, 1);
        // The second store has something of its own, and lower numbers.
        move_all(&mut stores, 1, 0, 1, &[Partition(0)]);
        put(&mut stores, &mut story, &KEYS[1][0], Some(b"first"));
        Self {
            stores,
            story,
            trip: Trip::new(number(2), 0, 1, &[MOVED]),
            changes,
        }
    }

    /// Goes on to the next moment.
    fn go_on(&mut self, moment: usize) {
        match moment {
            2..=8 | 13..=19 | 24..=30 => self.trip.go_on(&mut self.stores).unwrap(),
            9 | 20 => {
                let change = self.changes[usize::from(moment > 9)];
                self.change(change, moment as u8);
            }
            // The next trip goes the other way.
            12 => self.trip = Trip::new(number(3), 1, 0, &[MOVED]),
            23 => self.trip = Trip::new(number(4), 0, 1, &[MOVED]),
            1 | 10 | 21 => {
                for store in self.stores.open.iter_mut().flatten() {
                    save_all(store).unwrap();
                }
            }
            0 => self.change(self.changes[2], 0),
            _ => {
                // Now nothing old is left, or it could not go back.
                for store in self.stores.open.iter().flatten() {
                    merge_all(store, false);
                }
            }
        }
    }

    fn change(&mut self, change: Change, value: u8) {
        let value = match change {
            Change::Nothing => return,
            Change::Small => Some(vec![value; 300]),
            Change::Large => Some(vec![value; BIG]),
            Change::Delete => None,
        };
        put(
            &mut self.stores,
            &mut self.story,
            &KEYS[1][0],
            value.as_deref(),
        );
    }
}

/// A commit is based on a version that was looked up at every moment, and has its turn at every
/// later one. It is saved only if that is still the version, whatever happened in between and
/// wherever the object is.
#[test]
fn an_old_version_never_passes() {
    let mut cases = Vec::new();
    for seed in 0..3 {
        for first in CHANGES {
            for second in CHANGES {
                cases.push((seed, [first, second, CHANGES[(seed as usize + 1) % 4]]));
            }
        }
    }
    let counts = on_threads(&cases, |&(seed, changes)| {
        let mut counts = [0; 5];
        let mut journey = Journey::new(with_cache(SMALL, seed), changes);
        let (key, target) = (&KEYS[1][0], &KEYS[1][1]);
        // For each store, what was looked up for a commit at this moment.
        let mut early: Vec<(usize, usize, Looked, Wanted, CommitNo)> = Vec::new();
        let mut versions = vec![None];
        for moment in 0..MOMENTS {
            journey.go_on(moment);
            let Journey { stores, story, .. } = &mut journey;
            let now = version_in(&story.sure, key);
            if !versions.contains(&now) {
                versions.push(now);
            }
            for (at, _, looked, wanted, since) in early.extract_if(.., |early| early.1 == moment) {
                let is_here = owner(stores, MOVED) == Some(at) && can_be_changed(stores, MOVED);
                let expected = wanted[0].1;
                let store = stores.at_mut(at);
                if !is_here {
                    let (waiting, mut caller) = send(delete(target), Some(looked));
                    store.save(vec![waiting]);
                    assert_eq!(caller.told(), Some(Told::Invalid));
                    counts[0] += 1;
                    continue;
                }
                let changes = set(target, &[moment as u8; 30]);
                let checks = Some((looked, wanted.clone(), since));
                let mut told = story.save(store, vec![(changes.clone(), checks)]).unwrap()[0];
                if told == Told::LookAgain {
                    counts[1] += 1;
                    let looked = look_up(store, &wanted);
                    let checks = Some((looked, wanted, store.last_saved()));
                    told = story.save(store, vec![(changes, checks)]).unwrap()[0];
                }
                match told {
                    Told::Saved(_) => assert_eq!(expected, now),
                    Told::Changed => assert_ne!(expected, now),
                    told => panic!("{told:?}"),
                }
                counts[2 + usize::from(told == Told::Changed)] += 1;
            }
            // Every version that the object ever had is tried from here on.
            for at in 0..2 {
                let store = stores.at(at);
                if !store.territory().own.covers(MOVED.range()) {
                    continue;
                }
                for later in moment + 1..MOMENTS {
                    let version = versions[(later * 7 + moment) % versions.len()];
                    for expected in [now, version] {
                        let wanted = vec![(key.clone(), expected)];
                        let looked = look_up(store, &wanted);
                        early.push((at, later, looked, wanted, store.last_saved()));
                    }
                }
            }
        }
        check_all(&journey.stores, &journey.story.sure);
        counts[4] += versions.len();
        counts
    });
    println!("not here, looked up again, saved, changed, versions: {counts:?}");
    assert!(counts.iter().all(|count| *count > 100));
}

/// A read begins and ends at every moment of the journey, in both stores. It gives what was there
/// when it began, or something newer, and it never leaves anything old in the cache. Until the
/// partition is released, the old store never says that it is elsewhere.
#[test]
fn slow_reads_find_what_was_there() {
    let mut cases = Vec::new();
    for seed in 0..3 {
        for first in CHANGES {
            for second in CHANGES {
                cases.push((seed, [first, second, CHANGES[(seed as usize + 1) % 4]]));
            }
        }
    }
    let counts = on_threads(&cases, |&(seed, changes)| {
        let mut counts = [0; 4];
        let mut journey = Journey::new(with_cache(SMALL, seed), changes);
        let key = &KEYS[1][0];
        let mut slow: Vec<(usize, usize, Search, usize)> = Vec::new();
        // What the object was at each moment, and at which the stores have released it.
        let mut seen: Vec<Seen> = Vec::new();
        let mut released = [None; 2];
        for moment in 0..MOMENTS {
            journey.go_on(moment);
            let Journey { stores, story, .. } = &journey;
            seen.push(story.sure.get(key).cloned());
            for (at, has_gone) in released.iter_mut().enumerate() {
                let is_here = stores.at(at).territory().own.covers(MOVED.range());
                if !is_here {
                    has_gone.get_or_insert(moment);
                } else {
                    *has_gone = None;
                }
            }
            for (at, began, search, _) in slow.extract_if(.., |slow| slow.3 == moment) {
                let store = stores.at(at);
                let mut file = store.shared().open_file().unwrap();
                match store.shared().search(&search, &mut file).unwrap() {
                    Found::Elsewhere => {
                        assert!(released[at].is_some(), "{began} to {moment}");
                        counts[1] += 1;
                    }
                    Found::Here(found) => {
                        let found = found.map(|(value, version)| (read(value, &mut file), version));
                        let since = seen[began..].iter();
                        assert!(
                            since.clone().any(|seen| *seen == found),
                            "{began} to {moment}"
                        );
                        counts[0] += 1;
                    }
                }
            }
            check(stores, &story.sure);
            for at in 0..2 {
                let store = stores.at(at);
                let mut file = store.shared().open_file().unwrap();
                for end in moment + 1..MOMENTS {
                    if let Answer::OnDisk(search) = store.shared().get(key).unwrap() {
                        slow.push((at, moment, search, end));
                        counts[2] += 1;
                    }
                    // Now and then, somebody is fast and fills the cache.
                    if end % 5 == 0 && store.territory().own.covers(MOVED.range()) {
                        let found = read_key(store, key, &mut file);
                        assert_eq!(found, seen[moment]);
                        counts[3] += 1;
                    }
                }
            }
        }
        // They held on to tables that are gone by now.
        assert!(slow.is_empty());
        check_all(&journey.stores, &journey.story.sure);
        counts
    });
    println!("found, elsewhere by then, begun, fast ones: {counts:?}");
    assert!(counts.iter().all(|count| *count > 100));
}
