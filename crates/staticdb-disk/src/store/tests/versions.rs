//! Which version of an object a read gives. It has to be the number of the commit that saved the
//! object last, wherever the object is.

use super::*;

/// Larger than what sorted tables have.
const BIG: usize = SMALL.most_small + 1000;

fn delete(key: impl AsRef<[u8]>) -> Changes {
    let mut changes = Changes::new();
    changes.delete(key).unwrap();
    changes
}

/// Nothing but another commit changes a version: not a restart or a power cut, not saving a memory
/// table or merging, and not the way into the cache and out of it.
#[test]
fn a_version_stays_until_the_next_change() {
    (0..3).for_each(|seed| check_versions(with_cache(SMALL, seed)));
}

fn check_versions(settings: Settings) {
    let keys = ["small", "large", "deleted", "replaced", "made again", "new"];
    let check = |store: &Store, expected: &Versioned| {
        assert_eq!(versioned_objects(store), *expected);
        // It compares versions too, and some of these come from the cache.
        check_readers(store, keys.map(|key| Key::from(key.as_bytes())));
        check_slots(store);
    };
    let mut disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, settings).unwrap();
    let mut expected = Versioned::new();
    let save = |store: &mut Store, expected: &mut Versioned, group: &[Changes]| {
        let first = commit(store, group).unwrap();
        *expected = versions_after(expected, group, first);
        check(store, expected);
    };
    let first = [
        set("small", b"1"),
        set("large", &[1; BIG]),
        set("deleted", &[2; BIG]),
        set("replaced", b"3"),
        set("made again", b"4"),
    ];
    save(&mut store, &mut expected, &first);
    let second = [
        delete("deleted"),
        set("replaced", &[5; BIG]),
        delete("made again"),
        set("made again", b"6"),
    ];
    save(&mut store, &mut expected, &second);
    let versions = |expected: &Versioned| {
        let versions = expected.iter().map(|(key, (_, version))| {
            let key = String::from_utf8(key.clone()).unwrap();
            (key, version.0.0)
        });
        versions.collect::<Vec<_>>()
    };
    let numbers = [
        ("large", 2),
        ("made again", 9),
        ("replaced", 7),
        ("small", 1),
    ];
    let numbers = numbers.map(|(key, number)| (key.to_owned(), number));
    assert_eq!(versions(&expected), numbers);

    for round in 0..3 {
        // From the WAL, from a new table and from a merged one.
        for step in 0..3 {
            match step {
                0 => {}
                1 => save_all(&mut store).unwrap(),
                _ => merge_all(&store, true),
            }
            check(&store, &expected);
            disk = match round {
                0 => disk.after_kill(),
                _ => disk.after_power_cut(round),
            };
            store = open(&disk, settings).unwrap().0;
            check(&store, &expected);
        }
        // In a tiny cache, these push the others out.
        for number in 0..10 {
            let filler = set(format!("filler{number}"), &[round as u8; 700]);
            save(&mut store, &mut expected, &[filler]);
        }
        save(&mut store, &mut expected, &[set("new", b"new")]);
    }
}

/// A large value can be replaced while a read is looking for it. Then the read gives the new value,
/// and the version has to belong to that one.
#[test]
fn a_read_that_looks_again_gives_the_new_version() {
    let disk = FakeDisk::new(1);
    let (mut store, _) = open(&disk, Settings { cache: 0, ..SMALL }).unwrap();
    commit(&mut store, &[set("key", &[1; BIG])]).unwrap();
    save_all(&mut store).unwrap();
    // The table is opened again, so that its filter is not in memory yet.
    let (mut store, _) = open(&disk.after_kill(), Settings { cache: 0, ..SMALL }).unwrap();
    let mut file = store.shared().open_file().unwrap();
    let Answer::OnDisk(search) = store.shared().get(b"key").unwrap() else {
        panic!("it is in a sorted table");
    };
    commit(&mut store, &[set("other", b"1"), set("key", &[2; BIG])]).unwrap();
    let Found::Here(Some((value, version))) = store.shared().search(&search, &mut file).unwrap()
    else {
        panic!("it has a new value");
    };
    assert_eq!(read(value, &mut file).bytes[..], [2; BIG]);
    assert_eq!(version, Version(CommitNo(3)));
}
