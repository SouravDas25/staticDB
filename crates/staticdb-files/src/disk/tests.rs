//! The same steps on a real disk and on the one for tests. They have to do the same, because
//! everything else is tested only with the second one.

use super::fake::FakeDisk;
use super::*;
use crate::{FileKind, Log, LogId, Pages, Room};
use std::sync::Arc;

/// A folder of its own, which is gone again after the test.
struct Temporary(PathBuf);

impl Temporary {
    fn new(name: &str) -> Self {
        // Several copies of the tests can run at the same time.
        let name = format!("staticdb-files-{}-{name}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        assert!(!folder.exists());
        Self(folder)
    }

    fn disk(&self) -> RealDisk {
        RealDisk::new(&self.0).unwrap()
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn on_both_disks(name: &str, test: impl Fn(Arc<dyn Disk>)) {
    test(Arc::new(FakeDisk::new(1)));
    let folder = Temporary::new(name);
    test(Arc::new(folder.disk()));
}

fn names(disk: &dyn Disk, folder: &str) -> Vec<String> {
    let mut names = disk.list(folder).unwrap();
    names.sort();
    names
}

fn contents(disk: &dyn Disk, name: &str) -> Vec<u8> {
    disk.open(name).unwrap().read_all().unwrap()
}

#[test]
fn files_come_and_go() {
    on_both_disks("names", |disk| {
        let disk = &*disk;
        disk.create_folder("wal").unwrap();
        disk.create_folder("wal").unwrap();
        assert!(names(disk, "wal").is_empty());
        create_complete(disk, "wal/1", b"one").unwrap();
        create_complete(disk, "wal/2", b"two").unwrap();
        create_complete(disk, "top", b"").unwrap();
        assert_eq!(names(disk, "wal"), ["1", "2"]);
        assert!(names(disk, "").contains(&"top".to_owned()));
        assert_eq!(contents(disk, "wal/1"), b"one");

        // A new name replaces the file that had it.
        disk.rename("wal/2", "wal/1").unwrap();
        assert_eq!(names(disk, "wal"), ["1"]);
        assert_eq!(contents(disk, "wal/1"), b"two");
        create_complete(disk, "wal/1", b"three").unwrap();
        assert_eq!(contents(disk, "wal/1"), b"three");
        assert_eq!(disk.create("wal/1").unwrap().size().unwrap(), 0);

        disk.remove("wal/1").unwrap();
        disk.remove("wal/1").unwrap();
        let error = disk.open("wal/1").err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        disk.flush_names("wal").unwrap();
        disk.flush_names("").unwrap();

        // What a crash left unfinished.
        disk.create("wal/3.tmp").unwrap();
        disk.create("4.tmp").unwrap();
        delete_unfinished(disk, "").unwrap();
        assert_eq!(names(disk, "wal"), ["3.tmp"]);
        delete_unfinished(disk, "wal").unwrap();
        assert!(names(disk, "wal").is_empty());
        assert!(names(disk, "").contains(&"top".to_owned()));
        assert!(!names(disk, "").contains(&"4.tmp".to_owned()));
    });
}

#[test]
fn a_file_is_read_and_written_anywhere() {
    on_both_disks("bytes", |disk| {
        let file = disk.create("file").unwrap();
        let other = disk.open("file").unwrap();
        file.write_all_at(b"hello", 0).unwrap();
        file.write_all_at(b"world", 10_000).unwrap();
        file.flush().unwrap();
        // Everybody who has the file open sees the same.
        assert_eq!(other.size().unwrap(), 10_005);
        let mut buffer = [9; 5];
        other.read_exact_at(&mut buffer, 10_000).unwrap();
        assert_eq!(&buffer, b"world");
        // What was never written is zero here.
        other.read_exact_at(&mut buffer, 3).unwrap();
        assert_eq!(&buffer, b"lo\0\0\0");

        let error = other.read_exact_at(&mut buffer, 10_001).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(other.read_at(&mut buffer, 20_000).unwrap(), 0);

        other.set_size(3).unwrap();
        assert_eq!(file.read_all().unwrap(), b"hel");
        other.set_size(100_000).unwrap();
        assert_eq!(file.size().unwrap(), 100_000);
        assert_eq!(file.read_all().unwrap()[..5], *b"hel\0\0");
        other.flush().unwrap();
        drop((file, other));
        assert_eq!(contents(&*disk, "file").len(), 100_000);
    });
}

#[test]
fn only_one_can_have_the_lock() {
    let folder = Temporary::new("lock");
    let (one, two) = (folder.disk(), folder.disk());
    let lock = one.lock("LOCK").unwrap().unwrap();
    assert!(two.lock("LOCK").unwrap().is_none());
    assert!(one.lock("LOCK").unwrap().is_none());
    drop(lock);
    assert!(two.lock("LOCK").unwrap().is_some());
}

#[test]
fn a_real_disk_says_how_large_it_is() {
    let folder = Temporary::new("space");
    let disk = folder.disk();
    let (free, total) = (disk.free_space().unwrap(), disk.total_space().unwrap());
    assert!(free > 0 && free <= total, "{free} {total}");
    let bytes: [u8; 32] = random(&disk).unwrap();
    assert_ne!(bytes, random::<32>(&disk).unwrap());
    // Errors say which file it was.
    let error = disk.open("missing").err().unwrap();
    assert!(error.to_string().contains("missing"), "{error}");
}

/// A log and a page file on a real disk, opened again after each round.
#[test]
fn logs_and_places_work_on_both_disks() {
    on_both_disks("whole", |disk| {
        let id = LogId {
            name: "log".to_owned(),
            kind: FileKind::Manifest,
            file_no: 0,
            store_no: 1,
        };
        Pages::create(&*disk, 1).unwrap();
        Log::create(&*disk, &id, 1, None).unwrap();
        for round in 0..5_u8 {
            // The log says where the places are, as the manifest does.
            let mut infos = Vec::new();
            let (mut log, ignored) = Log::open(&*disk, &id, 1, true, |group| {
                infos.push(crate::PlaceInfo::read(&mut staticdb_types::Input(
                    group.entries,
                ))?);
                Ok(())
            })
            .unwrap();
            assert_eq!((infos.len(), ignored), (round.into(), 0));

            let pages = Pages::open(Arc::clone(&disk), 1, 1 << 20).unwrap();
            let mut file = pages.open_file().unwrap();
            let mut places = Vec::new();
            for (number, info) in (0..).zip(&infos) {
                let place = pages.claim(info).unwrap();
                let mut bytes = Vec::new();
                file.read_into(&place, 0, usize::MAX, &mut bytes).unwrap();
                assert!(bytes.len() == 700_000 && bytes.iter().all(|&byte| byte == number));
                places.push(place);
            }

            let mut writing = pages.start();
            pages.reserve(&mut writing, Room::For(700_000)).unwrap();
            file.write(&mut writing, &vec![round; 700_000]).unwrap();
            let written = writing.finish();
            let place = written.after(&pages.flush().unwrap());
            log.save(|out| place.info().write(out)).unwrap();
        }
    });
}
