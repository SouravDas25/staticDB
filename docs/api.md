# API

A database can be used from the [command line](#command-line), from [Python](#python) and from [Rust](#rust). All three
can open the same database, one after the other, and read what the others have saved. How to install them is in the
[README](../README.md), and how it works inside is in [Architecture](./architecture.md).

- [What all of them share](#what-all-of-them-share)
- [Command line](#command-line)
- [Python](#python)
- [Rust](#rust)
- [Errors](#errors)
- [Settings](#settings)
- [Config file](#config-file)
- [Monitoring](#monitoring)
- [Limits](#limits)

## What all of them share

**Collections.** Everything is in a collection, which is like a table. It has a name, and holds either objects or files.
An object has fields. A file is just bytes, and can be streamed.

**Partition key and ID.** They say which object is meant, for example `user` and `order_id`. Their names and types are
decided when the collection is made, and never change. All other fields can be different in every object.

| | Partition key | ID |
|---|---|---|
| Needed | No | Yes |
| What it does | Keeps everything with the same one together on one SSD | Tells apart what has the same partition key. Without partition keys, it is alone |
| What it makes possible | Quick lists, and changing several objects together | Finding one object |

A good partition key has many different values, and all that belongs to one of them fits on one SSD. A user is good, a
country is not.

| Type of a key | Command line | Python | Rust |
|---|---|---|---|
| Text | `text`, or nothing | `str` | `String` |
| Whole number, from -2^63 to 2^63 - 1 | `number` | `int` | `i8` to `i64`, `u8` to `u64` |
| Bytes | `bytes`, written like `0x0aff` | `bytes` | `Vec<u8>`, `[u8; N]` |

Every other field can be bytes too. Rust saves a `Vec<u8>` or `[u8; N]` as a list of numbers, and Python reads that as
`bytes` if it is a field of the object itself. Deeper inside, like in a list or in another struct, Rust has to save it with
the crate `serde_bytes`. Otherwise, it is a `StructError` in Python.

**Saving.** Once a function that saves something returns, or the command line says `saved`, it survives a crash or a power
cut. If it fails, nothing has changed, except after [`ResultUnknown`](#errors).

| Word | If there is one already | If there is none |
|---|---|---|
| `insert` | Error | Adds it |
| `put`, only in programs | Replaces it | Adds it |
| `update` | Changes it. If several do that at once, no change is lost | Error |
| `replace`, only in programs | Replaces it, but only if it is still the version that was read | Error |
| `delete` | Deletes it | Says so. On the command line, that is an error |

**Transactions** save several changes together or not at all. They can be in several collections, but need the same
partition key. In a collection without partition keys, the ID counts as one. Each object can be changed only once, and
nobody can see the changes before the end, not even the program itself.

**Lists** of one partition key are quick and sorted by ID. A list of a whole collection has no useful order and reads the
whole database. What is saved or deleted while a list goes on can be in it or not. Everything else is there exactly once.

## Command line

```
staticdb <folder>... new                    makes a database
staticdb <folder>...                        asks for sentences, or reads them from a file or another program
staticdb <folder>... "<sentence>"           does one sentence
staticdb <folder>... --json "<sentence>"    the same, with one JSON object in each line
```

Give one folder for each SSD, and always all of them, or a [config file](#config-file) instead: `staticdb shop.toml`. If
something fails, the exit code is not 0. Sentences from a file end at the first problem.

| Sentence | What it does |
|---|---|
| `create orders with partition key = user, id = order_id number` | Makes a collection for objects |
| `create users with id = name` | The same without a partition key |
| `create photos for files with partition key = user, id = name` | Makes a collection for files |
| `insert orders user = anna, order_id = 17, price = 50` | Adds an object |
| `get orders where user = anna, order_id = 17` | Shows one object |
| `get orders where user = anna` | Shows all with this partition key |
| `get orders` | Shows everything. It reads the whole database |
| `update orders where user = anna, order_id = 17 set price = 60` | Changes these fields, or adds them, and keeps the others |
| `delete orders where user = anna, order_id = 17` | Deletes an object or a file |
| `insert photos user = anna, name = beach.jpg from C:/beach.jpg` | Copies a file into the database |
| `get photos where user = anna, name = beach.jpg to C:/copy.jpg` | Copies it out. It never replaces a file |
| `begin`, then `commit` or `rollback` | A transaction |
| `drop orders forever` | Deletes a collection and all that is in it |
| `show collections` | All collections with their keys |
| `show status` | How full each store is |
| `compact` | Frees the space of old data right away. That also happens by itself |
| `help`, `quit` | |

**Values:**

| Written | Saved as |
|---|---|
| `50`, `2.5`, `true`, `null` | A number, true or false, nothing |
| `anna` | Text |
| `"Anna B"`, `'Anna B'` | Text. Spaces, commas and `=` need quotes |
| `"01234"` | Text, because it is in quotes |
| `["a", "b"]`, `{"city": "Dublin"}` | A list, or an object inside of the object |

- `update` does not change the type of a field: a number stays a number. But every field can become `null`.
- Only `=` works after `where`, and only with the partition key and the ID.
- With `--json`, bytes are text like `"0x0aff"`. If nothing is found, nothing is written.

[Commands](./rust-engine-design.md#commands) has the finer rules, and what it says if a sentence is wrong.

## Python

### Open and close

```python
import staticdb
from staticdb import Folder

with staticdb.open("my-data") as db:  # Makes the database if there is none. Closes it at the end.
    ...

db = staticdb.open(Folder("D:/data", limit=500 * 2**30), "E:/data", cache_memory=2**30)  # See Settings
db.close()

db = staticdb.open("shop.toml")  # The same from a config file, see there
```

### Objects

```python
from dataclasses import dataclass


@dataclass
class Order:
    user: str
    order_id: int
    price: int


# Finds the collection or makes it. The two names can be left out if it is there already.
orders = db.collection("orders", Order, partition_key="user", id="order_id")

orders.insert(Order("anna", 17, 50))                       # ExistsError if there is one
orders.put(Order("anna", 17, 55))                          # whether there is one or not
order = orders.get(user="anna", order_id=17)               # None if there is none
orders.update(user="anna", order_id=17, set={"price": 60}) # NotFoundError if there is none
was_there = orders.delete(user="anna", order_id=16)

for order in orders.list(user="anna"):                     # sorted by order_id
    print(order)
for order in orders.list():                                # everything, reads the whole database
    print(order)
```

If the new value depends on the old one, `update` is not enough. Then say which version the change is based on:

```python
while found := orders.get_with_version(user="anna", order_id=17):
    order, version = found
    order.price += 1
    try:
        orders.replace(order, version)
        break
    except staticdb.ChangedError:  # Somebody else was faster, so read it again.
        pass
```

- The class can change later. A new field needs a default, and fields that the class does not have any more are ignored.
- A field with a value of another type than the class says is a `StructError`, and nothing is saved.
- A key with the wrong name or type is a `TypeError`.
- A list can go on after an error: `next` tries the same place again. An object that does not fit the class gives its
  error once.

### Files

```python
photos = db.files("photos", partition_key="user", id="name")  # id=("photo_id", int) if it is not text

with open("beach.jpg", "rb") as file:
    photos.insert(file, user="anna", name="beach.jpg")        # bytes or an open file. Also `put`
photo = photos.get(user="anna", name="beach.jpg")             # all of it as bytes, or None
with photos.get_stream(user="anna", name="beach.jpg") as stream:
    start = stream.read(1000)
for photo in photos.list(user="anna"):                        # does not read the files themselves
    print(photo)                                              # {'user': 'anna', 'name': 'beach.jpg', 'size': 1234}
was_there = photos.delete(user="anna", name="beach.jpg")
```

`insert` and `put` also take `size=`. Then there is certain to be room for all of it, and a file that ends too early is
an error.

### Transactions

```python
with db.transaction() as t:  # Saved at the end of the block, or not at all after an exception
    t.insert(orders, Order("anna", 18, 20))
    t.update(orders, user="anna", order_id=17, set={"price": 0})
    t.insert(photos, b"...", user="anna", name="cat.jpg")
    t.delete(photos, user="anna", name="beach.jpg")
```

There are also `t.put` and `t.replace`. If somebody else was faster, the end raises `ChangedError` or `ExistsError`, and all
of the block can be tried again.

### The database

```python
db.names()                     # the names of all collections
db.drop("orders")              # deletes a collection for ever, and says whether there was one
db.compact()                   # frees the space of old data right away, which can take long
db.stores()                    # see Monitoring
db.set_limit(1, 200 * 2**30)   # another limit for store 1
db.missing()                   # stores that were missing when it was opened
```

Several threads can use everything at once. There is no `async` version, so use `await asyncio.to_thread(orders.put, order)`.
A process that was forked has to open the database itself.

`help(staticdb)` shows the documentation of every function.

## Rust

The functions are `async` and work with any runtime.

### Open and close

```rust
use staticdb::{Database, Folder, Options};

let db = Database::open("my-data").await?; // makes it if there is none
db.close().await; // only after this is it certain that it can be opened again

let mut options = Options::default(); // see Settings
options.cache_memory = 1 << 30;
let folders = [Folder::with_limit("D:/data", 500 << 30), Folder::new("E:/data")];
let db = Database::open_with(folders, options).await?;

let db = Database::open("shop.toml").await?; // the same from a config file, see there
```

### Structs

```rust
use serde::{Deserialize, Serialize};
use staticdb::Record;

#[derive(Serialize, Deserialize, Record)]
struct Order {
    #[partition_key] // optional
    user: String,
    #[id]
    order_id: u64,
    price: u32,
}

let orders = db.collection::<Order>("orders").await?; // finds it or makes it

orders.insert(&order).await?; // `Exists` if there is one
orders.put(&order).await?; // whether there is one or not
let order: Option<Order> = orders.get(("anna", 17)).await?;
orders.update(("anna", 17), |order| order.price += 5).await?; // `NotFound` if there is none
let was_there: bool = orders.delete(("anna", 16)).await?;

let mut list = orders.list("anna")?; // sorted by ID. `list_all()?` gives everything
while let Some(order) = list.next().await? {
    println!("{}: {}", order.order_id, order.price);
}
```

An address is a pair of the partition key and the ID, or only the ID if the struct has no partition key. The compiler
checks the types.

The function in `update` can run more than once, if somebody else changes the order at the same time. For a change that
takes long or needs `await`, say which version it is based on:

```rust
if let Some((mut order, version)) = orders.get_with_version(("anna", 17)).await? {
    order.price = new_price(&order).await;
    orders.replace(&order, version).await?; // `Changed` if somebody else was faster
}
```

- A struct can change later. A new field needs `#[serde(default)]`, unless it is an `Option`. Fields that the struct does
  not have any more are ignored, and are gone once the object is saved again.
- `Collection` and `Files` are cheap to clone and can be kept. To use the `Database` in several tasks, put it in an `Arc`.

### Files

```rust
let photos = db.files("photos", ("user", "name")).await?; // `("photo_id", KeyType::Number)` if it is not text

photos.insert(("anna", "beach.jpg"), file, Some(size)).await?; // everything that is `AsyncRead`. Also `put`
let photo: Option<Arc<[u8]>> = photos.get(("anna", "beach.jpg")).await?; // all of it in memory
let stream = photos.get_stream(("anna", "beach.jpg")).await?; // is `AsyncRead` too, and knows its `size()`
let mut list = photos.list("anna")?; // or `list_all()?`
while let Some(photo) = list.next().await? {
    println!("{:?} has {} bytes", photo.id, photo.size);
}
let was_there = photos.delete(("anna", "beach.jpg")).await?;
```

The size can be `None`. If it is given, there is certain to be room for all of it, and a file that ends too early is an
error.

### Transactions

```rust
let mut t = db.transaction();
t.insert(&orders, &order)?;
t.update(&orders, ("anna", 17), |order| order.price = 0).await?;
t.insert_file(&photos, ("anna", "cat.jpg"), file, None).await?;
t.delete_file(&photos, ("anna", "beach.jpg"))?;
t.commit().await?; // without this, nothing is saved
```

There are also `put`, `replace`, `delete` and `put_file`. If somebody else was faster, `commit` gives `Changed` or `Exists`,
and the whole transaction can be made again.

### The database

```rust
db.names(); // the names of all collections
db.drop_collection("orders").await?; // deletes it for ever, and says whether there was one
db.compact().await?; // frees the space of old data right away, which can take long
db.stores(); // see Monitoring
db.set_limit(1, 200 << 30)?; // another limit for store 1
db.missing(); // stores that were missing when it was opened
db.recovery(); // how many commits were read back from the log when it was opened
```

`cargo doc -p staticdb --open` shows the documentation of every function, with the errors of each one.

## Errors

In Python, all of them are a `staticdb.Error`.

| Rust | Python | What it means | What to do |
|---|---|---|---|
| `Exists` | `ExistsError` | `insert`: there is one with the same keys | |
| `NotFound` | `NotFoundError` | `update`: there is none with these keys | |
| `Changed` | `ChangedError` | Somebody else has changed the object since it was read | Read it again and try again |
| `Invalid` | `InvalidError` | Something that was given is not allowed, or the collection was dropped | |
| `Config` | `ConfigError` | The [config file](#config-file) cannot be used | The text says which line is wrong, and why |
| `TooLarge` | `TooLargeError` | Something is over its [limit](#limits) | |
| `Struct` | `StructError` | The object does not fit the struct or class | |
| `Input` | The exception of the file | The file that is saved could not be read | |
| `NotSaved` | `NotSavedError` | Writing failed, and nothing has changed. If it is about one store, the text begins with `store 2: ` | Try again |
| `ResultUnknown` | `ResultUnknownError` | It may have been saved or not. If it is about one store, the text begins with `store 2: ` | Open the database again and look |
| `StoreFull` | `StoreFullError` | This store has no room | Delete something, or raise the limit |
| `Unavailable` | `UnavailableError` | The database is closed, a folder is missing, or a flush has failed | Open it again, with all folders |
| `Missing` | `MissingError` | A folder of the database was not given | Give all folders |
| `Locked` | `LockedError` | Somebody else has the database open | Close it there |
| `Damaged` | `DamagedError` | A file does not contain what was written to it | Use a backup. Everything else can still be read |
| `Io` | `IoError` | The disk could not be used. If it is about one store, the text begins with `store 2: ` | |

That there is no object is not an error of `get`, which gives `None` then.

If a program never got the answer, for example because it stopped waiting, the change may have been saved. Trying an
`insert` again can then give `Exists` because of the program's own object.

## Settings

They are given each time the database is opened, and are not saved in it. The best place for them is a
[config file](#config-file), because then all programs and the command line use the same ones. In Rust, they are also fields
of `Options`, and in Python, arguments of `staticdb.open` with the same names. There, sizes are numbers of bytes.

| Setting | Normal | What it does |
|---|---|---|
| `limit` of a folder | 80% of the disk | How much it may take, at least 4 GB. New values are refused at 90% of it, or a bit earlier if it is small |
| `cache_memory` | 256 MB | How much memory each folder can take to keep objects, so that reading them again needs no disk |
| `stream_memory` | 256 MB | How much memory all streams can take together. If it is used up, new ones wait |
| `stream_buffer` | 255 KB | How much a stream reads or writes at once. Each stream has two of these buffers |
| `largest_value` | 1 GB | The largest object or file |
| `without_missing` | No | Opens the database although a folder is missing. What is in it gives `Unavailable`, and no collection can be made or dropped |

The limits when a database is made also decide which share of the data each folder gets. That does not change later.

## Config file

One file says where the database is and how it is opened. Its name ends with `.toml`, and it is opened instead of the folders:
`staticdb shop.toml` on the command line, `staticdb.open("shop.toml")` in Python and `Database::open("shop.toml")` in Rust.

```toml
# shop.toml
folders = [
  { path = "D:/data", limit = "500 GB" },  # At most this much is stored here.
  { path = "E:/data" },                    # Without a limit, it is 80% of the disk.
]

# All of these can be left out. This is what they are then.
cache_memory = "256 MB"    # For each folder: objects that are kept in memory
stream_memory = "256 MB"   # For all uploads and downloads of large files together
stream_buffer = "255 KB"   # How much of a file is read or written at once
largest_value = "1 GB"     # The largest object or file
without_missing = false    # Whether it opens although a folder is missing
```

- **Sizes** are a whole number and `KB`, `MB`, `GB` or `TB`, in quotes. As in Windows, 1 GB is 1,024 MB. A number without a unit
  is an error, so nobody has to guess what it means.
- **Paths** are written with `/`, also in Windows. One like `data` begins at the folder of the config file, wherever the program
  is started.
- **It is opened alone.** All folders and settings are in it, so giving others in addition is an error.
- **Mistakes** are errors that name the line, also a setting that does not exist.
- **Limits** can be changed later, and count from the next time the database is opened. Folders cannot be added, and always have
  to be all there. If one is lost, take it out of the file and set `without_missing = true` to read the rest.

## Monitoring

`stores()` gives these numbers for each folder:

| Name | What it says |
|---|---|
| `store` | The number of the store, which never changes |
| `limit`, `used`, `free` | How many bytes it may take, takes now, and can still take before it is full |
| `fill` | Normal, a warning from 80% on, or full |
| `is_stopped` | A flush has failed, so changes are refused until the database is opened again |
| `refused` | How many changes were refused because it was full |
| `large_values` | How many values are over 255 KB |
| `unmerged_tables` | How many tables wait to be merged. With more than 8, saving is slowed down |
| `saves`, `save_time` | How many times it has flushed commits, and how long that took in total |

## Limits

1 GB is 1,024 MB here, and 1 MB is 1,024 KB.

| What | Limit |
|---|---|
| Partition key and ID together | 65,529 bytes. Neither can be empty |
| Name of a collection or a key | 1 to 255 bytes, without control characters |
| Collections | 10,000. For one per user, use a partition key instead |
| Object or file | 1 GB, see `largest_value` |
| Transaction | 64 MB, without the values over 255 KB, and 1 MB of checks. That is enough to `insert`, `update` or `replace` about 17,000 objects with short keys |
| Programs that have a database open | One at a time |
