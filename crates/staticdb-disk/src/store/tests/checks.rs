//! Commits that are only saved if the objects that they are based on are still the same. Every step
//! is done by hand, so nothing here depends on luck.

use super::*;
use crate::store::checks::{Newest, Verified};
use staticdb_joint::Wake;
use tokio::sync::oneshot;

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;

/// What the caller of a commit was told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Told {
    /// With the version, if it had checks.
    Saved(Option<Version>),
    Changed,
    LookAgain,
    NotSaved,
    Unknown,
    Unavailable,
    Full,
    Invalid,
}

impl Told {
    pub(super) fn failed(error: Error) -> Self {
        match error {
            Error::Changed => Self::Changed,
            Error::NotSaved(_) => Self::NotSaved,
            Error::ResultUnknown(_) => Self::Unknown,
            Error::Unavailable => Self::Unavailable,
            Error::StoreFull(_) => Self::Full,
            Error::Invalid(_) => Self::Invalid,
            error => panic!("{error}"),
        }
    }
}

/// Somebody who waits for a commit.
pub(super) enum Caller {
    Plain(oneshot::Receiver<Result<(), Error>>),
    Checked(oneshot::Receiver<Result<Tried, Error>>),
}

impl Caller {
    /// Gives `None` if there is no answer yet.
    pub(super) fn told(&mut self) -> Option<Told> {
        let result = match self {
            Self::Plain(result) => result.try_recv().ok()?.map(|()| Told::Saved(None)),
            Self::Checked(result) => result.try_recv().ok()?.map(|tried| match tried {
                Tried::Saved(version) => Told::Saved(Some(version)),
                Tried::LookAgain(_) => Told::LookAgain,
            }),
        };
        Some(result.unwrap_or_else(Told::failed))
    }
}

/// A commit for the writer. With a lookup, it is only saved if the checks hold.
pub(super) fn send(changes: Changes, looked: Option<Looked>) -> (Waiting, Caller) {
    match looked {
        None => {
            let (reply, result) = oneshot::channel();
            let ticket = Ticket::Own(reply);
            (waiting(changes, ticket), Caller::Plain(result))
        }
        Some(looked) => {
            let (reply, result) = oneshot::channel();
            let ticket = Ticket::Checked(Box::new(Attempt { looked, reply }));
            (waiting(changes, ticket), Caller::Checked(result))
        }
    }
}

/// Saves these together, and gives what everybody was told.
fn save(store: &mut Store, group: Vec<(Waiting, Caller)>) -> Vec<Option<Told>> {
    let (group, mut callers): (Vec<_>, Vec<_>) = group.into_iter().unzip();
    store.save(group);
    callers.iter_mut().map(Caller::told).collect()
}

/// Looks up what the keys of these checks have now.
pub(super) fn look_up<K: AsRef<[u8]>>(store: &Store, checks: &[(K, Option<Version>)]) -> Looked {
    let mut all = Checks::new();
    for (key, version) in checks {
        all.add(key, *version).unwrap();
    }
    match store.shared().look_up(&Arc::new(all)).unwrap() {
        LookUp::Known(looked) => looked,
        LookUp::OnDisk(unfinished) => {
            let mut file = store.shared().open_file().unwrap();
            let looked = store.shared().finish_look_up(unfinished, &mut file);
            looked.unwrap()
        }
    }
}

/// Saves this commit alone if these checks hold.
fn save_if(store: &mut Store, mut changes: Changes, checks: &[(&str, Option<Version>)]) -> Told {
    prepare(store, &mut changes).unwrap();
    let looked = look_up(store, checks);
    let has_changed = looked.has_changed();
    let told = save(store, vec![send(changes, Some(looked))])[0].expect("it is answered");
    // Nothing came in between, so the lookup knew it already.
    assert_eq!(has_changed, told == Told::Changed);
    told
}

const fn version(commit: u64) -> Option<Version> {
    Some(Version(CommitNo(commit)))
}

fn delete(key: impl AsRef<[u8]>) -> Changes {
    let mut changes = Changes::new();
    changes.delete(key).unwrap();
    changes
}

fn version_of(store: &Store, key: &str) -> Option<Version> {
    let mut file = store.shared().open_file().unwrap();
    read_key(store, key.as_bytes(), &mut file).map(|(_, version)| version)
}

/// The right versions pass and all others fail, wherever the objects are. If one of several checks
/// fails, nothing is saved, and nothing is even written.
#[test]
fn a_commit_needs_the_current_versions() {
    let some = |number| version(number);
    let all = [
        ("a", some(5)),
        ("big", some(2)),
        ("gone", None),
        ("never", None),
    ];
    let mut cases = vec![
        (vec![], true),
        (vec![("a", some(5))], true),
        // It was that one once.
        (vec![("a", some(1))], false),
        (vec![("a", some(6))], false),
        (vec![("a", None)], false),
        (vec![("big", some(2))], true),
        (vec![("big", some(1))], false),
        (vec![("big", None)], false),
        (vec![("gone", None)], true),
        (vec![("gone", some(3))], false),
        // The number of a delete is not a version of anything.
        (vec![("gone", some(4))], false),
        (vec![("never", None)], true),
        (vec![("never", some(0))], false),
        (vec![("a", some(5)), ("a", some(5))], true),
        (vec![("a", some(5)), ("a", some(1))], false),
        (all.to_vec(), true),
    ];
    for at in 0..all.len() {
        for wrong in [None, some(1), some(4), some(5), some(99)] {
            let mut checks = all.to_vec();
            checks[at].1 = wrong;
            cases.push((checks.clone(), checks == all));
        }
    }
    for (seed, place) in (0..3).flat_map(|seed| (0..5).map(move |place| (seed, place))) {
        let disk = FakeDisk::new(1);
        let settings = with_cache(LARGE, seed);
        let (mut store, _) = open(&disk, settings).unwrap();
        let group = [
            set("a", b"old"),
            set("big", &[1; BIG]),
            set("gone", b"1"),
            delete("gone"),
            set("a", b"new"),
        ];
        commit(&mut store, &group).unwrap();
        match place {
            0 => {}
            1 => store.save_early().unwrap(),
            _ => save_all(&mut store).unwrap(),
        }
        if place > 2 {
            merge_all(&store, true);
        }
        if place > 3 {
            store = open(&disk.after_kill(), settings).unwrap().0;
        }
        for (number, (checks, holds)) in cases.iter().enumerate() {
            let mut changes = set("target", &number.to_le_bytes());
            changes.delete("another").unwrap();
            let before = versioned_objects(&store);
            let (last, steps) = (store.last_saved(), disk.steps());
            let told = save_if(&mut store, changes.clone(), checks);
            if *holds {
                let next = CommitNo(last.0 + 1);
                assert_eq!(told, Told::Saved(Some(Version(next))), "{checks:?}");
                let after = versions_after(&before, &[changes], next);
                assert_eq!(versioned_objects(&store), after);
            } else {
                assert_eq!(told, Told::Changed, "{checks:?}");
                assert_eq!(versioned_objects(&store), before);
                assert_eq!((store.last_saved(), disk.steps()), (last, steps));
            }
        }
    }
}

/// The usual way: each save says which version it is based on, and gives the next one.
#[test]
fn a_save_gives_the_version_for_the_next_one() {
    for seed in 0..3 {
        let disk = FakeDisk::new(1);
        let (mut store, _) = open(&disk, with_cache(SMALL, seed)).unwrap();
        let mut before = None;
        let mut last = None;
        for round in 0..40_u8 {
            let changes = match round % 8 {
                7 => delete("key"),
                3 => set("key", &[round; BIG]),
                _ => set("key", &[round; 700]),
            };
            let is_deleted = round % 8 == 7;
            if store.must_wait() {
                store.shared().save_full_table().unwrap();
            }
            if round > 0 {
                let too_late = save_if(&mut store, changes.clone(), &[("key", before)]);
                assert_eq!(too_late, Told::Changed, "{round}");
            }
            let told = save_if(&mut store, changes, &[("key", last)]);
            let Told::Saved(Some(new)) = told else {
                panic!("{told:?}");
            };
            before = last;
            last = (!is_deleted).then_some(new);
            assert_eq!(version_of(&store, "key"), last);
            if round % 5 == 0 {
                merge_all(&store, false);
            }
        }
        let expected = versioned_objects(&store);
        assert_eq!(expected.len(), 0);
        let (store, _) = open(&disk.after_power_cut(seed), SMALL).unwrap();
        assert_eq!(versioned_objects(&store), expected);
    }
}

/// A hundred commits in one group are based on the same version. The first one is saved, and all
/// others are told so.
#[test]
fn one_of_a_hundred_is_saved() {
    for (old, new) in [
        (None, Some(b"new")),
        (Some(b"old"), Some(b"new")),
        (Some(b"old"), None),
    ] {
        let disk = FakeDisk::new(1);
        let (mut store, _) = open(&disk, LARGE).unwrap();
        commit(&mut store, &[set("other", b"1")]).unwrap();
        let base = old.map(|old| Version(commit(&mut store, &[set("key", old)]).unwrap()));
        let flushes = disk.flushes();
        let group = (0..100_u8).map(|number| {
            let mut changes = new.map_or_else(|| delete("key"), |new| set("key", new));
            changes.set("winner", [number], DataType::Block).unwrap();
            send(changes, Some(look_up(&store, &[("key", base)])))
        });
        let group = group.collect();
        let first = CommitNo(store.last_saved().0 + 1);
        let told = save(&mut store, group);
        assert_eq!(told[0], Some(Told::Saved(Some(Version(first)))));
        assert!(told[1..].iter().all(|told| *told == Some(Told::Changed)));
        assert_eq!((store.last_saved(), disk.flushes()), (first, flushes + 1));
        let all = versioned_objects(&store);
        assert_eq!(all[&b"winner"[..]].0.bytes[..], [0]);
        // A gap between the numbers would look like damage now.
        commit(&mut store, &[set("later", b"1")]).unwrap();
        let (store, _) = open(&disk.after_power_cut(1), LARGE).unwrap();
        assert_eq!(versioned_objects(&store).len(), all.len() + 1);
    }
}

/// Each commit in a group sees all that come before it, and those that fail in between take no
/// number. There are also some without checks, and one that is refused for another reason.
#[test]
fn a_commit_can_be_based_on_another_one_in_its_group() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, LARGE).unwrap();
    let number = commit(&mut store, &[set("key", b"0")]).unwrap();
    let start = Some(Version(number));
    let mut expected = versioned_objects(&store);
    let (mut group, mut told) = (Vec::new(), Vec::new());
    let (mut now, mut last) = (start, number);
    for round in 0..200_u8 {
        let value = [round];
        let (changes, base) = match round % 7 {
            // It is not the first one that is based on this.
            1 | 4 => (set("key", b"wrong"), Some(start)),
            2 => (delete("key"), Some(now)),
            5 => (set("plain", &value), None),
            6 if round % 2 == 0 => (set("key", &value), None),
            _ => (set("key", &value), Some(now)),
        };
        let looked = base.map(|base| look_up(&store, &[("key", base)]));
        let (mut waiting, caller) = send(changes.clone(), looked);
        if round % 50 == 49 {
            waiting.refused = Some(Error::StoreFull(1));
            told.push(Some(Told::Full));
        } else if base.is_some_and(|base| base != now) {
            told.push(Some(Told::Changed));
        } else {
            last.0 += 1;
            expected = versions_after(&expected, &[changes], last);
            now = expected.get(&b"key"[..]).map(|(_, version)| *version);
            told.push(Some(Told::Saved(base.map(|_| Version(last)))));
        }
        group.push((waiting, caller));
    }
    let count = |wanted| told.iter().filter(|told| **told == Some(wanted)).count();
    assert!(count(Told::Changed) > 40 && count(Told::Full) == 4);
    assert_eq!(save(&mut store, group), told);
    assert_eq!(store.last_saved(), last);
    assert_eq!(versioned_objects(&store), expected);
    let (store, recovery) = open(&disk.after_power_cut(1), LARGE).unwrap();
    assert_eq!(recovery.commits, last.0);
    assert_eq!(versioned_objects(&store), expected);
}

/// What was looked up can be out of date when it is the commit's turn. It is looked up, and has its
/// turn, at every possible moment while other commits are made, saved as tables and merged. If the
/// lookup needs the disk, that part of it is done at once or as late as possible.
#[test]
fn a_lookup_can_be_out_of_date() {
    let mut outcomes = [0; 4];
    for old in [None, Some(&b"old"[..]), Some(&[1; BIG])] {
        for new in [
            set("key", b"new"),
            set("key", &[2; BIG]),
            delete("key"),
            set("other", b"new"),
        ] {
            let disk = FakeDisk::new(1);
            let (mut store, _) = open(&disk, SMALL).unwrap();
            let first = old.map_or_else(|| delete("key"), |old| set("key", old));
            commit(&mut store, &[first, set("start", b"1")]).unwrap();
            save_all(&mut store).unwrap();
            for (seed, is_late) in (0..3).flat_map(|seed| [(seed, false), (seed, true)]) {
                for (start, end) in
                    (0..=6).flat_map(|start| (start..=6).map(move |end| (start, end)))
                {
                    let disk = disk.after_kill();
                    let (store, _) = open(&disk, with_cache(SMALL, seed)).unwrap();
                    check_lookup(store, &new, [start, end], is_late, &mut outcomes);
                }
            }
        }
    }
    println!("saved, changed, unknown, finished late: {outcomes:?}");
    assert!(outcomes.iter().all(|count| *count > 100));
}

fn check_lookup(
    mut store: Store,
    new: &Changes,
    [start, end]: [usize; 2],
    is_late: bool,
    outcomes: &mut [usize; 4],
) {
    let shared = Arc::clone(store.shared());
    let mut file = shared.open_file().unwrap();
    let has_key = new.keys().any(|key| key == b"key");
    let mut last_change = CommitNo(0);
    let mut started = None;
    for step in 0..=end {
        let before = versioned_objects(&store);
        let now = version_in(&before, b"key");
        if step == start {
            let mut checks = Checks::new();
            checks.add("key", now).unwrap();
            let mut look_up = shared.look_up(&Arc::new(checks)).unwrap();
            if !is_late && let LookUp::OnDisk(unfinished) = look_up {
                look_up = LookUp::Known(shared.finish_look_up(unfinished, &mut file).unwrap());
            }
            started = Some((look_up, now, store.last_saved()));
        }
        if step == end {
            let (look_up, base, since) = started.take().unwrap();
            let looked = match look_up {
                LookUp::Known(looked) => looked,
                LookUp::OnDisk(unfinished) => {
                    outcomes[3] += 1;
                    shared.finish_look_up(unfinished, &mut file).unwrap()
                }
            };
            // It gives what was there when it began.
            assert!(!looked.has_changed());
            let last_sorted = shared.listed_now().1.last_commit;
            let is_in_memory = has_key && last_change > last_sorted;
            let is_certain = is_in_memory || last_sorted <= since;
            let changes = set("target", &[1; BIG]);
            let mut prepared = changes.clone();
            prepare(&store, &mut prepared).unwrap();
            let told = save(&mut store, vec![send(prepared, Some(looked))])[0];
            if !is_certain {
                assert_eq!(told, Some(Told::LookAgain), "{start} to {end}");
                outcomes[2] += 1;
                assert_eq!(versioned_objects(&store), before);
                // The second time, it is certain.
                let again = save_if(&mut store, changes, &[("key", base)]);
                assert_eq!(again == Told::Changed, now != base);
            } else if now == base {
                let next = store.last_saved();
                assert_eq!(told, Some(Told::Saved(Some(Version(next)))));
                let after = versions_after(&before, &[changes], next);
                assert_eq!(versioned_objects(&store), after);
                outcomes[0] += 1;
            } else {
                assert_eq!(told, Some(Told::Changed), "{start} to {end}");
                assert_eq!(versioned_objects(&store), before);
                outcomes[1] += 1;
            }
        }
        match step {
            0 | 4 => last_change = commit(&mut store, std::slice::from_ref(new)).unwrap(),
            1 => store.save_early().unwrap(),
            2 => shared.save_full_table().unwrap(),
            3 => merge_all(&store, true),
            5 => save_all(&mut store).unwrap(),
            _ => {}
        }
    }
    check_slots(&store);
}

/// A memory table can be gone from one moment to the next while the writer looks for newer changes.
/// Then it has to know that it may have missed some.
#[test]
fn a_table_is_saved_while_the_writer_looks() {
    let disk = FakeDisk::new(1);
    // Every commit starts a new memory table.
    let settings = Settings {
        memory_table: 1,
        ..SMALL
    };
    let (mut store, _) = open(&disk, settings).unwrap();
    let shared = Arc::clone(store.shared());
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _end = SetOnDrop(&done);
        scope.spawn(|| save_tables_until(&done, &shared));
        scope.spawn(|| merge_tables_until(&done, &shared));
        let commit = |store: &mut Store, key: &str| {
            while store.must_wait() {
                std::thread::yield_now();
            }
            Version(store.commit(&[set(key, b"1")]).unwrap())
        };
        let mut base = None;
        for _ in 0..2000 {
            let looked = look_up(&store, &[("key", base)]);
            base = Some(commit(&mut store, "key"));
            // The table with that change is full now, and can be saved at any moment.
            commit(&mut store, "other");
            let (waiting, _) = send(set("x", b"1"), Some(looked));
            let group = [waiting];
            let Ticket::Checked(attempt) = &group[0].ticket else {
                panic!("it has checks");
            };
            loop {
                let newest = Newest::before(&store, &group).unwrap();
                match newest.verify(&attempt.looked, &shared.hasher) {
                    Verified::Yes => panic!("the key has changed"),
                    Verified::No => {}
                    Verified::Unknown => break,
                }
            }
        }
    });
}

/// The changes come back as they were, so that the caller can try again.
#[test]
fn a_commit_comes_back_if_nobody_can_tell() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL).unwrap();
    let looked = look_up(&store, &[("a", None), ("b", version(2))]);
    let sure = look_up(&store, &[("a", None), ("b", version(7)), ("a", None)]);
    commit(&mut store, &[set("b", b"1")]).unwrap();
    save_all(&mut store).unwrap();
    commit(&mut store, &[set("b", b"2")]).unwrap();
    let mut changes = set("c", &[3; 100]);
    changes.delete("d").unwrap();
    let (last, steps) = (store.last_saved(), disk.steps());
    // Nobody knows about the first key, but one check certainly fails.
    let told = save(&mut store, vec![send(changes.clone(), Some(sure))]);
    assert_eq!(told, [Some(Told::Changed)]);
    // Here, the second one holds, because the newest change is in memory.
    let (reply, mut result) = oneshot::channel();
    let ticket = Ticket::Checked(Box::new(Attempt { looked, reply }));
    store.save(vec![waiting(changes.clone(), ticket)]);
    let Ok(Ok(Tried::LookAgain(back))) = result.try_recv() else {
        panic!("only the disk can tell");
    };
    let all = |changes: &Changes| {
        let all = changes
            .iter()
            .map(|(key, change)| (Key::from(key), change.stored()));
        all.collect::<Vec<_>>()
    };
    assert_eq!((all(&back), back.size()), (all(&changes), changes.size()));
    assert_eq!((store.last_saved(), disk.steps()), (last, steps));
}

/// Fails at every step of saving a group. Then nobody in it is told that something has changed,
/// because nothing has. If nobody knows whether the group is saved, those that failed their checks
/// still know that they are not.
#[test]
fn a_group_fails_as_a_whole() {
    let [mut not_saved, mut unknown, mut saved] = [0; 3];
    for step in 1..20 {
        let disk = FakeDisk::new(step);
        let (mut store, _) = open(&disk, SMALL).unwrap();
        // The memory table is full, so the group starts a new one and a new WAL file.
        commit(&mut store, &[set("key", &[1; 6000]), set("other", b"1")]).unwrap();
        let before = versioned_objects(&store);
        let group = |store: &Store| {
            let with = |changes, key, base| {
                let looked = look_up(store, &[(key, version(base))]);
                send(changes, Some(looked))
            };
            vec![
                with(set("key", b"new"), "key", 1),
                with(set("key", b"newer"), "key", 3),
                // The first one is in the way of this one, and this one never could be saved.
                with(set("key", b"wrong"), "key", 1),
                with(set("key", b"wrong"), "other", 1),
                send(set("plain", b"1"), None),
            ]
        };
        let mut after = before.clone();
        for (number, changes) in [
            (3, ["key", "new"]),
            (4, ["key", "newer"]),
            (5, ["plain", "1"]),
        ] {
            let changes = [set(changes[0], changes[1].as_bytes())];
            after = versions_after(&after, &changes, CommitNo(number));
        }
        let good = [
            Told::Saved(version(3)),
            Told::Saved(version(4)),
            Told::Changed,
            Told::Changed,
            Told::Saved(None),
        ];
        disk.plan(Fault::Fail(step));
        let commits = group(&store);
        let told = save(&mut store, commits);
        let told: Vec<_> = told.into_iter().map(Option::unwrap).collect();
        let found = |disk: &FakeDisk, seed| {
            let (store, _) = open(&disk.after_power_cut(seed), SMALL).unwrap();
            versioned_objects(&store)
        };
        match told[0] {
            Told::NotSaved => {
                assert_eq!(told, [Told::NotSaved; 5], "step {step}");
                assert_eq!(versioned_objects(&store), before);
                assert!((0..10).all(|seed| found(&disk, seed) == before));
                if !store.is_stopped() {
                    // All of them can be tried again.
                    let commits = group(&store);
                    assert_eq!(save(&mut store, commits), good.map(Some));
                    assert_eq!(versioned_objects(&store), after);
                    assert_eq!(found(&disk, step), after);
                }
                not_saved += 1;
            }
            Told::Unknown => {
                let [unknown_one, certain] = [Told::Unknown, Told::Unavailable];
                let expected = [unknown_one, unknown_one, certain, certain, unknown_one];
                assert_eq!(told, expected, "step {step}");
                assert_eq!(versioned_objects(&store), before);
                assert!(store.is_stopped());
                let commits = group(&store);
                assert_eq!(save(&mut store, commits), [Some(certain); 5]);
                let found: Vec<_> = (0..10).map(|seed| found(&disk, seed)).collect();
                assert!(
                    found
                        .iter()
                        .all(|found| *found == before || *found == after)
                );
                unknown += 1;
            }
            _ => {
                assert!(disk.steps() < step);
                assert_eq!(told, good);
                assert_eq!(versioned_objects(&store), after);
                saved += 1;
            }
        }
    }
    assert!(
        not_saved > 2 && unknown > 0 && saved > 0,
        "{not_saved} {unknown} {saved}"
    );
}

/// The parts of a joint commit of two stores, and whoever waits for it.
fn joint(count: u64, changes: [Changes; 2]) -> ([Waiting; 2], Caller) {
    let head = JointHead {
        number: JointNo { opening: 0, count },
        stores: [1, 2].into(),
    };
    let wake = [(); 2].map(|()| Arc::new(|| {}) as Wake);
    let (reply, result) = oneshot::channel();
    let tickets = Ticket::joint(head, wake.into(), reply, None);
    let mut parts = changes.into_iter().zip(tickets);
    let mut next = || {
        let (changes, ticket) = parts.next().unwrap();
        waiting(changes, ticket)
    };
    ([next(), next()], Caller::Plain(result))
}

/// Two stores. The first one has three objects, which the first three commits have saved.
fn two_stores() -> [(FakeDisk, Store); 2] {
    let mut stores = [1, 2].map(|seed| {
        let disk = FakeDisk::new(seed);
        let (store, _) = open(&disk, LARGE).unwrap();
        (disk, store)
    });
    let group = ["key", "free", "last"].map(|key| set(key, b"old"));
    commit(&mut stores[0].1, &group).unwrap();
    stores
}

/// Somebody else's part of a joint commit is missing, so nobody knows yet whether it counts. Then
/// a check of a key that it changes fails, whatever it asks for. Nobody gets an answer before it is
/// decided, because they would only read the old version again.
#[test]
fn a_joint_commit_that_is_not_decided_yet() {
    for (counts, is_delete, is_one_group) in
        (0..8).map(|case| (case & 1 == 0, case & 2 == 0, case & 4 == 0))
    {
        let [(disk, mut here), (_, mut there)] = two_stores();
        let new = if is_delete {
            delete("key")
        } else {
            set("key", b"new")
        };
        let ([part, mut other], mut all) = joint(1, [new.clone(), set("far", b"1")]);
        let mut callers = Vec::new();
        let mut next = |changes, key, base| {
            let looked = look_up(&here, &[(key, base)]);
            let (waiting, caller) = send(changes, Some(looked));
            callers.push(caller);
            waiting
        };
        let mut group = vec![
            part,
            next(set("x", b"1"), "key", version(1)),
            next(set("x", b"2"), "key", version(4)),
            next(set("x", b"3"), "key", None),
            // This one is saved, but nobody can see it yet.
            next(set("free", b"new"), "free", version(2)),
            next(set("x", b"4"), "free", version(2)),
            next(set("last", b"new"), "free", version(5)),
            next(set("x", b"5"), "last", version(3)),
        ];
        let expected = [
            Told::Changed,
            Told::Changed,
            Told::Changed,
            Told::Saved(version(5)),
            Told::Changed,
            Told::Saved(version(6)),
            Told::Changed,
        ];
        if is_one_group {
            here.save(group);
        } else {
            for waiting in group.drain(..) {
                here.save(vec![waiting]);
            }
        }
        let told =
            |callers: &mut [Caller]| callers.iter_mut().map(Caller::told).collect::<Vec<_>>();
        assert_eq!(told(&mut callers), [None; 7]);
        here.settle();
        assert_eq!(told(&mut callers), [None; 7]);
        let versions = ["key", "free", "last"].map(|key| version_of(&here, key));
        assert_eq!(versions, [version(1), version(2), version(3)]);

        if !counts {
            other.refused = Some(Error::StoreFull(2));
        }
        there.save(vec![other]);
        assert_eq!(told(&mut callers), [None; 7]);
        here.settle();
        there.settle();
        assert_eq!(told(&mut callers), expected.map(Some));
        let result = if counts {
            Told::Saved(None)
        } else {
            Told::Full
        };
        assert_eq!(all.told(), Some(result));
        let now = match (counts, is_delete) {
            (false, _) => version(1),
            (true, false) => version(4),
            (true, true) => None,
        };
        let versions = ["key", "free", "last"].map(|key| version_of(&here, key));
        assert_eq!(versions, [now, version(5), version(6)]);
        assert_eq!(version_of(&here, "x"), None);

        // Trying again works, and the WAL has all of it.
        let again = save_if(&mut here, set("x", b"6"), &[("key", now)]);
        assert_eq!(again, Told::Saved(version(7)));
        here.save_note().unwrap();
        let (again, _) = open(&disk.after_power_cut(1), LARGE).unwrap();
        assert_eq!(versioned_objects(&again), versioned_objects(&here));
    }
}

/// The other store has its part or has given it up, but this one has not looked since. Then it is
/// certain what a key has, although nobody can see it yet.
#[test]
fn a_joint_commit_that_is_decided_but_not_visible_yet() {
    for (counts, is_delete) in [(true, true), (true, false), (false, true), (false, false)] {
        let [(_, mut here), (_, mut there)] = two_stores();
        let new = if is_delete {
            delete("key")
        } else {
            set("key", b"new")
        };
        let ([part, mut other], _all) = joint(1, [new, set("far", b"1")]);
        let now = match (counts, is_delete) {
            (false, _) => version(1),
            (true, false) => version(4),
            (true, true) => None,
        };
        let group = [version(1), version(4), None].map(|base| {
            let looked = look_up(&here, &[("key", base)]);
            (send(set("x", b"1"), Some(looked)), base == now)
        });
        let (group, expected): (Vec<_>, Vec<_>) = group.into_iter().unzip();
        here.save(vec![part]);
        if !counts {
            other.refused = Some(Error::StoreFull(2));
        }
        there.save(vec![other]);
        assert_eq!(version_of(&here, "key"), version(1));
        let told = save(&mut here, group);
        there.settle();
        let expected = expected.into_iter().map(|holds| match holds {
            true => Some(Told::Saved(version(5))),
            false => Some(Told::Changed),
        });
        assert_eq!(told, expected.collect::<Vec<_>>(), "{counts} {is_delete}");
        assert_eq!(version_of(&here, "key"), now);
    }
}

/// Nobody can tell whether a joint commit counts, and this store has stopped because of that. Those
/// who wait get an answer, and later ones the same error as a read.
#[test]
fn a_joint_commit_in_doubt() {
    let [(disk, mut here), (far_disk, mut there)] = two_stores();
    let ([part, other], mut all) = joint(1, [set("key", b"new"), set("far", b"1")]);
    let early = look_up(&here, &[("key", version(1))]);
    let next = |here: &mut Store, key, base| {
        let looked = look_up(here, &[(key, version(base))]);
        let (waiting, caller) = send(set("x", b"1"), Some(looked));
        here.save(vec![waiting]);
        caller
    };
    here.save(vec![part]);
    let mut changed = next(&mut here, "key", 1);
    let mut saved = next(&mut here, "free", 2);
    // The flush of the other store fails, and then this one cannot write that it is given up.
    far_disk.plan(Fault::Fail(2));
    there.save(vec![other]);
    disk.plan(Fault::Broken(1));
    assert_eq!((changed.told(), saved.told()), (None, None));
    here.settle();
    assert_eq!(all.told(), Some(Told::Unknown));
    assert_eq!(changed.told(), Some(Told::Changed));
    assert_eq!(saved.told(), Some(Told::Saved(version(5))));
    assert!(here.is_stopped());

    let mut checks = Checks::new();
    checks.add("key", version(1)).unwrap();
    let result = here.shared().look_up(&Arc::new(checks));
    assert!(matches!(result, Err(Error::Unavailable)));
    let told = save(&mut here, vec![send(set("x", b"2"), Some(early))]);
    assert_eq!(told, [Some(Told::Unavailable)]);
}

/// A key that another store has now cannot be checked here. If it has come back since the lookup,
/// that counts for nothing any more.
#[test]
fn checked_keys_can_move_away_and_come_back() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, SMALL).unwrap();
    let [inside, _, outside] = cached::keys_inside_and_outside(&store);
    commit(&mut store, &[set(&inside, b"old"), set(&outside, b"old")]).unwrap();
    let early = [(); 3].map(|()| look_up(&store, &[(&inside, version(1))]));
    let [first, second, third] = early;
    let change = || set(&outside, b"new");

    // The range goes away in the same group, right before them.
    let (part, _result) = handing_over(&store, Handover::Give(HALF)).unwrap();
    let (gone, mut gone_caller) = send(change(), Some(first));
    let stays = look_up(&store, &[(&outside, version(2))]);
    let (stays, mut stays_caller) = send(change(), Some(stays));
    store.save(vec![part, gone, stays]);
    assert_eq!(gone_caller.told(), Some(Told::Invalid));
    assert_eq!(stays_caller.told(), Some(Told::Saved(version(4))));
    // Now it is gone.
    let told = save(&mut store, vec![send(change(), Some(second))]);
    assert_eq!(told, [Some(Told::Invalid)]);
    let mut checks = Checks::new();
    checks.add(&inside, version(1)).unwrap();
    let checks = Arc::new(checks);
    assert!(matches!(
        store.shared().look_up(&checks),
        Err(Error::Invalid(_))
    ));

    save_all(&mut store).unwrap();
    merge_all(&store, true);
    let object = Object {
        data_type: DataType::Block,
        bytes: b"back"[..].into(),
    };
    let objects = Objects::from([(Key::from(inside.as_bytes()), object)]);
    take(&mut store, HALF, &objects).unwrap();
    let told = save(&mut store, vec![send(change(), Some(third))]);
    assert_eq!(told, [Some(Told::LookAgain)]);
    let told = save_if(&mut store, change(), &[(&inside, version(1))]);
    assert_eq!(told, Told::Changed);
    let now = version_of(&store, &inside);
    let told = save_if(&mut store, change(), &[(&inside, now)]);
    assert!(matches!(told, Told::Saved(Some(_))));
}

/// Commits without checks cost nothing more than before.
#[test]
fn nothing_is_looked_for_without_checks() {
    let disk = FakeDisk::new(1);
    let (store, _) = open(&disk, SMALL).unwrap();
    let nothing: &[(&str, _)] = &[];
    let empty = || look_up(&store, nothing);
    let mut group = vec![
        send(set("a", b"1"), None).0,
        send(set("b", b"1"), Some(empty())).0,
    ];
    assert!(Newest::before(&store, &group).is_none());
    let looked = look_up(&store, &[("a", None)]);
    group.push(send(set("c", b"1"), Some(looked)).0);
    assert!(Newest::before(&store, &group).is_some());
}

/// As many checks as one commit can have, in the right order with those that need the disk.
#[test]
fn there_is_a_limit_for_checks() {
    let mut checks = Checks::new();
    assert!(matches!(checks.add("", None), Err(Error::Invalid(_))));
    let too_long = vec![b'k'; MAX_KEY + 1];
    assert!(matches!(
        checks.add(too_long, None),
        Err(Error::TooLarge(_))
    ));
    let mut count = 0;
    while checks.add(format!("key{count:017}"), None).is_ok() {
        count += 1;
    }
    assert!((17_000..18_000).contains(&count), "{count}");
    let error = checks.add("key", None).unwrap_err();
    assert!(matches!(error, Error::TooLarge(_)));
    assert_eq!(checks.keys().count(), count);

    let disk = FakeDisk::new(1);
    let settings = Settings { cache: 0, ..LARGE };
    let (mut store, _) = open(&disk, settings).unwrap();
    let name = |number: usize| format!("key{number:05}");
    let group: Vec<_> = (0..2000)
        .step_by(2)
        .map(|number| set(name(number), b"1"))
        .collect();
    commit(&mut store, &group).unwrap();
    save_all(&mut store).unwrap();
    commit(&mut store, &group[..300]).unwrap();
    // Every second key does not exist, and some of the others are in memory.
    let mut checks: Vec<_> = (0..2000)
        .map(|number| (name(number), version_of(&store, &name(number))))
        .collect();
    let looked = look_up(&store, &checks);
    assert!(!looked.has_changed());
    let told = save(&mut store, vec![send(set("x", b"1"), Some(looked))]);
    assert_eq!(told, [Some(Told::Saved(version(1301)))]);
    for at in [0, 1, 598, 600, 1999] {
        let right = checks[at].1;
        checks[at].1 = version(1500);
        let looked = look_up(&store, &checks);
        assert!(looked.has_changed());
        let told = save(&mut store, vec![send(set("x", b"1"), Some(looked))]);
        assert_eq!(told, [Some(Told::Changed)], "{at}");
        checks[at].1 = right;
    }
}
