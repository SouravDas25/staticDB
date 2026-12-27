//! The one error type of the engine.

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
    /// The key, data type or changes are not allowed.
    Invalid(&'static str),
    /// The key or commit is over its limit.
    TooLarge(&'static str),
    /// Writing failed and nothing changed. It is safe to try again.
    NotSaved(Arc<io::Error>),
    /// The commit may or may not have been saved. The store refuses new commits
    /// until it is opened again, which settles the question.
    ResultUnknown(Arc<io::Error>),
    /// The store has stopped accepting commits. Reads still work.
    Unavailable,
    /// Another program, or another part of this one, has the store open.
    Locked,
    /// A file does not contain what was written to it.
    Damaged {
        /// The file, relative to the store's folder.
        file: String,
        /// Where in the file the problem starts.
        position: u64,
        /// What is wrong.
        problem: &'static str,
    },
    /// Opening the store failed because of the operating system or the disk.
    Io(Arc<io::Error>),
}

impl Error {
    pub(crate) fn damaged(file: &str, position: usize, problem: &'static str) -> Self {
        Self::Damaged {
            file: file.to_owned(),
            position: position as u64,
            problem,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(Arc::new(error))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(problem) | Self::TooLarge(problem) => f.write_str(problem),
            Self::NotSaved(error) => write!(f, "nothing was saved: {error}"),
            Self::ResultUnknown(error) => {
                write!(f, "the commit may or may not have been saved: {error}")
            }
            Self::Unavailable => {
                f.write_str("the store has stopped accepting commits and must be opened again")
            }
            Self::Locked => f.write_str("the store is already open"),
            Self::Damaged {
                file,
                position,
                problem,
            } => write!(f, "{file} is damaged at byte {position}: {problem}"),
            Self::Io(error) => write!(f, "the store could not be opened: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotSaved(error) | Self::ResultUnknown(error) | Self::Io(error) => Some(error),
            _ => None,
        }
    }
}
