"""StaticDB: a key-value store that never loses a confirmed commit.

Programs save the objects of a dataclass in a `Collection` and get objects back. Photos and other
files go to `Files`. Several `Changes` can be saved together.

    from dataclasses import dataclass
    import staticdb
    from staticdb import Key, PartitionKey

    @dataclass
    class Order:
        user: PartitionKey[str]
        id: Key[str]
        price: int

    with staticdb.open("my-data") as db:
        orders = db.create_collection("orders", Order)
        orders.put(Order("user1", "order-17", 50))
        order = orders.get(("user1", "order-17"))
        orders.delete(("user1", "order-17"))

Once a function that saves something returns, it survives a crash or power cut. Everything can be used by
several threads at once. In async programs, use `await asyncio.to_thread(orders.put, order)`.

Everything that can go wrong in the database is an `Error`. Rust programs can use the same database, and
read the same objects.
"""

import dataclasses
import io
import os
from typing import Annotated, Any, BinaryIO, Generic, NamedTuple, TypeVar, get_type_hints

import msgspec

from . import _native
from ._native import (
    ChangedError,
    DamagedError,
    Error,
    InvalidError,
    IoError,
    LockedError,
    MissingError,
    NotSavedError,
    ResultUnknownError,
    Status,
    StoreFullError,
    StructError,
    TooLargeError,
    UnavailableError,
    Upload,
    Version,
)

__all__ = [
    "Address",
    "ChangedError",
    "Changes",
    "Collection",
    "DamagedError",
    "Database",
    "Error",
    "Files",
    "Folder",
    "InvalidError",
    "IoError",
    "Key",
    "LockedError",
    "MissingError",
    "NotSavedError",
    "PartitionKey",
    "ResultUnknownError",
    "Status",
    "StoreFullError",
    "StructError",
    "TooLargeError",
    "UnavailableError",
    "Upload",
    "Version",
    "open",
]

T = TypeVar("T")
_Part = TypeVar("_Part", str, bytes)
_KEY, _PARTITION_KEY = object(), object()

Key = Annotated[_Part, _KEY]
"""Marks the field of a dataclass by which its objects are found: `id: Key[str]` or `id: Key[bytes]`."""

PartitionKey = Annotated[_Part, _PARTITION_KEY]
"""Marks the partition key of a dataclass, if it has one. All objects with the same one are on the same
SSD and can be changed together, and a `Key` only has to be unique among them."""

Address = str | bytes | tuple[str | bytes, str | bytes]
"""Where an object is. With a partition key, that is a tuple of the partition key and the key, like
`("user1", "order-17")`. Otherwise, it is just the key."""


class Folder(NamedTuple):
    """A folder for a database."""

    path: str | os.PathLike[str]
    limit: int | None = None
    """How many bytes it may take, at least 4 GiB. Without a limit, it is 80% of the disk."""


class _Objects(Generic[T]):
    """Turns the objects of a dataclass into bytes and back.

    They are MessagePack with the names of the fields, the same as for a struct in Rust."""

    def __init__(self, of: type[T]) -> None:
        if not (isinstance(of, type) and dataclasses.is_dataclass(of)):
            raise TypeError(f"{of!r} is not a dataclass")
        hints = get_type_hints(of, include_extras=True)
        fields = {field.name: hints[field.name] for field in dataclasses.fields(of)}

        def find(mark: object) -> str | None:
            found = [name for name, hint in fields.items() if mark in getattr(hint, "__metadata__", ())]
            if len(found) > 1:
                raise TypeError(f"{of.__name__} has several fields with the same kind of key: {found}")
            for name in found:
                if fields[name].__origin__ not in (str, bytes):
                    raise TypeError(f"{of.__name__}.{name} is a key, so it has to be str or bytes")
            return found[0] if found else None

        key = find(_KEY)
        if key is None:
            raise TypeError(f"{of.__name__} has no Key")
        self.of = of
        self.key = key
        self.partition_key = find(_PARTITION_KEY)
        self.decoder = msgspec.msgpack.Decoder(of)

    def address(self, object: T) -> Address:
        key = getattr(object, self.key)
        return key if self.partition_key is None else (getattr(object, self.partition_key), key)

    def to_bytes(self, object: T) -> bytes:
        if type(object) is not self.of:
            raise TypeError(f"this has to be of {self.of.__name__}, not {type(object).__name__}")
        try:
            data = msgspec.msgpack.encode(object)
        except (TypeError, ValueError, OverflowError, RecursionError) as error:
            raise StructError(str(error)) from error
        # Python does not check types. Without this, it could be saved, but never read again.
        self.from_bytes(data)
        return data

    def from_bytes(self, data: bytes) -> T:
        try:
            return self.decoder.decode(data)
        except (msgspec.MsgspecError, ValueError, RecursionError) as error:
            raise StructError(str(error)) from error


class _Stored:
    """What collections of objects and files have in common."""

    def __init__(self, native: _native.Collection) -> None:
        self._native = native

    def __repr__(self) -> str:
        return f"<{type(self).__name__} {self.name!r}>"

    @property
    def name(self) -> str:
        """The name that it was created with."""
        return self._native.name

    def delete(self, address: Address) -> None:
        """Deletes what is at this address. If there is nothing, that is not an error."""
        changes = _native.Changes()
        changes.delete(self._native, address)
        self._native.commit(changes)


class Collection(_Stored, Generic[T]):
    """A collection of objects of one dataclass, like a table. Made with `Database.create_collection`.

    The dataclass can change later. Fields that it does not have any more are ignored, and new ones need a
    default. If a field has another name or type, older objects give a `StructError`. `__post_init__` runs
    each time an object is read."""

    def __init__(self, native: _native.Collection, objects: _Objects[T]) -> None:
        super().__init__(native)
        self._objects = objects

    def get(self, address: Address) -> T | None:
        """The object at this address, or `None` if there is none."""
        data = self._native.get(address)
        return None if data is None else self._objects.from_bytes(data)

    def get_with_version(self, address: Address) -> tuple[T, Version] | None:
        """The same, and which version of the object it is, for `Collection.replace`."""
        found = self._native.get_with_version(address)
        return None if found is None else (self._objects.from_bytes(found[0]), found[1])

    def put(self, object: T) -> None:
        """Saves an object. If there is one with the same address, it is replaced.

        This is a commit of its own. To save several objects together, see `Changes`."""
        changes = Changes()
        changes.put(self, object)
        self._native.commit(changes._native)

    def replace(self, object: T, version: Version) -> None:
        """Saves an object, but only if nobody has saved or deleted it since this version was read.

        Otherwise, it raises `ChangedError`. Then read it again and try again:

            while found := orders.get_with_version(("user1", "order-17")):
                order, version = found
                order.price += 1
                try:
                    orders.replace(order, version)
                    break
                except staticdb.ChangedError:
                    pass
        """
        changes = Changes()
        changes.replace(self, object, version)
        self._native.commit(changes._native)


class Files(_Stored):
    """A collection of photos, videos and other files, which are bytes. Made with `Database.create_files`.

    Large files can be streamed, so they never have to fit in memory."""

    @property
    def has_partition_key(self) -> bool:
        """Whether the address of a file is a tuple of a partition key and a key, or just a key."""
        return self._native.has_partition_key

    def get(self, address: Address) -> bytes | None:
        """The file at this address, or `None` if there is none. All of it is read into memory."""
        return self._native.get(address)

    def get_stream(self, address: Address) -> BinaryIO | None:
        """The file at this address to read bit by bit, or `None` if there is none.

        It stays the same even if somebody replaces or deletes the file meanwhile. Use it with `with`,
        because an open one takes memory that others may wait for:

            with videos.get_stream("beach.mp4") as video:
                shutil.copyfileobj(video, output)
        """
        stream = self._native.get_stream(address)
        return None if stream is None else io.BufferedReader(_Reader(stream), _READ)

    def put(self, address: Address, data: bytes | BinaryIO) -> None:
        """Saves a file, from bytes or from an open file. If there is one with the same address, it is
        replaced. This is a commit of its own."""
        changes = Changes()
        changes.set(self, address, data if isinstance(data, bytes) else self.upload(address, data))
        self._native.commit(changes._native)

    def upload(self, address: Address, file: BinaryIO, size: int | None = None) -> Upload:
        """Writes an open file to the disk, to save it with other changes. Nobody can see it until
        it is committed with `Changes.set`.

        Give the size if it is known. Then there is certain to be room for all of it, and a file that ends
        too early is noticed."""
        return self._native.upload(address, file, size)


class Changes:
    """Changes that are saved together or not at all, with `Database.commit`.

    They can be in several collections, but all of them have to have the same partition key. In a
    collection without partition keys, the key itself counts as one.

        changes = staticdb.Changes()
        changes.put(orders, order)
        changes.delete(orders, ("user1", "order-16"))
        changes.set(photos, "user1", photo)
        db.commit(changes)
    """

    def __init__(self) -> None:
        self._native = _native.Changes()

    def put(self, collection: Collection[T], object: T) -> None:
        """Adds or replaces an object."""
        objects = collection._objects
        data = objects.to_bytes(object)
        self._native.set(collection._native, objects.address(object), data)

    def replace(self, collection: Collection[T], object: T, version: Version) -> None:
        """Replaces an object if this is still its current version when the changes are saved. Otherwise,
        none of them is saved, and the commit raises `ChangedError`. See `Collection.replace`."""
        objects = collection._objects
        data, address = objects.to_bytes(object), objects.address(object)
        # The check comes first, so the object is never replaced without it.
        self._native.check(collection._native, address, version)
        self._native.set(collection._native, address, data)

    def set(self, files: Files, address: Address, data: bytes | Upload) -> None:
        """Adds or replaces a file, from bytes or from `Files.upload`. An upload can be used once."""
        if isinstance(data, Upload):
            self._native.set_uploaded(files._native, address, data)
        else:
            self._native.set(files._native, address, data)

    def delete(self, collection: Collection[Any] | Files, address: Address) -> None:
        """Deletes an object or a file. If there is none, that is not an error."""
        self._native.delete(collection._native, address)


class Database:
    """An open database, made with `staticdb.open`. Use it with `with`, so that it is closed at the end."""

    def __init__(self, native: _native.Database) -> None:
        self._native = native

    def __enter__(self) -> "Database":
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    def create_collection(self, name: str, of: type[T]) -> Collection[T]:
        """Creates a collection for the objects of this dataclass. If there is one already with this name
        and the same kind of keys, this gives that one."""
        objects = _Objects(of)
        has_partition_key = objects.partition_key is not None
        return Collection(self._native.create_collection(name, has_partition_key), objects)

    def create_files(self, name: str, *, partition_key: bool = False) -> Files:
        """Creates a collection for files. It says whether they have a partition key and a key, like
        `("user1", "beach.jpg")`, or just a key."""
        return Files(self._native.create_collection(name, partition_key))

    def collection(self, name: str, of: type[T]) -> Collection[T] | None:
        """The collection with this name, or `None` if there is none, or if it has another kind of keys
        than this dataclass."""
        objects = _Objects(of)
        native = self._native.collection(name)
        if native is None or native.has_partition_key != (objects.partition_key is not None):
            return None
        return Collection(native, objects)

    def files(self, name: str) -> Files | None:
        """The files with this name, or `None` if there are none.

        For a collection of objects, this gives their bytes, which are MessagePack."""
        native = self._native.collection(name)
        return None if native is None else Files(native)

    def names(self) -> list[str]:
        """The names of all collections, of objects and of files, in order."""
        return self._native.names()

    def delete_collection(self, name: str) -> bool:
        """Deletes a collection and all that is in it, for ever. Gives `False` if there is none."""
        return self._native.delete_collection(name)

    def commit(self, changes: Changes) -> None:
        """Saves all of these changes together or none of them. If it fails, they can be tried again."""
        self._native.commit(changes._native)

    def compact(self) -> None:
        """Merges everything, so that replaced and deleted data takes no space any more. That goes on by
        itself all the time, so this is rarely needed. It can take long."""
        self._native.compact()

    def set_limit(self, store: int, limit: int) -> None:
        """Changes how many bytes the store with this number may take, at least 4 GiB."""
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

    A process that was forked cannot use it. Open it in the process that needs it.

    - `largest_value`: the largest file or object in bytes, 1 GiB by default.
    - `stream_memory`: how much memory all streams can take together, 256 MiB by default.
    - `stream_buffer`: how much a stream reads or writes at once, 255 KiB by default.
    - `cache_memory`: how much memory each folder can take to keep what was read or saved, 256 MiB by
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
