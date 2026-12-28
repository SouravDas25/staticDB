//! Crashes and failures at every step of a move, and what the stores make of it afterwards.

use super::*;

/// Everything that is said about this move, on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Notes {
    is_given: bool,
    has_copy: bool,
    is_owned: bool,
}

fn notes(stores: &Stores, number: MoveNo) -> Notes {
    let territories = [0, 1].map(|at| stores.at(at).territory());
    Notes {
        is_given: territories[0].leaving(number).is_ok(),
        has_copy: territories[1].copy(number).is_ok(),
        is_owned: territories[1].own.covers(MOVED[0].range()),
    }
}

/// Moves [`MOVED`] to the second store, while both have other work. When something fails, it goes
/// on as far as that is possible, but stops at once if a disk has no power any more.
fn work(stores: &mut Stores, story: &mut Story, kind: usize) -> Trip {
    let mut trip = Trip::new(number(5), 0, 1, &MOVED);
    let others = [Partition(1002), Partition(0)].map(|partition| keys_in(&[partition])[1].clone());
    let moved = &keys_in(&MOVED)[1..];
    for round in 0_u8.. {
        let mut results = vec![work_between(stores, kind).is_ok()];
        for (at, key) in others.iter().enumerate() {
            let value = vec![round; if round == 2 { BIG } else { 100 + at }];
            results.push(story.put(stores, key, Some(&value)).is_ok());
        }
        // As long as nothing is closed or once it has moved, the partitions can be changed too.
        if can_be_changed(stores, MOVED[0]) {
            let key = &moved[usize::from(round) % moved.len()];
            let value = vec![round; if round == 0 { BIG } else { 50 }];
            results.push(story.put(stores, key, Some(&value)).is_ok());
        }
        let has_ended = trip.has_ended();
        results.push(trip.go_on(stores).is_ok());
        let has_power = !stores.disks.iter().any(FakeDisk::power_is_off);
        assert!(has_power || results.contains(&false));
        if !has_power || has_ended {
            break;
        }
        // Nobody finds anything old or half done at any moment.
        check(stores, &story.sure);
        check_room(stores, std::slice::from_ref(&trip));
        check_somewhere(stores, story);
    }
    trip
}

/// Every object of the partitions that move can be read in one of the stores.
fn check_somewhere(stores: &Stores, story: &Story) {
    let expected = only(&story.sure, |partition| MOVED.contains(&partition));
    let found = stores.open.iter().flatten().any(|store| {
        let own = store.territory().own.clone();
        MOVED.iter().all(|partition| own.covers(partition.range()))
            && only(&versioned_objects(store), |partition| {
                MOVED.contains(&partition)
            }) == expected
    });
    assert!(found, "nobody has the objects");
}

/// Both stores work normally: everything can be changed and can move on or back, also right before
/// and after another crash.
fn check_that_all_works(stores: &mut Stores, story: &mut Story, seed: u64) {
    check_all(stores, &story.sure);
    let from = owner(stores, MOVED[0]).unwrap();
    let to = 1 - from;
    for (key, value) in keys_in(&MOVED)
        .iter()
        .zip([&[1; 60][..], &[2; BIG], &[3; 5]])
    {
        put(stores, story, key, Some(value));
    }
    put(stores, story, &keys_in(&MOVED)[3], None);
    // Whatever was there before has to be gone first.
    let is_clean = |stores: &Stores| {
        let ranges = MOVED.map(Partition::range);
        let territory = stores.at(to).territory();
        ranges
            .iter()
            .all(|range| territory.can_take(*range).is_ok())
    };
    if !is_clean(stores) {
        let mut trip = Trip::new(number(10), from, to, &MOVED);
        while !matches!(trip.state, State::Written(..)) {
            trip.go_on(stores).unwrap();
        }
        assert!(matches!(trip.go_on(stores), Err(Error::Invalid(_))));
        trip.finish(stores).unwrap();
        save_all(stores.at_mut(to)).unwrap();
        merge_all(stores.at(to), false);
        assert!(is_clean(stores));
    }
    check_all(stores, &story.sure);
    move_all(stores, 11, from, to, &MOVED);
    for key in &keys_in(&MOVED)[2..6] {
        put(stores, story, key, Some(b"moved again"));
    }
    check_all(stores, &story.sure);
    stores.restart(|disk| disk.after_power_cut(seed));
    stores.open_all().unwrap();
    check_all(stores, &story.sure);
    for store in stores.open.iter_mut().flatten() {
        save_all(store).unwrap();
        merge_all(store, false);
        assert_eq!(store.territory().given, []);
        assert!(store.shared().is_idle());
    }
    check_all(stores, &story.sure);
}

/// Goes on after a crash. One of the two can be missing at first.
fn check_after_crash(
    stores: &mut Stores,
    story: &mut Story,
    missing: Option<usize>,
    seed: u64,
) -> Vec<Todo> {
    if let Some(missing) = missing {
        stores.open_one(1 - missing).unwrap();
        // Nobody can tell anything about the move, so nothing happens.
        let before = stores.at(1 - missing).territory();
        assert_eq!(stores.go_on().unwrap(), []);
        assert_eq!(stores.at(1 - missing).territory(), before);
        story.settle(stores);
        check(stores, &story.sure);
        // All others can be used as usual.
        let other = [Partition(1002), Partition(0)][1 - missing];
        put(stores, story, &keys_in(&[other])[2], Some(b"alone"));
        work_between(stores, seed as usize % 4).unwrap();
        check(stores, &story.sure);
        check_room(stores, &[]);
        stores.restart(FakeDisk::after_kill);
    }
    stores.open_all().unwrap();
    let before = notes(stores, number(5));
    let done = stores.go_on().unwrap();
    let expected = match before {
        Notes {
            is_given: true,
            has_copy: true,
            is_owned: false,
        } => &[Todo::Own, Todo::Release][..],
        Notes {
            is_given: true,
            has_copy: false,
            is_owned: true,
        } => &[Todo::Release],
        Notes {
            is_given: false,
            has_copy: true,
            is_owned: false,
        } => &[Todo::Drop],
        Notes {
            is_given: false,
            has_copy: false,
            ..
        } => &[],
        notes => panic!("{notes:?} makes no sense"),
    };
    assert_eq!(done, expected);
    story.settle(stores);
    check_all(stores, &story.sure);
    done
}

/// The disks of a base, and a new run on copies of them.
struct Base {
    disks: Vec<FakeDisk>,
    settings: Settings,
    story: Story,
}

impl Base {
    fn new(seed: u64) -> Self {
        let settings = with_cache(SMALL, seed);
        let (mut stores, story) = two_stores(settings);
        // Some of it is in levels, some in new tables and some in the WAL.
        for store in stores.open.iter_mut().flatten() {
            merge_all(store, seed == 0);
        }
        Self {
            disks: stores.disks.iter().map(FakeDisk::after_kill).collect(),
            settings,
            story,
        }
    }

    fn start(&self) -> (Stores, Story) {
        let mut stores = Stores {
            disks: self.disks.iter().map(FakeDisk::after_kill).collect(),
            open: self.disks.iter().map(|_| None).collect(),
            settings: self.settings,
        };
        stores.open_all().unwrap();
        for disk in &stores.disks {
            disk.plan(Fault::None);
        }
        (stores, self.story.clone())
    }
}

/// A fault on one of the two disks, while the stores do this kind of work between the steps.
#[derive(Debug, Clone, Copy)]
struct Case {
    kind: usize,
    at: usize,
    fault: Fault,
}

/// Every step of the whole work on both disks, with each of these faults.
fn cases(bases: &[Base], faults: &[fn(u64) -> Fault]) -> Vec<Case> {
    let mut cases = Vec::new();
    for kind in 0..4 {
        let (mut stores, mut story) = bases[kind % bases.len()].start();
        let trip = work(&mut stores, &mut story, kind);
        assert!(matches!(trip.state, State::Released));
        check_all(&stores, &story.sure);
        let steps: Vec<_> = stores.disks.iter().map(FakeDisk::steps).collect();
        println!("kind {kind}: {steps:?} steps");
        assert!(steps.iter().all(|steps| *steps > 25));
        for (at, steps) in steps.into_iter().enumerate() {
            let steps = 1..=steps;
            let faults = steps.flat_map(|step| faults.iter().map(move |fault| fault(step)));
            cases.extend(faults.map(|fault| Case { kind, at, fault }));
        }
    }
    cases
}

/// The power goes off at every step, on one disk or the other. Whatever is on the disks then, both
/// stores together still know who has the partitions, also if one of them is missing at first.
#[test]
fn power_cut_at_every_step_of_a_move() {
    let bases = [0, 1, 2].map(Base::new);
    let cases = cases(&bases, &[Fault::PowerCut]);
    let counts = on_threads(&cases, |case| {
        let base = &bases[case.kind % 3];
        let mut counts = [0; 6];
        let (mut stores, mut story) = base.start();
        stores.disks[case.at].plan(case.fault);
        work(&mut stores, &mut story, case.kind);
        assert!(stores.disks[case.at].power_is_off());
        for seed in 0..6 {
            let mut story = story.clone();
            let mut again = Stores {
                disks: stores
                    .disks
                    .iter()
                    .map(|disk| disk.after_power_cut(seed))
                    .collect(),
                open: vec![None, None],
                settings: base.settings,
            };
            let missing = [None, Some(0), Some(1)][seed as usize % 3];
            let done = check_after_crash(&mut again, &mut story, missing, seed);
            counts[0] += usize::from(done.contains(&Todo::Drop));
            counts[1] += usize::from(done.contains(&Todo::Own));
            counts[2] += usize::from(done == [Todo::Release]);
            counts[3] += usize::from(done.is_empty());
            let is_moved = owner(&again, MOVED[0]) == Some(1);
            counts[4 + usize::from(is_moved)] += 1;
            if seed < 3 {
                check_that_all_works(&mut again, &mut story, seed);
            }
        }
        counts
    });
    println!("dropped, owned, released, nothing to do, stayed, moved: {counts:?}");
    assert!(counts.iter().all(|&count| count > 100));
}

/// The disk of one store fails at every step, in every way. Without opening the stores again,
/// everything can still be read, and nothing is done that could be wrong. Afterwards, they find out
/// how to go on.
#[test]
fn every_failure_at_every_step_of_a_move() {
    let bases = [0, 1, 2].map(Base::new);
    let cases = cases(&bases, &[Fault::Fail, Fault::Forget, Fault::Broken]);
    let counts = on_threads(&cases, |case| {
        let base = &bases[case.kind % 3];
        let mut counts = [0; 7];
        let (mut stores, mut story) = base.start();
        stores.disks[case.at].plan(case.fault);
        let trip = work(&mut stores, &mut story, case.kind);
        let is_stopped = [0, 1].map(|at| stores.at(at).is_stopped());
        check(&stores, &story.sure);
        check_somewhere(&stores, &story);
        match trip.state {
            State::Released => counts[0] += 1,
            State::GivenUp => counts[1] += 1,
            State::Unclear => {
                counts[2] += 1;
                // Neither of them has deleted anything.
                let Notes {
                    has_copy, is_owned, ..
                } = notes(&stores, number(5));
                assert!(has_copy != is_owned && is_stopped[case.at]);
                assert!(stores.at(0).territory().own.covers(MOVED[0].range()));
            }
            _ => panic!("it has ended"),
        }
        if is_stopped == [false; 2] {
            counts[3] += 1;
            stores.disks[case.at].plan(Fault::None);
            // It could not be done before.
            let done = stores.go_on().unwrap();
            assert!(done.is_empty());
            check_that_all_works(&mut stores, &mut story, 1);
            return counts;
        }
        for seed in 0..4 {
            let mut story = story.clone();
            let next = |disk: &FakeDisk| match seed {
                0 => disk.after_kill(),
                _ => disk.after_power_cut(seed),
            };
            let mut again = Stores {
                disks: stores.disks.iter().map(next).collect(),
                open: vec![None, None],
                settings: base.settings,
            };
            let missing = [None, None, Some(0), Some(1)][seed as usize];
            check_after_crash(&mut again, &mut story, missing, seed);
            let is_moved = owner(&again, MOVED[0]) == Some(1);
            counts[4] += usize::from(is_moved && matches!(trip.state, State::Unclear));
            counts[5] += usize::from(!is_moved && matches!(trip.state, State::Unclear));
            counts[6] += 1;
            if seed < 2 {
                check_that_all_works(&mut again, &mut story, seed);
            }
        }
        counts
    });
    println!(
        "moved, given up, unclear, went on without a restart, unclear and then moved, unclear and \
         then not, restarts: {counts:?}"
    );
    assert!(counts.iter().all(|&count| count > 20));
}

/// The program is killed after each step of a move, and then the power goes off at every step of
/// opening the stores again and deciding how to go on.
#[test]
fn power_cut_at_every_step_of_the_decision() {
    let bases = [0, 1, 2].map(Base::new);
    let mut cases = Vec::new();
    for kind in 0..4 {
        for moved in 4..=6 {
            for fault in [Fault::PowerCut, Fault::Fail, Fault::Forget, Fault::Broken] {
                for at in 0..2 {
                    cases.extend((1..=14).map(|step| (kind, moved, at, fault(step))));
                }
            }
        }
    }
    let counts = on_threads(&cases, |&(kind, moved, at, fault)| {
        let base = &bases[kind % 3];
        let (mut stores, story) = base.start();
        let mut trip = Trip::new(number(5), 0, 1, &MOVED);
        for _ in 0..moved {
            trip.go_on(&mut stores).unwrap();
        }
        work_between(&mut stores, kind).unwrap();
        stores.restart(FakeDisk::after_kill);
        stores.disks[at].plan(fault);
        let result = stores.open_all().and_then(|()| stores.go_on());
        let is_done = result.is_ok();
        if stores.open.iter().all(Option::is_some) {
            check(&stores, &story.sure);
            check_somewhere(&stores, &story);
        }
        let mut counts = [0; 3];
        for seed in 0..4 {
            let mut story = story.clone();
            let next = |disk: &FakeDisk| match seed {
                0 if !disk.power_is_off() => disk.after_kill(),
                _ => disk.after_power_cut(seed),
            };
            let mut again = Stores {
                disks: stores.disks.iter().map(next).collect(),
                open: vec![None, None],
                settings: base.settings,
            };
            let missing = [None, None, Some(0), Some(1)][seed as usize];
            let done = check_after_crash(&mut again, &mut story, missing, seed);
            assert!(done.is_empty() || !is_done);
            // What was decided once stays.
            assert_eq!(owner(&again, MOVED[0]), Some(usize::from(moved > 4)));
            counts[0] += 1;
            counts[1] += usize::from(is_done);
            counts[2] += usize::from(!done.is_empty());
            if seed < 2 {
                check_that_all_works(&mut again, &mut story, seed);
            }
        }
        counts
    });
    println!("decided again, was done before, was not: {counts:?}");
    assert!(counts.iter().all(|&count| count > 100));
}
