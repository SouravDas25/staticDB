//! Partitions that move while objects in them are not needed any more. The last two keys of each
//! partition are in the collections `a` and `b`.

use super::*;
use crate::clearing::Marks;
use crate::store::tests::clearing::stopping;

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
    save_all(stores.at_mut(0)).unwrap();
    story.delete_all(&mut stores, "a");
    let (is_needed, asked, go_on) = stopping(&stores.gone);
    stores.at_mut(0).clear_out(ClearingNo(1), is_needed);
    let moving = close(stores.at_mut(0), number(5), &MOVED).unwrap();
    let transfer = Transfer::new(stores.at(0).shared(), stores.at(1).shared()).unwrap();
    let copy = std::thread::scope(|scope| {
        let copy = scope.spawn(|| transfer.copy_closed(&moving).unwrap());
        asked.recv().unwrap();
        story.delete_all(&mut stores, "b");
        stores.tell(0);
        finish(stores.at_mut(0), false);
        go_on.send(()).unwrap();
        copy.join().unwrap()
    });
    assert_eq!(copy.cleared, ClearingNo(1));
    let keys = keys_in(&MOVED);
    let table = copy.table.as_ref().unwrap();
    // Small objects of the second collection are still in it.
    assert!((table.objects() as usize) > keys.len() / 2);
    assert!((table.objects() as usize) < keys.len() / 4 * 3);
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
