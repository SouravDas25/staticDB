//! The only module that touches files.
//!
//! Everything uses the [`Disk`] trait, so tests can swap in a disk that fails or
//! loses power at any step. Names are relative to the store's folder, with `/`
//! between folders.

#[cfg(any(test, feature = "testing"))]
pub mod fake;
#[cfg(test)]
mod tests;

use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// Keeps a store locked until it is dropped.
pub type Lock = Box<dyn Send>;

/// One store's folder.
pub trait Disk: Send + Sync + 'static {
    /// Makes a folder if it does not exist yet.
    fn create_folder(&self, name: &str) -> io::Result<()>;
    /// The names in a folder, without the folder's own name. `""` is the store's folder.
    fn list(&self, folder: &str) -> io::Result<Vec<String>>;
    /// Makes an empty file, replacing one with the same name.
    fn create(&self, name: &str) -> io::Result<Box<dyn DiskFile>>;
    fn open(&self, name: &str) -> io::Result<Box<dyn DiskFile>>;
    /// Renames a file, replacing one that already has the new name.
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    /// Deletes a file. It is not an error if there is none.
    fn remove(&self, name: &str) -> io::Result<()>;
    /// Makes new and changed names in a folder survive a power cut, once their files are flushed too.
    fn flush_names(&self, folder: &str) -> io::Result<()>;
    /// Locks the store, or gives `None` if it is locked already.
    fn lock(&self, name: &str) -> io::Result<Option<Lock>>;
    /// How many bytes this program could still write to the disk.
    fn free_space(&self) -> io::Result<u64>;
    /// The size of the disk, whoever uses it.
    fn total_space(&self) -> io::Result<u64>;
    /// Fills this with random bytes. They are different every time, but tests can repeat
    /// them.
    fn fill_random(&self, bytes: &mut [u8]) -> io::Result<()>;
}

pub trait DiskFile: Send {
    /// May read less than asked for. Reads nothing only at the end of the file.
    fn read_at(&self, buffer: &mut [u8], position: u64) -> io::Result<usize>;
    /// May write less than asked for.
    fn write_at(&self, bytes: &[u8], position: u64) -> io::Result<usize>;
    fn size(&self) -> io::Result<u64>;
    /// If the file gets longer, the space is reserved right away.
    fn set_size(&self, size: u64) -> io::Result<()>;
    /// Makes everything written so far survive a power cut. Its name needs [`Disk::flush_names`] too.
    fn flush(&self) -> io::Result<()>;

    fn read_exact_at(&self, mut buffer: &mut [u8], mut position: u64) -> io::Result<()> {
        while !buffer.is_empty() {
            match self.read_at(buffer, position) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(count) => {
                    buffer = &mut buffer[count..];
                    position += count as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn read_all(&self) -> io::Result<Vec<u8>> {
        let size = usize::try_from(self.size()?).map_err(io::Error::other)?;
        let mut bytes = vec![0; size];
        self.read_exact_at(&mut bytes, 0)?;
        Ok(bytes)
    }

    fn write_all_at(&self, mut bytes: &[u8], mut position: u64) -> io::Result<()> {
        while !bytes.is_empty() {
            match self.write_at(bytes, position) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => {
                    bytes = &bytes[count..];
                    position += count as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// Why something new could not be written.
#[derive(Debug)]
pub enum WriteError {
    /// Nothing that was there before has changed. It is safe to try again.
    Write(io::Error),
    /// A flush failed, so nobody knows what is on the disk.
    Flush(io::Error),
}

impl From<WriteError> for io::Error {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::Write(error) | WriteError::Flush(error) => error,
        }
    }
}

/// Why nothing can be written any more: an earlier flush failed, and the store has to be opened again.
///
/// It is the payload of the `io::Error` that everything gives from then on, so that those who only
/// see the error can tell that it is not a new problem of their own.
#[derive(Debug)]
pub struct Stopped;

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an earlier flush failed")
    }
}

impl std::error::Error for Stopped {}

/// The error that everything gives once an earlier flush has failed.
pub fn stopped() -> io::Error {
    io::Error::other(Stopped)
}

/// Whether this error only says that an earlier flush failed.
pub fn is_stopped(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<Stopped>())
}

/// Makes a file with these contents. It gets its name once it is complete, and replaces
/// a file that already has it. Afterwards, all of this survives a power cut.
pub fn create_complete(
    disk: &dyn Disk,
    name: &str,
    contents: &[u8],
) -> Result<Box<dyn DiskFile>, WriteError> {
    let folder = name.rsplit_once('/').map_or("", |(folder, _)| folder);
    let temporary = format!("{name}{UNFINISHED}");
    let file = disk.create(&temporary).map_err(WriteError::Write)?;
    file.write_all_at(contents, 0).map_err(WriteError::Write)?;
    file.flush().map_err(WriteError::Flush)?;
    disk.rename(&temporary, name).map_err(WriteError::Write)?;
    // Windows needs the first one for the new name, and Linux the second.
    file.flush().map_err(WriteError::Flush)?;
    disk.flush_names(folder).map_err(WriteError::Flush)?;
    Ok(file)
}

pub fn random<const N: usize>(disk: &dyn Disk) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    disk.fill_random(&mut bytes)?;
    Ok(bytes)
}

/// The end of a file's name until the file is complete.
const UNFINISHED: &str = ".tmp";

/// Deletes the files that [`create_complete`] left behind when a crash interrupted it.
pub fn delete_unfinished(disk: &dyn Disk, folder: &str) -> io::Result<()> {
    for name in disk.list(folder)? {
        if name.ends_with(UNFINISHED) {
            let separator = if folder.is_empty() { "" } else { "/" };
            disk.remove(&format!("{folder}{separator}{name}"))?;
        }
    }
    Ok(())
}

/// A folder on a real disk.
pub struct RealDisk {
    folder: PathBuf,
}

impl RealDisk {
    /// Uses this folder, and makes it if needed.
    pub fn new(folder: &Path) -> io::Result<Self> {
        Self::new_with(folder, flush_folder)
    }

    /// Tests use another `flush`, to see which folders are flushed.
    fn new_with(folder: &Path, mut flush: impl FnMut(&Path) -> io::Result<()>) -> io::Result<Self> {
        let disk = Self {
            folder: std::path::absolute(folder)?,
        };
        let above = disk.folder.ancestors().skip(1);
        if !disk.folder.is_dir() {
            // Nothing is made in a folder that cannot be flushed.
            if let Some(parent) = above.clone().find(|folder| folder.is_dir()) {
                flush(parent)?;
            }
            name_file(&disk.folder, fs::create_dir_all(&disk.folder))?;
        }
        // Nothing is put into the folder before all names above it are safe. So if it is empty, they
        // may be new, also if the program that made them has ended since.
        if disk.list("").is_ok_and(|names| !names.is_empty()) {
            return Ok(disk);
        }
        for folder in above {
            let Err(error) = flush(folder) else { continue };
            match error.kind() {
                // It may not be read, or its file system cannot flush folders. Because of the check
                // above, nothing was made in it.
                io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput => {}
                _ => return Err(error),
            }
        }
        Ok(disk)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.join(name)
    }
}

impl Disk for RealDisk {
    fn create_folder(&self, name: &str) -> io::Result<()> {
        let path = self.path(name);
        name_file(&path, fs::create_dir_all(&path))
    }

    fn list(&self, folder: &str) -> io::Result<Vec<String>> {
        let path = self.path(folder);
        let mut names = Vec::new();
        for entry in name_file(&path, fs::read_dir(&path))? {
            // The store never makes names that are not Unicode.
            if let Ok(name) = name_file(&path, entry)?.file_name().into_string() {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn create(&self, name: &str) -> io::Result<Box<dyn DiskFile>> {
        let path = self.path(name);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(true);
        Ok(Box::new(name_file(&path, options.open(&path))?))
    }

    fn open(&self, name: &str) -> io::Result<Box<dyn DiskFile>> {
        let path = self.path(name);
        let file = OpenOptions::new().read(true).write(true).open(&path);
        Ok(Box::new(name_file(&path, file)?))
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let path = self.path(to);
        name_file(&path, fs::rename(self.path(from), &path))
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        let path = self.path(name);
        match fs::remove_file(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => name_file(&path, result),
        }
    }

    fn flush_names(&self, folder: &str) -> io::Result<()> {
        flush_folder(&self.path(folder))
    }

    fn lock(&self, name: &str) -> io::Result<Option<Lock>> {
        let path = self.path(name);
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        let file = name_file(&path, options.open(&path))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Box::new(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => name_file(&path, Err(error)),
        }
    }

    fn free_space(&self) -> io::Result<u64> {
        name_file(&self.folder, fs4::available_space(&self.folder))
    }

    fn total_space(&self) -> io::Result<u64> {
        name_file(&self.folder, fs4::total_space(&self.folder))
    }

    fn fill_random(&self, bytes: &mut [u8]) -> io::Result<()> {
        getrandom::fill(bytes).map_err(|error| io::Error::other(error.to_string()))
    }
}

impl DiskFile for File {
    #[cfg(windows)]
    fn read_at(&self, buffer: &mut [u8], position: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(self, buffer, position)
    }

    #[cfg(windows)]
    fn write_at(&self, bytes: &[u8], position: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_write(self, bytes, position)
    }

    #[cfg(unix)]
    fn read_at(&self, buffer: &mut [u8], position: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(self, buffer, position)
    }

    #[cfg(unix)]
    fn write_at(&self, bytes: &[u8], position: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::write_at(self, bytes, position)
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn set_size(&self, size: u64) -> io::Result<()> {
        // Linux and others only note the new length, and the disk could be full later.
        #[cfg(unix)]
        if size > self.metadata()?.len() {
            match fs4::FileExt::allocate(self, size) {
                Err(error) if error.kind() == io::ErrorKind::Unsupported => {}
                result => return result,
            }
        }
        self.set_len(size)
    }

    fn flush(&self) -> io::Result<()> {
        self.sync_data()
    }
}

#[cfg(unix)]
fn flush_folder(path: &Path) -> io::Result<()> {
    name_file(path, File::open(path).and_then(|folder| folder.sync_all()))
}

/// Windows has no documented way to flush a folder. NTFS writes name changes to its
/// own log in order, and flushing a file flushes that log. So whoever needs a name to be
/// safe also flushes the file after it got the name.
#[cfg(windows)]
#[expect(clippy::unnecessary_wraps, reason = "it can fail on other systems")]
const fn flush_folder(_: &Path) -> io::Result<()> {
    Ok(())
}

/// Adds the path to an error, because the operating system leaves it out.
fn name_file<T>(path: &Path, result: io::Result<T>) -> io::Result<T> {
    result.map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))
}
