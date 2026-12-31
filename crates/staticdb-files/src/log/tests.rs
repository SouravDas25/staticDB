use super::*;
use crate::fake::{FakeDisk, Fault};
use staticdb_types::testing::Random;

const NAME: &str = "folder/log";
/// The number of the first group. It does not have to be 1.
const FIRST: u64 = 5;

fn id() -> LogId {
    LogId {
        name: NAME.to_owned(),
        kind: FileKind::Wal,
        file_no: 3,
        store_no: 9,
    }
}

fn new_disk() -> FakeDisk {
    let disk = FakeDisk::new(1);
    Log::create(&disk, &id(), FIRST, None).unwrap();
    disk
}

/// Opens it as the last file, and gives what is in it and how many bytes were ignored.
fn open(disk: &FakeDisk) -> Result<(Log, Vec<Vec<u8>>, u64), Error> {
    open_as(disk, true)
}

fn open_as(disk: &FakeDisk, is_last: bool) -> Result<(Log, Vec<Vec<u8>>, u64), Error> {
    let mut groups = Vec::new();
    let (log, ignored) = Log::open(disk, &id(), FIRST, is_last, |group| {
        assert_eq!(group.number, FIRST + groups.len() as u64);
        groups.push(group.entries.to_vec());
        Ok(())
    })?;
    assert_eq!(log.next_group(), FIRST + groups.len() as u64);
    let sizes = groups.iter().map(|group| GROUP_HEAD + group.len());
    assert_eq!(log.size(), (HEADER + sizes.sum::<usize>()) as u64);
    Ok((log, groups, ignored))
}

fn save(log: &mut Log, entries: &[u8]) -> Result<(), SaveError> {
    log.save(|out| out.extend_from_slice(entries))
}

/// Some groups of different sizes, from empty to many sectors.
fn some_groups(random: &mut Random, count: usize) -> Vec<Vec<u8>> {
    let mut group = || {
        let most = [1, 50, 3000][random.below(3)];
        let size = random.below(most);
        random.bytes(size)
    };
    (0..count).map(|_| group()).collect()
}

fn expect_damage<T>(result: Result<T, Error>, at: usize) {
    match result {
        Err(Error::Damaged { file, position, .. }) => {
            assert_eq!((&*file, position), (NAME, at as u64));
        }
        Err(error) => panic!("{error}"),
        Ok(_) => panic!("damage was not noticed"),
    }
}

#[test]
fn everything_comes_back_in_order() {
    let disk = new_disk();
    let groups = some_groups(&mut Random(1), 30);
    let mut expected: Vec<Vec<u8>> = Vec::new();
    for part in groups.chunks(7) {
        // Each time, it goes on where it ended.
        let (mut log, found, ignored) = open(&disk).unwrap();
        assert_eq!((found, ignored), (expected.clone(), 0));
        for group in part {
            let flushes = disk.flushes();
            save(&mut log, group).unwrap();
            assert_eq!(disk.flushes() - flushes, 1);
            expected.push(group.clone());
        }
    }
    assert_eq!(open(&disk).unwrap().1, expected);
    // A file that others follow is complete, and nothing in it has to be written again.
    let steps = disk.steps();
    assert_eq!(open_as(&disk, false).unwrap().1, expected);
    assert_eq!(disk.steps(), steps);
}

#[test]
fn a_new_file_can_have_a_first_group() {
    let disk = FakeDisk::new(1);
    let mut log = Log::create(&disk, &id(), FIRST, Some(b"first")).unwrap();
    save(&mut log, b"second").unwrap();
    assert_eq!(open(&disk).unwrap().1, [&b"first"[..], b"second"]);
    // It replaces one with the same name. Its groups start with other bytes, so that the old
    // ones could never be mistaken for new ones.
    let before = disk.read(NAME);
    Log::create(&disk, &id(), FIRST, Some(b"first")).unwrap();
    let after = disk.read(NAME);
    assert_ne!(before[HEADER..HEADER + 8], after[HEADER..HEADER + 8]);
    assert_eq!(open(&disk).unwrap().1, [b"first"]);
}

/// A new file is there completely or not at all, whenever the power goes off.
#[test]
fn a_new_file_is_complete() {
    let (mut old, mut new) = (0, 0);
    for step in 1.. {
        let disk = FakeDisk::new(1);
        Log::create(&disk, &id(), FIRST, Some(b"old")).unwrap();
        disk.plan(Fault::PowerCut(step));
        let is_created = Log::create(&disk, &id(), FIRST, Some(&[7; 2000])).is_ok();
        for seed in 0..40 {
            let (_, groups, ignored) = open(&disk.after_power_cut(seed)).unwrap();
            assert_eq!(ignored, 0);
            if groups == [vec![7; 2000]] {
                new += 1;
            } else {
                assert_eq!(groups, [b"old"]);
                assert!(!is_created, "step {step}, seed {seed}");
                old += 1;
            }
        }
        if is_created {
            break;
        }
    }
    assert!(old > 20 && new > 20, "{old} {new}");
}

/// The program was killed after a new file got its name, but before that was safe. Whoever has seen
/// the file can rely on it.
#[test]
fn a_file_that_was_seen_stays() {
    for first_group in [None, Some(&b"first"[..])] {
        let disk = FakeDisk::new(1);
        disk.plan(Fault::Broken(5));
        assert!(Log::create(&disk, &id(), FIRST, first_group).is_err());
        let disk = disk.after_kill();
        disk.flush_names("folder").unwrap();
        let found = open(&disk).unwrap().1;
        assert_eq!(found.len(), first_group.iter().len());
        for seed in 0..40 {
            assert_eq!(open(&disk.after_power_cut(seed)).unwrap().1, found);
        }
    }
}

/// The power goes off at every step. Each group that was confirmed is there, the last one may
/// be, and nothing else is.
#[test]
fn a_power_cut_at_every_step() {
    let mut random = Random(2);
    let groups = some_groups(&mut random, 12);
    let (mut lost, mut kept, mut cut_off) = (0, 0, 0);
    for step in 1.. {
        let disk = new_disk();
        let (mut log, ..) = open(&disk).unwrap();
        disk.plan(Fault::PowerCut(step));
        let saved = groups
            .iter()
            .take_while(|group| save(&mut log, group).is_ok());
        let saved = saved.count();
        if saved == groups.len() {
            break;
        }
        for seed in 0..40 {
            let disk = disk.after_power_cut(seed);
            let (mut log, mut found, ignored) = open(&disk).unwrap();
            assert!(found == groups[..saved] || found == groups[..=saved]);
            match found.len() - saved {
                0 => lost += 1,
                _ => kept += 1,
            }
            cut_off += u64::from(ignored > 0);
            // It goes on, and what was found once stays, even if the power goes off again.
            if seed % 2 == 0 {
                save(&mut log, b"next").unwrap();
                found.push(b"next".to_vec());
            }
            let disk = disk.after_power_cut(random.next());
            let (_, again, ignored) = open(&disk).unwrap();
            assert_eq!(again, found);
            assert!(ignored == 0 || seed % 2 == 1);
        }
    }
    assert!(
        lost > 50 && kept > 50 && cut_off > 50,
        "{lost} {kept} {cut_off}"
    );
}

/// Every step fails once, in every way in which a disk can fail.
#[test]
fn a_failure_at_every_step() {
    let mut random = Random(3);
    let groups = some_groups(&mut random, 8);
    let (mut not_saved, mut unknown, mut stopped) = (0, 0, 0);
    for fault in [Fault::Fail, Fault::Forget, Fault::Broken] {
        for step in 1.. {
            let disk = new_disk();
            let (mut log, ..) = open(&disk).unwrap();
            disk.plan(fault(step));
            let mut saved = Vec::new();
            let mut maybe = None;
            for group in &groups {
                match save(&mut log, group) {
                    Ok(()) => saved.push(group.clone()),
                    // The next one takes its place, as if it had never been there.
                    Err(SaveError::NotSaved { .. }) => not_saved += 1,
                    Err(SaveError::Unknown(_)) => {
                        assert!(log.is_stopped() && maybe.is_none());
                        maybe = Some(group.clone());
                        unknown += 1;
                    }
                    Err(SaveError::Stopped) => {
                        assert!(log.is_stopped());
                        stopped += 1;
                    }
                }
            }
            if disk.steps() < step {
                assert_eq!(saved, groups);
                break;
            }
            let mut with_last = saved.clone();
            with_last.extend(maybe);
            disk.plan(Fault::None);
            for seed in 0..20 {
                let copy = match seed {
                    0 => disk.after_kill(),
                    _ => disk.after_power_cut(seed),
                };
                let (_, found, _) = open(&copy).unwrap();
                assert!(found == saved || found == with_last, "{fault:?} {step}");
                // Somebody has seen it now, so it has to stay.
                let copy = copy.after_power_cut(random.next());
                assert_eq!(open(&copy).unwrap().1, found);
            }
        }
    }
    assert!(not_saved > 10 && unknown > 10 && stopped > 10);
}

/// Goes on for a long time with crashes and failures in between.
#[test]
fn random_use() {
    let (mut saved, mut crashes) = (0, 0);
    for seed in 0..100 {
        let mut random = Random(seed);
        let mut disk = new_disk();
        let mut possible = vec![Vec::new()];
        for _ in 0..15 {
            // Opening can fail too. That changes nothing.
            let step = 1 + random.below(12) as u64;
            disk.plan(
                [Fault::Fail, Fault::Forget, Fault::Broken, Fault::PowerCut][random.below(4)](step)
            );
            if let Ok((mut log, mut now, _)) = open(&disk) {
                assert!(possible.contains(&now), "seed {seed}");
                possible = vec![now.clone()];
                for group in some_groups(&mut random, 6) {
                    let mut next = now.clone();
                    next.push(group.clone());
                    match save(&mut log, &group) {
                        Ok(()) => {
                            now = next;
                            possible = vec![now.clone()];
                            saved += 1;
                        }
                        Err(SaveError::Unknown(_)) => possible.push(next),
                        Err(SaveError::NotSaved { .. } | SaveError::Stopped) => {}
                    }
                }
            }
            disk = if disk.power_is_off() || random.chance(50) {
                disk.after_power_cut(random.next())
            } else {
                disk.after_kill()
            };
            crashes += 1;
        }
        let (_, found, _) = open(&disk).unwrap();
        assert!(possible.contains(&found), "seed {seed}");
    }
    assert!(saved > 1000 && crashes == 1500, "{saved}");
}

#[test]
fn damage_is_never_taken_for_a_crash() {
    let disk = new_disk();
    let (mut log, ..) = open(&disk).unwrap();
    let groups = [&b"one"[..], b"two and more", b"three"];
    let mut starts = Vec::new();
    for group in groups {
        starts.push(usize::try_from(log.size()).unwrap());
        save(&mut log, group).unwrap();
    }
    let good = disk.read(NAME);
    for at in 0..good.len() {
        let mut bad = good.clone();
        bad[at] ^= 1 << (at % 8);
        disk.overwrite(NAME, &bad);
        let before = starts.iter().rposition(|&start| start <= at);
        match before {
            None => expect_damage(open(&disk), 0),
            // Newer groups follow, so this one was complete once.
            Some(group) if group < 2 => expect_damage(open(&disk), starts[group]),
            // The last one may never have been complete. But if there is a newer file, it was.
            Some(_) => {
                expect_damage(open_as(&disk, false), starts[2]);
                let (_, found, ignored) = open(&disk).unwrap();
                assert_eq!((found.len(), ignored), (2, (good.len() - starts[2]) as u64));
            }
        }
    }
    for cut in 0..good.len() {
        disk.overwrite(NAME, &good[..cut]);
        let complete = starts.iter().filter(|&&start| start <= cut).count();
        match complete.checked_sub(1) {
            None => expect_damage(open(&disk), 0),
            Some(complete) => {
                let (_, found, ignored) = open(&disk).unwrap();
                assert_eq!(found, groups[..complete]);
                assert_eq!(ignored, (cut - starts[complete]) as u64);
            }
        }
    }
    disk.delete(NAME);
    expect_damage(open(&disk), 0);
}

#[test]
fn groups_cannot_be_missing_or_repeated() {
    let disk = new_disk();
    let (mut log, ..) = open(&disk).unwrap();
    let mut ends = vec![HEADER];
    for group in [b"one", b"two", b"six"] {
        save(&mut log, group).unwrap();
        ends.push(usize::try_from(log.size()).unwrap());
    }
    let good = disk.read(NAME);
    let part = |from: usize, to: usize| &good[ends[from]..ends[to]];
    let head = &good[..HEADER];
    let without_the_second = [head, part(0, 1), part(2, 3)].concat();
    let twice = [head, part(0, 1), part(0, 1)].concat();
    let without_the_first = [head, part(1, 3)].concat();
    for (bad, at) in [
        (without_the_second, ends[1]),
        (twice, ends[1]),
        (without_the_first, ends[0]),
    ] {
        disk.overwrite(NAME, &bad);
        expect_damage(open(&disk), at);
    }

    // Whoever reads the groups can find something wrong too.
    disk.overwrite(NAME, &good);
    let result = Log::open(&disk, &id(), FIRST, true, |group| match group.entries {
        b"two" => Err("this makes no sense"),
        _ => Ok(()),
    });
    expect_damage(result, ends[1]);
}

/// What a crash left behind is longer than the next group. It must not come back later.
#[test]
fn nothing_is_left_of_an_unfinished_group() {
    let disk = new_disk();
    let (mut log, ..) = open(&disk).unwrap();
    save(&mut log, b"one").unwrap();
    let end = disk.read(NAME).len();
    save(&mut log, &[1; 3000]).unwrap();
    let mut bytes = disk.read(NAME);
    bytes[end + 1000] ^= 1;
    disk.overwrite(NAME, &bytes);

    let (mut log, _, ignored) = open(&disk).unwrap();
    assert_eq!(ignored, 3000 + GROUP_HEAD as u64);
    // Reading alone changes nothing, so somebody can still look at it.
    assert_eq!(disk.read(NAME), bytes);
    save(&mut log, b"two").unwrap();
    assert_eq!(disk.read(NAME).len(), end + GROUP_HEAD + 3);
    let (_, found, ignored) = open(&disk).unwrap();
    assert_eq!(
        (found, ignored),
        (vec![b"one".to_vec(), b"two".to_vec()], 0)
    );
}

#[test]
fn a_failed_new_file_says_whether_the_old_one_can_go_on() {
    let error = || io::Error::other("the test disk failed");
    let disk = new_disk();
    let (mut log, ..) = open(&disk).unwrap();
    // Nothing has changed, so it can be tried again later.
    let result = log.not_replaced(WriteError::Write(error()));
    assert!(matches!(result, SaveError::NotSaved { .. }) && !log.is_stopped());
    save(&mut log, b"one").unwrap();
    // The new file may have replaced this one. Whatever is written here could be lost.
    let result = log.not_replaced(WriteError::Flush(error()));
    assert!(matches!(result, SaveError::NotSaved { .. }) && log.is_stopped());
    assert!(matches!(save(&mut log, b"two"), Err(SaveError::Stopped)));
    assert!(matches!(log.cut_tail(), Err(SaveError::Stopped)));
    assert_eq!(open(&disk).unwrap().1, [b"one"]);
}
