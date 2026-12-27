//! The only module that touches files.
//!
//! The engine uses the [`Disk`] trait, so tests can swap in a disk that fails or
//! loses power at any step. Names are relative to the store's folder, with `/`
//! between folders.

#[cfg(test)]
pub(crate) mod fake;

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// Keeps a store locked until it is dropped.
pub(crate) type Lock = Box<dyn Send>;

/// One store's folder.
pub(crate) trait Disk: Send + Sync + 'static {
    /// Makes a folder if it does not exist yet.
    fn create_folder(&self, name: &str) -> io::Result<()>;
    /// The names in a folder, without the folder's own name. `""` is the store's folder.
    fn list(&self, folder: &str) -> io::Result<Vec<String>>;
    /// Makes an empty file, replacing one with the same name.
    fn create(&self, name: &str) -> io::Result<Box<dyn DiskFile>>;
    fn open(&self, name: &str) -> io::Result<Box<dyn DiskFile>>;
    /// Renames a file, replacing one that already has the new name.
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    /// Makes new and changed names in a folder survive a power cut.
    fn flush_names(&self, folder: &str) -> io::Result<()>;
    /// Locks the store, or gives `None` if it is locked already.
    fn lock(&self, name: &str) -> io::Result<Option<Lock>>;
}

pub(crate) trait DiskFile: Send {
    /// May read less than asked for. Reads nothing only at the end of the file.
    fn read_at(&self, buffer: &mut [u8], position: u64) -> io::Result<usize>;
    /// May write less than asked for.
    fn write_at(&self, bytes: &[u8], position: u64) -> io::Result<usize>;
    fn size(&self) -> io::Result<u64>;
    fn set_size(&self, size: u64) -> io::Result<()>;
    /// Makes everything written so far survive a power cut.
    fn flush(&self) -> io::Result<()>;

    fn read_all(&self) -> io::Result<Vec<u8>> {
        let size = usize::try_from(self.size()?).map_err(io::Error::other)?;
        let mut bytes = vec![0; size];
        let mut done = 0;
        while done < size {
            match self.read_at(&mut bytes[done..], done as u64) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(count) => done += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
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

/// A folder on a real disk.
pub(crate) struct RealDisk {
    folder: PathBuf,
}

impl RealDisk {
    /// Uses this folder, and makes it if needed.
    pub fn new(folder: &Path) -> io::Result<Self> {
        let disk = Self {
            folder: std::path::absolute(folder)?,
        };
        if !disk.folder.is_dir() {
            name_file(&disk.folder, fs::create_dir_all(&disk.folder))?;
            if let Some(parent) = disk.folder.parent() {
                flush_folder(parent)?;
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
/// own log in order, and flushing a file flushes that log. Every new file is flushed
/// again before a commit in it is confirmed, so its name is on disk by then.
#[cfg(windows)]
#[expect(clippy::unnecessary_wraps, reason = "it can fail on other systems")]
const fn flush_folder(_: &Path) -> io::Result<()> {
    Ok(())
}

/// Adds the path to an error, because the operating system leaves it out.
fn name_file<T>(path: &Path, result: io::Result<T>) -> io::Result<T> {
    result.map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))
}
