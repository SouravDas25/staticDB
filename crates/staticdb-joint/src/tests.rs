//! Tries all combinations of what stores can have saved, and compares the decision with a
//! plain model of what may be confirmed.

use super::*;

const NOW: u64 = 5;

fn number(count: u64) -> JointNo {
    JointNo {
        opening: NOW,
        count,
    }
}

fn head(count: u64, stores: &[u32]) -> JointHead {
    JointHead {
        number: number(count),
        stores: stores.into(),
    }
}

/// What a store can have on its disk about one joint commit, in the order in which it is
/// written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Saved {
    Nothing,
    Part,
    /// The part, and that it is settled and counts.
    Counts,
    /// The part, and that it was given up.
    GivenUp,
    /// No part, but that it was given up.
    NoPartGivenUp,
}

const ALL: [Saved; 5] = [
    Saved::Nothing,
    Saved::Part,
    Saved::Counts,
    Saved::GivenUp,
    Saved::NoPartGivenUp,
];

fn standing(store_no: u32, saved: Saved, stores: &[u32]) -> Standing {
    let head = head(7, stores);
    let mut notes = Notes::default();
    notes.open(NOW, NOW);
    let mut standing = Standing {
        store_no,
        ..Standing::default()
    };
    let settled = |given_up: &[JointNo]| Settled {
        up_to: number(7),
        given_up: given_up.to_vec(),
    };
    match saved {
        Saved::Nothing => {}
        Saved::Part => standing.held.push(head),
        Saved::Counts => {
            notes.add(&settled(&[]));
            standing.counted.push(head);
        }
        Saved::GivenUp | Saved::NoPartGivenUp => notes.add(&settled(&[number(7)])),
    }
    standing.notes = notes;
    standing
}

/// Three stores, each in any state or missing.
#[test]
fn every_combination_is_decided_right() {
    let mut seen = [0; 4];
    for combination in 0..6_usize.pow(3) {
        let states = [0, 1, 2].map(|at| ALL.get(combination / 6_usize.pow(at) % 6).copied());
        let stores: Vec<_> = (1..)
            .zip(states)
            .filter_map(|(store_no, saved)| Some(standing(store_no, saved?, &[1, 2, 3])))
            .collect();
        let has = |saved| states.contains(&Some(saved));
        let result = settle(&stores);

        let is_impossible = has(Saved::Nothing) || has(Saved::GivenUp) || has(Saved::NoPartGivenUp);
        if has(Saved::Counts) && is_impossible {
            // It was confirmed once, so a part must have been there.
            assert!(result.is_err(), "{states:?}");
            seen[0] += 1;
            continue;
        }
        let outcomes = result.unwrap();
        if !has(Saved::Part) {
            assert!(outcomes.is_empty());
            continue;
        }
        let expected = if is_impossible {
            Outcome::GivenUp
        } else if has(Saved::Counts) || !states.contains(&None) {
            Outcome::Counts
        } else {
            Outcome::InDoubt
        };
        assert_eq!(outcomes[&number(7)], expected, "{states:?}");
        seen[match expected {
            Outcome::GivenUp => 1,
            Outcome::Counts => 2,
            Outcome::InDoubt => 3,
        }] += 1;
    }
    assert!(seen.iter().all(|&count| count > 3), "{seen:?}");
}

/// Stores that are not part of a commit have no say in it.
#[test]
fn only_its_own_stores_are_asked() {
    let part = |store_no| standing(store_no, Saved::Part, &[1, 2]);
    let other = standing(3, Saved::Nothing, &[1, 2]);
    let outcomes = settle(&[part(1), part(2), other.clone()]).unwrap();
    assert_eq!(outcomes[&number(7)], Outcome::Counts);
    let outcomes = settle(&[part(1), other]).unwrap();
    assert_eq!(outcomes[&number(7)], Outcome::InDoubt);
}

/// A store has never had a commit from an opening in which it did not get that far.
#[test]
fn each_opening_has_its_own_last_commit() {
    let mut notes = Notes::default();
    notes.open(3, 3);
    let settled = |opening, count| Settled {
        up_to: JointNo { opening, count },
        given_up: Vec::new(),
    };
    notes.add(&settled(3, 10));
    notes.open(4, 3);
    notes.add(&settled(4, 2));
    // The order does not matter.
    notes.add(&settled(3, 8));
    let counts = |notes: &Notes, opening, count| notes.counts(JointNo { opening, count });
    assert_eq!(counts(&notes, 3, 10), Some(true));
    assert_eq!(counts(&notes, 3, 11), None);
    assert_eq!(counts(&notes, 4, 2), Some(true));
    assert_eq!(counts(&notes, 4, 3), None);
    assert_eq!(counts(&notes, 5, 1), None);

    // Once everything before the last opening is settled everywhere, it is forgotten.
    notes.given_up.insert(JointNo {
        opening: 3,
        count: 4,
    });
    notes.open(5, 4);
    assert_eq!((notes.settled.len(), notes.given_up.len()), (1, 0));
    // What is still in the WAL says it again, for the parts that are there too. Until it was
    // read, nobody may think that they count.
    assert_eq!(counts(&notes, 3, 4), None);
    notes.add(&settled(3, 12));
    assert_eq!(counts(&notes, 3, 4), Some(true));
}

/// A copy of a store from long ago does not go together with the others.
#[test]
fn a_store_that_went_back_in_time_is_noticed() {
    let mut new = standing(2, Saved::Nothing, &[1, 2]);
    new.notes.open(NOW + 1, NOW + 1);
    let old = standing(1, Saved::Part, &[1, 2]);
    assert_eq!(settle(&[old, new.clone()]), Err(Lost(1)));
    let old = standing(1, Saved::Counts, &[1, 2]);
    assert_eq!(settle(&[old, new]), Ok(BTreeMap::new()));
}

/// There are no readers here.
struct Nothing;

impl Half for Nothing {
    fn show_together(_: Vec<Self>, _: Option<Then>) {}
}

type Started = (
    Vec<Arc<JointPart<Nothing>>>,
    oneshot::Receiver<Result<(), Error>>,
);

fn start(count: usize) -> Started {
    let (reply, result) = oneshot::channel();
    let numbers: Vec<_> = (1..).take(count).collect();
    let wake = numbers.iter().map(|_| Arc::new(|| {}) as Wake).collect();
    (Joint::start(head(1, &numbers), wake, reply, None), result)
}

fn unknown() -> Error {
    Error::ResultUnknown(Arc::new(std::io::Error::other("flush")))
}

/// All orders in which three parts can be saved, fail or be unknown. The caller must never
/// hear that nothing was saved while all parts could still be there after a crash.
#[test]
fn the_answer_is_only_given_when_it_is_certain() {
    for combination in 0..4_usize.pow(3) {
        let reports = [0, 1, 2].map(|at| combination / 4_usize.pow(at) % 4);
        for order in [[0, 1, 2], [2, 0, 1], [1, 2, 0], [2, 1, 0]] {
            let (parts, mut result) = start(3);
            let mut on_disk = [false; 3];
            let mut is_given_up = false;
            let mut check = |on_disk: [bool; 3], is_given_up: bool| {
                let could_count = on_disk == [true; 3] && !is_given_up;
                match result.try_recv() {
                    Ok(Err(Error::ResultUnknown(_))) => {
                        assert!(could_count);
                        true
                    }
                    Ok(Err(_)) => {
                        assert!(!could_count, "{reports:?}");
                        true
                    }
                    Ok(Ok(())) => panic!("nobody can see it yet"),
                    Err(_) => false,
                }
            };
            let mut is_answered = false;
            for at in order {
                let part = &parts[at];
                match reports[at] {
                    0 => {
                        on_disk[at] = true;
                        part.saved();
                    }
                    1 => part.failed(Error::StoreFull(1)),
                    // These two may be there after all.
                    2 => {
                        on_disk[at] = true;
                        part.failed(unknown());
                    }
                    _ => {
                        on_disk[at] = true;
                        part.saved();
                    }
                }
                is_answered |= check(on_disk, is_given_up);
            }
            // Those that can only be given up by writing it down. The last kind of store
            // fails at that.
            for (at, part) in parts.iter().enumerate() {
                if part.has_to_give_up() {
                    assert!(!is_answered);
                    if reports[at] == 3 {
                        part.could_not_give_up();
                    } else {
                        is_given_up = true;
                        part.gave_up();
                    }
                    is_answered |= check(on_disk, is_given_up);
                }
            }
            let expected = if reports.contains(&1) || is_given_up {
                Verdict::GivenUp
            } else if reports.contains(&2) {
                Verdict::InDoubt
            } else {
                Verdict::Counts
            };
            assert!(parts.iter().all(|part| part.verdict() == expected));
            assert_eq!(is_answered, expected != Verdict::Counts);
        }
    }
}

/// If a writer is gone, the others must not wait for it.
#[test]
fn nobody_waits_for_a_writer_that_is_gone() {
    let (mut parts, mut result) = start(2);
    parts[1].saved();
    drop(parts.remove(0));
    assert!(parts[0].has_to_give_up());
    parts[0].gave_up();
    assert!(matches!(result.try_recv(), Ok(Err(Error::NotSaved(_)))));

    let (mut parts, mut result) = start(2);
    drop(parts.remove(0));
    drop(parts.remove(0));
    assert!(matches!(
        result.try_recv(),
        Ok(Err(Error::ResultUnknown(_)))
    ));
}
