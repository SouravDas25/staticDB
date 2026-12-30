//! A disk in memory that can fail or lose power at any step.
//!
//! It is meant to be harsher than a real one. After a power cut, only flushed data
//! is certain. Everything else may be there completely, partly or not at all, and
//! space that was never written can hold garbage. A name is only certain once both its
//! folder and its file were flushed, because Linux needs the first and Windows the second.

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use staticdb_types::testing::Random;

use super::{Disk, DiskFile, Lock};

/// The smallest piece that is written completely or not at all.
const SECTOR: usize = 512;
/// How much of a file is copied at once when it changes.
const CHUNK: usize = 4096;

/// What goes wrong, and at which step. Every call that changes something is a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    None,
    /// The power goes off during this step. Everything after it fails.
    PowerCut(u64),
    /// This step fails. A write may still have written some of its bytes.
    Fail(u64),
    /// Like `Fail`, but a failed flush also forgets the data. The program can still
    /// read it, but it never reaches the disk. Linux can do this. Names and sizes are
    /// not forgotten, because file systems keep those in a log of their own.
    Forget(u64),
    /// Every step from this one on fails, as with a disk that breaks.
    Broken(u64),
}

/// What can be made to wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    Read,
    Write,
    Flush,
}

#[derive(Clone)]
pub struct FakeDisk(Arc<Mutex<State>>);

struct State {
    /// The files as the program sees them.
    names: BTreeMap<String, usize>,
    /// The names that survive a power cut for certain.
    saved_names: BTreeMap<String, usize>,
    /// All others, from the oldest to the newest.
    name_changes: Vec<UnsavedName>,
    files: Vec<Contents>,
    fault: Fault,
    /// These wait for a while.
    held: Vec<Work>,
    /// How many calls wait now.
    waiting: usize,
    /// Files cannot be made longer with `set_size`, as on a full disk.
    is_full: bool,
    /// How many reads still work, if not all of them do.
    reads_left: Option<u64>,
    /// How much fits on the disk.
    capacity: usize,
    steps: u64,
    flushes: u64,
    power_off: Arc<AtomicBool>,
    random: Random,
}

#[derive(Clone, Default)]
struct Contents {
    now: Bytes,
    /// What survives a power cut for certain.
    saved: Bytes,
    changes: Vec<Change>,
}

/// The bytes of a file. Copies share what is the same in both, because a page file is
/// large and tests copy it often.
#[derive(Clone, Default)]
struct Bytes {
    /// Everything after `size` is zero.
    chunks: Vec<Arc<[u8; CHUNK]>>,
    size: usize,
}

impl Bytes {
    fn new(bytes: &[u8]) -> Self {
        let mut new = Self::default();
        new.write(bytes, 0);
        new
    }

    fn read(&self, buffer: &mut [u8], position: usize) -> usize {
        let count = buffer.len().min(self.size.saturating_sub(position));
        let mut done = 0;
        while done < count {
            let (chunk, at) = ((position + done) / CHUNK, (position + done) % CHUNK);
            let part = (count - done).min(CHUNK - at);
            buffer[done..done + part].copy_from_slice(&self.chunks[chunk][at..at + part]);
            done += part;
        }
        count
    }

    fn write(&mut self, bytes: &[u8], position: usize) {
        self.resize(self.size.max(position + bytes.len()));
        let mut done = 0;
        while done < bytes.len() {
            let (chunk, at) = ((position + done) / CHUNK, (position + done) % CHUNK);
            let part = (bytes.len() - done).min(CHUNK - at);
            Arc::make_mut(&mut self.chunks[chunk])[at..at + part]
                .copy_from_slice(&bytes[done..done + part]);
            done += part;
        }
    }

    fn resize(&mut self, size: usize) {
        let chunks = size.div_ceil(CHUNK);
        if chunks > self.chunks.len() {
            self.chunks.resize(chunks, Arc::new([0; CHUNK]));
        } else {
            self.chunks.truncate(chunks);
            if size < self.size && !size.is_multiple_of(CHUNK) {
                Arc::make_mut(&mut self.chunks[chunks - 1])[size % CHUNK..].fill(0);
            }
        }
        self.size = size;
    }

    fn to_vec(&self) -> Vec<u8> {
        let mut bytes = vec![0; self.size];
        self.read(&mut bytes, 0);
        bytes
    }
}

#[derive(Clone)]
enum Change {
    Write { position: usize, bytes: Vec<u8> },
    Size(usize),
}

#[derive(Clone)]
enum NameChange {
    Add(String, usize),
    Rename(String, String, usize),
    Remove(String),
}

#[derive(Clone)]
struct UnsavedName {
    change: NameChange,
    /// The folder was flushed after this.
    is_in_folder: bool,
    /// The file was flushed after this, or one with a newer change. Windows keeps all of them in
    /// one log.
    is_in_log: bool,
}

/// What a step should do.
enum Step {
    Work,
    Fail,
    /// Start the work, then lose power.
    Interrupt,
}

impl FakeDisk {
    pub fn new(seed: u64) -> Self {
        Self::from_state(State {
            names: BTreeMap::new(),
            saved_names: BTreeMap::new(),
            name_changes: Vec::new(),
            files: Vec::new(),
            fault: Fault::None,
            held: Vec::new(),
            waiting: 0,
            is_full: false,
            reads_left: None,
            capacity: usize::MAX / 2,
            steps: 0,
            flushes: 0,
            power_off: Arc::default(),
            random: Random(seed),
        })
    }

    fn from_state(state: State) -> Self {
        Self(Arc::new(Mutex::new(state)))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// Plans a fault. Steps are counted from here on.
    pub fn plan(&self, fault: Fault) {
        let mut state = self.state();
        state.fault = fault;
        state.steps = 0;
    }

    pub fn fail_growth(&self, is_full: bool) {
        self.state().is_full = is_full;
    }

    /// This many reads still work, and all others fail. With `None`, all of them work again.
    pub fn fail_reads_after(&self, count: Option<u64>) {
        self.state().reads_left = count;
    }

    /// Lets this many bytes fit on the disk.
    pub fn set_capacity(&self, bytes: usize) {
        self.state().capacity = bytes;
    }

    /// How many bytes all files have together.
    pub fn used(&self) -> usize {
        self.state().used()
    }

    pub fn steps(&self) -> u64 {
        self.state().steps
    }

    pub fn flushes(&self) -> u64 {
        self.state().flushes
    }

    /// Until this is dropped, writing and flushing wait.
    pub fn hold(&self) -> impl Drop {
        self.hold_only(&[Work::Write, Work::Flush])
    }

    /// Until this is dropped, these wait. Only one can be there at a time.
    pub fn hold_only(&self, work: &[Work]) -> impl Drop + use<> {
        struct Held(FakeDisk);
        impl Drop for Held {
            fn drop(&mut self) {
                self.0.state().held.clear();
            }
        }
        self.state().held = work.to_vec();
        Held(self.clone())
    }

    /// How many calls wait because the disk is held.
    pub fn waiting(&self) -> usize {
        self.state().waiting
    }

    /// The same as [`FakeDisk::state`], once this kind of work is not held.
    fn state_for(&self, work: Work) -> MutexGuard<'_, State> {
        let mut state = self.state();
        if state.held.contains(&work) {
            state.waiting += 1;
            while state.held.contains(&work) {
                drop(state);
                std::thread::sleep(std::time::Duration::from_millis(1));
                state = self.state();
            }
            state.waiting -= 1;
        }
        state
    }

    pub fn power_is_off(&self) -> bool {
        self.state().power_is_off()
    }

    /// From now on, the power goes off for all of these disks at once.
    pub fn share_power(disks: &[Self]) {
        let power_off = Arc::<AtomicBool>::default();
        for disk in disks {
            disk.state().power_off = Arc::clone(&power_off);
        }
    }

    /// The disk as another program would find it after this one was killed. The
    /// operating system still has everything, but unflushed data is still at risk.
    pub fn after_kill(&self) -> Self {
        let state = self.state();
        assert!(!state.power_is_off());
        Self::from_state(State {
            names: state.names.clone(),
            saved_names: state.saved_names.clone(),
            name_changes: state.name_changes.clone(),
            files: state.files.clone(),
            fault: Fault::None,
            held: Vec::new(),
            waiting: 0,
            is_full: false,
            reads_left: None,
            capacity: state.capacity,
            steps: 0,
            flushes: 0,
            power_off: Arc::default(),
            random: state.random.clone(),
        })
    }

    /// The disk after a power cut. Another seed gives another possible outcome.
    pub fn after_power_cut(&self, seed: u64) -> Self {
        let state = self.state();
        let mut random = Random(seed);

        // Name changes reach the disk in order, but the last ones can be missing.
        let mut names = state.saved_names.clone();
        let kept = random.below(state.name_changes.len() + 1);
        for unsaved in &state.name_changes[..kept] {
            unsaved.change.apply(&mut names);
        }

        // Sometimes nearly everything made it to the disk, sometimes nearly nothing.
        let percent = [0, 10, 50, 90, 100][random.below(5)];
        let files: Vec<_> = state
            .files
            .iter()
            .map(|file| {
                let bytes = file.after_power_cut(percent, &mut random);
                Contents {
                    now: bytes.clone(),
                    saved: bytes,
                    changes: Vec::new(),
                }
            })
            .collect();
        Self::from_state(State {
            saved_names: names.clone(),
            names,
            name_changes: Vec::new(),
            files,
            fault: Fault::None,
            held: Vec::new(),
            waiting: 0,
            is_full: false,
            reads_left: None,
            capacity: state.capacity,
            steps: 0,
            flushes: 0,
            power_off: Arc::default(),
            // Never the same numbers again, even if the seed is.
            random: Random(random.next() ^ state.random.clone().next()),
        })
    }

    /// What is in a file now.
    pub fn read(&self, name: &str) -> Vec<u8> {
        let state = self.state();
        state.files[state.names[name]].now.to_vec()
    }

    /// Replaces the contents of a file, as if it had always been like this.
    pub fn overwrite(&self, name: &str, bytes: &[u8]) {
        let mut state = self.state();
        let file = state.names[name];
        let bytes = Bytes::new(bytes);
        state.files[file] = Contents {
            now: bytes.clone(),
            saved: bytes,
            changes: Vec::new(),
        };
    }

    pub fn delete(&self, name: &str) {
        let mut state = self.state();
        state.names.remove(name);
        state.saved_names.remove(name);
    }
}

impl State {
    fn power_is_off(&self) -> bool {
        self.power_off.load(Ordering::Relaxed)
    }

    fn used(&self) -> usize {
        self.names
            .values()
            .map(|&file| self.files[file].now.size)
            .sum()
    }

    /// Fails if this file cannot get this size, because the disk is full.
    fn check_room(&self, file: usize, size: usize) -> io::Result<()> {
        let grows_by = size.saturating_sub(self.files[file].now.size);
        if grows_by > 0 && self.used() + grows_by > self.capacity {
            return Err(io::ErrorKind::StorageFull.into());
        }
        Ok(())
    }

    fn step(&mut self) -> Step {
        if self.power_is_off() {
            return Step::Fail;
        }
        self.steps += 1;
        match self.fault {
            Fault::PowerCut(step) if step == self.steps => {
                self.power_off.store(true, Ordering::Relaxed);
                Step::Interrupt
            }
            Fault::Fail(step) | Fault::Forget(step) if step == self.steps => Step::Fail,
            Fault::Broken(step) if step <= self.steps => Step::Fail,
            _ => Step::Work,
        }
    }

    fn change_name(&mut self, change: NameChange) -> io::Result<()> {
        let step = self.step();
        if matches!(step, Step::Work | Step::Interrupt) {
            change.apply(&mut self.names);
            self.name_changes.push(UnsavedName {
                change,
                is_in_folder: false,
                is_in_log: false,
            });
        }
        done(&step)
    }

    /// Those that need nothing else are safe from now on.
    fn save_names(&mut self) {
        let is_safe = |name: &mut UnsavedName| name.is_in_folder && name.is_in_log;
        for unsaved in self.name_changes.extract_if(.., is_safe) {
            unsaved.change.apply(&mut self.saved_names);
        }
    }
}

impl NameChange {
    fn apply(&self, names: &mut BTreeMap<String, usize>) {
        match self {
            Self::Add(name, file) => {
                names.insert(name.clone(), *file);
            }
            Self::Rename(from, to, file) => {
                let renamed = names.remove(from);
                assert_eq!(renamed, Some(*file), "renames follow what they rename");
                names.insert(to.clone(), *file);
            }
            Self::Remove(name) => {
                names.remove(name);
            }
        }
    }

    fn folder(&self) -> &str {
        let (Self::Add(name, _) | Self::Rename(_, name, _) | Self::Remove(name)) = self;
        name.rsplit_once('/').map_or("", |(folder, _)| folder)
    }

    /// Whether this file got a name.
    fn is_for(&self, file: usize) -> bool {
        matches!(self, Self::Add(_, named) | Self::Rename(_, _, named) if *named == file)
    }
}

impl Contents {
    fn apply(bytes: &mut Bytes, change: &Change) {
        match change {
            Change::Write {
                position,
                bytes: new,
            } => bytes.write(new, *position),
            Change::Size(size) => bytes.resize(*size),
        }
    }

    fn change(&mut self, change: Change) {
        Self::apply(&mut self.now, &change);
        self.changes.push(change);
    }

    fn after_power_cut(&self, percent: usize, random: &mut Random) -> Bytes {
        let mut bytes = self.saved.clone();
        for change in &self.changes {
            match change {
                Change::Size(_) => {
                    if random.chance(percent) {
                        Self::apply(&mut bytes, change);
                    }
                }
                Change::Write {
                    position,
                    bytes: new,
                } => {
                    let end = position + new.len();
                    // The file can already be longer although the data is missing.
                    if bytes.size < end && random.chance(50) {
                        let missing = end - bytes.size;
                        let filler = match random.chance(50) {
                            true => vec![0; missing],
                            false => random.bytes(missing),
                        };
                        bytes.write(&filler, bytes.size);
                    }
                    let mut from = *position;
                    while from < end {
                        let to = end.min((from / SECTOR + 1) * SECTOR);
                        if random.chance(percent) {
                            bytes.write(&new[from - position..to - position], from);
                        }
                        from = to;
                    }
                }
            }
        }
        bytes
    }
}

fn done(step: &Step) -> io::Result<()> {
    match step {
        Step::Work => Ok(()),
        Step::Fail | Step::Interrupt => Err(io::Error::other("the test disk failed")),
    }
}

impl Disk for FakeDisk {
    // Folders do not need to exist here.
    fn create_folder(&self, _: &str) -> io::Result<()> {
        done(&self.state().step())
    }

    fn list(&self, folder: &str) -> io::Result<Vec<String>> {
        let state = self.state();
        Ok(state
            .names
            .keys()
            .filter_map(|name| match folder {
                "" => Some(name.as_str()),
                _ => name.strip_prefix(folder)?.strip_prefix('/'),
            })
            .filter(|name| !name.contains('/'))
            .map(str::to_owned)
            .collect())
    }

    fn create(&self, name: &str) -> io::Result<Box<dyn DiskFile>> {
        let mut state = self.state();
        let file = state.files.len();
        state.files.push(Contents::default());
        state.change_name(NameChange::Add(name.to_owned(), file))?;
        Ok(Box::new(FakeFile {
            disk: self.clone(),
            file,
        }))
    }

    fn open(&self, name: &str) -> io::Result<Box<dyn DiskFile>> {
        let file = *self
            .state()
            .names
            .get(name)
            .ok_or(io::ErrorKind::NotFound)?;
        Ok(Box::new(FakeFile {
            disk: self.clone(),
            file,
        }))
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let mut state = self.state();
        let file = *state.names.get(from).ok_or(io::ErrorKind::NotFound)?;
        state.change_name(NameChange::Rename(from.to_owned(), to.to_owned(), file))
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        self.state()
            .change_name(NameChange::Remove(name.to_owned()))
    }

    fn flush_names(&self, folder: &str) -> io::Result<()> {
        let mut state = self.state();
        let step = state.step();
        if matches!(step, Step::Work) {
            for unsaved in &mut state.name_changes {
                unsaved.is_in_folder |= unsaved.change.folder() == folder;
            }
            state.save_names();
        }
        done(&step)
    }

    fn lock(&self, _: &str) -> io::Result<Option<Lock>> {
        Ok(Some(Box::new(())))
    }

    fn free_space(&self) -> io::Result<u64> {
        let state = self.state();
        Ok(state.capacity.saturating_sub(state.used()) as u64)
    }

    fn total_space(&self) -> io::Result<u64> {
        Ok(self.state().capacity as u64)
    }

    fn fill_random(&self, bytes: &mut [u8]) -> io::Result<()> {
        let mut state = self.state();
        bytes.fill_with(|| state.random.next().to_le_bytes()[0]);
        Ok(())
    }
}

struct FakeFile {
    disk: FakeDisk,
    file: usize,
}

impl DiskFile for FakeFile {
    fn read_at(&self, buffer: &mut [u8], position: u64) -> io::Result<usize> {
        let mut state = self.disk.state_for(Work::Read);
        if let Some(left) = &mut state.reads_left {
            let rest = left.checked_sub(1);
            *left = rest.ok_or_else(|| io::Error::other("the test disk cannot read"))?;
        }
        let position = usize::try_from(position).unwrap();
        Ok(state.files[self.file].now.read(buffer, position))
    }

    fn write_at(&self, bytes: &[u8], position: u64) -> io::Result<usize> {
        let mut state = self.disk.state_for(Work::Write);
        let end = usize::try_from(position).unwrap() + bytes.len();
        state.check_room(self.file, end)?;
        let step = state.step();
        if state.power_is_off() && matches!(step, Step::Fail) {
            return Err(io::Error::other("the test disk has no power"));
        }
        let count = match step {
            Step::Work | Step::Interrupt => bytes.len(),
            // Everything can be written and still be reported as failed.
            Step::Fail if state.random.chance(25) => bytes.len(),
            Step::Fail => state.random.below(bytes.len() + 1),
        };
        if count > 0 {
            state.files[self.file].change(Change::Write {
                position: usize::try_from(position).unwrap(),
                bytes: bytes[..count].to_vec(),
            });
        }
        done(&step).map(|()| count)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.disk.state().files[self.file].now.size as u64)
    }

    fn set_size(&self, size: u64) -> io::Result<()> {
        let mut state = self.disk.state();
        let size = usize::try_from(size).unwrap();
        if state.is_full && size > state.files[self.file].now.size {
            state.steps += 1;
            return Err(io::ErrorKind::StorageFull.into());
        }
        state.check_room(self.file, size)?;
        let step = state.step();
        if matches!(step, Step::Work | Step::Interrupt) {
            state.files[self.file].change(Change::Size(size));
        }
        done(&step)
    }

    fn flush(&self) -> io::Result<()> {
        let mut state = self.disk.state_for(Work::Flush);
        let step = state.step();
        state.flushes += 1;
        let forget = matches!((&step, state.fault), (Step::Fail, Fault::Forget(_)));
        let file = &mut state.files[self.file];
        if matches!(step, Step::Work) {
            for change in std::mem::take(&mut file.changes) {
                Contents::apply(&mut file.saved, &change);
            }
            let mut names = state.name_changes.iter();
            if let Some(last) = names.rposition(|name| name.change.is_for(self.file)) {
                for unsaved in &mut state.name_changes[..=last] {
                    unsaved.is_in_log = true;
                }
                state.save_names();
            }
        } else if forget {
            file.changes
                .retain(|change| matches!(change, Change::Size(_)));
        }
        done(&step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_flushed_data_is_certain() {
        let disk = FakeDisk::new(1);
        let file = disk.create("a").unwrap();
        disk.flush_names("").unwrap();
        file.write_all_at(&[1; 2000], 0).unwrap();
        file.flush().unwrap();
        file.write_all_at(&[2; 2000], 2000).unwrap();
        disk.create("b").unwrap();

        let (mut lost, mut kept, mut torn, mut named) = (false, false, false, false);
        for seed in 0..200 {
            let after = disk.after_power_cut(seed);
            let bytes = after.read("a");
            assert_eq!(bytes[..2000], [1; 2000]);
            let new = bytes[2000..].iter().filter(|&&byte| byte == 2).count();
            lost |= bytes.len() == 2000;
            kept |= new == 2000;
            torn |= (500..1900).contains(&new);
            named |= after.list("").unwrap().len() == 2;
        }
        assert!(lost && kept && torn && named);
    }

    #[test]
    fn a_name_needs_a_flush_of_its_folder_and_its_file() {
        let is_certain = |disk: &FakeDisk, name: &str| {
            let has_name = |seed| disk.after_power_cut(seed).state().names.contains_key(name);
            (0..50).all(has_name)
        };
        for folder_is_first in [false, true] {
            let disk = FakeDisk::new(1);
            let file = disk.create("a/b.tmp").unwrap();
            let flush = |is_folder| match is_folder {
                true => disk.flush_names("a").unwrap(),
                false => file.flush().unwrap(),
            };
            flush(true);
            flush(false);
            assert!(is_certain(&disk, "a/b.tmp"));
            disk.rename("a/b.tmp", "a/b").unwrap();
            // Neither another folder nor a file with an older name is enough.
            let other = disk.create("a/c").unwrap();
            disk.flush_names("").unwrap();
            assert!(!is_certain(&disk, "a/b"));
            flush(folder_is_first);
            assert!(!is_certain(&disk, "a/b"));
            flush(!folder_is_first);
            assert!(is_certain(&disk, "a/b") && !is_certain(&disk, "a/c"));
            // All older changes are safe together with a newer one.
            disk.remove("a/b").unwrap();
            disk.rename("a/c", "a/d").unwrap();
            disk.flush_names("a").unwrap();
            assert!(!is_certain(&disk, "a/d"));
            other.flush().unwrap();
            assert!(is_certain(&disk, "a/d"));
            assert!((0..50).all(|seed| disk.after_power_cut(seed).list("a").unwrap() == ["d"]));
        }
    }

    #[test]
    fn a_forgotten_flush_can_be_read_but_is_not_saved() {
        let disk = FakeDisk::new(1);
        let file = disk.create("a").unwrap();
        disk.flush_names("").unwrap();
        disk.plan(Fault::Forget(2));
        file.write_all_at(&[1; 100], 0).unwrap();
        assert!(file.flush().is_err());
        file.flush().unwrap();
        assert_eq!(disk.after_kill().read("a").len(), 100);
        assert_eq!(disk.after_power_cut(5).read("a").len(), 0);
    }

    #[test]
    fn copies_of_a_file_do_not_affect_each_other() {
        let mut random = Random(1);
        let (mut bytes, mut model) = (Bytes::default(), Vec::new());
        for _ in 0..500 {
            let (copy, before) = (bytes.clone(), model.clone());
            let position = random.below(3 * CHUNK);
            if random.chance(30) {
                bytes.resize(position);
                model.resize(position, 0);
            } else {
                let count = random.below(2 * CHUNK);
                let new = random.bytes(count);
                bytes.write(&new, position);
                let end = position + new.len();
                model.resize(end.max(model.len()), 0);
                model[position..end].copy_from_slice(&new);
            }
            assert!(bytes.to_vec() == model && copy.to_vec() == before);
            let mut part = vec![0; random.below(2 * CHUNK)];
            let count = bytes.read(&mut part, position);
            let start = position.min(model.len());
            assert_eq!(count, part.len().min(model.len() - start));
            assert_eq!(part[..count], model[start..start + count]);
        }
    }

    #[test]
    fn nothing_works_after_a_power_cut() {
        let disk = FakeDisk::new(1);
        let file = disk.create("a").unwrap();
        disk.plan(Fault::PowerCut(2));
        file.write_all_at(&[1; 10], 0).unwrap();
        assert!(file.flush().is_err());
        assert!(disk.power_is_off());
        assert!(file.write_all_at(&[1; 10], 10).is_err());
        assert!(file.set_size(0).is_err());
        assert!(disk.rename("a", "b").is_err());
    }
}
