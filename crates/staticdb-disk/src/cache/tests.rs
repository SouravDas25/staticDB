//! The cache is checked against the newest version of every key, without a store around it.

use std::collections::BTreeMap;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;

use super::*;
use crate::stored::Pointer;
use staticdb_files::OwnerId;
use staticdb_types::testing::{Random, odd_key};
use staticdb_types::{DataType, KeyHash, KeyHasher, Object};

const LAST: CommitNo = CommitNo(u64::MAX);

fn hasher() -> KeyHasher {
    KeyHasher::new([5; 16])
}

fn small(bytes: &[u8]) -> Stored {
    Stored::Small(Object {
        data_type: DataType::Block,
        bytes: bytes.into(),
    })
}

/// How much memory an object with this key and this many bytes takes.
fn size_of_object(key: &[u8], bytes: usize) -> usize {
    ENTRY_MEMORY + key.len() + "block".len() + bytes
}

impl Cache {
    /// Checks that every part is in order and within its limit, and gives how many bytes all of
    /// them take.
    fn check(&self) -> usize {
        let mut total = 0;
        for part in &self.parts {
            let part = lock(part);
            let sizes = part.entries.iter().map(Entry::size);
            assert_eq!(part.size, sizes.sum::<usize>());
            assert!(part.size <= self.limit, "{} bytes", part.size);
            assert_eq!(part.places.len(), part.entries.len());
            for (at, entry) in part.entries.iter().enumerate() {
                assert_eq!(part.places[&entry.whole], at);
            }
            let room = part.entries.capacity();
            assert!(room <= 4 * part.entries.len() + 4, "{room} places");
            total += part.size;
        }
        total
    }

    /// Adds this object as if it came from a memory table.
    fn put(&self, key: &[u8], commit: u64, stored: &Stored) {
        let key = hasher().with_hashes(key);
        self.change().set(&key, CommitNo(commit), Some(stored));
    }

    fn find(&self, key: &[u8]) -> Option<Stored> {
        let found = self.get(&hasher().with_hashes(key), LAST);
        found.map(|(stored, _)| stored)
    }
}

/// Does whatever a store does, in any order, and compares with the newest versions. Gives how many
/// lookups found something, how many did not although the key exists, and how many reads were too
/// slow.
fn compare(seed: u64, limit: usize, most: usize) -> [usize; 3] {
    const KEYS: usize = 60;
    let mut random = Random(seed);
    let hasher = hasher();
    let cache = Cache::new(limit);
    let mut newest: BTreeMap<Key, (CommitNo, Stored)> = BTreeMap::new();
    // What slow reads have found, and since when they are on their way.
    let mut slow: Vec<(Key, CommitNo, Stored, Moment)> = Vec::new();
    let [mut hits, mut misses, mut too_slow] = [0; 3];
    for number in 1..1500 {
        let commit = CommitNo(number);
        let key = odd_key(random.below(KEYS));
        let hashed = hasher.with_hashes(&key);
        match random.below(10) {
            0 | 1 => {
                let size = random.below(most);
                let stored = if random.chance(10) {
                    Stored::Large(Pointer {
                        data_type: DataType::label("image/png").unwrap(),
                        owner: OwnerId(number),
                        size: 1 << 30,
                    })
                } else {
                    small(&random.bytes(size))
                };
                cache.change().set(&hashed, commit, Some(&stored));
                newest.insert(key, (commit, stored));
            }
            2 => {
                cache.change().set(&hashed, commit, None);
                newest.remove(&key);
            }
            3 => {
                let moment = cache.now();
                let found = newest.get(&key);
                slow.extend(found.map(|(commit, stored)| (key, *commit, stored.clone(), moment)));
            }
            4 if !slow.is_empty() => {
                let (key, commit, stored, since) = slow.swap_remove(random.below(slow.len()));
                too_slow += usize::from(since != cache.now());
                cache.keep(&hasher.with_hashes(&key), commit, &stored, since);
            }
            5 if random.chance(5) => {
                let half = |key: &[u8]| hasher.hash(key) < KeyHash(1 << 63);
                cache.change().retain(half);
                let all = cache.objects();
                assert!(all.iter().all(|(key, ..)| half(key)));
            }
            _ => {
                let expected = newest.get(&key);
                match cache.get(&hashed, commit) {
                    Some((stored, Version(commit))) => {
                        assert_eq!(Some(&(commit, stored)), expected);
                        hits += 1;
                    }
                    None => misses += usize::from(expected.is_some()),
                }
                if let Some((commit, _)) = expected {
                    // Nobody finds something that is too new for them.
                    assert_eq!(cache.get(&hashed, CommitNo(commit.0 - 1)), None);
                }
            }
        }
        cache.check();
        for (key, commit, stored) in cache.objects() {
            assert_eq!(newest.get(&key), Some(&(commit, stored)), "seed {seed}");
        }
    }
    [hits, misses, too_slow]
}

#[test]
fn it_never_has_anything_but_the_newest_version() {
    let mut tiny = [0; 3];
    for seed in 0..60 {
        let seen = compare(seed, 5000, 1500);
        tiny = std::array::from_fn(|at| tiny[at] + seen[at]);
    }
    for seed in 0..5 {
        // This one has several parts.
        let [hits, _, _] = compare(seed, 5 << 20, 100_000);
        assert!(hits > 100, "{hits}");
        assert_eq!(compare(seed, 0, 1500)[0], 0);
    }
    assert!(tiny.iter().all(|&count| count > 500), "{tiny:?}");
}

#[test]
fn everything_stays_while_there_is_room() {
    let cache = Cache::new(200 << 20);
    assert_eq!(cache.parts.len(), PARTS);
    let mut total = 0;
    for number in 0..20_000 {
        let key = odd_key(number);
        cache.put(&key, 1, &small(&key));
        total += size_of_object(&key, key.len());
    }
    assert_eq!(cache.check(), total);
    for number in 0..20_000 {
        let key = odd_key(number);
        assert_eq!(cache.find(&key), Some(small(&key)));
    }
    // All parts get about the same.
    let sizes = cache.parts.iter().map(|part| lock(part).entries.len());
    let (least, most) = (sizes.clone().min().unwrap(), sizes.max().unwrap());
    assert!(least > 200 && most < 450, "{least} to {most}");
}

/// Both reading and writing many objects once leaves those alone that are read again and again.
#[test]
fn used_objects_survive_a_flood() {
    let hot: Vec<_> = (0..50).map(odd_key).collect();
    for is_read in [false, true] {
        let cache = Cache::new(200 * size_of_object(b"1234567890", 100));
        for key in &hot {
            cache.put(key, 1, &small(&[1; 100]));
        }
        for number in 0..20_000_usize {
            if number % 50 == 0 {
                for key in &hot {
                    assert!(cache.find(key).is_some(), "after {number} objects");
                }
            }
            let key = format!("{number:010}");
            if is_read {
                let key = hasher().with_hashes(key.as_bytes());
                cache.keep(&key, CommitNo(1), &small(&[2; 100]), cache.now());
            } else {
                cache.put(key.as_bytes(), 1, &small(&[2; 100]));
            }
            // The new one is there for now, and those before it have to go.
            assert!(cache.find_unused(key.as_bytes()));
            let old = number.checked_sub(200).map(|old| format!("{old:010}"));
            assert!(old.is_none_or(|old| !cache.find_unused(old.as_bytes())));
        }
        cache.check();
        // Once nobody reads them any more, they go as well.
        for number in 20_000..20_500 {
            cache.put(format!("{number:010}").as_bytes(), 1, &small(&[2; 100]));
        }
        assert!(hot.iter().all(|key| cache.find(key).is_none()));
    }
}

impl Cache {
    /// Whether it has this key, and nobody has read it. It does not count as reading it.
    fn find_unused(&self, key: &[u8]) -> bool {
        let key = hasher().with_hashes(key);
        let part = self.part(key.whole).unwrap();
        let at = part.find(&key);
        at.is_some_and(|at| !part.entries[at].is_used)
    }
}

#[test]
fn objects_are_replaced_and_removed() {
    let cache = Cache::new(10_000);
    cache.put(b"a", 1, &small(b"old"));
    cache.put(b"b", 2, &small(b"b"));
    assert_eq!(cache.find(b"a"), Some(small(b"old")));
    cache.put(b"a", 3, &small(b"newer"));
    assert_eq!(cache.find(b"a"), Some(small(b"newer")));
    let expected = size_of_object(b"a", 5) + size_of_object(b"b", 1);
    assert_eq!(cache.check(), expected);
    // It was read before, so it still counts as used.
    cache.put(b"a", 4, &small(b"last"));
    assert!(!cache.find_unused(b"a") && cache.find_unused(b"b"));

    let key = hasher();
    cache
        .change()
        .set(&key.with_hashes(b"a"), CommitNo(5), None);
    cache
        .change()
        .set(&key.with_hashes(b"c"), CommitNo(5), None);
    assert_eq!((cache.find(b"a"), cache.find(b"c")), (None, None));
    assert_eq!(cache.check(), size_of_object(b"b", 1));
}

/// Nothing goes for an object that is not kept anyway, except its own old version.
#[test]
fn objects_that_are_too_large_are_not_kept() {
    let cache = Cache::new(10_000);
    let most = 10_000 - size_of_object(b"a", 0);
    cache.put(b"a", 1, &small(&vec![1; most]));
    assert_eq!(cache.check(), 10_000);
    cache.put(b"b", 2, &small(&vec![1; most + 1]));
    assert!(cache.find(b"b").is_none() && cache.find(b"a").is_some());
    cache.put(b"a", 3, &small(&vec![2; most + 1]));
    assert!(cache.find(b"a").is_none());
    assert_eq!(cache.check(), 0);
    cache.put(b"b", 4, &small(&vec![1; most]));
    assert!(cache.find(b"b").is_some());

    // The largest small object fits in every cache of a sensible size.
    let cache = Cache::new(64 << 20);
    assert_eq!(cache.parts.len(), PARTS);
    let largest = small(&vec![1; crate::stored::MOST_SMALL]);
    cache.put(b"a", 1, &largest);
    assert_eq!(cache.find(b"a"), Some(largest));
}

/// The limit also covers what many small objects leave behind.
#[test]
fn small_objects_make_room_for_large_ones() {
    let cache = Cache::new(1 << 20);
    for number in 0..10_000 {
        cache.put(&odd_key(number), 1, &small(b""));
    }
    assert!(lock(&cache.parts[0]).entries.len() > 3000);
    // Some of them are skipped in the first round, because they take the places of others.
    for number in 0..30 {
        cache.put(&odd_key(number), 2, &small(&[1; 200_000]));
    }
    assert!(lock(&cache.parts[0]).entries.len() < 10);
    // This also looks at the empty places.
    cache.check();
}

#[test]
fn without_a_limit_nothing_is_kept() {
    let cache = Cache::new(0);
    assert!(cache.is_off());
    cache.put(b"a", 1, &small(b"1"));
    let key = hasher();
    let key = key.with_hashes(b"a");
    cache.keep(&key, CommitNo(1), &small(b"1"), cache.now());
    cache.change().set(&key, CommitNo(2), None);
    cache.change().retain(|_| false);
    assert_eq!((cache.find(b"a"), cache.objects()), (None, Vec::new()));
}

/// It never happens by chance, but then a key must not get the object of another one.
#[test]
fn keys_with_the_same_hash_are_never_mixed_up() {
    let cache = Cache::new(10_000);
    let key = |key: &'static [u8]| HashedKey {
        key,
        hash: KeyHash(7),
        whole: 7,
    };
    let (a, b) = (key(b"a"), key(b"ab"));
    let set = |key: &HashedKey<'_>, commit: u64, stored: Option<&Stored>| {
        cache.change().set(key, CommitNo(commit), stored);
        cache.check();
    };
    let found = |bytes: &[u8], commit: u64| Some((small(bytes), Version(CommitNo(commit))));
    set(&a, 5, Some(&small(b"1")));
    assert_eq!(cache.get(&b, LAST), None);
    // This one is older, but it is another key.
    set(&b, 2, Some(&small(b"2")));
    assert_eq!(cache.get(&b, LAST), found(b"2", 2));
    assert_eq!(cache.get(&a, LAST), None);
    set(&a, 6, None);
    assert_eq!(cache.get(&b, LAST), found(b"2", 2));
    cache.keep(&a, CommitNo(5), &small(b"1"), cache.now());
    assert_eq!(cache.get(&a, LAST), found(b"1", 5));
    assert_eq!(cache.get(&b, LAST), None);
    set(&a, 7, None);
    assert_eq!(cache.check(), 0);
}

/// From the first moment of a change on, reads that began before it keep nothing.
#[test]
fn a_slow_read_keeps_nothing() {
    let cache = Cache::new(10_000);
    let hasher = hasher();
    let key = hasher.with_hashes(b"a");
    let old = small(b"old");
    let before = cache.now();
    cache.keep(&key, CommitNo(1), &old, before);
    assert_eq!(cache.find(b"a"), Some(old.clone()));

    let change = cache.change();
    change.set(&key, CommitNo(2), None);
    cache.keep(&key, CommitNo(1), &old, before);
    assert_eq!(cache.find(b"a"), None);
    let after = cache.now();
    cache.keep(&key, CommitNo(1), &old, before);
    assert_eq!(cache.find(b"a"), None);
    cache.keep(&key, CommitNo(3), &small(b"new"), after);
    assert_eq!(cache.find(b"a"), Some(small(b"new")));

    // Before the first key is set, it is too late already.
    let before = cache.now();
    let _change = cache.change();
    cache.keep(&hasher.with_hashes(b"b"), CommitNo(1), &old, before);
    assert_eq!(cache.find(b"b"), None);
}

/// Threads that read and save the way a store does. What is in memory and in the tables is only a
/// number for each key here, so there are far more saves than in a real store.
#[test]
fn readers_never_go_back_in_time() {
    const KEYS: usize = 8;
    /// What each key has in memory, or 0, and in the tables.
    type Layers = [(u64, u64); KEYS];
    for limit in [2 * size_of_object(b"key0", 8), 1 << 20] {
        let hasher = hasher();
        let names: [String; KEYS] = std::array::from_fn(|at| format!("key{at}"));
        let cache = Cache::new(limit);
        let layers = RwLock::<Layers>::default();
        let done = AtomicBool::new(false);
        let hits = AtomicU64::new(0);
        std::thread::scope(|scope| {
            for thread in 0..6 {
                let (hasher, names, cache) = (&hasher, &names, &cache);
                let (layers, done, hits) = (&layers, &done, &hits);
                scope.spawn(move || {
                    let mut random = Random(thread);
                    let mut last = [0; KEYS];
                    while !done.load(Ordering::Relaxed) {
                        let at = random.below(KEYS);
                        let key = hasher.with_hashes(names[at].as_bytes());
                        let moment = cache.now();
                        let (memory, saved) = layers.read().unwrap()[at];
                        let mut found = memory;
                        if memory == 0
                            && let Some((Stored::Small(object), version)) = cache.get(&key, LAST)
                        {
                            found = u64::from_le_bytes(object.bytes[..].try_into().unwrap());
                            assert_eq!(version, Version(CommitNo(found)));
                            hits.fetch_add(1, Ordering::Relaxed);
                        } else if memory == 0 {
                            if random.chance(10) {
                                std::thread::yield_now();
                            }
                            found = saved;
                            let stored = small(&saved.to_le_bytes());
                            cache.keep(&key, CommitNo(saved), &stored, moment);
                        }
                        assert!(found >= last[at], "{found} after {}", last[at]);
                        last[at] = found;
                    }
                });
            }
            let mut random = Random(99);
            for number in 1..10_000_000 {
                let at = random.below(KEYS);
                layers.write().unwrap()[at].0 = number;
                let key = hasher.with_hashes(names[at].as_bytes());
                let stored = small(&number.to_le_bytes());
                cache.change().set(&key, CommitNo(number), Some(&stored));
                layers.write().unwrap()[at] = (0, number);
                // On a busy machine, the readers can take longer.
                if number > 50_000 && hits.load(Ordering::Relaxed) > 1000 {
                    break;
                }
            }
            done.store(true, Ordering::Relaxed);
        });
        cache.check();
        assert!(hits.into_inner() > 1000);
    }
}
