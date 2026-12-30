# Architecture

How StaticDB works today, on a few pages. How to use it is in [API](./api.md). Every detail, the reasons, the exact
bytes of the files and what comes next are in the [design and plan](./rust-engine-design.md).

StaticDB is a library, not a server. A program opens a database, which is one folder on each SSD, and the threads of
the library do the work inside of that program. A [config file](./api.md#config-file) can say which folders these are, so
that all programs open the database in the same way.

## Layers

```mermaid
flowchart TD
    cli["staticdb-cli<br/>command line"] --> store
    python["staticdb-python<br/>Python package"] --> store
    rust["staticdb<br/>Rust library"] --> store
    store["staticdb-store<br/>collections, and which SSD has what"]
    store --> disk1["staticdb-disk<br/>store 1"]
    store --> disk2["staticdb-disk<br/>store 2"]
    disk1 --> files1["staticdb-files<br/>folder on SSD 1"]
    disk2 --> files2["staticdb-files<br/>folder on SSD 2"]
```

| Crate | Its job | What it does not know |
|---|---|---|
| `staticdb`, `staticdb-python`, `staticdb-cli` | Turn structs, dataclasses and sentences into bytes and back | Where anything is |
| `staticdb-store` | Reads the config file, knows the collections, turns an address into a key, and picks the SSD for it | What is inside a folder |
| `staticdb-disk` | Everything about one folder: saves and finds the bytes of a key, and survives crashes | Collections, structs and other folders |
| `staticdb-files` | Reads and writes files, with checksums | Keys and commits |
| `staticdb-bitmap` | Which parts of the large file are free | Everything else |
| `staticdb-types` | Keys, versions and errors, which all others share | Files |
| `staticdb-derive` | The macro `#[derive(Record)]` for `staticdb` | Everything else |

A crate only uses the ones below it. Programs only use the three at the top, and the others can change at any time.

One word has two meanings: a **store** is one folder with all that belongs to it, as in the error "store 1 is full". The
crate `staticdb-store` is what puts all of the stores together.

## Where an object is

Every object is in a **collection**, which is like a table. In it, the object is found by its **partition key** and its
**ID**, or only by its ID if the collection has no partition key.

```mermaid
flowchart LR
    address["orders<br/>user = anna, order_id = 17"] -->|hash of anna| partition["partition<br/>0 to 65,535"]
    partition -->|table in memory| store["store 2"]
    store -->|key| object["the bytes<br/>of the order"]
```

1. The partition key is hashed. The first 16 bits of the hash are the **partition**. Without a partition key, the ID is
   hashed instead.
2. A table says which store has this partition. It was made together with the database, and gives each store as many
   partitions as fit its share of all size limits. With limits of 500 GB and 250 GB, the first one gets two thirds of
   them, so both fill up at about the same time. It never changes, so no folder can be added later.
3. The store gets one key, made from the partition key, the number of the collection and the ID. For it, that is just
   bytes.

So everything with the same partition key is on the same SSD, in all collections. That is why it can be listed quickly
and changed together, and also why it has to fit on one SSD.

## The files of a store

```
my-data/
├── STORE         all stores of the database, who has which partitions, and all collections
├── LOCK          keeps a second program from opening it
├── MANIFEST      which parts of pages.dat are in use, and for what
├── wal/          the newest changes, until they are in pages.dat too
└── pages.dat     all data
```

- **`pages.dat`** is divided into slots of 64 KB, and each slot into blocks of 4 KB with a checksum. A slot that is in
  use is never written over. New data goes into free slots, and the old ones become free after that.
- **`wal/`** is the write-ahead log. It is only read when a database is opened.
- **`STORE`** is the same in all folders, except for the number of the store. If they differ after a crash, the newest one
  counts.

[File formats](./rust-engine-design.md#file-formats) has every byte of them.

## Saving

```mermaid
sequenceDiagram
    participant P as Program
    participant W as Writer thread
    participant L as wal/
    participant M as Memory table
    participant D as pages.dat
    P->>W: commit
    W->>W: collects all that wait, checks versions
    W->>L: writes all of them, with one flush
    W->>M: now others can read them
    W-->>P: saved
    M->>D: later, in the background
```

1. All changes of a commit have the same partition key, so they go to one store. Each store has one writer thread.
2. The writer takes all commits that are waiting, writes them to the log and flushes once. So many small commits at the
   same time cost little more than one.
3. Only then can others see the changes, and the program gets its answer. **Nobody ever reads something that a power cut
   could still take away.**
4. Once the memory table has 128 MB, it is written to `pages.dat` as a **sorted table**, and its part of the log is
   deleted.

`insert`, `update` and `replace` say which version of the object they are based on. The writer checks that right before
it saves them. If somebody else was faster, nothing is saved. `update` then starts again by itself, see
[two saves at the same time](./rust-engine-design.md#two-saves-at-the-same-time).

## Reading

A read looks in these places and stops at the first one that has the key:

1. the memory tables, with the newest changes
2. the cache, with objects that were read or saved before
3. the sorted tables on the SSD, from the newest to the oldest

The first two need no disk thread. For the third, an index in memory says which block of a table to read, and filters
rule out most tables that do not have the key. A read never waits for a commit, and never sees half of one.

**Lists** of one partition key are quick, because its objects are next to each other in every table, sorted by ID. A list
of a whole collection reads everything in the database. Both are read in small parts, so they need little memory, and
in between they hold nothing open.

## Merging

Sorted tables are never changed. An object that was replaced or deleted is still in an older table, so a thread merges
tables in the background and leaves out what is old:

```
memory → new tables      any of them can have any key. From 4 on, they are merged
         levels          each is ten times as large as the one above it, and has each key only once
```

If saving is faster than merging for a long time, commits are slowed down. `compact` merges everything at once.

## Large values

A value over 255 KB gets slots of its own in `pages.dat`, and the sorted table only says which value it is. So it can
be streamed, merging does not copy it, and its room is free as soon as it is deleted.

An upload is written to free slots while it arrives. Nobody can see it before the commit at the end. If it breaks off,
the slots are simply free again. A download keeps its slots until it ends, even if the file was replaced meanwhile.

## Collections

The list of all collections is in memory, and in `STORE` in every folder. Creating or dropping one writes that file to
one folder after the other. A new collection can be used once all of them have it.

A dropped collection is gone at once, however large it was. Each store then removes its objects in the background. A new
collection with the same name has another number, so it starts empty.

## When something goes wrong

| What happens | What StaticDB does |
|---|---|
| The program or the computer crashes | The next opening reads the log again. All confirmed commits are there. One that was cut off is left out as a whole |
| Writing to the log fails | The commit gives `NotSaved`. Nothing has changed |
| A flush fails | Nobody can know what is on the SSD. The commit gives `ResultUnknown`, and this store refuses changes until the database is opened again |
| A block is damaged | Its checksum does not fit, and reading it gives `Damaged`, never wrong data. The rest can still be read |
| A folder is missing | The database does not open. With `without_missing` it does, and what is in that folder gives `Unavailable`, never "not found" |
| A store is full | It refuses new values with `StoreFull`. Reading and deleting still work, and other stores go on |
| An SSD dies | Its data is lost. StaticDB has no second copy, so use a RAID or make backups: close the database and copy all of its folders together |

All of this relies on the SSD keeping what it says it has flushed. More is in
[Recovery](./rust-engine-design.md#recovery).

## Space and memory

**Space.** Each store has a limit, 80% of its disk unless the program or the [config file](./api.md#config-file) gives
another one. It counts as full at 90% of that limit, or earlier if the limit is small, because deleting and merging need
some room too.

**Memory,** with the normal [settings](./api.md#settings). 1 GB is 1,024 MB:

| What | At most | For |
|---|---|---|
| Memory tables | about 256 MB | each store |
| Cache of objects | 256 MB, `cache_memory` | each store |
| Indexes and filters | 512 MB | each store |
| Buffers of all streams | 256 MB, `stream_memory` | the database |

There are also about 150 bytes for each large value, and commits that are waiting. `get` reads a large file into
memory as a whole, so use `get_stream` for those.

## Threads

Whoever waits does not need a thread. The functions of the Rust library are `async` and work with any runtime, because
the disk work runs on threads of StaticDB itself. Each store has:

| Threads | Work |
|---|---|
| 1 | Writes and flushes the log |
| 16 | Read from `pages.dat`, and write uploads to it |
| 1 | Flushes uploads |
| 1, and 1 more at times | Write full memory tables, and put their objects in the cache |
| 1, and up to 4 more | Merge tables |

Creating, dropping and opening each use a thread that ends when it is done.

## Finding your way in the code

| To change | Begin in |
|---|---|
| The functions for Rust | `crates/staticdb/src/collection.rs`, `files.rs`, `transaction.rs` |
| The functions for Python | `crates/staticdb-python/python/staticdb/__init__.py` |
| The sentences of the command line | `crates/staticdb-cli/src/sentence.rs` reads them, `shell.rs` does them |
| How a key is made | `crates/staticdb-store/src/address.rs` |
| The config file | `crates/staticdb-store/src/config.rs` |
| Which store gets what | `crates/staticdb-store/src/partitions.rs`, `placement.rs`, `router.rs` |
| The threads and queues of a store | `crates/staticdb-disk/src/worker.rs` |
| What a store does, without threads | `crates/staticdb-disk/src/store/` |
| Merging | `crates/staticdb-disk/src/compaction.rs` |
| Slots, blocks and files | `crates/staticdb-files/src/pages.rs`, `slots.rs`, `disk.rs` |

[Modules](./rust-engine-design.md#modules) has all of them.

`cargo test` runs all tests except those of the Python package, which `uv run pytest` runs in `crates/staticdb-python`.
Files are only touched in `disk.rs`, so the tests can swap in a disk that fails or loses power at any moment. GitHub runs
everything on Linux and Windows for each pull request.
