//! A collection of plain bytes.

use std::sync::Arc;

use staticdb_store::{
    Address, Changes, Check, Collection, Error, List, OwnedPart, Part, ValueStream,
};
use tokio::io::AsyncRead;

/// A collection of photos, videos and other files, which are plain bytes. Made or found with
/// [`Database::files`].
///
/// It works like a [`Collection`](crate::Collection), but large files can be streamed, so that they
/// never have to fit in memory. The address of a file is a pair of its partition key and its ID, like
/// `("user1", "beach.jpg")`, or just its ID if there are no partition keys.
///
/// [`Database::files`]: crate::Database::files
#[derive(Debug, Clone)]
pub struct Files(pub(crate) Collection);

impl Files {
    /// The name that it was created with.
    #[must_use]
    pub fn name(&self) -> &str {
        self.0.name()
    }

    /// Adds a file, but only if there is none with the same keys yet. If there is one, nothing is read from
    /// the input.
    ///
    /// It is written to the disk while it arrives, so it never has to fit in memory. Nobody can see it before
    /// all of it is saved. If this fails or the caller stops waiting, nothing is left behind.
    ///
    /// Give the size if it is known. Then there is certain to be room for all of it, and a file that ends too
    /// early is noticed.
    ///
    /// Unless the size is known to be under 255 KB, it waits if too many streams are open. See
    /// [`Options::stream_memory`](crate::Options::stream_memory).
    ///
    /// ```no_run
    /// # async fn example(database: staticdb::Database) -> Result<(), staticdb::Error> {
    /// # let video: &[u8] = &[];
    /// let videos = database.files("videos", "name").await?;
    /// videos.insert("beach.mp4", video, None).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// * [`Error::Exists`]: there is one with the same keys already.
    /// * [`Error::Input`]: the input could not be read.
    /// * [`Error::Invalid`]: the file does not have the size that was given, there can never be a file
    ///   at this address, or the collection was dropped.
    /// * [`Error::TooLarge`]: the file or the address is over its limit.
    /// * [`Error::StoreFull`]: there is no room for it.
    /// * [`Error::NotSaved`]: it is safe to try again.
    /// * [`Error::ResultUnknown`]: opening the database again shows whether it was saved.
    /// * [`Error::Unavailable`]: a folder is missing, or the database is closed or has to be opened again.
    /// * [`Error::Damaged`] or [`Error::Io`]: the disk could not say whether there is one.
    pub async fn insert(
        &self,
        address: impl Into<Address<'_>>,
        file: impl AsyncRead,
        size: Option<u64>,
    ) -> Result<(), Error> {
        self.save(address.into(), file, size, true).await
    }

    /// Saves a file, whether there is one with the same keys or not. Otherwise, it is like
    /// [`Files::insert`]. Whoever reads the old one already can go on.
    ///
    /// # Errors
    ///
    /// The same as for [`Files::insert`], but never [`Error::Exists`].
    pub async fn put(
        &self,
        address: impl Into<Address<'_>>,
        file: impl AsyncRead,
        size: Option<u64>,
    ) -> Result<(), Error> {
        self.save(address.into(), file, size, false).await
    }

    /// The file at this address, or `None` if there is none. All of it is read into memory. It never
    /// waits for commits.
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`] or [`Error::TooLarge`]: there can never be a file at this address, or the
    ///   collection was dropped.
    /// * [`Error::Damaged`]: the disk no longer has what was written to it. Other files can still be
    ///   read.
    /// * [`Error::Unavailable`]: the folder that has the file is missing, or the database is closed.
    /// * [`Error::Io`]: the disk could not be read.
    pub async fn get(&self, address: impl Into<Address<'_>>) -> Result<Option<Arc<[u8]>>, Error> {
        self.0.get(address).await
    }

    /// The file at this address as a stream, or `None` if there is none. Large ones are read bit by
    /// bit. If the file is replaced or deleted meanwhile, a stream that somebody reads already goes on.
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
        self.0.get_stream(address).await
    }

    /// Deletes the file at this address, and says whether there was one.
    ///
    /// # Errors
    ///
    /// The same as for [`Collection::delete`](crate::Collection::delete).
    pub async fn delete(&self, address: impl Into<Address<'_>>) -> Result<bool, Error> {
        self.0.delete(address).await
    }

    /// The keys and sizes of all files with this partition key, sorted by ID. The files themselves are not
    /// read. Otherwise, it is like [`Collection::list`](crate::Collection::list).
    ///
    /// ```no_run
    /// # async fn example(photos: staticdb::Files) -> Result<(), staticdb::Error> {
    /// let mut all = photos.list("user1")?;
    /// while let Some(photo) = all.next().await? {
    ///     println!("{:?} has {} bytes", photo.id, photo.size);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`] or [`Error::TooLarge`]: there are no partition keys, or this can never be one, or
    ///   the collection was dropped.
    /// * [`Error::Unavailable`]: the folder with this partition key is missing, or the database is closed.
    pub fn list<'a>(&self, partition_key: impl Into<Part<'a>>) -> Result<FileList, Error> {
        self.0.list(Some(partition_key.into())).map(FileList)
    }

    /// The keys and sizes of all files, in no useful order. This reads the whole database, also what is in
    /// other collections, so it can take long.
    ///
    /// # Errors
    ///
    /// * [`Error::Invalid`]: the collection was dropped.
    /// * [`Error::Unavailable`]: a folder is missing, or the database is closed.
    pub fn list_all(&self) -> Result<FileList, Error> {
        self.0.list(None).map(FileList)
    }

    async fn save(
        &self,
        address: Address<'_>,
        file: impl AsyncRead,
        size: Option<u64>,
        is_new: bool,
    ) -> Result<(), Error> {
        let mut changes = Changes::new();
        self.add(&mut changes, address, file, size, is_new).await?;
        self.0.commit(changes).await
    }

    /// Writes this file to the disk, and adds it to a commit.
    pub(crate) async fn add(
        &self,
        changes: &mut Changes,
        address: Address<'_>,
        file: impl AsyncRead,
        size: Option<u64>,
        is_new: bool,
    ) -> Result<(), Error> {
        // All of this is checked again later. But then all of the file would have been written for nothing.
        changes.can_change(&self.0, address)?;
        if is_new && self.0.exists(address).await? {
            return Err(Error::Exists);
        }
        let upload = self.0.upload(address, file, size).await?;
        let check = if is_new { Check::IsNew } else { Check::Nothing };
        changes.set_uploaded_if(&self.0, address, upload, check)
    }
}

/// Some or all of the files in a collection. Made with [`Files::list`] or [`Files::list_all`].
pub struct FileList(List);

/// One of the files in a [`FileList`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedFile {
    /// `None` if the collection has no partition keys.
    pub partition_key: Option<OwnedPart>,
    /// Together with the partition key, this is its address.
    pub id: OwnedPart,
    /// How many bytes it has.
    pub size: u64,
}

impl FileList {
    /// The next one, or `None` at the end. After an error, the next call tries the same place again.
    ///
    /// # Errors
    ///
    /// The same as for [`List::next`](crate::List::next), but never [`Error::Struct`].
    pub async fn next(&mut self) -> Result<Option<ListedFile>, Error> {
        let file = self.0.next().await?;
        Ok(file.map(|file| ListedFile {
            partition_key: file.partition_key,
            id: file.id,
            size: file.size,
        }))
    }
}
