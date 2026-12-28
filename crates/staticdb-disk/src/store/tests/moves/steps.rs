//! Each step by itself, and everything that is not possible then.

use super::*;

/// Everything that can be asked of a store about a move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Close,
    /// With a number that is used already.
    CloseOther,
    Open,
    Copy,
    /// Of the same partitions, with another number.
    CopyOther,
    Give,
    Own,
    Drop,
    Release,
    /// The other way of moving, with a joint commit.
    GiveRange,
    TakeRange,
}

const CALLS: [Call; 11] = [
    Call::Close,
    Call::CloseOther,
    Call::Open,
    Call::Copy,
    Call::CopyOther,
    Call::Give,
    Call::Own,
    Call::Drop,
    Call::Release,
    Call::GiveRange,
    Call::TakeRange,
];

fn empty_copy(moving: Moving) -> Copied {
    Copied {
        moving,
        table: None,
        large: Vec::new(),
        cleared: ClearingNo::MAX,
    }
}

fn call(store: &mut Store, moving: &Moving, call: Call) -> Result<(), Error> {
    let later = Moving {
        number: number(99),
        ..moving.clone()
    };
    let range = moving.ranges.iter().next().unwrap();
    let to = 3 - store.shared().store_no;
    match call {
        Call::Close => close(store, number(98), &MOVED).map(drop),
        Call::CloseOther => close(store, moving.number, &[Partition(5)]).map(drop),
        Call::Open => open_again(store, moving.number),
        Call::Copy => save_copy(store, empty_copy(moving.clone())),
        Call::CopyOther => save_copy(store, empty_copy(later)),
        Call::Give => give(store, moving, to),
        Call::Own => note(
            store,
            Handover::Note(Note::Owns(moving.number, moving.last_commit)),
        ),
        Call::Drop => drop_copy(store, moving.number),
        Call::Release => release(store, moving.number),
        Call::GiveRange => hand_over(store, Handover::Give(range)),
        Call::TakeRange => {
            let object = Object {
                data_type: DataType::Block,
                bytes: b"taken"[..].into(),
            };
            let hasher = store.hasher().clone();
            let mut keys = KEYS.iter().flatten();
            let key = keys.find(|key| range.contains(hasher.hash(key))).unwrap();
            take(store, range, &Objects::from([(key.clone(), object)]))
        }
    }
}

/// Tries everything that is not possible for this store now. It has to give an error and change
/// nothing.
fn check_wrong_calls(stores: &mut Stores, at: usize, moving: &Moving, possible: &[Call]) {
    for wrong in CALLS.iter().filter(|call| !possible.contains(call)) {
        let steps = stores.disks[at].steps();
        let store = stores.at_mut(at);
        let state = |store: &Store| {
            let closed = (store.closed.clone(), store.last_closed);
            (store.last_saved(), store.territory(), closed)
        };
        let before = state(store);
        let result = call(store, moving, *wrong);
        assert!(
            matches!(result, Err(Error::Invalid(_))),
            "{wrong:?} on {at}: {result:?}"
        );
        assert_eq!(state(store), before, "{wrong:?} on {at}");
        // The other way writes its table first, and notes that the joint commit was given up.
        if !matches!(wrong, Call::GiveRange | Call::TakeRange) {
            assert_eq!(stores.disks[at].steps(), steps, "{wrong:?} on {at}");
        }
    }
}

/// Whether a commit to this key is possible. It is based on a version that never was, so nothing is
/// saved in any case.
fn can_change(store: &mut Store, key: &Key) -> bool {
    let kept = store.territory().kept();
    let is_open = |partition: Partition| {
        let range = partition.range();
        kept.covers(range)
            && !store
                .closed
                .iter()
                .any(|moving| moving.ranges.overlaps(range))
    };
    let mut keys = KEYS.iter().flatten();
    let other = keys.find(|key| is_open(partition_of(key))).unwrap();
    let wrong = Some(Version(CommitNo(u64::MAX)));
    let looked = look_up(store, &[(other, wrong)]);
    let (waiting, mut caller) = send(delete(key), Some(looked));
    store.save(vec![waiting]);
    match caller.told().unwrap() {
        Told::Changed => true,
        Told::Invalid => false,
        told => panic!("{told:?}"),
    }
}

/// Checks that this store gives the right versions of all objects in the partitions, or says that
/// it does not have them.
fn check_partitions(store: &Store, partitions: &[Partition], expected: Option<&Versioned>) {
    let mut file = store.shared().open_file().unwrap();
    for key in keys_in(partitions) {
        // The second time, it usually comes from the cache.
        for _ in 0..2 {
            let found = match store.shared().get(&key).unwrap() {
                Answer::Known(found) => found,
                Answer::OnDisk(search) => store.shared().search(&search, &mut file).unwrap(),
            };
            match (found, expected) {
                (Found::Elsewhere, None) => {}
                (Found::Here(found), Some(expected)) => {
                    let found = found.map(|(value, version)| (read(value, &mut file), version));
                    assert_eq!(found.as_ref(), expected.get(&key), "{}", key.escape_ascii());
                }
                (Found::Elsewhere, Some(_)) => panic!("it should have the key"),
                (Found::Here(_), None) => panic!("it should not have the key"),
            }
        }
    }
}

/// The whole way, with every question that makes no sense at each step.
#[test]
fn a_move_goes_step_by_step() {
    for (seed, kind) in (0..3).flat_map(|seed| (0..4).map(move |kind| (seed, kind))) {
        let (mut stores, mut story) = two_stores(with_cache(SMALL, seed));
        let ranges: Ranges = MOVED.into_iter().collect();
        let nothing = Moving {
            number: number(5),
            from: 1,
            ranges,
            last_commit: CommitNo(0),
        };
        let mut trip = Trip::new(number(5), 0, 1, &MOVED);
        let moved = &keys_in(&MOVED)[0];
        let other = &keys_in(&[Partition(1002)])[0];
        let mut last = CommitNo(0);
        loop {
            work_between(&mut stores, kind).unwrap();
            // Nobody has them for a moment.
            let owned = check(&stores, &story.sure);
            check_room(&stores, std::slice::from_ref(&trip));
            let is_given = matches!(trip.state, State::Given);
            assert_eq!(owned.covers(HashRange::ALL), !is_given);
            let moving = match &trip.state {
                State::Closed(moving, _) | State::Written(moving, _) | State::Complete(moving) => {
                    last = moving.last_commit;
                    moving.clone()
                }
                _ => nothing.clone(),
            };
            let (old, new): (&[Call], &[Call]) = match trip.state {
                State::New | State::Prepared(_) => (
                    &[Call::Close, Call::CloseOther, Call::GiveRange],
                    &[Call::Copy, Call::CopyOther, Call::TakeRange],
                ),
                State::Closed(..) | State::Written(..) => (
                    &[Call::Open, Call::Give],
                    &[Call::Copy, Call::CopyOther, Call::TakeRange],
                ),
                State::Complete(_) => (&[Call::Open, Call::Give], &[Call::Own, Call::Drop]),
                State::Given => (&[Call::Release], &[Call::Own, Call::Drop]),
                State::Owned => (&[Call::Release], &[Call::Close, Call::GiveRange]),
                // Once nothing old is left, they could come back.
                State::Released if kind == 3 => {
                    (&[Call::TakeRange], &[Call::Close, Call::GiveRange])
                }
                State::Released => (&[], &[Call::Close, Call::GiveRange]),
                _ => panic!("nothing went wrong"),
            };
            let moving = if is_given {
                // The new store would notice any other last commit.
                stores.at(1).territory().copy(number(5)).unwrap().clone()
            } else {
                moving
            };
            check_wrong_calls(&mut stores, 0, &moving, old);
            check_wrong_calls(&mut stores, 1, &moving, new);

            let is_open = matches!(trip.state, State::New | State::Prepared(_));
            let is_moved = matches!(trip.state, State::Owned | State::Released);
            let is_read = !matches!(trip.state, State::Released);
            assert_eq!(can_change(stores.at_mut(0), moved), is_open);
            assert_eq!(can_change(stores.at_mut(1), moved), is_moved);
            assert!(can_change(stores.at_mut(0), other));
            check_partitions(stores.at(0), &MOVED, is_read.then_some(&story.sure));
            check_partitions(stores.at(1), &MOVED, is_moved.then_some(&story.sure));
            if trip.has_ended() {
                break;
            }
            // Both stores have other work as well. A large value comes after the others were copied.
            put(&mut stores, &mut story, other, Some(b"new"));
            put(&mut stores, &mut story, &keys_in(&[Partition(0)])[1], None);
            if matches!(trip.state, State::Prepared(_)) {
                put(&mut stores, &mut story, moved, Some(&[5; BIG]));
            }
            trip.go_on(&mut stores).unwrap();
        }
        assert!(put(&mut stores, &mut story, moved, Some(b"moved")) > last);
        check_all(&stores, &story.sure);
        // At the end, nothing old is left.
        work_between(&mut stores, 3).unwrap();
        for store in stores.open.iter().flatten() {
            merge_all(store, false);
            assert_eq!(store.territory().given, []);
            assert!(store.shared().is_idle());
        }
        check_all(&stores, &story.sure);
        check_wrong_calls(&mut stores, 0, &nothing, &[Call::TakeRange]);
    }
}

/// Giving up is possible until the old store has given the partitions away. Everything goes on as
/// before then, and the room of the copy is free at once.
#[test]
fn a_move_can_be_given_up() {
    for (seed, kind, steps) in (0..3)
        .flat_map(|seed| (0..4).flat_map(move |kind| (0..5).map(move |steps| (seed, kind, steps))))
    {
        let (mut stores, mut story) = two_stores(with_cache(SMALL, seed));
        let mut trip = Trip::new(number(5), 0, 1, &MOVED);
        let slots = slots_in_use(&stores.at(1).shared().pages);
        for _ in 0..steps {
            trip.go_on(&mut stores).unwrap();
        }
        let is_complete = matches!(trip.state, State::Complete(_));
        assert_eq!(is_complete, steps == 4);
        assert_eq!(
            slots_in_use(&stores.at(1).shared().pages) > slots,
            steps > 0
        );
        work_between(&mut stores, kind).unwrap();
        let saved = slots_in_use(&stores.at(1).shared().pages);
        trip.state = State::GivingUp;
        trip.finish(&mut stores).unwrap();
        let left = slots_in_use(&stores.at(1).shared().pages);
        assert!(left < saved || steps == 0);
        assert!(kind > 0 || left == slots);
        check_all(&stores, &story.sure);
        let moved = &keys_in(&MOVED)[1];
        put(&mut stores, &mut story, moved, Some(b"still here"));

        // The number is used up, but the partitions can still move.
        let used = close(stores.at_mut(0), number(5), &MOVED);
        assert_eq!(matches!(used, Err(Error::Invalid(_))), steps > 1);
        if used.is_ok() {
            open_again(stores.at_mut(0), number(5)).unwrap();
        }
        move_all(&mut stores, 6, 0, 1, &MOVED);
        put(&mut stores, &mut story, moved, Some(b"moved"));
        check_all(&stores, &story.sure);
        stores.restart(|disk| disk.after_power_cut(seed));
        stores.open_all().unwrap();
        check_all(&stores, &story.sure);
    }
}

/// Closing has its place in the order of all commits, also in the middle of a group. The number of
/// the last commit does not have to be the last one that the store has.
#[test]
fn closing_waits_for_its_turn() {
    let mut stores = Stores::new(1, 1, LARGE);
    let store = stores.at_mut(0);
    let (moved, other) = (&KEYS[1][0], &KEYS[4][0]);
    let group = |store: &mut Store, count: u64| {
        let (before, mut before_caller) = send(set(moved, b"before"), None);
        let (closing, mut closed) = Waiting::closing(number(count), [Partition(1000)], 1);
        let (after, mut after_caller) = send(set(moved, b"after"), None);
        // It says for itself that there is nothing, but it may not even be looked at.
        let looked = look_up(
            store,
            &[(moved, version_in(&versioned_objects(store), moved))],
        );
        let (checked, mut checked_caller) = send(set(other, b"checked"), Some(looked));
        let (elsewhere, mut other_caller) = send(set(other, b"other"), None);
        store.save(vec![before, closing, after, checked, elsewhere]);
        let told = [
            &mut before_caller,
            &mut after_caller,
            &mut checked_caller,
            &mut other_caller,
        ]
        .map(|caller| caller.told().unwrap());
        (told, closed.try_recv().unwrap())
    };
    let (told, closed) = group(store, 1);
    let saved = Told::Saved(None);
    assert_eq!(told, [saved, Told::Invalid, Told::Invalid, saved]);
    let moving = closed.unwrap();
    assert_eq!((moving.last_commit, moving.from), (CommitNo(1), 1));
    assert_eq!(store.last_saved(), CommitNo(2));
    assert_eq!(objects(store)[moved].bytes[..], *b"before");
    open_again(store, number(1)).unwrap();

    // If the group is not saved, nothing is closed. The next commit gets the same number.
    stores.disks[0].plan(Fault::Fail(1));
    let store = stores.at_mut(0);
    let (told, closed) = group(store, 2);
    let missing = Told::NotSaved;
    assert_eq!(told, [missing, Told::Invalid, Told::Invalid, missing]);
    assert!(matches!(closed, Err(Error::NotSaved(_))));
    assert!(can_change(store, moved));
    // The number was not used either.
    let moving = close(store, number(2), &[Partition(1000)]).unwrap();
    assert_eq!(moving.last_commit, CommitNo(2));

    // Opening works in any case.
    let disk = &stores.disks[0];
    disk.plan(Fault::Fail(1));
    let store = stores.open[0].as_mut().unwrap();
    let (opening, mut opened) = Waiting::reopening(number(2));
    let (after, mut caller) = send(set(moved, b"after"), None);
    store.save(vec![opening, after]);
    assert!(opened.try_recv().unwrap().is_ok());
    assert_eq!(caller.told(), Some(Told::NotSaved));
    assert!(can_change(store, moved));

    // A store that has stopped closes nothing.
    disk.plan(Fault::Fail(2));
    assert!(matches!(
        commit(store, &[set(other, b"1")]),
        Err(Error::ResultUnknown(_))
    ));
    let closed = close(store, number(3), &[Partition(1000)]);
    assert!(matches!(closed, Err(Error::Unavailable)));
}

/// A commit that has parts in other stores can be undecided when partitions are closed. Closing waits
/// for it, because it may change them. If it comes later, it is given up in all stores.
#[test]
fn closing_waits_for_joint_commits() {
    let mut stores = Stores::new(2, 1, SMALL);
    let mut story = Story::default();
    fill(&mut stores, &mut story, 3);
    move_all(&mut stores, 1, 0, 1, &PARTITIONS[4..]);
    let keys = [&KEYS[1][0], &KEYS[5][0]];
    let joint = |count: u64| {
        let (reply, result) = oneshot::channel();
        let head = JointHead {
            number: JointNo { opening: 0, count },
            stores: [1, 2].into(),
        };
        let nobody: staticdb_joint::Wake = Arc::new(|| {});
        let tickets = Ticket::joint(head, vec![nobody; 2], reply, None).into_iter();
        let parts = tickets
            .zip(keys)
            .map(|(ticket, key)| waiting(set(key, b"joint"), ticket));
        let parts: [Waiting; 2] = parts.collect::<Vec<_>>().try_into().ok().unwrap();
        (parts, Caller::Plain(result))
    };
    let ([part, other], mut caller) = joint(1);
    // The other part is not saved yet, so this one is undecided.
    let last = stores.at(0).last_saved();
    let old = stores.at_mut(0);
    old.save(vec![part]);
    let (closing, mut closed) = Waiting::closing(number(2), [Partition(1000)], 1);
    old.save(vec![closing]);
    assert!(closed.try_recv().is_err());
    stores.at_mut(1).save(vec![other]);
    stores.at_mut(0).settle();
    stores.at_mut(1).settle();
    assert_eq!(caller.told(), Some(Told::Saved(None)));
    let moving = closed.try_recv().unwrap().unwrap();
    assert_eq!(moving.last_commit, CommitNo(last.0 + 1));
    for (at, key) in keys.into_iter().enumerate() {
        let found = &versioned_objects(stores.at(at))[key];
        assert_eq!(found.0.bytes[..], *b"joint");
        story.sure.insert(key.clone(), found.clone());
    }

    // Now they are closed. Neither store keeps its part of the next one.
    let ([part, other], mut caller) = joint(2);
    stores.at_mut(1).save(vec![other]);
    stores.at_mut(0).save(vec![part]);
    stores.at_mut(1).settle();
    assert_eq!(caller.told(), Some(Told::Invalid));
    check(&stores, &story.sure);
    // The copy has what the joint commit saved.
    let (old, new) = (stores.at(0).shared(), stores.at(1).shared());
    let copy = Transfer::new(old, new)
        .unwrap()
        .copy_closed(&moving)
        .unwrap();
    save_copy(stores.at_mut(1), copy).unwrap();
    give(stores.at_mut(0), &moving, 2).unwrap();
    own(stores.at_mut(1), number(2)).unwrap();
    release(stores.at_mut(0), number(2)).unwrap();
    check_all(&stores, &story.sure);
    stores.restart(|disk| disk.after_power_cut(1));
    stores.open_all().unwrap();
    check_all(&stores, &story.sure);
}

/// Notes can wait behind a joint commit that is not decided yet. They are certain already, so the
/// next ones go by them. Nobody gets an answer before it is their turn.
#[test]
fn notes_that_wait_count_for_the_next_ones() {
    for is_saved in [false, true] {
        let mut stores = Stores::new(2, 1, SMALL);
        let mut story = Story::default();
        fill(&mut stores, &mut story, 3);
        move_all(&mut stores, 1, 0, 1, &PARTITIONS[4..]);
        let mut trip = Trip::new(number(5), 0, 1, &[MOVED[0]]);
        while !matches!(trip.state, State::Complete(_)) {
            trip.go_on(&mut stores).unwrap();
        }
        let State::Complete(moving) = &trip.state else {
            unreachable!("it was just there");
        };
        let moved = &KEYS[1][0];
        // The part of each store comes before everything else there. A third store has not saved
        // its part, so nobody knows whether the commit counts.
        let (reply, result) = oneshot::channel();
        let head = JointHead {
            number: JointNo {
                opening: 0,
                count: 1,
            },
            stores: [1, 2, 3].into(),
        };
        let nobody: staticdb_joint::Wake = Arc::new(|| {});
        let mut tickets = Ticket::joint(head, vec![nobody; 3], reply, None);
        let third = tickets.pop().unwrap();
        let mut joint = Caller::Plain(result);
        let keys = [&KEYS[2][0], &KEYS[5][0]];
        for ((at, ticket), key) in (0..).zip(tickets).zip(keys) {
            stores
                .at_mut(at)
                .save(vec![waiting(set(key, b"joint"), ticket)]);
        }
        let leaving = Leaving {
            number: moving.number,
            to: 2,
            ranges: moving.ranges.clone(),
        };
        let notes = [
            (0, Note::Given(leaving.clone())),
            (1, Note::Owns(moving.number, moving.last_commit)),
            (0, Note::Released(moving.number)),
        ];
        let mut callers = Vec::new();
        for (at, note) in notes {
            let store = stores.at_mut(at);
            for is_wrong in [false, true] {
                // The second time, it is not possible any more.
                let changes = Changes::handing_over(Handover::Note(note.clone())).unwrap();
                let (waiting, mut caller) = send(changes, None);
                store.save(vec![waiting]);
                assert_eq!(caller.told(), is_wrong.then_some(Told::Invalid), "{note:?}");
                if !is_wrong {
                    callers.push(caller);
                }
            }
        }
        // Commits to the partition go by the notes too.
        let (late, mut refused) = send(set(moved, b"late"), None);
        stores.at_mut(0).save(vec![late]);
        assert_eq!(refused.told(), Some(Told::Invalid));
        let (new, caller) = send(set(moved, b"new"), None);
        stores.at_mut(1).save(vec![new]);
        callers.push(caller);
        assert!(callers.iter_mut().all(|caller| caller.told().is_none()));
        assert!(stores.at(1).last_saved() > moving.last_commit);
        let last = stores.at(1).last_saved();

        let Ticket::Part(third) = third else {
            unreachable!("all of them are parts");
        };
        if is_saved {
            third.saved();
            // The other two show it when the last one is ready. This one has nothing to show.
            drop(third);
        } else {
            third.failed(Error::StoreFull(3));
        }
        for at in [0, 1, 0, 1] {
            stores.at_mut(at).settle();
        }
        let expected = if is_saved {
            Told::Saved(None)
        } else {
            Told::Full
        };
        assert_eq!(joint.told(), Some(expected));
        for caller in &mut callers {
            assert_eq!(caller.told(), Some(Told::Saved(None)));
        }
        let saved = [(0, keys[0]), (1, keys[1])];
        for (at, key) in saved.into_iter().filter(|_| is_saved) {
            let found = versioned_objects(stores.at(at))[key].clone();
            assert_eq!(found.0.bytes[..], *b"joint");
            story.sure.insert(key.clone(), found);
        }
        story.sure = versions_after(&story.sure, &[set(moved, b"new")], last);
        check_all(&stores, &story.sure);
    }
}

/// Numbers in the WAL can only be left out where a store takes over partitions, and then it is
/// certain how many. Everything else is damage.
#[test]
fn a_gap_in_the_numbers_is_damage() {
    let mut stores = Stores::new(2, 1, LARGE);
    let mut story = Story::default();
    fill(&mut stores, &mut story, 1);
    let mut trip = Trip::new(number(5), 0, 1, &MOVED);
    while !matches!(trip.state, State::Given) {
        trip.go_on(&mut stores).unwrap();
    }
    let new = stores.at(1);
    let last = new.last_saved();
    let copied = new.territory().copy(number(5)).unwrap().last_commit;
    assert!(copied.0 > last.0 + 10);
    let owns = |last| Changes::handing_over(Handover::Note(Note::Owns(number(5), last))).unwrap();
    let next = |last: CommitNo| CommitNo(last.0 + 1);
    let plain = Changes::new();
    for (number, changes, is_good) in [
        (next(last), &plain, true),
        (next(next(last)), &plain, false),
        (last, &plain, false),
        (next(copied), &plain, false),
        (next(copied), &owns(copied), true),
        (next(next(copied)), &owns(copied), false),
        (copied, &owns(copied), false),
        (next(last), &owns(copied), false),
        // The numbers fit, but not to the copy.
        (next(next(copied)), &owns(next(copied)), false),
        (next(last), &owns(last), false),
    ] {
        let disk = stores.disks[1].after_kill();
        let start = wal::WalStart::FIRST;
        let opened = wal::Wal::open(Arc::new(disk.clone()), 2, start, |_| Ok(()));
        opened
            .unwrap()
            .0
            .save(None, [(number, None, changes)])
            .unwrap();
        let mut again = Stores::on(vec![stores.disks[0].after_kill(), disk], LARGE);
        let result = again.open_one(1);
        if is_good {
            result.unwrap();
            assert_eq!(again.at(1).last_saved(), number);
        } else {
            assert!(
                matches!(result, Err(Error::Damaged { .. })),
                "{number:?} {changes:?}"
            );
        }
    }
}

/// Partitions without a single object move like all others. Nobody gets a number twice for an
/// object that was in them once.
#[test]
fn empty_partitions_can_move() {
    for kind in 0..4 {
        let (mut stores, mut story) = two_stores(SMALL);
        let key = &keys_in(&[Partition(1000)])[0];
        for key in keys_in(&[Partition(1000)]) {
            put(&mut stores, &mut story, &key, Some(b"1"));
            put(&mut stores, &mut story, &key, None);
        }
        let highest = story.highest[key];
        let many: Vec<_> = (0..600).map(|at| Partition(at * 100 + 50)).collect();
        let empty = [&many[..], &[Partition(1000)]].concat();
        let mut trip = Trip::new(number(5), 0, 1, &empty);
        while !trip.has_ended() {
            trip.go_on(&mut stores).unwrap();
            work_between(&mut stores, kind).unwrap();
            if let State::Complete(_) = trip.state {
                let copies = lock(&stores.at(1).shared().copies);
                let copy = &copies[&number(5)];
                assert!(copy.table.is_none() && copy.large.is_empty());
            }
        }
        check_all(&stores, &story.sure);
        assert!(put(&mut stores, &mut story, key, Some(b"new")) > highest.0);
        assert_eq!(owner(&stores, Partition(1000)), Some(1));
        stores.restart(|disk| disk.after_power_cut(1));
        stores.open_all().unwrap();
        check_all(&stores, &story.sure);
        assert_eq!(owner(&stores, many[599]), Some(1));
    }
}

/// Leaves only this many free slots, until what it gives is dropped. The file cannot grow.
fn take_room(store: &Store, left: usize) -> Vec<Writing> {
    let pages = &store.shared().pages;
    pages.set_limit(0);
    let mut others = Vec::new();
    loop {
        let mut other = pages.start();
        if pages.reserve(&mut other, Room::For(1)).is_err() {
            break;
        }
        others.push(other);
    }
    // The file has a few free slots in any case.
    assert!(others.len() >= left);
    others.truncate(others.len() - left);
    others
}

/// If there is too little room for the copy, nothing is left of it, and the move is given up.
#[test]
fn a_copy_that_does_not_fit_leaves_nothing_behind() {
    let mut failed = [0; 3];
    for room in 0..12 {
        let (mut stores, mut story) = two_stores(SMALL);
        // Whatever is new after the large values were copied needs room as well.
        let mut trip = Trip::new(number(5), 0, 1, &MOVED);
        let others = take_room(stores.at(1), room);
        let mut result = Ok(());
        while result.is_ok() && !trip.has_ended() {
            if matches!(trip.state, State::Prepared(_)) {
                put(
                    &mut stores,
                    &mut story,
                    &keys_in(&MOVED)[1],
                    Some(&[1; BIG]),
                );
            }
            let state = std::mem::discriminant(&trip.state);
            result = trip.go_on(&mut stores);
            if result.is_err() {
                let is_first = state == std::mem::discriminant(&State::New);
                failed[usize::from(!is_first)] += 1;
            }
        }
        let is_moved = result.is_ok();
        if let Err(error) = result {
            assert!(matches!(error, Error::StoreFull(2)), "{error:?}");
        }
        failed[2] += usize::from(is_moved);
        trip.finish(&mut stores).unwrap();
        assert!(!stores.at(1).is_stopped());
        drop(others);
        check_all(&stores, &story.sure);
        assert_eq!(owner(&stores, MOVED[0]), Some(usize::from(is_moved)));
        stores.at(1).shared().pages.set_limit(u64::MAX);
        if !is_moved {
            move_all(&mut stores, 6, 0, 1, &MOVED);
        }
        for key in keys_in(&MOVED) {
            put(&mut stores, &mut story, &key, Some(b"there is room again"));
        }
        check_all(&stores, &story.sure);
    }
    println!("large values did not fit, the rest did not, all did: {failed:?}");
    assert!(failed.iter().all(|count| *count > 0));
}

/// A store can be so full that not even its memory can be saved, because of a copy that nobody
/// needs. It can still note that the copy is gone, and then there is room.
#[test]
fn a_full_store_can_drop_a_copy() {
    let (mut stores, mut story) = two_stores(SMALL);
    let mut trip = Trip::new(number(5), 0, 1, &MOVED);
    while !matches!(trip.state, State::Complete(_)) {
        trip.go_on(&mut stores).unwrap();
    }
    let others = take_room(stores.at(1), 0);
    let key = &keys_in(&[Partition(0)])[0];
    let is_full = (0..100).any(|_| story.put(&mut stores, key, Some(&[1; 700])).is_err());
    assert!(is_full && stores.at(1).must_wait() && !stores.at(1).is_stopped());
    let before = stores.at(1).last_saved();
    trip.state = State::GivingUp;
    trip.go_on(&mut stores).unwrap();
    assert!(matches!(trip.state, State::GivenUp));
    assert_eq!(stores.at(1).last_saved(), CommitNo(before.0 + 1));
    // Now the memory table can be saved.
    put(&mut stores, &mut story, key, Some(b"there is room again"));
    check(&stores, &story.sure);
    drop(others);
    check_room(&stores, &[]);
    stores.restart(|disk| disk.after_power_cut(1));
    stores.open_all().unwrap();
    assert_eq!(stores.go_on().unwrap(), []);
    check_all(&stores, &story.sure);
}

/// A copy that does not have what the old store has now, or is somewhere else, is noticed.
#[test]
fn a_wrong_copy_is_refused() {
    let mut stores = Stores::new(3, 1, SMALL);
    let mut story = Story::default();
    fill(&mut stores, &mut story, 1);
    let transfer = |stores: &Stores, from: usize, to: usize| {
        Transfer::new(stores.at(from).shared(), stores.at(to).shared()).unwrap()
    };
    let moving = close(stores.at_mut(0), number(1), &MOVED).unwrap();
    // Another store did not close them, and a third one has the copy.
    let result = transfer(&stores, 1, 2).copy_closed(&moving);
    assert!(matches!(result, Err(Error::Invalid(_))));
    let copy = transfer(&stores, 0, 2).copy_closed(&moving).unwrap();
    assert!(copy.table.is_some() && !copy.large.is_empty());
    let result = save_copy(stores.at_mut(1), copy);
    assert!(matches!(result, Err(Error::Invalid(_))));
    // They were changed in between.
    open_again(stores.at_mut(0), number(1)).unwrap();
    let old = transfer(&stores, 0, 1);
    put(&mut stores, &mut story, &keys_in(&MOVED)[0], Some(b"new"));
    let result = old.copy_closed(&moving);
    assert!(matches!(result, Err(Error::Invalid(_))));
    let copy = transfer(&stores, 0, 1).copy_closed(&moving);
    assert!(copy.is_err());
    // The same number does not close them again, so an old copy never fits to a new try.
    let result = close(stores.at_mut(0), number(1), &MOVED);
    assert!(matches!(result, Err(Error::Invalid(_))));
    check_all(&stores, &story.sure);
    assert_eq!(stores.at(1).territory().copies, []);
}

/// Several moves of one store can be on their way at once, and their notes can be in one group.
#[test]
fn moves_do_not_disturb_each_other() {
    for is_saved in [false, true] {
        let mut stores = Stores::new(3, 1, SMALL);
        let mut story = Story::default();
        fill(&mut stores, &mut story, 2);
        let mut trips = [
            Trip::new(number(1), 0, 1, &PARTITIONS[..2]),
            Trip::new(number(2), 0, 2, &PARTITIONS[2..4]),
            Trip::new(number(3), 0, 1, &PARTITIONS[5..7]),
        ];
        // They overtake each other.
        for at in [
            0, 1, 0, 1, 2, 1, 2, 2, 0, 1, 1, 2, 2, 0, 2, 1, 0, 0, 0, 1, 2,
        ] {
            trips[at].go_on(&mut stores).unwrap();
            check(&stores, &story.sure);
            check_room(&stores, &trips);
            if is_saved {
                work_between(&mut stores, 2).unwrap();
            }
        }
        assert!(
            trips
                .iter()
                .all(|trip| matches!(trip.state, State::Released))
        );
        check_all(&stores, &story.sure);
        let owners = PARTITIONS.map(|partition| owner(&stores, partition).unwrap());
        assert_eq!(owners, [1, 1, 2, 2, 0, 1, 1, 0]);

        // Two copies come and are owned in the same group. The numbers go on above the higher one.
        let old = stores.at_mut(0);
        let moving = close(old, number(7), &[Partition(577)]).unwrap();
        let other = close(old, number(8), &[Partition(9)]).unwrap();
        let last = CommitNo(old.last_saved().0 + 1000);
        let other = Moving {
            last_commit: last,
            ..other
        };
        let new = stores.at_mut(2);
        let before = new.last_saved();
        let owns = |moving: &Moving| Handover::Note(Note::Owns(moving.number, moving.last_commit));
        let notes = [
            Handover::Copied(Arc::new(empty_copy(moving.clone()))),
            Handover::Copied(Arc::new(empty_copy(other.clone()))),
            owns(&other),
            owns(&moving),
        ];
        let notes = notes.map(|note| Changes::handing_over(note).unwrap());
        new.commit(&notes).unwrap();
        assert!(before < last);
        assert_eq!(new.last_saved(), CommitNo(last.0 + 2));
        let own = new.territory().own.clone();
        assert!(own.covers(Partition(9).range()) && own.covers(Partition(577).range()));
        stores.restart(FakeDisk::after_kill);
        stores.open_all().unwrap();
        assert_eq!(stores.at(2).last_saved(), CommitNo(last.0 + 2));
        assert_eq!(stores.at(2).territory().own, own);
    }
}

/// How much moves at once always ends where a partition does. A partition that is larger than a step
/// moves alone, and with all that it has.
#[test]
fn a_step_ends_where_a_partition_does() {
    let mut stores = Stores::new(2, 1, SMALL);
    for (at, partition) in PARTITIONS.into_iter().enumerate() {
        let mut changes = Changes::new();
        for key in keys_in(&[partition]) {
            // The second half has large values.
            let size = if at < 4 { 100 } else { BIG };
            changes.set(key, vec![1; size], DataType::Block).unwrap();
        }
        let store = stores.at_mut(0);
        prepare(store, &mut changes).unwrap();
        store.commit(&[changes]).unwrap();
        save_memory(store).unwrap();
    }
    let (old, new) = (stores.at(0).shared(), stores.at(1).shared());
    let from = |first: u16| HashRange {
        first: Partition(first).range().first,
        last: KeyHash(u64::MAX),
    };
    let prepare = |first: u16, small: u64, large: u64| {
        let mut transfer = Transfer::new(old, new).unwrap();
        let (range, bytes) = transfer.prepare(from(first), small, large).unwrap();
        let partitions = range.partitions().expect("whole partitions");
        assert_eq!(*partitions.start(), first);
        (*partitions.end(), bytes)
    };
    let big = 4 * BIG as u64;
    // Each partition ends right before the next one that has something.
    for most in [0, 1, 400] {
        let mut first = 0;
        for next in [1000, 1001, 1002, 30_000, 40_000, 40_001, 65_535]
            .map(Some)
            .into_iter()
            .chain([None])
        {
            let is_small = first < 30_000;
            let (last, bytes) = match is_small {
                true => prepare(first, most, u64::MAX),
                false => prepare(first, u64::MAX, most),
            };
            assert_eq!(last, next.map_or(u16::MAX, |next: u16| next - 1));
            let expected = if is_small { 400..500 } else { big..big + 500 };
            assert!(expected.contains(&bytes), "{bytes}");
            let Some(next) = next else { break };
            first = next;
        }
    }
    // With more room, more of them go together.
    assert_eq!(prepare(0, 500, u64::MAX).0, 1000);
    assert_eq!(prepare(1000, 1000, u64::MAX).0, 29_999);
    assert_eq!(prepare(1000, 10_000, big + 1).0, 40_000);
    let (last, bytes) = prepare(0, u64::MAX, u64::MAX);
    assert_eq!(last, u16::MAX);
    assert!((4 * big..5 * big).contains(&bytes));
    check_slots(stores.at(1));
}
