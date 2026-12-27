use super::blocks::{self, BLOCK, SLOT_BLOCKS, write_block};
use super::testing::{place_info, position, slots_in_use};
use super::*;
use crate::fake::{FakeDisk, Fault};
use staticdb_types::Input;
use staticdb_types::testing::Random;

const OWNER: OwnerId = OwnerId(77);
/// How much data a slot holds.
const SLOT_DATA: usize = SLOT_BLOCKS as usize * PIECE;

fn new_disk() -> FakeDisk {
    let disk = FakeDisk::new(1);
    Pages::create(&disk, 1).unwrap();
    disk
}

/// It grows by two slots at first.
fn open(disk: &FakeDisk) -> Result<Pages, Error> {
    Pages::open(Arc::new(disk.clone()), 1, 2 * SLOT as u64)
}

/// Writes these bytes in one go.
fn write(pages: &Pages, file: &mut PageFile, bytes: &[u8]) -> io::Result<Unflushed> {
    let mut writing = pages.start();
    pages.reserve(&mut writing, Room::For(bytes.len() as u64))?;
    file.write(&mut writing, bytes)?;
    Ok(writing.finish())
}

/// Writes and flushes them.
fn save(pages: &Pages, bytes: &[u8]) -> Place {
    let mut file = pages.open_file().unwrap();
    let written = write(pages, &mut file, bytes).unwrap();
    written.after(&pages.flush().unwrap())
}

fn read(file: &mut PageFile, place: &Place) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    let size = usize::try_from(place.size()).unwrap();
    file.read_into(place, 0, size, &mut bytes)?;
    Ok(bytes)
}

fn expect_damage<T: std::fmt::Debug>(result: Result<T, Error>, expected: u64) {
    match result {
        Err(Error::Damaged { file, position, .. }) => {
            assert_eq!((&*file, position), (PAGES, expected));
        }
        result => panic!("{result:?}"),
    }
}

#[test]
fn the_layout_matches_the_design() {
    let mut block = [7; BLOCK];
    write_block(&mut block, OWNER, 5, b"data");
    assert_eq!(block[..4], crc32fast::hash(&block[4..]).to_le_bytes());
    assert_eq!(block[4..8], 5_u32.to_le_bytes());
    assert_eq!(block[8..16], 77_u64.to_le_bytes());
    assert_eq!(block[16..20], *b"data");
    assert!(block[20..].iter().all(|&byte| byte == 0));

    // The first place comes right after the slot with the header.
    let disk = new_disk();
    let place = save(&open(&disk).unwrap(), &[3; PIECE + 1]);
    let bytes = disk.read(PAGES);
    let second = &bytes[SLOT + BLOCK..][..BLOCK];
    assert_eq!(second[4..8], 1_u32.to_le_bytes());
    assert_eq!(second[8..16], place.owner().0.to_le_bytes());
    assert_eq!(second[16..18], [3, 0]);
}

#[test]
fn any_part_of_a_scattered_place_can_be_read() {
    let disk = new_disk();
    let pages = open(&disk).unwrap();
    let mut file = pages.open_file().unwrap();
    // Leave holes of one slot between other owners.
    let ones: Vec<_> = (0..40).map(|_| save(&pages, b"other")).collect();
    let others: Vec<_> = ones.into_iter().step_by(2).collect();
    let bytes = Random(1).bytes(30 * SLOT_DATA - 5000);

    // However many bytes come at once, the result is the same.
    let mut places = Vec::new();
    for at_once in [1, 7, 64, 65, 200] {
        let mut writing = pages.start();
        for part in bytes.chunks(at_once * PIECE) {
            let room = Room::AtLeast(part.len() as u64);
            pages.reserve(&mut writing, room).unwrap();
            file.write(&mut writing, part).unwrap();
        }
        assert_eq!(writing.size(), bytes.len() as u64);
        places.push(writing.finish().after(&pages.flush().unwrap()));
    }
    assert!(places[0].slots().runs().len() > 10);

    let mut random = Random(2);
    for place in &places {
        assert_eq!(read(&mut file, place).unwrap(), bytes);
        for _ in 0..200 {
            let from = random.below(bytes.len() + 1);
            let most = [1, PIECE, 3 * SLOT_DATA][random.below(3)];
            let count = random.below((bytes.len() - from).min(most) + 1);
            let mut out = b"before".to_vec();
            file.read_into(place, from as u64, count, &mut out).unwrap();
            assert!(out[..6] == *b"before" && out[6..] == bytes[from..from + count]);

            // It is cut only where pieces end.
            let mut at = from;
            let check = |piece: &[u8]| {
                let end = (at / PIECE + 1) * PIECE;
                assert_eq!(piece, &bytes[at..end.min(from + count)]);
                at += piece.len();
            };
            file.read(place, from as u64, count as u64, check).unwrap();
            assert_eq!(at, from + count);
        }
    }
    drop((others, places));
    assert_eq!(slots_in_use(&pages), 0);
}

#[test]
fn reading_and_writing_have_borders() {
    fn is_refused(work: impl FnOnce()) -> bool {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).is_err()
    }
    let disk = new_disk();
    let pages = open(&disk).unwrap();
    let mut file = pages.open_file().unwrap();
    let place = save(&pages, &[1; 5000]);
    for (from, count) in [(0, 5001), (5000, 1), (5001, 0), (1, u64::MAX)] {
        assert!(is_refused(|| {
            let _ = file.read(&place, from, count, |_| ());
        }));
    }
    file.read(&place, 5000, 0, |_| panic!()).unwrap();

    // Without room, nothing may be written. It would go to somebody else's slots.
    let mut writing = pages.start();
    assert!(is_refused(|| file.write(&mut writing, b"1").unwrap()));
    let mut writing = pages.start();
    pages.reserve(&mut writing, Room::For(10)).unwrap();
    let too_much = vec![1; SLOT_DATA + 1];
    assert!(is_refused(|| file.write(&mut writing, &too_much).unwrap()));
    // Nothing can follow half a piece.
    let mut writing = pages.start();
    pages.reserve(&mut writing, Room::For(10)).unwrap();
    file.write(&mut writing, b"12345").unwrap();
    assert!(is_refused(|| file.write(&mut writing, b"6").unwrap()));
    assert!(is_refused(|| drop(pages.start().finish())));
}

#[test]
fn wrong_blocks_are_noticed() {
    let disk = new_disk();
    let pages = open(&disk).unwrap();
    let place = save(&pages, &Random(1).bytes(2 * PIECE));
    let mut file = pages.open_file().unwrap();
    let good = disk.read(PAGES);
    let start = usize::try_from(position(&place, 0)).unwrap();
    assert_eq!(start, SLOT);
    let position = |block: usize| (start + block * BLOCK) as u64;

    for at in (0..2 * BLOCK).step_by(7) {
        let mut bad = good.clone();
        bad[start + at] ^= 4;
        disk.overwrite(PAGES, &bad);
        // The other block is still good.
        let block = at / BLOCK;
        let other = (1 - block) * PIECE;
        file.read(&place, other as u64, 5, |_| ()).unwrap();
        expect_damage(read(&mut file, &place), position(block));
        let mut out = b"before".to_vec();
        let result = file.read_into(&place, 0, 2 * PIECE, &mut out);
        expect_damage(result, position(block));
        assert_eq!(out, b"before");
    }

    // Undamaged blocks, but in the wrong place or from someone else.
    let swap = |bytes: &mut Vec<u8>, other: &[u8]| {
        bytes[start..start + BLOCK].copy_from_slice(other);
    };
    let mut bad = good.clone();
    swap(&mut bad, &good[start + BLOCK..start + 2 * BLOCK]);
    disk.overwrite(PAGES, &bad);
    expect_damage(read(&mut file, &place), position(0));
    let mut other = [0; BLOCK];
    write_block(&mut other, OWNER, 0, b"other");
    swap(&mut bad, &other);
    disk.overwrite(PAGES, &bad);
    expect_damage(read(&mut file, &place), position(0));
    // The file was cut off by something else.
    disk.overwrite(PAGES, &good[..start + BLOCK]);
    expect_damage(read(&mut file, &place), position(0));
}

#[test]
fn places_are_found_again() {
    let disk = new_disk();
    let mut pages = open(&disk).unwrap();
    let wall = save(&pages, b"wall");
    let hole = save(&pages, b"hole");
    let (mut kept, mut before) = (Vec::new(), Vec::new());
    for size in [1, PIECE, PIECE + 1, SLOT_DATA, SLOT_DATA + 1, 9 * SLOT_DATA] {
        let bytes = Random(size as u64).bytes(size);
        let place = save(&pages, &bytes);
        let mut written = Vec::new();
        let info = place.info();
        info.write(&mut written);
        assert_eq!(written.len(), place.info_length());
        assert_eq!((info.owner(), info.size()), (place.owner(), size as u64));
        assert_eq!(PlaceInfo::read(&mut Input(&written)), Ok(info));
        kept.push((written, bytes));
        before.push(place);
    }
    drop((wall, hole, before));

    pages = open(&disk).unwrap();
    assert_eq!(slots_in_use(&pages), 0);
    let mut file = pages.open_file().unwrap();
    let mut places = Vec::new();
    for (written, bytes) in &kept {
        let info = PlaceInfo::read(&mut Input(written)).unwrap();
        let place = pages.claim(&info).unwrap();
        assert_eq!(read(&mut file, &place).unwrap(), *bytes);
        // Nobody else gets it.
        assert!(pages.claim(&info).is_none());
        places.push(place);
    }
    assert_eq!(slots_in_use(&pages), 1 + 1 + 1 + 1 + 2 + 9);
    let other = open(&disk).unwrap();
    assert!(places.iter().all(|place| pages.has(place)));
    assert!(!places.iter().any(|place| other.has(place)));
    // The first slot, and what is behind the end of the file.
    let slots = u32::try_from(pages.sizes().0 / SLOT as u64).unwrap();
    for first in [0, slots, u32::MAX] {
        assert!(other.claim(&place_info(OWNER, 1, &[(first, 1)])).is_none());
    }
}

#[test]
fn a_place_with_the_wrong_size_is_an_error() {
    let mut good = Vec::new();
    let info = place_info(OWNER, SLOT_DATA as u64 + 1, &[(5, 1), (3, 1)]);
    info.write(&mut good);
    let mut expected = Vec::new();
    expected.extend_from_slice(&77_u64.to_le_bytes());
    expected.extend_from_slice(&(SLOT_DATA as u64 + 1).to_le_bytes());
    expected.extend_from_slice(&[5_u32, 1, 3, 1].map(u32::to_le_bytes).concat());
    assert_eq!(good, expected);

    let read = |bytes: &[u8]| PlaceInfo::read(&mut Input(bytes));
    assert_eq!(read(&good), Ok(info));
    for cut in 0..good.len() {
        assert!(read(&good[..cut]).is_err(), "cut {cut}");
    }
    assert!(read(&[&good[..], &[1; 8]].concat()).is_err());
    let with_size = |size: u64| [&good[..8], &size.to_le_bytes(), &good[16..]].concat();
    assert!(read(&with_size(2 * SLOT_DATA as u64)).is_ok());
    for size in [0, SLOT_DATA as u64, 2 * SLOT_DATA as u64 + 1, u64::MAX] {
        assert!(read(&with_size(size)).is_err(), "{size}");
    }
    // Its blocks could not be numbered.
    let slots = 1 << 28;
    let size = u64::from(slots) * SLOT_DATA as u64;
    let too_large = |slots, size: u64| {
        let mut out = with_size(size);
        out.truncate(16);
        out.extend_from_slice(&[0, slots].map(u32::to_le_bytes).concat());
        read(&out)
    };
    assert!(too_large(slots, size).is_err());
    assert!(too_large(slots - 1, size - SLOT_DATA as u64).is_ok());
}

#[test]
fn only_the_room_that_is_needed_is_taken() {
    let disk = new_disk();
    let pages = open(&disk).unwrap();
    let mut file = pages.open_file().unwrap();
    let used = || slots_in_use(&pages);
    let data = SLOT_DATA as u64;

    // The size is known.
    let mut writing = pages.start();
    assert_eq!(used(), 0);
    let missing = pages.missing(&writing, Room::For(3 * data + 1));
    assert_eq!(missing, 4 * SLOT as u64);
    pages
        .reserve(&mut writing, Room::For(3 * data + 1))
        .unwrap();
    assert_eq!(
        (used(), pages.missing(&writing, Room::For(4 * data))),
        (4, 0)
    );
    // It ends sooner than it was said.
    file.write(&mut writing, &[1; 100]).unwrap();
    let small = writing.finish().after(&pages.flush().unwrap());
    assert_eq!(used(), 1);

    // It is not known.
    let mut writing = pages.start();
    pages.reserve(&mut writing, Room::AtLeast(1)).unwrap();
    assert_eq!(used(), 1 + 16);
    for _ in 0..17 {
        pages.reserve(&mut writing, Room::AtLeast(data)).unwrap();
        file.write(&mut writing, &vec![2; SLOT_DATA]).unwrap();
    }
    assert_eq!(used(), 1 + 32);
    let place = writing.finish();
    assert_eq!((used(), place.owner() == small.owner()), (1 + 17, false));

    // In a nearly full file, others may need the rest.
    let limit = pages.sizes().1 + u64::from(PLENTY) * SLOT as u64;
    pages.set_limit(limit);
    let writing = pages.start();
    let ahead = || pages.missing(&writing, Room::AtLeast(1)) / SLOT as u64;
    assert_eq!((pages.room(), ahead()), (256 * SLOT as u64, 16));
    let one = save(&pages, b"one");
    assert_eq!(ahead(), 1);

    // A place that was given up is free again, whatever became of it.
    let mut given_up = pages.start();
    pages.reserve(&mut given_up, Room::For(9 * data)).unwrap();
    assert_eq!(used(), 1 + 17 + 1 + 9);
    drop((given_up, one, small));
    assert_eq!(used(), 17);
    drop(place);
    assert_eq!(used(), 0);

    // No file can be that large.
    let mut huge = pages.start();
    for bytes in [u64::MAX, 1 << 60, 1 << 44] {
        let error = pages.reserve(&mut huge, Room::For(bytes)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
    }
    assert_eq!(room_for(0), 0);
    assert_eq!(room_for(1), SLOT as u64);
    assert_eq!(room_for(data + 1), 2 * SLOT as u64);
}

#[test]
fn the_file_grows_only_when_it_has_to() {
    let disk = new_disk();
    let pages = open(&disk).unwrap();
    let sizes = || pages.slots.counts();
    assert_eq!(sizes(), (1, 0));
    let one = pages.take(1).unwrap();
    assert_eq!(sizes(), (3, 1));
    let ten = pages.take(10).unwrap();
    assert_eq!(sizes(), (13, 1));
    drop(one);
    // It is long enough already.
    let two = pages.take(2).unwrap();
    assert_eq!(sizes(), (13, 0));
    let _more = pages.take(1).unwrap();
    assert_eq!(sizes(), (26, 12));
    drop((ten, two));

    // A failure changes nothing, and it can be tried again.
    disk.plan(Fault::Broken(1));
    assert!(pages.take(100).is_err());
    assert_eq!(sizes(), (26, 24));
    disk.plan(Fault::None);
    assert_eq!(pages.take(100).unwrap().count(), 100);
    assert_eq!(sizes(), (126, 124));
    let size = || disk.read(PAGES).len() / SLOT;
    assert_eq!(size(), 126);

    // If there is no room for that much, it takes only what it needs.
    let all = pages.take(124).unwrap();
    disk.set_capacity(disk.used() + 10 * SLOT);
    assert_eq!(pages.take(10).unwrap().count(), 10);
    assert_eq!((sizes(), size()), ((136, 10), 136));
    assert!(pages.take(11).is_err());
    disk.set_capacity(usize::MAX / 2);
    // The same with the store's own limit.
    pages.set_limit(150 * SLOT as u64 + 5);
    assert_eq!(pages.limit(), 150 * SLOT as u64);
    assert_eq!(pages.room(), 24 * SLOT as u64);
    assert_eq!(pages.take(24).unwrap().count(), 24);
    let error = pages.take(25).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    assert_eq!((sizes(), size()), ((150, 24), 150));
    drop(all);
}

#[test]
fn free_space_at_the_end_is_given_back() {
    let disk = new_disk();
    let pages = open(&disk).unwrap();
    let sizes = || pages.slots.counts();
    let low = pages.take(9).unwrap();
    let high = pages.take(90).unwrap();
    assert_eq!(sizes(), (100, 0));
    assert!(!pages.shrink().unwrap());

    // The last slot is in use, so nothing can be cut off.
    let middle = [pages.take(1).unwrap(), pages.take(98).unwrap()];
    let last = pages.take(1).unwrap();
    drop((high, middle));
    assert_eq!(sizes(), (200, 189));
    assert!(!pages.shrink().unwrap());
    drop(last);
    while pages.shrink().unwrap() {}
    // It keeps some free slots, because they are soon needed again.
    assert_eq!(sizes(), (16, 6));
    assert_eq!(disk.read(PAGES).len(), 16 * SLOT);
    assert_eq!(pages.take(6).unwrap().runs().next().unwrap().first, 10);
    assert_eq!(low.count(), 9);

    // If it fails, the slots are still there.
    let more = pages.take(80).unwrap();
    drop(more);
    let before = sizes();
    disk.plan(Fault::Broken(1));
    assert!(pages.shrink().is_err());
    assert_eq!(sizes(), before);
}

#[test]
fn the_header_is_checked() {
    let disk = FakeDisk::new(1);
    assert!(matches!(open(&disk), Err(Error::Damaged { .. })));
    Pages::create(&disk, 1).unwrap();
    let bytes = disk.read(PAGES);
    assert_eq!(bytes.len(), SLOT);
    assert!(open(&disk).is_ok());
    let other_store = Pages::open(Arc::new(disk.clone()), 2, 0);
    assert!(matches!(other_store, Err(Error::Damaged { .. })));
    for bad in [&bytes[..100], &bytes[..0], &[7; SLOT]] {
        disk.overwrite(PAGES, bad);
        assert!(matches!(open(&disk), Err(Error::Damaged { .. })));
    }
    // Half a slot at the end is not used.
    disk.overwrite(PAGES, &[&bytes[..], &[1; 100]].concat());
    assert_eq!(open(&disk).unwrap().sizes().0, SLOT as u64);
}

#[test]
fn after_a_failed_flush_nothing_is_certain_any_more() {
    let disk = new_disk();
    let pages = open(&disk).unwrap();
    let before = save(&pages, b"before");
    let mut file = pages.open_file().unwrap();
    let _written = write(&pages, &mut file, b"new").unwrap();
    disk.plan(Fault::Forget(1));
    assert!(matches!(pages.flush(), Err(WriteError::Flush(_))));
    // The disk works again, but it has forgotten something.
    assert!(matches!(pages.flush(), Err(WriteError::Flush(_))));
    assert_eq!(read(&mut file, &before).unwrap(), b"before");

    // Whoever noticed it stops everything else.
    pages.close();
    drop(before);
    let mut writing = pages.start();
    assert!(pages.reserve(&mut writing, Room::For(1)).is_err());
    assert!(!pages.shrink().unwrap());
}

/// Whatever step fails, nothing that is there is harmed, and the same can be tried again.
#[test]
fn a_failure_at_every_step() {
    let bytes = Random(1).bytes(3 * SLOT_DATA);
    let mut failures = 0;
    for step in 1.. {
        let disk = new_disk();
        let pages = open(&disk).unwrap();
        let mut file = pages.open_file().unwrap();
        let before = save(&pages, &bytes[..SLOT_DATA + 9]);
        let used = slots_in_use(&pages);

        disk.plan(Fault::Fail(step));
        let mut writing = pages.start();
        let mut done = 0;
        let mut try_part = |writing: &mut Writing, part: &[u8]| {
            pages.reserve(writing, Room::AtLeast(part.len() as u64))?;
            file.write(writing, part)
        };
        for part in bytes.chunks(20 * PIECE) {
            // Only one step fails, so the second time works.
            if try_part(&mut writing, part).is_err() {
                assert_eq!(writing.size(), done);
                failures += 1;
                try_part(&mut writing, part).unwrap();
            }
            done += part.len() as u64;
        }
        let written = writing.finish();
        match pages.flush() {
            Ok(flushed) => {
                let place = written.after(&flushed);
                assert_eq!(read(&mut file, &place).unwrap(), bytes);
                drop(place);
            }
            Err(_) => {
                failures += 1;
                drop(written);
            }
        }
        assert_eq!(slots_in_use(&pages), used);
        assert_eq!(read(&mut file, &before).unwrap(), bytes[..SLOT_DATA + 9]);
        if disk.steps() < step {
            break;
        }
    }
    // Three writes and the flush. If the file cannot grow that much, it grows less.
    assert!(failures >= 4, "{failures}");
}

/// The power goes off at every step. What was flushed is always there, and what was not is
/// never taken for something good.
#[test]
fn a_power_cut_at_every_step() {
    let first = Random(1).bytes(SLOT_DATA + 9);
    let second = Random(2).bytes(3 * SLOT_DATA + 1);
    let mut incomplete = 0;
    let mut complete = 0;
    for step in 1.. {
        let disk = new_disk();
        let pages = open(&disk).unwrap();
        let mut file = pages.open_file().unwrap();
        // The new data goes where this was.
        let old = save(&pages, &Random(3).bytes(5 * SLOT_DATA));
        let kept = save(&pages, &first).info();
        drop(old);

        disk.plan(Fault::PowerCut(step));
        let mut writing = pages.start();
        let saved = pages
            .reserve(&mut writing, Room::For(second.len() as u64))
            .and_then(|()| file.write(&mut writing, &second));
        let is_written = saved.is_ok();
        let written = is_written.then(|| writing.finish());
        let is_flushed = pages.flush().is_ok();
        // Only this test looks at the place without a flush.
        let place = written.map(|written| written.after(&Flushed::new()));
        let info = place.map(|place| place.info());

        for seed in 0..30 {
            let disk = disk.after_power_cut(seed);
            let pages = open(&disk).unwrap();
            let mut file = pages.open_file().unwrap();
            let place = pages.claim(&kept).unwrap();
            assert_eq!(read(&mut file, &place).unwrap(), first);
            let Some(info) = &info else { continue };
            // Nothing refers to it before the flush, but even then it could not be mistaken.
            let place = pages.claim(info);
            match place.map(|place| read(&mut file, &place)) {
                Some(Ok(bytes)) => {
                    assert_eq!(bytes, second);
                    complete += 1;
                }
                Some(Err(Error::Damaged { .. })) | None if !is_flushed => incomplete += 1,
                result => panic!("step {step}, seed {seed}: {result:?}"),
            }
        }
        if is_flushed {
            break;
        }
    }
    assert!(incomplete > 5 && complete > 5, "{incomplete} {complete}");
}

/// Writes, drops, keeps and finds places again at random, and compares all of them with what
/// they should hold.
#[test]
fn random_use() {
    /// Something that is not finished, and what was written to it.
    type Half = (Writing, Vec<u8>);
    for seed in 0..60 {
        let mut random = Random(seed);
        let mut disk = new_disk();
        let mut pages = open(&disk).unwrap();
        let mut file = pages.open_file().unwrap();
        let mut places: Vec<(Place, Vec<u8>)> = Vec::new();
        let mut half: Vec<Half> = Vec::new();
        for _ in 0..150 {
            match random.below(100) {
                0..35 => half.push((pages.start(), Vec::new())),
                35..70 if !half.is_empty() => {
                    let at = random.below(half.len());
                    let (writing, bytes) = &mut half[at];
                    let is_last = random.chance(40);
                    let mut part = vec![0; random.below(40) * PIECE];
                    if is_last || part.is_empty() {
                        part.resize(part.len() + 1 + random.below(PIECE), 0);
                    }
                    part.fill_with(|| random.next().to_le_bytes()[0]);
                    let ends = !part.len().is_multiple_of(PIECE);
                    let size = part.len() as u64;
                    let room = [Room::For(size), Room::AtLeast(size)][random.below(2)];
                    pages.reserve(writing, room).unwrap();
                    file.write(writing, &part).unwrap();
                    bytes.extend_from_slice(&part);
                    if ends {
                        let (writing, bytes) = half.swap_remove(at);
                        let written = writing.finish();
                        let place = written.after(&pages.flush().unwrap());
                        places.push((place, bytes));
                    }
                }
                70..85 if !places.is_empty() => {
                    drop(places.swap_remove(random.below(places.len())));
                }
                85..90 if !half.is_empty() => {
                    drop(half.swap_remove(random.below(half.len())));
                }
                90..95 => while pages.shrink().unwrap() {},
                95.. => {
                    let kept = places.drain(..).map(|(place, bytes)| (place.info(), bytes));
                    let kept: Vec<_> = kept.collect();
                    half.clear();
                    disk = disk.after_power_cut(random.next());
                    pages = open(&disk).unwrap();
                    file = pages.open_file().unwrap();
                    let claimed = kept.into_iter().map(|(info, bytes)| {
                        let place = pages.claim(&info).expect("it was flushed");
                        (place, bytes)
                    });
                    places.extend(claimed);
                }
                _ => {}
            }
            let finished = places.iter().map(|(place, _)| place.slots().count());
            let open = half.iter().map(|(writing, _)| writing.slots().count());
            let expected = finished.chain(open).sum::<u32>();
            assert_eq!(slots_in_use(&pages), expected.into(), "seed {seed}");
            for (place, _) in &places {
                assert_eq!(
                    u64::from(place.slots().count()),
                    blocks::slots_for(place.size())
                );
            }
            if random.chance(20) {
                for (place, bytes) in &places {
                    assert_eq!(read(&mut file, place).unwrap(), *bytes, "seed {seed}");
                }
            }
        }
    }
}

/// Many threads write and read at the same time, and none gets what belongs to another.
#[test]
fn threads_do_not_disturb_each_other() {
    let disk = new_disk();
    let pages = open(&disk).unwrap();
    std::thread::scope(|scope| {
        for thread in 0..8 {
            let pages = &pages;
            scope.spawn(move || {
                let mut random = Random(thread);
                let mut file = pages.open_file().unwrap();
                let mut places: Vec<(Place, Vec<u8>)> = Vec::new();
                for _ in 0..60 {
                    let size = 1 + random.below(3 * SLOT_DATA);
                    let bytes = random.bytes(size);
                    let written = write(pages, &mut file, &bytes).unwrap();
                    places.push((written.after(&pages.flush().unwrap()), bytes));
                    if places.len() > 5 {
                        let (place, bytes) = places.swap_remove(random.below(5));
                        assert_eq!(read(&mut file, &place).unwrap(), bytes);
                    }
                }
                for (place, bytes) in places {
                    assert_eq!(read(&mut file, &place).unwrap(), bytes);
                }
            });
        }
    });
    assert_eq!(slots_in_use(&pages), 0);
}
