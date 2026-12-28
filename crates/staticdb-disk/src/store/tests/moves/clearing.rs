//! Partitions that move while objects in them are not needed any more. The last two keys of each
//! partition are in the collections `a` and `b`.

use super::crashes::{Base, Case};
use super::*;
use crate::clearing::Marks;
use crate::store::tests::clearing::{stopping, unneeded};

/// What this store says now. It has to be true, and stay so.
fn cleared(stores: &Stores, story: &Story, at: usize) -> u64 {
    check(stores, &story.sure);
    stores.at(at).shared().cleared().0
}

/// Does everything that the threads of a store would do.
fn finish(store: &mut Store, everything: bool) {
    while store.shared().should_save_early() || store.shared().has_full_table() {
        save_all(store).unwrap();
    }
    merge_all(store, everything);
}

/// Gives every key in [`MOVED`] a value, some of them large.
fn fill_moved(stores: &mut Stores, story: &mut Story) {
    for (at, key) in keys_in(&MOVED).iter().enumerate() {
        put(
            stores,
            story,
            key,
            Some(&vec![at as u8; [BIG, 100][at % 2]]),
        );
    }
}

/// A copy has only what is needed, whichever of the two stores was told first. The higher number
/// counts.
#[test]
fn a_copy_leaves_out_what_is_not_needed() {
    for told in [&[0, 1][..], &[0], &[1]] {
        let (mut stores, mut story) = two_stores(LARGE);
        fill_moved(&mut stores, &mut story);
        save_all(stores.at_mut(0)).unwrap();
        story.delete_all(&mut stores, "a");
        told.iter().for_each(|at| stores.tell(*at));
        if told.contains(&0) {
            // The large values of the old store are gone, but tables still say that they are there.
            finish(stores.at_mut(0), false);
        }
        let mut trip = Trip::new(number(5), 0, 1, &MOVED);
        while !matches!(trip.state, State::Written(..)) {
            trip.go_on(&mut stores).unwrap();
        }
        let State::Written(_, copy) = &trip.state else {
            unreachable!("it was just checked");
        };
        assert_eq!(copy.cleared, ClearingNo(1));
        let expected = only(&story.sure, |partition| MOVED.contains(&partition));
        let objects = copy.table.as_ref().unwrap().objects();
        assert_eq!(objects as usize, expected.len());
        let is_large = |(object, _): &&(Object, Version)| object.bytes.len() == BIG;
        let large = expected.values().filter(is_large).count();
        assert_eq!((copy.large.len(), large), (large, large.max(2)));
        trip.finish(&mut stores).unwrap();

        // Nobody has to look at it again.
        stores.tell(1);
        // The first one came earlier, with other partitions.
        let last_marks = |stores: &Stores| {
            let layers = stores.at(1).shared().now().0;
            layers.tables.taken.last().unwrap().marks
        };
        assert_eq!(last_marks(&stores), Marks::cleared(ClearingNo(1)));
        check_all(&stores, &story.sure);
        stores.restart(|disk| disk.after_power_cut(1));
        stores.open_all().unwrap();
        assert_eq!(last_marks(&stores), Marks::cleared(ClearingNo(1)));
        for at in [0, 1] {
            finish(stores.at_mut(at), true);
            assert_eq!(cleared(&stores, &story, at), 1);
        }
        check_all(&stores, &story.sure);
    }
}

/// The new store has already said that it has nothing of a collection. Then a copy arrives that was
/// made before that. If it was taken, what is in it would stay for ever.
#[test]
fn a_copy_from_before_is_refused() {
    let (mut stores, mut story) = two_stores(LARGE);
    fill_moved(&mut stores, &mut story);
    let mut trip = Trip::new(number(5), 0, 1, &MOVED);
    while !matches!(trip.state, State::Written(..)) {
        trip.go_on(&mut stores).unwrap();
    }
    story.delete_all(&mut stores, "a");
    for at in [0, 1] {
        stores.tell(at);
        finish(stores.at_mut(at), true);
        assert_eq!(cleared(&stores, &story, at), 1);
    }
    // All stores have said it, so the collection is forgotten.
    assert_eq!(stores.gone.forget(ClearingNo(1)), 1);
    let error = trip.go_on(&mut stores).unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
    trip.finish(&mut stores).unwrap();
    assert!(matches!(trip.state, State::GivenUp));
    check_all(&stores, &story.sure);
    // A new one is all right.
    move_all(&mut stores, 6, 0, 1, &MOVED);
    check_all(&stores, &story.sure);

    // The other way of moving has the same rule.
    let range = MOVED[0].range();
    let [old, new] = [1, 0].map(|at| Arc::clone(stores.at(at).shared()));
    save_memory(stores.at_mut(0)).unwrap();
    merge_all(stores.at(0), false);
    let [_, take] = Transfer::new(&old, &new).unwrap().copy(range).unwrap();
    story.delete_all(&mut stores, "b");
    stores.tell(0);
    let take = take.handover().unwrap().clone();
    let error = hand_over(stores.at_mut(0), take).unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
}

/// A copy that nobody uses yet can have something that is not needed. As long as it is there, the
/// store cannot be sure. After that, a store without anything to do still gets it done.
#[test]
fn a_waiting_copy_holds_the_number_back() {
    for (is_given_up, is_restarted) in [(false, false), (false, true), (true, false), (true, true)]
    {
        let (mut stores, mut story) = two_stores(LARGE);
        fill_moved(&mut stores, &mut story);
        let mut trip = Trip::new(number(5), 0, 1, &MOVED);
        while !matches!(trip.state, State::Complete(_)) {
            trip.go_on(&mut stores).unwrap();
        }
        story.delete_all(&mut stores, "a");
        stores.tell(0);
        stores.tell(1);
        finish(stores.at_mut(1), true);
        assert!(stores.at(1).shared().is_idle());
        assert_eq!(cleared(&stores, &story, 1), 0);
        if is_restarted {
            // Now the copy is in the manifest, and the old store has given the partitions away.
            if !is_given_up {
                trip.go_on(&mut stores).unwrap();
            }
            stores.restart(|disk| disk.after_power_cut(1));
            stores.open_all().unwrap();
            assert_eq!(cleared(&stores, &story, 1), 0);
            stores.go_on().unwrap();
        } else if is_given_up {
            trip.state = State::GivingUp;
            trip.finish(&mut stores).unwrap();
        } else {
            trip.finish(&mut stores).unwrap();
        }
        check_all(&stores, &story.sure);
        if !is_given_up {
            // It is among the tables now, but not in the manifest yet.
            assert_eq!(cleared(&stores, &story, 1), 0);
            assert!(stores.at(1).shared().should_save_early());
        }
        finish(stores.at_mut(1), true);
        assert_eq!(cleared(&stores, &story, 1), 1);
        check_all(&stores, &story.sure);
    }
}

/// The old store learns about it while a copy is made, and frees large values right away. The copy
/// leaves them out, and is marked only for the number that it was made with.
#[test]
fn large_values_can_go_while_they_are_copied() {
    let (mut stores, mut story) = two_stores(LARGE);
    fill_moved(&mut stores, &mut story);
    // Two of the three objects in the second collection are large.
    let keys = keys_in(&MOVED);
    for key in [&keys[3], &keys[11]] {
        put(&mut stores, &mut story, key, Some(&[5; BIG]));
    }
    save_all(stores.at_mut(0)).unwrap();
    story.delete_all(&mut stores, "a");
    let (is_needed, stopped) = stopping(&stores.gone);
    stores.at_mut(0).clear_out(ClearingNo(1), is_needed);
    let moving = close(stores.at_mut(0), number(5), &MOVED).unwrap();
    let transfer = Transfer::new(stores.at(0).shared(), stores.at(1).shared()).unwrap();
    let copy = std::thread::scope(|scope| {
        let copy = scope.spawn(|| transfer.copy_closed(&moving).unwrap());
        stopped.meanwhile(|| {
            story.delete_all(&mut stores, "b");
            stores.tell(0);
            finish(stores.at_mut(0), false);
        });
        copy.join().unwrap()
    });
    assert_eq!(copy.cleared, ClearingNo(1));
    // Of twelve objects, three are not needed at the first number. The two large ones are gone too.
    assert_eq!(copy.table.as_ref().unwrap().objects(), 7);
    save_copy(stores.at_mut(1), copy).unwrap();
    give(stores.at_mut(0), &moving, 2).unwrap();
    own(stores.at_mut(1), number(5)).unwrap();
    release(stores.at_mut(0), number(5)).unwrap();
    check_all(&stores, &story.sure);
    stores.tell(1);
    assert_eq!(cleared(&stores, &story, 1), 0);
    finish(stores.at_mut(1), true);
    assert_eq!(cleared(&stores, &story, 1), 2);
    check_all(&stores, &story.sure);
}

/// What was given away is still on the disk for a while, and can have something that is not needed.
#[test]
fn what_was_given_away_counts_until_it_is_gone() {
    let (mut stores, mut story) = two_stores(LARGE);
    fill_moved(&mut stores, &mut story);
    finish(stores.at_mut(0), true);
    save_all(stores.at_mut(0)).unwrap();
    merge_all(stores.at(0), true);
    stores.at(0).shared().set_cleaning(false);
    move_all(&mut stores, 5, 0, 1, &MOVED);
    // Everything else of the collection is gone in both stores.
    let others = PARTITIONS.map(|partition| keys_in(&[partition])[2].clone());
    for key in others {
        put(&mut stores, &mut story, &key, None);
    }
    story.delete_all(&mut stores, "a");
    stores.tell(0);
    while stores.at(0).shared().should_save_early() || stores.at(0).shared().has_full_table() {
        save_all(stores.at_mut(0)).unwrap();
        assert_eq!(cleared(&stores, &story, 0), 0);
    }
    merge_all(stores.at(0), true);
    assert_eq!(cleared(&stores, &story, 0), 1);
    assert_eq!(stores.said(0), 1);
}

/// Deletes two collections, one after the other, while both stores have other work. In some kinds,
/// [`MOVED`] go to the other store at the same time. When something fails, it goes on as far as that is
/// possible, but stops at once if a disk has no power any more.
fn work(stores: &mut Stores, story: &mut Story, kind: usize) {
    let mut trip = Trip::new(number(5), 0, 1, &MOVED);
    let others = [Partition(1002), Partition(0)].map(|partition| keys_in(&[partition]));
    for round in 0_usize.. {
        let mut results = Vec::new();
        if let Some(at) = [2, 7].iter().position(|when| *when == round) {
            story.delete_all(stores, ["a", "b"][at]);
            [0, 1].iter().for_each(|at| stores.tell(*at));
        }
        for store in stores.open.iter_mut().flatten() {
            // Each kind does this in another order.
            for step in 0..3 {
                results.push(match (step + kind) % 3 {
                    0 if store.shared().should_save_early() => store.save_early().is_ok(),
                    0 => true,
                    1 => store.shared().save_full_table().is_ok(),
                    _ => merge(store, kind == 3 && round % 4 == 3).is_ok(),
                });
            }
        }
        if kind % 2 == 1 {
            results.push(trip.go_on(stores).is_ok());
        }
        // Only what is still needed is changed. This is in both stores.
        for keys in &others {
            let value = vec![round as u8; if round % 3 == 0 { BIG } else { 100 }];
            if round < 2 {
                results.push(story.put(stores, &keys[2 + round], Some(&value)).is_ok());
            }
            results.push(story.put(stores, &keys[round % 2], Some(&value)).is_ok());
        }
        let has_power = !stores.disks.iter().any(FakeDisk::power_is_off);
        assert!(has_power || results.contains(&false));
        let is_idle = |store: &Store| store.is_stopped() || store.shared().is_idle();
        let is_done = round > 12 && stores.open.iter().flatten().all(is_idle);
        if !has_power || is_done || round == 40 {
            break;
        }
        // No store says too much at any moment.
        check(stores, &story.sure);
        check_room(stores, std::slice::from_ref(&trip));
    }
}

/// Goes on until both stores have cleared out everything.
fn finish_all(stores: &mut Stores, story: &Story) {
    let number = stores.gone.number;
    for at in [0, 1] {
        finish(stores.at_mut(at), false);
        assert!(stores.at(at).shared().is_idle());
        check(stores, &story.sure);
        // Too little for writing a table again can still be there.
        finish(stores.at_mut(at), true);
    }
    check_all(stores, &story.sure);
    assert_eq!([0, 1].map(|at| ClearingNo(stores.said(at))), [number; 2]);
    let left = [0, 1].map(|at| unneeded(stores.at(at), &stores.gone, number));
    assert_eq!(left, [0; 2]);
}

/// Every step of the whole work on both disks, with each of these faults.
fn cases(bases: &[Base], faults: &[fn(u64) -> Fault]) -> Vec<Case> {
    let mut cases = Vec::new();
    for kind in 0..4 {
        let (mut stores, mut story) = bases[kind % bases.len()].start();
        work(&mut stores, &mut story, kind);
        cases.extend(Case::all(kind, &stores, faults));
        finish_all(&mut stores, &story);
    }
    cases
}

/// After a crash, the stores are opened with the last number. What they said before is still true,
/// nothing that is needed is missing, and a new pass finishes.
fn check_after_crash(stores: &mut Stores, story: &mut Story, seed: u64) -> [usize; 2] {
    stores.open_all().unwrap();
    stores.go_on().unwrap();
    story.settle(stores);
    check_all(stores, &story.sure);
    let is_done = [0, 1].map(|at| stores.at(at).shared().cleared() == stores.gone.number);
    if seed.is_multiple_of(2) {
        finish_all(stores, story);
    } else {
        // There is another crash in the middle of it.
        for at in [0, 1] {
            let store = stores.at_mut(at);
            if store.shared().should_save_early() {
                save_all(store).unwrap();
            }
            merge(store, false).unwrap();
        }
        check_all(stores, &story.sure);
        stores.restart(|disk| disk.after_power_cut(seed));
        stores.open_all().unwrap();
        check_all(stores, &story.sure);
        finish_all(stores, story);
    }
    [true, false].map(|is_it| is_done.iter().filter(|done| **done == is_it).count())
}

#[test]
fn power_cut_at_every_step_of_clearing() {
    let bases = [0, 1, 2].map(Base::new);
    let cases = cases(&bases, &[Fault::PowerCut]);
    let counts = on_threads(&cases, |case| {
        let base = &bases[case.kind % 3];
        let (mut stores, mut story) = base.start();
        stores.disks[case.at].plan(case.fault);
        work(&mut stores, &mut story, case.kind);
        assert!(stores.disks[case.at].power_is_off());
        let mut counts = [0; 2];
        for seed in 0..6 {
            let mut again = stores.after(|disk| disk.after_power_cut(seed));
            let [done, open] = check_after_crash(&mut again, &mut story.clone(), seed);
            counts[0] += done;
            counts[1] += open;
        }
        counts
    });
    println!("had finished, went on: {counts:?}");
    assert!(counts.iter().all(|&count| count > 100));
}

/// A disk fails at every step, in every way. If its store does not stop, it goes on by itself. If it
/// does, it says nothing until it is opened again.
#[test]
fn every_failure_at_every_step_of_clearing() {
    let bases = [0, 1, 2].map(Base::new);
    let cases = cases(&bases, &[Fault::Fail, Fault::Forget, Fault::Broken]);
    let counts = on_threads(&cases, |case| {
        let base = &bases[case.kind % 3];
        let (mut stores, mut story) = base.start();
        stores.disks[case.at].plan(case.fault);
        work(&mut stores, &mut story, case.kind);
        check(&stores, &story.sure);
        let mut counts = [0; 4];
        for seed in 0..3 {
            counts[1] += 1;
            let mut again = stores.after(|disk| match seed {
                0 => disk.after_kill(),
                _ => disk.after_power_cut(seed),
            });
            let [done, open] = check_after_crash(&mut again, &mut story.clone(), seed);
            counts[2] += done;
            counts[3] += open;
        }
        if stores.at(case.at).is_stopped() {
            assert_eq!(stores.at(case.at).shared().cleared(), ClearingNo(0));
        } else {
            counts[0] += 1;
            stores.disks[case.at].plan(Fault::None);
            // What could not be done before is done now, without opening it again.
            stores.go_on().unwrap();
            finish_all(&mut stores, &story);
        }
        counts
    });
    println!("went on without a restart, restarts, had finished, went on: {counts:?}");
    assert!(counts.iter().all(|&count| count > 50));
}
