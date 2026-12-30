"""StaticDB: a key-value store that never loses a confirmed commit.

Programs save the objects of a dataclass in a `Collection` and get objects back. Photos and other
files go to `Files`. A `Transaction` saves several changes together.

    from dataclasses import dataclass
    import staticdb

    @dataclass
    class Order:
        user: str
        order_id: int
        price: int

    with staticdb.open("my-data") as db:
        orders = db.collection("orders", Order, partition_key="user", id="order_id")
        orders.insert(Order("user1", 17, 50))
        order = orders.get(user="user1", order_id=17)
        orders.update(user="user1", order_id=17, set={"price": 60})
        for order in orders.list(user="user1"):
            print(order)
        orders.delete(user="user1", order_id=17)

Once a function that saves something returns, it survives a crash or power cut. Everything can be used by
several threads at once. In async programs, use `await asyncio.to_thread(orders.put, order)`.

Everything that can go wrong in the database is an `Error`. Rust programs can use the same database, and
read the same objects.
"""

import contextlib
import dataclasses
import io
import os
from collections.abc import Callable, Iterator, Mapping, Set
from typing import Annotated, Any, BinaryIO, Generic, NamedTuple, TypeVar, get_type_hints

import msgspec

from . import _native
from ._native import (
    ChangedError,
    ConfigError,
    DamagedError,
    Error,
    ExistsError,
    InvalidError,
    IoError,
    LockedError,
    MissingError,
    NotFoundError,
    NotSavedError,
    ResultUnknownError,
    Status,
    StoreFullError,
    StructError,
    TooLargeError,
    UnavailableError,
    Version,
)

__all__ = [
    "ChangedError",
    "Collection",
    "ConfigError",
    "DamagedError",
    "Database",
    "Error",
    "ExistsError",
    "Files",
    "Folder",
    "InvalidError",
    "IoError",
    "LockedError",
    "MissingError",
    "NotFoundError",
    "NotSavedError",
    "ResultUnknownError",
    "Status",
    "StoreFullError",
    "StructError",
    "TooLargeError",
    "Transaction",
    "UnavailableError",
    "Version",
    "open",
]

T = TypeVar("T")
_Key = str | int | bytes
_Address = tuple[_Key | None, _Key]
_Field = tuple[str, type[_Key]]


class Folder(NamedTuple):
    """A folder for a database."""

    path: str | os.PathLike[str]
    limit: int | None = None
    """How many bytes it may take, at least 4 GB. Without a limit, it is 80% of the disk."""


def _read(decoder: "msgspec.msgpack.Decoder[T]", data: bytes) -> T:
    try:
        return decoder.decode(data)
    except (msgspec.MsgspecError, ValueError, RecursionError) as error:
        raise StructError(str(error)) from error


class _Objects(Generic[T]):
    """Turns the objects of a dataclass into bytes and back.

    They are MessagePack with the names of the fields, the same as for a struct in Rust."""

    # The value of each field stays as it is, byte by byte.
    fields = msgspec.msgpack.Decoder(dict[str, msgspec.Raw])
    numbers = msgspec.msgpack.Decoder(list[Annotated[int, msgspec.Meta(ge=0, le=255)]])

    def __init__(self, of: type[T]) -> None:
        if not (isinstance(of, type) and dataclasses.is_dataclass(of)):
            raise TypeError(f"{of!r} is not a dataclass")
        hints = get_type_hints(of)
        self.of = of
        self.types = {field.name: hints[field.name] for field in dataclasses.fields(of)}
        self.bytes = {name for name, type_ in self.types.items() if type_ in (bytes, bytes | None)}
        self.decoder = msgspec.msgpack.Decoder(of)

    def key(self, name: str | None) -> tuple[str, Any] | None:
        if name is None:
            return None
        if name not in self.types:
            raise TypeError(f"{self.of.__name__} has no field {name}")
        return name, self.types[name]

    def to_bytes(self, object: T | dict[str, Any], lists: Set[str] = frozenset()) -> bytes:
        try:
            data = msgspec.msgpack.encode(object)
        except (TypeError, ValueError, OverflowError, RecursionError) as error:
            raise StructError(str(error)) from error
        # Python does not check types. Without this, it could be saved, but never read again.
        self.from_bytes(data, lists)
        return data

    def from_bytes(self, data: bytes, lists: Set[str] | None = None) -> T:
        """Rust saves a `Vec<u8>` as a list of numbers. The fields in `lists` can be one, by default all that
        are bytes."""
        try:
            return _read(self.decoder, data)
        except StructError:
            lists = self.bytes if lists is None else lists
            fields = _read(self.fields, data) if lists else {}
            found = {}
            for name in lists & fields.keys():
                with contextlib.suppress(msgspec.MsgspecError):
                    found[name] = bytes(self.numbers.decode(fields[name]))
            if not found:
                raise
        return _read(self.decoder, msgspec.msgpack.encode({**fields, **found}))

    def change(self, data: bytes, set: Mapping[str, Any]) -> bytes:
        """Changes only these fields. Also those that the class does not know are kept."""
        # Only what is there already can be from Rust.
        return self.to_bytes({**_read(self.fields, data), **set}, self.bytes - set.keys())


class _Stored(Generic[T]):
    """What collections of objects and of files have in common."""

    def __init__(self, native: _native.Collection) -> None:
        self._native = native
        self._keys = dict(key for key in native.keys if key)

    def __repr__(self) -> str:
        return f"<{type(self).__name__} {self.name!r}>"

    @property
    def name(self) -> str:
        """The name that it was created with."""
        return self._native.name

    def delete(self, /, **where: _Key) -> bool:
        """Deletes the one with these keys, and says whether there was one."""
        return self._native.delete(self._address(where))

    def _ready(self, value: T, size: int | None, where: Mapping[str, Any]) -> tuple[_Address, bytes | BinaryIO]:
        """Where a value belongs, and what the store gets for it."""
        raise NotImplementedError

    def _address(self, where: Mapping[str, Any]) -> _Address:
        if where.keys() != self._keys.keys():
            raise TypeError(f"{self.name} needs {' and '.join(self._keys)}")
        *partition_key, id = (self._key(name, where[name]) for name in self._keys)
        return (partition_key[0] if partition_key else None, id)

    def _key(self, name: str, value: _Key) -> _Key:
        type_ = self._keys[name]
        if type(value) is not type_:
            raise TypeError(f"{name} has to be {type_.__name__}, not {type(value).__name__}")
        if isinstance(value, int) and not -(2**63) <= value < 2**63:
            raise InvalidError(f"{name} has to be between -2^63 and 2^63 - 1")
        return value

    def _list(self, where: Mapping[str, Any]) -> _native.List:
        *partition_key, _ = self._keys
        if where and [*where] != partition_key:
            by = f"by {partition_key[0]} or " if partition_key else ""
            raise TypeError(f"{self.name} can only be listed {by}as a whole")
        return self._native.list(*(self._key(name, value) for name, value in where.items()))


class Collection(_Stored[T]):
    """A collection of objects of one dataclass, like a table. Made with `Database.collection`.

    The dataclass can change later. Fields that it does not have any more are ignored, and new ones need a
    default. If a field has another name or type, older objects give a `StructError`. `__post_init__` runs
    each time an object is read."""

    def __init__(self, native: _native.Collection, objects: _Objects[T]) -> None:
        super().__init__(native)
        self._objects = objects

    def get(self, /, **where: _Key) -> T | None:
        """The object with these keys, or `None` if there is none:

            order = orders.get(user="user1", order_id=17)
        """
        data = self._native.get(self._address(where))
        return None if data is None else self._objects.from_bytes(data)

    def get_with_version(self, /, **where: _Key) -> tuple[T, Version] | None:
        """The same, and which version of the object it is, for `Collection.replace`."""
        found = self._native.get_with_version(self._address(where))
        return None if found is None else (self._objects.from_bytes(found[0]), found[1])

    def list(self, /, **where: _Key) -> Iterator[T]:
        """All objects with this partition key, sorted by ID: `orders.list(user="user1")`.

        Without it, everything in the collection in any order. That reads the whole database.

        What is saved or deleted meanwhile can be in it or not. The end only comes after everything else. After
        an error, `next` goes on, and an object that does not fit the dataclass gives a `StructError` once."""
        # A generator would end after the first error, and look complete.
        return map(self._objects.from_bytes, self._list(where))

    def insert(self, object: T) -> None:
        """Saves a new object. If there is one with the same keys already, it raises `ExistsError`."""
        with _transaction(self._native.commit) as t:
            t.insert(self, object)

    def put(self, object: T) -> None:
        """Saves an object. If there is one with the same keys already, it is replaced."""
        with _transaction(self._native.commit) as t:
            t.put(self, object)

    def update(self, /, *, set: Mapping[str, Any], **where: _Key) -> None:
        """Changes some fields of an object, and leaves all others as they are:

            orders.update(user="user1", order_id=17, set={"price": 60})

        If somebody else changes other fields at the same time, both changes are kept. If there is no such
        object, it raises `NotFoundError`. For a change that depends on the old value, see `replace`."""
        while True:
            try:
                with _transaction(self._native.commit) as t:
                    t.update(self, set=set, **where)
                return
            except ChangedError:
                pass

    def replace(self, object: T, version: Version) -> None:
        """Saves an object, but only if nobody has saved or deleted it since this version was read.

        Otherwise, it raises `ChangedError`. Then read it again and try again:

            while found := orders.get_with_version(user="user1", order_id=17):
                order, version = found
                order.price += 1
                try:
                    orders.replace(order, version)
                    break
                except staticdb.ChangedError:
                    pass
        """
        with _transaction(self._native.commit) as t:
            t.replace(self, object, version)

    def _ready(self, value: T, size: int | None, where: Mapping[str, Any]) -> tuple[_Address, bytes]:
        of = self._objects.of
        if type(value) is not of:
            raise TypeError(f"this has to be of {of.__name__}, not {type(value).__name__}")
        if where or size is not None:
            raise TypeError(f"{self.name} needs only the object, which has its keys itself")
        address = self._address({name: getattr(value, name) for name in self._keys})
        return address, self._objects.to_bytes(value)


class Files(_Stored[bytes | BinaryIO]):
    """A collection of photos, videos and other files, which are bytes. Made with `Database.files`.

    Large files can be streamed, so they never have to fit in memory."""

    def get(self, /, **where: _Key) -> bytes | None:
        """The file with these keys, or `None` if there is none. All of it is read into memory:

            data = photos.get(user="user1", name="beach.jpg")
        """
        return self._native.get(self._address(where))

    def get_stream(self, /, **where: _Key) -> BinaryIO | None:
        """The file with these keys to read bit by bit, or `None` if there is none.

        It stays the same even if somebody replaces or deletes the file meanwhile. Use it with `with`,
        because an open one takes memory that others may wait for:

            with photos.get_stream(user="user1", name="beach.jpg") as photo:
                shutil.copyfileobj(photo, output)
        """
        stream = self._native.get_stream(self._address(where))
        return None if stream is None else io.BufferedReader(_Reader(stream), _READ)

    def list(self, /, **where: _Key) -> Iterator[dict[str, Any]]:
        """The keys and sizes of files, like `{"user": "user1", "name": "beach.jpg", "size": 1234}`.
        They are not read. Everything else is the same as for `Collection.list`."""
        names = [*self._keys, "size"]
        return map(lambda file: dict(zip(names, file)), self._list(where))

    def insert(self, file: bytes | BinaryIO, /, *, size: int | None = None, **where: _Key) -> None:
        """Saves a new file, from bytes or from an open file:

            photos.insert(file, user="user1", name="beach.jpg")

        If there is one with the same keys already, it raises `ExistsError`. Give the size if it is known. Then
        there is certain to be room for all of it, and a file that ends too early is noticed."""
        with _transaction(self._native.commit) as t:
            t.insert(self, file, size=size, **where)

    def put(self, file: bytes | BinaryIO, /, *, size: int | None = None, **where: _Key) -> None:
        """The same, but if there is one with the same keys already, it is replaced."""
        with _transaction(self._native.commit) as t:
            t.put(self, file, size=size, **where)

    def _ready(
        self, value: bytes | BinaryIO, size: int | None, where: Mapping[str, Any]
    ) -> tuple[_Address, bytes | BinaryIO]:
        if size is not None and isinstance(value, bytes):
            value = io.BytesIO(value)  # The store only checks the size of what it reads.
        return self._address(where), value


class Transaction:
    """Changes that are saved together or not at all. Made with `Database.transaction`.

        with db.transaction() as t:
            t.insert(orders, order)
            t.update(users, name="user1", set={"last_order": 17})
            t.insert(photos, file, user="user1", name="beach.jpg")

    They are saved at the end of the `with` block. After an exception in it, nothing is saved. Until then,
    nobody can see them, and `get` gives what was there before.

    They can be in several collections, but all of them have to have the same partition key. In a
    collection without partition keys, the ID itself counts as one. Each object can be changed only once."""

    def __init__(self, native: _native.Changes) -> None:
        self._native = native

    def insert(self, to: _Stored[T], value: T, /, *, size: int | None = None, **where: _Key) -> None:
        """Adds a new object or file. If there is one with the same keys already, nothing is saved, and the end
        raises `ExistsError`. An open file is written to the disk right away, and raises it before that."""
        address, data = to._ready(value, size, where)
        self._native.set(to._native, address, data, size, is_new=True)

    def put(self, to: _Stored[T], value: T, /, *, size: int | None = None, **where: _Key) -> None:
        """Adds or replaces an object or a file."""
        address, data = to._ready(value, size, where)
        self._native.set(to._native, address, data, size)

    def update(self, of: Collection[Any], /, *, set: Mapping[str, Any], **where: _Key) -> None:
        """Changes some fields of an object, see `Collection.update`. It is read right away. If somebody else
        changes it before the end, nothing is saved, and the end raises `ChangedError`."""
        address, objects = of._address(where), of._objects
        for name in set:
            if name in of._keys:
                raise InvalidError(f"{name} cannot change, because it says which one it is")
            if name not in objects.types:
                raise InvalidError(f"{objects.of.__name__} has no field {name}")
        data, version = of._native.get_to_change(address)
        self._native.replace(of._native, address, objects.change(data, set), version)

    def replace(self, of: Collection[T], object: T, version: Version) -> None:
        """Replaces an object. If this is not its current version at the end, nothing is saved, and the end
        raises `ChangedError`. See `Collection.replace`."""
        address, data = of._ready(object, None, {})
        self._native.replace(of._native, address, data, version)

    def delete(self, of: _Stored[Any], /, **where: _Key) -> None:
        """Deletes an object or a file. If there is none, that is not an error."""
        self._native.delete(of._native, of._address(where))


def _other_kind(native: _native.Collection) -> InvalidError:
    both = zip(("partition_key", "id"), native.keys)
    keys = " and ".join(f'{which}="{key[0]}" ({key[1].__name__})' for which, key in both if key)
    what = "files" if native.holds_files else "objects"
    return InvalidError(f"{native.name} is there already, for {what} with {keys}")


@contextlib.contextmanager
def _transaction(commit: Callable[[_native.Changes], None]) -> Iterator[Transaction]:
    changes = _native.Changes()
    try:
        yield Transaction(changes)
        commit(changes)
    finally:
        changes.end()


class Database:
    """An open database, made with `staticdb.open`. Use it with `with`, so that it is closed at the end."""

    def __init__(self, native: _native.Database) -> None:
        self._native = native

    def __enter__(self) -> "Database":
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    def collection(
        self, name: str, of: type[T], *, partition_key: str | None = None, id: str | None = None
    ) -> Collection[T]:
        """Finds a collection for the objects of this dataclass, or makes it:

            orders = db.collection("orders", Order, partition_key="user", id="order_id")

        These are the names of fields that are `str`, `int` or `bytes`, and an object is found by both of them.
        All objects with the same partition key are on the same SSD, so they can be listed quickly and changed
        together. Without a partition key, the ID alone has to be unique.

        If the collection is there already, the names can be left out. They never change, so other ones are an
        `InvalidError`."""
        objects = _Objects(of)
        native = self._open(name, False, objects.key(partition_key), objects.key(id))
        found = Collection(native, objects)
        if any(objects.types.get(key) is not type_ for key, type_ in found._keys.items()):
            raise _other_kind(native)
        return found

    def files(
        self,
        name: str,
        *,
        partition_key: str | _Field | None = None,
        id: str | _Field | None = None,
    ) -> Files:
        """Finds a collection for files, or makes it: `db.files("photos", partition_key="user", id="name")`.

        The keys are text, or have another type with `id=("photo_id", int)`. Everything else is the same as for
        `Database.collection`."""
        keys = ((key, str) if isinstance(key, str) else key for key in (partition_key, id))
        return Files(self._open(name, True, *keys))

    def _open(
        self, name: str, holds_files: bool, partition_key: _Field | None, id: _Field | None
    ) -> _native.Collection:
        native = self._native.collection(name)
        for key in (partition_key, id, *(native.keys if native else ())):
            if key and key[1] not in (str, int, bytes):
                raise TypeError(f"{key[0]} is a key, so it has to be str, int or bytes")
            if key and (key[0] == "set" or key[0] == "size" and holds_files):
                raise InvalidError(f"a key cannot be called {key[0]}, because that means something else here")
        if native is None:
            if id is None:
                raise InvalidError(f'there is no {name} yet. To make it, give the name of its ID: id="..."')
            return self._native.create_collection(name, holds_files, partition_key, id)
        if native.holds_files != holds_files or (partition_key, id) not in ((None, None), native.keys):
            raise _other_kind(native)
        return native

    def names(self) -> list[str]:
        """The names of all collections, of objects and of files, in order."""
        return self._native.names()

    def drop(self, name: str) -> bool:
        """Deletes a collection and all that is in it, for ever. Gives `False` if there is none."""
        return self._native.drop(name)

    def transaction(self) -> contextlib.AbstractContextManager[Transaction]:
        """For several changes that are saved together or not at all, see `Transaction`:

            with db.transaction() as t:
                t.delete(orders, user="user1", order_id=16)
                t.insert(orders, order)
        """
        return _transaction(self._native.commit)

    def compact(self) -> None:
        """Merges everything, so that replaced and deleted data takes no space any more. That goes on by
        itself all the time, so this is rarely needed. It can take long."""
        self._native.compact()

    def set_limit(self, store: int, limit: int) -> None:
        """Changes how many bytes the store with this number may take, at least 4 GB."""
        self._native.set_limit(store, limit)

    def stores(self) -> list[Status]:
        """Numbers for monitoring, for each folder."""
        return self._native.stores()

    def missing(self) -> list[int]:
        """The numbers of the stores that were missing when the database was opened."""
        return self._native.missing()

    def close(self) -> None:
        """Saves the commits that are waiting and unlocks the folders. After that, everything raises
        `UnavailableError`, but closing it again does no harm.

        If the program ends without this, no confirmed commit is lost."""
        self._native.close()


def open(
    *folders: str | os.PathLike[str] | Folder,
    largest_value: int | None = None,
    stream_memory: int | None = None,
    stream_buffer: int | None = None,
    cache_memory: int | None = None,
    without_missing: bool = False,
) -> Database:
    """Opens the database that is spread over these folders, and makes a new one if there is none.

    Each SSD should have one of them. Which folder has what is decided when the database is made, and never
    changes. So it always needs the same folders, and no other one can be added later.

    Instead of folders and settings, it can be a config file that ends with `.toml`, so that every program
    opens the database in the same way: `staticdb.open("shop.toml")`.

        cache_memory = "1 GB"
        folders = [
          { path = "D:/data", limit = "500 GB" },
          { path = "E:/data" },
        ]

    The settings in it have the same names as here. A path that is not a whole one begins at the folder of the
    file. 1 GB is 1,024 MB. If something in it is wrong, it raises `ConfigError`.

    A process that was forked cannot use it. Open it in the process that needs it.

    - `largest_value`: the largest file or object in bytes, 1 GB by default.
    - `stream_memory`: how much memory all streams can take together, 256 MB by default.
    - `stream_buffer`: how much a stream reads or writes at once, 255 KB by default.
    - `cache_memory`: how much memory each folder can take to keep what was read or saved, 256 MB by
      default.
    - `without_missing`: open it although some folders are missing. What is in them raises
      `UnavailableError`."""
    all = [folder if isinstance(folder, Folder) else Folder(folder) for folder in folders]
    options = (largest_value, stream_memory, stream_buffer, cache_memory, without_missing)
    return Database(_native.open(all, *options))


_READ = 256 << 10


class _Reader(io.RawIOBase):
    """Lets Python read a stream like every other file."""

    def __init__(self, stream: _native.Stream) -> None:
        self._stream = stream

    def readable(self) -> bool:
        return True

    def readinto(self, buffer: Any) -> int:
        data = self._stream.read(len(buffer))
        buffer[: len(data)] = data
        return len(data)

    def close(self) -> None:
        self._stream.close()
        super().close()
