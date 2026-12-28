//! A collection as programs use it.

use std::fmt;

use crate::collections::{Entry, Keys};

/// A collection of objects, like a table. Made with `Database::create_collection` or found with
/// `Database::collection`.
///
/// Cloning it is cheap, and it can be kept for as long as the program likes. It does not keep the
/// database open.
#[derive(Clone)]
pub struct Collection {
    entry: Entry,
}

impl Collection {
    pub(crate) const fn new(entry: Entry) -> Self {
        Self { entry }
    }

    #[cfg(test)]
    pub(crate) const fn entry(&self) -> &Entry {
        &self.entry
    }

    /// The name that it was created with.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.entry.name
    }

    /// What its keys are made of.
    #[must_use]
    pub const fn keys(&self) -> Keys {
        self.entry.keys
    }
}

impl fmt::Debug for Collection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = f.debug_struct("Collection");
        out.field("name", &self.name()).field("keys", &self.keys());
        out.finish_non_exhaustive()
    }
}
