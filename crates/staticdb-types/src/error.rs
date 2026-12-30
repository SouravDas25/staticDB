//! The one error type of StaticDB.

use std::fmt;
use std::io;
use std::sync::Arc;

/// Everything that can go wrong.
///
/// It can be cloned, because one failed flush is reported to every commit that
/// was waiting for it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Error {
    /// Something that was given is not allowed, such as a key, name, size or limit.
    Invalid(&'static str),
    /// The config file cannot be used. The text says where and why.
    Config(Arc<str>),
    /// The key, value or commit is over its limit.
    TooLarge(&'static str),
    /// A struct and its bytes do not fit together, for example because the collection has other
    /// structs, or a field has another type now. The text says what is wrong. The disk is not damaged,
    /// and nothing changed.
    Struct(Arc<str>),
    /// The stream that a value should come from could not be read. Nothing changed.
    Input(Arc<io::Error>),
    /// Writing failed and nothing changed. It is safe to try again.
    NotSaved(Arc<io::Error>),
    /// The commit may or may not have been saved, or the collection may or may not be there. Opening
    /// the database again settles the question. Until then, the store that a commit is for refuses
    /// new ones.
    ResultUnknown(Arc<io::Error>),
    /// The commit is based on a version of an object that is not the current one any more. Nothing
    /// changed. After reading the object again, the change can be made and tried again.
    Changed,
    /// There is an object at this address already, so it could not be added as a new one. Nothing
    /// changed.
    Exists,
    /// There is no object at this address, so it could not be changed.
    NotFound,
    /// A store that is needed for this is missing, or has stopped accepting commits. Nothing
    /// changed.
    Unavailable,
    /// The store with this number has no room for more values. Nothing changed. Deleting makes
    /// room.
    StoreFull(u32),
    /// The store with this number belongs to the database, but was not given.
    Missing(u32),
    /// Another program, or another part of this one, has the store open.
    Locked,
    /// A file does not contain what was written to it.
    Damaged {
        /// The store and its file, such as `store 2/pages.dat`. As long as nobody knows which store it
        /// is, this has the path of the folder instead. If a key makes no sense, it is the name of the
        /// collection.
        file: String,
        /// Where in the file the problem starts.
        position: u64,
        /// What is wrong.
        problem: &'static str,
    },
    /// Opening, reading or compacting failed because of the operating system or the disk.
    Io(Arc<io::Error>),
}

impl Error {
    /// Something in this file is wrong.
    #[doc(hidden)]
    #[must_use]
    pub fn damaged(file: &str, position: u64, problem: &'static str) -> Self {
        Self::Damaged {
            file: file.to_owned(),
            position,
            problem,
        }
    }

    /// If something is damaged, this adds in which folder or store.
    #[doc(hidden)]
    #[must_use]
    pub fn inside(mut self, place: &str) -> Self {
        if let Self::Damaged { file, .. } = &mut self {
            *file = format!("{place}/{file}");
        }
        self
    }

    /// The same for the store with this number.
    #[doc(hidden)]
    #[must_use]
    pub fn in_store(self, store_no: u32) -> Self {
        self.inside(&format!("store {store_no}"))
    }
}

impl From<io::Error> for Error {
    /// A stream can only give an [`io::Error`], so its real error may be inside of that.
    fn from(error: io::Error) -> Self {
        let inner = error.downcast();
        inner.unwrap_or_else(|error| Self::Io(Arc::new(error)))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(problem) | Self::TooLarge(problem) => f.write_str(problem),
            Self::Config(problem) => f.write_str(problem),
            Self::Struct(problem) => write!(f, "the struct does not fit: {problem}"),
            Self::Input(error) => write!(f, "the value could not be read: {error}"),
            Self::NotSaved(error) => write!(f, "nothing was saved: {error}"),
            Self::ResultUnknown(error) => {
                write!(f, "it may or may not have been saved: {error}")
            }
            Self::Changed => f.write_str("nothing was saved, because an object has changed since"),
            Self::Exists => {
                f.write_str("nothing was saved, because there is one with the same keys already")
            }
            Self::NotFound => f.write_str("there is none with these keys, so nothing was changed"),
            Self::Unavailable => f.write_str(
                "the database is closed, a folder is missing, or it has to be opened again",
            ),
            Self::StoreFull(store) => write!(f, "store {store} is full"),
            Self::Missing(store) => write!(f, "store {store} is missing"),
            Self::Locked => {
                f.write_str("another program, or another part of this one, has it open")
            }
            Self::Damaged {
                file,
                position,
                problem,
            } => write!(f, "{file} is damaged at byte {position}: {problem}"),
            Self::Io(error) => write!(f, "the disk could not be used: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Input(error)
            | Self::NotSaved(error)
            | Self::ResultUnknown(error)
            | Self::Io(error) => Some(error),
            _ => None,
        }
    }
}
