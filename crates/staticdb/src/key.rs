//! What can be a partition key or an ID.

use staticdb_store::{Error, Holds, KeyField, KeyType, Kind, Part};

/// The types of partition keys and IDs: text is a `String`, bytes are a `Vec<u8>` or `[u8; N]`, and numbers
/// are `i8` to `i64` and `u8` to `u64`.
///
/// Lists are sorted by the size of the numbers, or by the bytes of the text. A number over `i64::MAX`
/// is [`Error::Invalid`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be a partition key or an ID",
    note = "these can: `String`, `Vec<u8>`, `[u8; N]`, `i8` to `i64` and `u8` to `u64`"
)]
pub trait AsKey {
    /// How it is written in an address, like `&str` for a `String`.
    type Borrowed<'a>;
    /// Whether it is text, a number or bytes.
    const TYPE: KeyType;

    /// Itself as it is written in an address.
    fn as_key(&self) -> Self::Borrowed<'_>;

    /// The same for the store.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`]: it is a number over `i64::MAX`.
    fn part(key: Self::Borrowed<'_>) -> Result<Part<'_>, Error>;
}

impl AsKey for String {
    type Borrowed<'a> = &'a str;
    const TYPE: KeyType = KeyType::Text;

    fn as_key(&self) -> &str {
        self
    }

    fn part(key: Self::Borrowed<'_>) -> Result<Part<'_>, Error> {
        Ok(Part::Text(key))
    }
}

impl AsKey for Vec<u8> {
    type Borrowed<'a> = &'a [u8];
    const TYPE: KeyType = KeyType::Bytes;

    fn as_key(&self) -> &[u8] {
        self
    }

    fn part(key: Self::Borrowed<'_>) -> Result<Part<'_>, Error> {
        Ok(Part::Bytes(key))
    }
}

impl<const N: usize> AsKey for [u8; N] {
    type Borrowed<'a> = &'a Self;
    const TYPE: KeyType = KeyType::Bytes;

    fn as_key(&self) -> &Self {
        self
    }

    fn part(key: Self::Borrowed<'_>) -> Result<Part<'_>, Error> {
        Ok(Part::Bytes(key))
    }
}

macro_rules! numbers {
    ($($number:ty)*) => {$(
        impl AsKey for $number {
            type Borrowed<'a> = Self;
            const TYPE: KeyType = KeyType::Number;

            fn as_key(&self) -> Self {
                *self
            }

            fn part(key: Self::Borrowed<'_>) -> Result<Part<'_>, Error> {
                let number = i64::try_from(key);
                let problem = "a partition key or an ID can be at most 9,223,372,036,854,775,807";
                number.map(Part::Number).map_err(|_| Error::Invalid(problem))
            }
        }
    )*};
}

numbers!(i8 i16 i32 i64 u8 u16 u32 u64);

/// Takes the place of the partition key for a struct that has none. There is no value of this type, so
/// nobody can ask for a [list](crate::Collection::list) of one partition key.
#[derive(Debug, Clone, Copy)]
pub enum NoPartitionKey {}

/// The names of the partition key and the ID of [`Files`](crate::Files), like `("user", "name")`, or only of
/// the ID, like `"name"`.
///
/// Both are text. Another type is written next to the name:
///
/// ```no_run
/// # async fn example(database: staticdb::Database) -> Result<(), staticdb::Error> {
/// use staticdb::KeyType;
///
/// let photos = database.files("photos", ("user", ("photo_id", KeyType::Number))).await?;
/// let photo = photos.get(("user1", 17)).await?;
/// # Ok(())
/// # }
/// ```
pub trait FileKeys {
    #[doc(hidden)]
    fn kind(self) -> Kind;
}

impl FileKeys for &str {
    fn kind(self) -> Kind {
        files(None, self.field())
    }
}

impl FileKeys for (&str, KeyType) {
    fn kind(self) -> Kind {
        files(None, self.field())
    }
}

impl<P: KeyName, I: KeyName> FileKeys for (P, I) {
    fn kind(self) -> Kind {
        files(Some(self.0.field()), self.1.field())
    }
}

const fn files(partition_key: Option<KeyField>, id: KeyField) -> Kind {
    let holds = Holds::Files;
    Kind {
        holds,
        partition_key,
        id,
    }
}

/// The name of one key, with its type if it is not text. Programs cannot see it.
pub trait KeyName {
    fn field(self) -> KeyField;
}

impl KeyName for &str {
    fn field(self) -> KeyField {
        (self, KeyType::Text).field()
    }
}

impl KeyName for (&str, KeyType) {
    fn field(self) -> KeyField {
        let (name, ty) = (self.0.into(), self.1);
        KeyField { name, ty }
    }
}
