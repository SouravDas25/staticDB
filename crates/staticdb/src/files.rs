//! A collection of plain bytes.

use std::sync::Arc;

use crate::keys::{Address, Keys};
use staticdb_store::{Collection, Error, Upload, ValueStream};
use tokio::io::AsyncRead;

/// A collection of photos, videos and other files, which are plain bytes. Made with
/// [`Database::create_files`] or found with [`Database::files`].
///
/// It works like a [`Collection`](crate::Collection), but large files can be streamed, so that they
/// never have to fit in memory. To change something, see [`Changes`](crate::Changes).
///
/// If it has [partition keys](Keys::WithPartition), the address of a file is a partition key and a
/// key, like `("user1", "beach.jpg")`. Otherwise, it is just the key.
///
/// [`Database::create_files`]: crate::Database::create_files
/// [`Database::files`]: crate::Database::files
#[derive(Debug, Clone)]
pub struct Files(pub(crate) Collection);

impl Files {
    /// The name that it was created with.
    #[must_use]
    pub fn name(&self) -> &str {
        self.0.name()
    }

    /// What its keys are made of.
    #[must_use]
    pub const fn keys(&self) -> Keys {
        Keys::of(&self.0)
    }

    /// The file at this address, or `None` if there is none. All of it is read into memory. It never
    /// waits for commits.
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`] or [`Error::TooLarge`]: there can never be a file at this address, or the
    ///   collection was deleted.
    /// * [`Error::Damaged`]: the disk no longer has what was written to it. Other files can still be
    ///   read.
    /// * [`Error::Unavailable`]: the folder that has the file is missing, or the database is closed.
    /// * [`Error::Io`]: the disk could not be read.
    pub async fn get(&self, address: impl Into<Address<'_>>) -> Result<Option<Arc<[u8]>>, Error> {
        self.0.get(address.into()).await
    }

    /// The file at this address as a stream, or `None` if there is none. Large ones are read bit by
    /// bit. If the collection is deleted meanwhile, a stream that somebody reads already goes on.
    ///
    /// It waits if too many streams of large files are open. See
    /// [`Options::stream_memory`](crate::Options::stream_memory).
    ///
    /// # Errors
    ///
    /// The same as for [`Files::get`].
    pub async fn get_stream(
        &self,
        address: impl Into<Address<'_>>,
    ) -> Result<Option<ValueStream>, Error> {
        self.0.get_stream(address.into()).await
    }

    /// Reads a file from this stream and writes it to the disk while it arrives. Nobody can see it
    /// until it is committed with [`Changes::set_uploaded`](crate::Changes::set_uploaded).
    ///
    /// The address says on which disk it is written. If it is committed for another one after all, it
    /// may have to be copied.
    ///
    /// Give the size if it is known. Then there is certain to be room for all of it, and an upload
    /// that ends too early is noticed.
    ///
    /// Unless the size is known to be under 255 KiB, it waits if too many streams are open. See
    /// [`Options::stream_memory`](crate::Options::stream_memory).
    ///
    /// If this fails or the caller stops waiting, nothing is left behind.
    ///
    /// ```no_run
    /// # async fn example(database: staticdb::Database) -> Result<(), staticdb::Error> {
    /// # let video: &[u8] = &[];
    /// use staticdb::{Changes, Keys};
    ///
    /// let videos = database.create_files("videos", Keys::Plain).await?;
    /// let upload = videos.upload("beach.mp4", video, None).await?;
    /// let mut changes = Changes::new();
    /// changes.set_uploaded(&videos, "beach.mp4", upload)?;
    /// database.commit(changes).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// * [`Error::Input`]: the stream could not be read.
    /// * [`Error::Invalid`]: the file does not have the size that was given, there can never be a file
    ///   at this address, or the collection was deleted.
    /// * [`Error::TooLarge`]: the file or the address is over its limit.
    /// * [`Error::StoreFull`]: there is no room for it.
    /// * [`Error::NotSaved`]: it could not be written. It is safe to try again.
    /// * [`Error::Unavailable`]: a folder is missing, or the database has to be opened again.
    pub async fn upload(
        &self,
        address: impl Into<Address<'_>>,
        input: impl AsyncRead,
        size: Option<u64>,
    ) -> Result<Upload, Error> {
        self.0.upload(address.into(), input, size).await
    }
}
